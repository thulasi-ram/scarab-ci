//! Named plugin connections on the admin API (ADR 0097 §5, §8, s1): a slot
//! whose manifest declares `multiple` holds several named connections; the
//! routes from before name `default` only; the list groups each slot's
//! connections; an upgrade or an uninstall takes their credentials with them;
//! `whoami` tells the plugin each slot's names and nothing else.
//!
//! Over HTTP with the broker tests' harness ([`super::broker_proxy`]): real
//! Postgres, the fake token verifier and the fake secret store. The plugin
//! is the Argo CD fixture with `multiple` on its `argocd` slot and a second
//! `multiple` slot, `grafana`, with the same read rules.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};

use scarab_plugin::PluginStore;
use scarab_secrets::SecretProvider;
use scarab_server::step_up::ops::{OpInput, PLUGIN_CONNECTION_DELETE, PLUGIN_CONNECTION_PUT};
use scarab_server::test_support::{argocd_fetcher, manifest_sha256, ARGOCD_MANIFEST};

use super::broker_proxy::{
    admin, harness_with, install, plugin_scope, send, Harness, ARGO_TOKEN, REPO,
};

/// The installed image.
fn image() -> String {
    format!("{REPO}@sha256:{}", "a".repeat(64))
}

/// The multi-connection manifest's file at `commit` (one character, 40 times).
pub(super) fn multi_at(commit: char) -> String {
    format!(
        "github.com/acme/plugins//argocd-multi/manifest.json@{}",
        commit.to_string().repeat(40)
    )
}

/// The Argo CD manifest with `edit` applied, as a file.
fn manifest_with(edit: impl FnOnce(&mut Value)) -> String {
    let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    edit(&mut m);
    m.to_string()
}

/// The Argo CD manifest with `multiple` on `argocd` and a second `multiple`
/// slot `grafana` with the same read rules.
pub(super) fn multi_manifest() -> String {
    manifest_with(|m| {
        let slots = m["connections"].as_array_mut().unwrap();
        slots[0]["multiple"] = json!(true);
        let mut grafana = slots[0].clone();
        grafana["name"] = json!("grafana");
        slots.push(grafana);
    })
}

/// [`multi_manifest`] without its `grafana` slot.
pub(super) fn multi_without_grafana() -> String {
    manifest_with(|m| {
        m["connections"][0]["multiple"] = json!(true);
    })
}

/// [`multi_manifest`] with `multiple` dropped from `argocd`.
fn multi_without_argocd_multiple() -> String {
    manifest_with(|m| {
        let slots = m["connections"].as_array_mut().unwrap();
        let mut grafana = slots[0].clone();
        grafana["name"] = json!("grafana");
        grafana["multiple"] = json!(true);
        slots.push(grafana);
    })
}

/// The broker tests' harness, with the multi-connection manifest served at
/// [`multi_at`]`('1')`, and the upgrades of it at `'2'` (no `grafana`),
/// `'3'` (no `multiple` on `argocd`) and `'4'` (the same file again).
pub(super) async fn multi_harness() -> Option<Harness> {
    harness_with(|st| {
        let fetcher = argocd_fetcher();
        fetcher.serve(&multi_at('1'), &multi_manifest());
        fetcher.serve(&multi_at('2'), &multi_without_grafana());
        fetcher.serve(&multi_at('3'), &multi_without_argocd_multiple());
        fetcher.serve(&multi_at('4'), &multi_manifest());
        st.with_library_fetcher(Arc::new(fetcher))
    })
    .await
}

/// Install the multi-connection manifest as `argo` in `acme`; returns (id,
/// token).
pub(super) async fn install_multi(h: &Harness) -> (String, String) {
    let (status, body) = admin(
        &h.public,
        "POST",
        "/v1/orgs/acme/plugins",
        Some(json!({
            "name": "argo",
            "image": image(),
            "source": multi_at('1'),
            "manifest_sha256": manifest_sha256(&multi_manifest()),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = serde_json::from_str::<Value>(&body).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let token = format!("tok-{id}");
    (id, token)
}

/// `PUT …/slots/{slot}/connections/{name}` with `credential`.
pub(super) async fn bind_named(
    h: &Harness,
    slot: &str,
    name: &str,
    base_url: &str,
    credential: &str,
) -> (StatusCode, String) {
    admin(
        &h.public,
        "PUT",
        &format!("/v1/orgs/acme/plugins/argo/slots/{slot}/connections/{name}"),
        Some(json!({ "base_url": base_url, "credential": credential })),
    )
    .await
}

async fn list(h: &Harness) -> Value {
    let (status, body) = admin(
        &h.public,
        "GET",
        "/v1/orgs/acme/plugins/argo/connections",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    serde_json::from_str(&body).unwrap()
}

/// The names bound in `slot`, as the list shows them, in its order.
fn names_in(list: &Value, slot: &str) -> Vec<String> {
    let slot = list
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["slot"] == slot)
        .unwrap_or_else(|| panic!("no slot {slot} in {list}"));
    slot["connections"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect()
}

/// The routes from before named connections bind and remove `default` and
/// nothing else: their DELETE leaves `qa` bound. The named routes bind and
/// remove the one connection they name. Kills: the short DELETE removing
/// every connection of the slot, or the named PUT writing `default`.
#[tokio::test]
async fn the_short_routes_reach_default_only_and_the_named_routes_their_own_name() {
    let Some(h) = multi_harness().await else {
        return;
    };
    install_multi(&h).await;

    let (status, body) = admin(
        &h.public,
        "PUT",
        "/v1/orgs/acme/plugins/argo/connections/argocd",
        Some(json!({ "base_url": "https://argo.default.test", "credential": "t-default" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let put: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(put["slot"], "argocd");
    assert_eq!(put["configured"], json!(true));
    assert_eq!(put["base_url"], "https://argo.default.test");

    let (status, body) = bind_named(&h, "argocd", "qa", "https://argo.qa.test", "t-qa").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let put: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(put["name"], "qa");
    assert_eq!(put["base_url"], "https://argo.qa.test");
    assert_eq!(names_in(&list(&h).await, "argocd"), ["default", "qa"]);

    // The short DELETE removes `default` only.
    let (status, body) = admin(
        &h.public,
        "DELETE",
        "/v1/orgs/acme/plugins/argo/connections/argocd",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    let after = list(&h).await;
    assert_eq!(names_in(&after, "argocd"), ["qa"]);
    assert_eq!(after[0]["configured"], json!(false), "{after}");

    // The named DELETE removes its own name; a name not bound is 404.
    let (status, _) = bind_named(&h, "argocd", "staging", "https://argo.stg.test", "t-s").await;
    assert_eq!(status, StatusCode::OK);
    let qa = "/v1/orgs/acme/plugins/argo/slots/argocd/connections/qa";
    let (status, body) = admin(&h.public, "DELETE", qa, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT, "{body}");
    assert_eq!(names_in(&list(&h).await, "argocd"), ["staging"]);
    let (status, body) = admin(&h.public, "DELETE", qa, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    h.finish().await;
}

/// A name is a DNS-1123 label, the body is strict, and a name other than
/// `default` needs a slot that declares `multiple`. Nothing is bound by a
/// refused request.
#[tokio::test]
async fn a_name_is_a_label_the_body_is_strict_and_other_names_need_multiple() {
    let Some(h) = multi_harness().await else {
        return;
    };
    install_multi(&h).await;
    for name in ["Qa", "a_b", "-x"] {
        let (status, body) = bind_named(&h, "argocd", name, "https://argo.test", "t").await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{name}: {body}");
        assert!(
            body.contains(&format!(
                "connection name `{name}` must be a DNS-1123 label"
            )),
            "{name}: {body}"
        );
    }
    let (status, body) = admin(
        &h.public,
        "PUT",
        "/v1/orgs/acme/plugins/argo/slots/argocd/connections/qa",
        Some(json!({ "base_url": "https://argo.test", "credential": "t", "name": "prod" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("unknown field `name`"), "{body}");
    assert!(names_in(&list(&h).await, "argocd").is_empty());
    assert!(h
        .secrets
        .list_scoped(&plugin_scope())
        .await
        .unwrap()
        .is_empty());
    h.finish().await;

    // The fixture's `argocd` slot does not declare `multiple`.
    let Some(h) = multi_harness().await else {
        return;
    };
    install(&h).await;
    let (status, body) = bind_named(&h, "argocd", "qa", "https://argo.test", "t").await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.contains("multiple"), "{body}");
    let (status, body) = bind_named(&h, "argocd", "default", "https://argo.test", "t").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    h.finish().await;
}

/// A slot holds at most 32 connections: the 33rd is 409 and leaves no
/// secret behind; re-binding one of the 32 still works.
#[tokio::test]
async fn the_thirty_third_connection_of_a_slot_is_409() {
    let Some(h) = multi_harness().await else {
        return;
    };
    install_multi(&h).await;
    for i in 0..scarab_plugin::MAX_CONNECTIONS_PER_SLOT {
        let (status, body) =
            bind_named(&h, "argocd", &format!("c{i}"), "https://argo.test", "t").await;
        assert_eq!(status, StatusCode::OK, "c{i}: {body}");
    }
    let (status, body) = bind_named(&h, "argocd", "one-more", "https://argo.test", "t").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        h.secrets.list_scoped(&plugin_scope()).await.unwrap().len(),
        scarab_plugin::MAX_CONNECTIONS_PER_SLOT,
        "the refused bind's secret is deleted"
    );
    let (status, body) = bind_named(&h, "argocd", "c0", "https://argo2.test", "t2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    h.finish().await;
}

/// The list shows each slot's connections `default` first, then by name;
/// the slot's own fields describe `default`; no body carries a credential
/// or its secret key.
#[tokio::test]
async fn the_list_puts_default_first_and_never_shows_a_credential() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, _) = install_multi(&h).await;
    let mut bodies = Vec::new();
    for (name, url, secret) in [
        ("staging", "https://argo.stg.test", "secret-staging-1"),
        ("default", "https://argo.default.test", "secret-default-2"),
        ("qa", "https://argo.qa.test", "secret-qa-3"),
    ] {
        let (status, body) = bind_named(&h, "argocd", name, url, secret).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        bodies.push(body);
    }
    let listed = list(&h).await;
    assert_eq!(names_in(&listed, "argocd"), ["default", "qa", "staging"]);
    assert!(names_in(&listed, "grafana").is_empty());
    let argocd = &listed[0];
    assert_eq!(argocd["multiple"], json!(true));
    assert_eq!(argocd["base_url"], "https://argo.default.test");
    assert_eq!(argocd["connections"][0]["base_url"], argocd["base_url"]);
    assert_eq!(argocd["connections"][1]["base_url"], "https://argo.qa.test");
    assert_eq!(argocd["connections"][1]["credential_set"], json!(true));

    bodies.push(listed.to_string());
    let refs: Vec<String> =
        h.pg.connections(&id)
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.credential_ref)
            .collect();
    assert_eq!(refs.len(), 3);
    for body in &bodies {
        for secret in ["secret-staging-1", "secret-default-2", "secret-qa-3"] {
            assert!(!body.contains(secret), "a credential in {body}");
        }
        for r in &refs {
            assert!(!body.contains(r.as_str()), "a credential key in {body}");
        }
    }
    h.finish().await;
}

/// The step-up summary of a named connection names it, so an admin sees
/// which connection a passkey confirms. (The confirmation's digest covers
/// the concrete path, pinned for every operation by the guard's own tests.)
#[test]
fn a_step_up_summary_names_the_connection() {
    let input = |path: &str, params: &[(&str, &str)]| OpInput {
        method: "PUT".into(),
        path: path.into(),
        params: params
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect(),
        query: vec![],
        body: json!({ "base_url": "https://argo.qa.test", "credential": "(hidden)" }),
    };
    let named = input(
        "/v1/orgs/acme/plugins/argo/slots/argocd/connections/qa",
        &[
            ("org", "acme"),
            ("name", "argo"),
            ("slot", "argocd"),
            ("connection", "qa"),
        ],
    );
    assert_eq!(
        PLUGIN_CONNECTION_PUT.summary(&named).target,
        "acme/argo/argocd/qa"
    );
    assert_eq!(
        PLUGIN_CONNECTION_DELETE.summary(&named).target,
        "acme/argo/argocd/qa"
    );
    let short = input(
        "/v1/orgs/acme/plugins/argo/connections/argocd",
        &[("org", "acme"), ("name", "argo"), ("slot", "argocd")],
    );
    assert_eq!(
        PLUGIN_CONNECTION_PUT.summary(&short).target,
        "acme/argo/argocd"
    );
}

/// An upgrade that drops a slot deletes every connection in it with its
/// credential, and its review lists each by name; one that drops
/// `multiple` from a slot holding other names is refused in the review.
/// An uninstall deletes every credential left.
#[tokio::test]
async fn an_upgrade_or_an_uninstall_takes_every_named_credential_with_it() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, _) = install_multi(&h).await;
    for (slot, name) in [
        ("argocd", "default"),
        ("argocd", "qa"),
        ("grafana", "qa"),
        ("grafana", "staging"),
    ] {
        let (status, body) = bind_named(
            &h,
            slot,
            name,
            "https://svc.test",
            &format!("t-{slot}-{name}"),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let refs_of = |slot: &'static str| {
        let pg = h.pg.clone();
        let id = id.clone();
        async move {
            pg.connections(&id)
                .await
                .unwrap()
                .into_iter()
                .filter(|c| c.slot == slot)
                .map(|c| c.credential_ref)
                .collect::<Vec<_>>()
        }
    };
    let grafana_refs = refs_of("grafana").await;
    assert_eq!(grafana_refs.len(), 2);

    // Dropping `multiple` from `argocd` while `qa` is bound: refused in the
    // review, before any step-up.
    let (status, body) = admin(
        &h.public,
        "POST",
        "/v1/orgs/acme/plugins/argo/upgrade-fetch",
        Some(json!({ "commit": "3".repeat(40) })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.contains("`qa`"), "{body}");

    let (status, body) = admin(
        &h.public,
        "POST",
        "/v1/orgs/acme/plugins/argo/upgrade-fetch",
        Some(json!({ "commit": "2".repeat(40) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let review: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        review["deleted_connections"],
        json!(["grafana/qa", "grafana/staging"])
    );
    let (status, body) = admin(
        &h.public,
        "POST",
        "/v1/orgs/acme/plugins/argo/upgrade",
        Some(json!({
            "image": image(),
            "source": review["source"],
            "manifest_sha256": review["manifest_sha256"],
            "expected_current_sha256": review["current_manifest_sha256"],
        })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(refs_of("grafana").await.is_empty());
    let left = h.secrets.list_scoped(&plugin_scope()).await.unwrap();
    for r in &grafana_refs {
        assert!(!left.contains(r), "{r} outlived its connection");
    }
    assert_eq!(left.len(), 2, "argocd's two remain: {left:?}");

    let (status, body) = admin(&h.public, "DELETE", "/v1/orgs/acme/plugins/argo", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(h
        .secrets
        .list_scoped(&plugin_scope())
        .await
        .unwrap()
        .is_empty());
    h.finish().await;
}

/// The review lists a connection whose auth scheme its slot no longer
/// takes, as the store deletes it: here `argocd/default` bound as
/// passthrough (`none`, as a slot that was passthrough would have left it)
/// on a slot that takes only `bearer`. Kills: a review that lists dropped
/// slots only, and so shows less than the upgrade deletes.
#[tokio::test]
async fn an_upgrade_review_lists_a_connection_its_slot_no_longer_takes() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (id, _) = install_multi(&h).await;
    for name in ["default", "qa"] {
        let (status, body) = bind_named(&h, "argocd", name, "https://argo.test", "t").await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    sqlx::query(
        "UPDATE plugin_slot_connections SET auth_scheme = 'none'
          WHERE installation_id = $1 AND slot = 'argocd' AND name = 'default'",
    )
    .bind(&id)
    .execute(&h.tdb.pool)
    .await
    .unwrap();

    let (status, body) = admin(
        &h.public,
        "POST",
        "/v1/orgs/acme/plugins/argo/upgrade-fetch",
        Some(json!({ "commit": "4".repeat(40) })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let review: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(review["deleted_connections"], json!(["argocd/default"]));
    h.finish().await;
}

/// `whoami` lists every declared slot with its connection names — `[]` for
/// a slot with nothing bound — and whether each is suspended (ADR 0097 §7),
/// and never a destination, a credential or who suspended it.
#[tokio::test]
async fn whoami_lists_each_slot_s_names_and_nothing_else() {
    let Some(h) = multi_harness().await else {
        return;
    };
    let (_, token) = install_multi(&h).await;
    for name in ["qa", "default"] {
        let (status, body) =
            bind_named(&h, "argocd", name, "https://argo.whoami.test", ARGO_TOKEN).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let req = Request::builder()
        .uri("/_scarab/plugin/v1/whoami")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let (status, body) = admin(
        &h.public,
        "POST",
        "/v1/orgs/acme/plugins/argo/slots/argocd/connections/qa/suspend",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let suspended: Value = serde_json::from_str(&body).unwrap();
    assert!(suspended["suspended_at"].is_i64(), "{body}");
    let (status, _, body) = send(&h.broker, req).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let me: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        me["connections"],
        json!({
            "argocd": [
                { "name": "default", "suspended": false },
                { "name": "qa", "suspended": true }
            ],
            "grafana": []
        })
    );
    assert!(!body.contains("suspended_by"), "{body}");
    assert!(!body.contains("argo.whoami.test"), "{body}");
    assert!(!body.contains(ARGO_TOKEN), "{body}");
    assert!(!body.contains("pc-"), "{body}");
    h.finish().await;
}

/// A re-bind keeps a connection's suspension, and the PUT's answer says so:
/// it is the stored row, not the request's (flow audit 0.24.0 L14). Kills:
/// an API client that rebinds a suspended connection reading it as active.
#[tokio::test]
async fn a_rebind_answers_the_suspension_it_keeps() {
    let Some(h) = multi_harness().await else {
        return;
    };
    install_multi(&h).await;
    let (status, body) = bind_named(&h, "argocd", "qa", "https://argo.qa.test", "t-qa").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, body) = admin(
        &h.public,
        "POST",
        "/v1/orgs/acme/plugins/argo/slots/argocd/connections/qa/suspend",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");

    let (status, body) = bind_named(&h, "argocd", "qa", "https://argo.qa2.test", "t-qa2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let put: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(put["base_url"], "https://argo.qa2.test", "{body}");
    assert!(put["suspended_at"].is_i64(), "{body}");
    assert!(put["suspended_by"].is_string(), "{body}");
    h.finish().await;
}
