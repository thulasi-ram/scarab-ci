//! An installation's open waits and its connections (ADR 0097 §5, §10): a
//! connection an open wait chose is not removed (409, naming the Run and
//! the step), a wait from before choices were stored chose `default`, the
//! open-waits read lists every wait while an uninstall still goes through,
//! and a wait passes only while no connection it chose is suspended.
//!
//! On [`super::gate_connections::multi_world`]: real admission with
//! Postgres as the run store, so the 409 reads the waits Run creation
//! stored.

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_engine::RunId;
use scarab_plugin::{
    ConnectionSuspension, PluginConnection, PluginConnectionAuthScheme, PluginStore,
};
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

/// Suspend (`true`) or resume `argocd/<name>` of `argo`, as the store does
/// for the admin routes.
async fn set_suspended(w: &MultiWorld, name: &str, suspend: bool) {
    let suspension = ConnectionSuspension {
        by: "admin".into(),
        at: 1,
    };
    let now =
        w.pg.set_connection_suspended(&w.id, "argocd", name, suspend.then_some(&suspension), None)
            .await
            .unwrap();
    assert!(now.is_some(), "argocd/{name} is bound");
}

/// A plugin's pass of a wait that chose `argocd/qa` is 409
/// `connection_suspended` while `qa` is suspended, and the wait stays open;
/// after a resume the same Attempt passes. `default`, which the wait did not
/// choose in `argocd`, being suspended does not stop it (flow audit 0.24.0
/// L1). Kills: no check; a check of every connection of the installation;
/// a refusal that ends the wait.
#[tokio::test]
async fn a_wait_does_not_pass_while_a_connection_it_chose_is_suspended() {
    let Some((w, run)) = super::gate_connections::run_choosing_qa().await else {
        return;
    };
    set_suspended(&w, "qa", true).await;
    set_suspended(&w, "default", true).await;
    let attempt = attempt_of(&w.pending().await, "live");
    let pass = json!({ "attempt": attempt, "passed": true, "outputs": { "revision": "abc123" } });

    let (status, body) = release(&w.broker, &run, "live", &w.token, pass.clone()).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("connection_suspended"), "{body}");
    assert!(body["message"].as_str().unwrap().contains("`qa`"), "{body}");
    // Still open, on the same Attempt.
    assert_eq!(attempt_of(&w.pending().await, "live"), attempt);

    set_suspended(&w, "qa", false).await;
    let (status, body) = release(&w.broker, &run, "live", &w.token, pass).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    w.tdb.cleanup().await;
}

/// A fail verdict goes through while the chosen connection is suspended: it
/// only stops the Run (flow audit 0.24.0 L1). Kills: the suspension check
/// made before the verdict is read.
#[tokio::test]
async fn a_wait_fails_while_a_connection_it_chose_is_suspended() {
    let Some((w, run)) = super::gate_connections::run_choosing_qa().await else {
        return;
    };
    set_suspended(&w, "qa", true).await;
    let attempt = attempt_of(&w.pending().await, "live");
    let (status, body) = release(
        &w.broker,
        &run,
        "live",
        &w.token,
        json!({ "attempt": attempt, "passed": false, "reason": "argocd/qa is suspended" }),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    w.tdb.cleanup().await;
}

/// A plugin's pass of a wait whose chosen `argocd/qa` was unbound after the
/// wait opened is 409 `connection_unbound`, and the wait stays open (flow
/// audit 0.25.0 L2). The admin route refuses that unbind while the wait is
/// open, but the scheduler opens a wait before it checks the choice, so an
/// unbind can commit in between; the store call stands in for it. Kills: a
/// pass check that reads only suspensions, which lets the pass through.
#[tokio::test]
async fn a_wait_does_not_pass_once_a_connection_it_chose_is_unbound() {
    let Some((w, run)) = super::gate_connections::run_choosing_qa().await else {
        return;
    };
    let attempt = attempt_of(&w.pending().await, "live");
    let removed = PluginStore::delete_connection(w.pg.as_ref(), &w.id, "argocd", "qa")
        .await
        .unwrap();
    assert!(removed.is_some(), "argocd/qa was bound");

    let pass = json!({ "attempt": attempt, "passed": true, "outputs": { "revision": "abc123" } });
    let (status, body) = release(&w.broker, &run, "live", &w.token, pass).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], json!("connection_unbound"), "{body}");
    assert!(body["message"].as_str().unwrap().contains("`qa`"), "{body}");
    assert_eq!(attempt_of(&w.pending().await, "live"), attempt);
    w.tdb.cleanup().await;
}

/// git-bug 5a5a191: a Rerun reaches a gate again with the name it chose.
/// When that name is no longer bound, the gate fails at once with the
/// reason, on the scheduler pass that reaches it, and the plugin never
/// lists the wait (before, the plugin got a broker 404 and the gate waited
/// until it expired). The scheduler runs under the server's executor
/// decorator with the plugin store, as `main.rs` wires it. Kills: no check
/// at the reach; a check only at Run creation; a refusal that leaves the
/// wait open.
#[tokio::test]
async fn a_rerun_fails_the_gate_at_once_when_its_chosen_name_is_unbound() {
    use std::sync::Arc;

    use scarab_engine::ports::ExecState;
    use scarab_engine::stores::*;
    use scarab_engine::{Clock, Scheduler, StepId, StepStatus};
    use scarab_server::{LogService, SecretInjectingExecutor};
    use scarab_testkit::{FakeExecutor, FakeSecrets, InMemoryObjectStore};

    let Some((w, run)) = super::gate_connections::run_choosing_qa().await else {
        return;
    };
    end_wait(&w, &run).await;
    let (status, body) = remove(&w, "/slots/argocd/connections/qa").await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let live = StepId("live".into());
    scarab_engine::rerun_step(
        w.pg.as_ref(),
        w.clock.as_ref(),
        &run,
        &live,
        Some("ada".into()),
    )
    .await
    .expect("the gate is rerun");

    let backend = Arc::new(FakeExecutor::new());
    backend.script_outcome(ExecState::Succeeded);
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        w.pg.clone(),
    ));
    let exec =
        SecretInjectingExecutor::new(backend, w.pg.clone(), Arc::new(FakeSecrets::new()), logs)
            .with_plugins(w.pg.clone());
    let sched = Scheduler::new(
        w.pg.as_ref(),
        w.clock.as_ref() as &dyn Clock,
        &exec,
        "sched",
    );
    // No clock moves: the gate fails on the passes that reach it, not at
    // its expiry 600 s on.
    for _ in 0..3 {
        sched.tick(&run).await.unwrap();
    }

    let gate =
        w.pg.steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step == live)
            .expect("the gate");
    assert_eq!(gate.status, StepStatus::Failed);
    let attempts = w.pg.attempts_of_step(&run, &live).await.unwrap();
    let detail = attempts
        .last()
        .unwrap()
        .failure_detail
        .clone()
        .unwrap_or_default();
    assert!(
        detail.contains("connection `qa` of slot `argocd`") && detail.contains("no longer bound"),
        "{detail}"
    );
    assert_eq!(w.pending().await["gates"], json!([]));
    w.tdb.cleanup().await;
}
