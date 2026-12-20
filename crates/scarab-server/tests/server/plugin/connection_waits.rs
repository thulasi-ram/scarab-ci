//! An installation's open waits and its connections (ADR 0097 §5, §10): a
//! connection an open wait chose is not removed (409, naming the Run and
//! the step), a wait from before choices were stored chose `default`, and
//! the open-waits read lists every wait while an uninstall still goes
//! through.
//!
//! On [`super::gate_connections::multi_world`]: real admission with
//! Postgres as the run store, so the 409 reads the waits Run creation
//! stored.

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_engine::RunId;
use scarab_plugin::{PluginConnection, PluginConnectionAuthScheme, PluginStore};
use scarab_server::test_support::manifest_sha256;

use super::connections::{multi_at, multi_manifest};
use super::gate_connections::{gate_pipeline, multi_world, MultiWorld};
use super::gates::{attempt_of, call, image, release};

/// `DELETE /v1/orgs/acme/plugins/argo{path}`.
async fn remove(w: &MultiWorld, path: &str) -> (StatusCode, Value) {
    call(
        &w.public,
        "DELETE",
        &format!("/v1/orgs/acme/plugins/argo{path}"),
        None,
        None,
    )
    .await
}

/// End `run`'s wait of `live`: the plugin fails it.
async fn end_wait(w: &MultiWorld, run: &RunId) {
    let attempt = attempt_of(&w.pending().await, "live");
    let (status, body) = release(
        &w.broker,
        run,
        "live",
        &w.token,
        json!({ "attempt": attempt, "passed": false, "reason": "not yet" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    w.drive(run).await;
}

/// ADR 0097 §5: removing `argocd/qa` while an open wait chose it is 409,
/// naming the Run and the step; `argocd/staging` and `grafana/qa`, which
/// the wait did not choose, go, and so does `argocd/qa` of an installation
/// of the same name in another org; once the wait ends, `argocd/qa` goes
/// too. Kills: no check; a check by name alone (`grafana/qa`); the waits
/// read without the org (the releaser `plugin:argo` is the same in both);
/// counting ended waits.
#[tokio::test]
async fn removing_a_chosen_connection_is_409_until_its_wait_ends() {
    let Some(w) = multi_world(&[
        ("argocd", "default"),
        ("argocd", "qa"),
        ("argocd", "staging"),
        // `grafana` holds `qa` too, and `default`, which the Step uses there
        // because it names none (a slot without `default` refuses the Run).
        ("grafana", "default"),
        ("grafana", "qa"),
    ])
    .await
    else {
        return;
    };
    let run = w.created(&gate_pipeline("argocd: qa")).await;

    let (status, body) = remove(&w, "/slots/argocd/connections/qa").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("connection_chosen_by_open_waits"));
    let message = body["message"].as_str().unwrap();
    assert!(
        message.contains(&run.0) && message.contains("step `live`"),
        "{message}"
    );
    for path in [
        "/slots/argocd/connections/staging",
        "/slots/grafana/connections/qa",
    ] {
        let (status, body) = remove(&w, path).await;
        assert_eq!(status, StatusCode::NO_CONTENT, "{path}: {body}");
    }

    // `argo` in org `globex`, with its own `argocd/qa` and no open wait.
    let (status, body) = call(
        &w.public,
        "POST",
        "/v1/orgs/globex/plugins",
        None,
        Some(json!({
            "name": "argo",
            "image": image(),
            "source": multi_at('1'),
            "manifest_sha256": manifest_sha256(&multi_manifest()),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    w.pg.put_connection(&PluginConnection {
        installation_id: body["id"].as_str().unwrap().into(),
        slot: "argocd".into(),
        name: "qa".into(),
        base_url: "https://qa.globex.test".into(),
        auth_scheme: PluginConnectionAuthScheme::Bearer,
        credential_ref: "ref-globex-qa".into(),
        ca_pem: None,
        updated_by: "test".into(),
        updated_at: 0,
        suspended: None,
    })
    .await
    .unwrap();
    let (status, body) = call(
        &w.public,
        "DELETE",
        "/v1/orgs/globex/plugins/argo/slots/argocd/connections/qa",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "another org's: {body}");

    end_wait(&w, &run).await;
    let (status, body) = remove(&w, "/slots/argocd/connections/qa").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    w.tdb.cleanup().await;
}

/// Audit 12: a name already gone is 404, even while an open wait still
/// names it: the 409 is for a connection that is bound. Kills: a removal
/// of nothing answered "remove it once they end".
#[tokio::test]
async fn removing_a_name_already_gone_is_404_while_a_wait_names_it() {
    let Some(w) = multi_world(&[("argocd", "default"), ("argocd", "qa")]).await else {
        return;
    };
    w.created(&gate_pipeline("argocd: qa")).await;
    assert!(w
        .pg
        .delete_connection(&w.id, "argocd", "qa")
        .await
        .unwrap()
        .is_some());
    let (status, body) = remove(&w, "/slots/argocd/connections/qa").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    w.tdb.cleanup().await;
}

/// ADR 0097 §10: the upgrade review lists the open waits on the
/// connections it deletes, and does not refuse: an upgrade that drops
/// `grafana` deletes `grafana/default` and `grafana/qa`, and names the wait
/// that chose `grafana: qa`. Kills: the review without the open waits.
#[tokio::test]
async fn the_upgrade_review_lists_the_open_waits_on_connections_it_deletes() {
    let Some(w) = multi_world(&[
        ("argocd", "default"),
        ("grafana", "default"),
        ("grafana", "qa"),
    ])
    .await
    else {
        return;
    };
    let run = w.created(&gate_pipeline("grafana: qa")).await;
    let (status, body) = call(
        &w.public,
        "POST",
        "/v1/orgs/acme/plugins/argo/upgrade-fetch",
        None,
        Some(json!({ "commit": "2".repeat(40) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["deleted_connections"],
        json!(["grafana/default", "grafana/qa"])
    );
    let waits = body["open_waits_on_deleted_connections"]
        .as_array()
        .unwrap();
    assert_eq!(waits.len(), 1, "{body}");
    assert_eq!(waits[0]["run_id"], json!(run.0));
    assert_eq!(waits[0]["step"], json!("live"));
    assert_eq!(
        waits[0]["connections"],
        json!({ "argocd": "default", "grafana": "qa" })
    );
    w.tdb.cleanup().await;
}

/// A gate from before choices were stored (`gate_connections` NULL) chose
/// `default` of every slot: removing `argocd`'s `default` through the short
/// route is 409. Kills: NULL not read as `default`, which would let every
/// wait from before the migration lose its connection.
#[tokio::test]
async fn a_gate_with_no_stored_choice_blocks_removing_default() {
    let Some(w) = multi_world(&[("argocd", "default")]).await else {
        return;
    };
    let run = w.created(&gate_pipeline("")).await;
    sqlx::query("UPDATE step_runs SET gate_connections = NULL WHERE run_id = $1")
        .bind(&run.0)
        .execute(&w.tdb.pool)
        .await
        .unwrap();

    let (status, body) = remove(&w, "/connections/argocd").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("connection_chosen_by_open_waits"));
    w.tdb.cleanup().await;
}

/// ADR 0097 §10: the open-waits read lists each wait with its Run, step,
/// when it opened and the chosen connection of every slot; uninstalling
/// with the wait open still goes through. Kills: an uninstall that refuses;
/// a read without the stored choice.
#[tokio::test]
async fn open_waits_list_and_uninstall_still_succeeds() {
    let Some(w) = multi_world(&[("argocd", "default"), ("argocd", "qa")]).await else {
        return;
    };
    let run = w.created(&gate_pipeline("argocd: qa")).await;

    let (status, body) = call(
        &w.public,
        "GET",
        "/v1/orgs/acme/plugins/argo/open-waits",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["truncated"], json!(false));
    let waits = body["waits"].as_array().unwrap();
    assert_eq!(waits.len(), 1, "{body}");
    assert_eq!(waits[0]["run_id"], json!(run.0));
    assert_eq!(waits[0]["step"], json!("live"));
    assert!(waits[0]["waiting_since"].is_i64(), "{body}");
    // The Run's project, which a link to the Run's page names.
    let project: Option<String> =
        sqlx::query_scalar("SELECT tenant_project FROM runs WHERE id = $1")
            .bind(&run.0)
            .fetch_one(&w.tdb.pool)
            .await
            .unwrap();
    let project = project.expect("the Run has a project");
    assert_eq!(waits[0]["project"], json!(project));
    assert_eq!(
        waits[0]["connections"],
        json!({ "argocd": "qa", "grafana": "default" })
    );

    let (status, body) = remove(&w, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    w.tdb.cleanup().await;
}
