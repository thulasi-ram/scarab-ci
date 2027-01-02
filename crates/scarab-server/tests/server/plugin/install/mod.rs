//! Plugins end to end over HTTP (ADR-0072, MMP slice d1): an org admin
//! fetches a plugin's manifest from its git source, installs it by image
//! digest with the manifest hash they reviewed, and the plugin proves
//! who it is to the CredentialBroker's own router (`whoami`) — refused when
//! its token maps to nothing, and from the very next request once killed.
//! Report ingest went with the Deployment record (ADR-0074).
//!
//! Every plugin installs the same way, the Argo CD plugin included.
//!
//! Real Postgres for every store; the fakes are the token verifier (it
//! stands in for TokenReview, a true external — slice d2) and the forge a
//! manifest is read from (`StaticFetcher`, so no test makes a network call);
//! the clock is a `FakeClock`. Each test gets its own database (`migrated_db`) and skips
//! cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

mod broker_access;
mod contract;
mod third_party;
mod unreadable;
mod upgrade;
mod upgrade_step_up;

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{Binding, BindingOrigin, Principal, Role, Scope};
use scarab_plugin::{PluginTokenVerifier, TokenRejected, VerifiedServiceAccount};
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::test_support::{
    argocd_fetcher, argocd_install_body, manifest_sha256, StaticFetcher, ARGOCD_MANIFEST,
    ARGOCD_MANIFEST_SOURCE,
};
use scarab_server::{broker, router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, InMemoryDb, InMemoryObjectStore, InMemoryRbac, InMemorySessions,
    SeedRoles,
};

const CLOCK_START_MS: i64 = 1_000_000;

const REPO: &str = "ghcr.io/thulasi-ram/scarab-plugin-argocd";

const NAMESPACE: &str = "scarab-plugins";

fn image() -> String {
    format!("{REPO}@sha256:{}", "a".repeat(64))
}

/// Stands in for TokenReview: `tok-<id>` is the projected token of
/// installation `<id>`'s ServiceAccount in the plugin namespace;
/// `foreign-<id>` is the same ServiceAccount name in another namespace;
/// anything else is rejected.
struct FakeTokenReview;

#[async_trait::async_trait]
impl PluginTokenVerifier for FakeTokenReview {
    async fn verify(&self, token: &str) -> Result<VerifiedServiceAccount, TokenRejected> {
        let (namespace, id) = if let Some(id) = token.strip_prefix("tok-") {
            (NAMESPACE, id)
        } else if let Some(id) = token.strip_prefix("foreign-") {
            ("default", id)
        } else {
            return Err(TokenRejected("unknown token".into()));
        };
        Ok(VerifiedServiceAccount {
            namespace: namespace.into(),
            service_account: format!("plugin-{id}"),
        })
    }
}

fn policy(enabled: bool) -> PluginPolicy {
    PluginPolicy {
        enabled,
        namespace: NAMESPACE.into(),
        dev_allow_tag: false,
        trusted_publishers: Vec::new(),
    }
}

fn state(pg: Arc<PostgresDb>, enabled: bool) -> AppState {
    state_with(pg, enabled, Arc::new(argocd_fetcher()))
}

/// [`state`], reading manifests from `fetcher`.
fn state_with(pg: Arc<PostgresDb>, enabled: bool, fetcher: Arc<StaticFetcher>) -> AppState {
    let db = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    AppState::new(db, Arc::new(FakeClock::new(CLOCK_START_MS)), logs)
        .with_org_environments(pg.clone())
        .with_plugins(pg, policy(enabled))
        .with_plugin_tokens(Arc::new(FakeTokenReview))
        .with_library_fetcher(fetcher)
}

/// The public API and the broker over one state, authz off (every caller an
/// owner).
struct Apps {
    public: axum::Router,
    broker: axum::Router,
}

fn apps(pg: Arc<PostgresDb>) -> Apps {
    apps_with(pg, Arc::new(argocd_fetcher()))
}

/// [`apps`], reading manifests from `fetcher`.
fn apps_with(pg: Arc<PostgresDb>, fetcher: Arc<StaticFetcher>) -> Apps {
    let st = state_with(pg, true, fetcher);
    Apps {
        public: router(st.clone()),
        broker: broker::router(st),
    }
}

async fn migrated() -> Option<(crate::common::TestDb, Arc<PostgresDb>)> {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    Some((tdb, pg))
}

async fn call(
    app: &axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

/// The install body for the Argo CD plugin as `name`.
fn argocd(name: &str) -> Value {
    argocd_install_body(name, &image())
}

/// `body` with `key` set to `value`.
fn with(mut body: Value, key: &str, value: Value) -> Value {
    body[key] = value;
    body
}

/// `POST …/plugin-fetch` of `source`, anonymously.
async fn fetch(app: &axum::Router, org: &str, source: &str) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        &format!("/v1/orgs/{org}/plugin-fetch"),
        None,
        Some(json!({ "source": source })),
    )
    .await
}

/// The names of `org`'s installations.
async fn installed(app: &axum::Router, org: &str) -> Vec<String> {
    let (status, list) = call(app, "GET", &format!("/v1/orgs/{org}/plugins"), None, None).await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list.as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].as_str().unwrap().to_string())
        .collect()
}

/// Install the Argo CD plugin as `name` and return its token.
async fn install(app: &axum::Router, org: &str, name: &str) -> String {
    let (status, body) = call(
        app,
        "POST",
        &format!("/v1/orgs/{org}/plugins"),
        None,
        Some(argocd(name)),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    format!("tok-{}", body["id"].as_str().unwrap())
}

async fn whoami(apps: &Apps, token: Option<&str>) -> (StatusCode, Value) {
    call(
        &apps.broker,
        "GET",
        "/_scarab/plugin/v1/whoami",
        token,
        None,
    )
    .await
}

/// Like [`call`], with the response headers.
async fn call_with_headers(
    app: &axum::Router,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri);
    if let Some(bearer) = bearer {
        req = req.header("authorization", format!("Bearer {bearer}"));
    }
    let req = match body {
        Some(b) => req
            .header("content-type", "application/json")
            .body(Body::from(b.to_string())),
        None => req.body(Body::empty()),
    }
    .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// A plugin is installed by image digest, whoever published it: a tag, a
/// digest of the wrong shape or a bare repository is a 400 and stores
/// nothing, and any repository is accepted by digest. With
/// SCARAB_PLUGINS=off every install is refused.
///
/// This test once asserted that every plugin but Argo CD from one repository
/// was refused. That allowlist is gone: what an admin approves, for every
/// plugin alike, is the image digest and the manifest they reviewed (see
/// the tests below for the manifest half).
#[tokio::test]
async fn a_plugin_installs_only_by_digest_and_only_while_plugins_are_on() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg.clone());
    for image in [
        format!("{REPO}:latest"),
        REPO.to_string(),
        format!("{REPO}@sha256:{}", "A".repeat(64)),
        format!("{REPO}@sha256:{}", "a".repeat(63)),
        format!("{REPO}@sha512:{}", "a".repeat(64)),
        format!("{REPO}:v1@sha256:{}", "a".repeat(64)),
    ] {
        let (status, body) = call(
            &apps.public,
            "POST",
            "/v1/orgs/acme/plugins",
            None,
            Some(argocd_install_body("p", &image)),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{image}: {body}");
        assert!(body.to_string().contains("sha256"), "{body}");
    }
    assert_eq!(installed(&apps.public, "acme").await, Vec::<String>::new());

    // By digest, it installs from the repository its manifest names.
    let (status, body) = call(
        &apps.public,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(argocd("argocd-a")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["image"], json!(image()));

    // With SCARAB_PLUGINS=off every install is refused.
    let off = router(state(pg, false));
    let (status, _) = call(
        &off,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(argocd("argocd")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(installed(&off, "acme").await, vec!["argocd-a".to_string()]);
    tdb.cleanup().await;
}

/// The manifest names the plugin, so an install cannot: a body that still
/// carries `plugin`, or that lacks the source or the reviewed hash, is
/// refused before any source is read or anything stored.
#[tokio::test]
async fn an_install_body_that_names_the_plugin_or_skips_the_review_is_refused() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(argocd_fetcher());
    let apps = apps_with(pg, fetcher.clone());
    for body in [
        with(argocd("argocd"), "plugin", json!("argocd")),
        with(argocd("argocd"), "plugin", json!("flux")),
        json!({ "name": "argocd", "image": image() }),
        json!({ "name": "argocd", "image": image(), "source": ARGOCD_MANIFEST_SOURCE }),
        json!({
            "name": "argocd",
            "image": image(),
            "manifest_sha256": manifest_sha256(ARGOCD_MANIFEST),
        }),
    ] {
        let (status, msg) = call(
            &apps.public,
            "POST",
            "/v1/orgs/acme/plugins",
            None,
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}: {msg}");
    }
    assert_eq!(fetcher.asked(), Vec::<String>::new(), "no source was read");
    assert_eq!(installed(&apps.public, "acme").await, Vec::<String>::new());
    tdb.cleanup().await;
}

/// The admin approves the manifest they reviewed, by its hash. An install
/// is refused with 409 when the source now reads as another manifest (one
/// read rule more), when the hash is one no fetch returned, or when the
/// reviewed hash is sent with another source. Nothing is stored; the
/// reviewed pair still installs.
#[tokio::test]
async fn an_install_whose_source_no_longer_reads_as_the_reviewed_manifest_is_409() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(argocd_fetcher());
    let apps = apps_with(pg, fetcher.clone());
    let (status, fetched) = fetch(&apps.public, "acme", ARGOCD_MANIFEST_SOURCE).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    let reviewed = fetched["manifest_sha256"].as_str().unwrap().to_string();
    assert_eq!(reviewed, manifest_sha256(ARGOCD_MANIFEST));

    let mut wider: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    wider["connections"][0]["read_rules"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "method": "GET", "path": "/api/v1/account" }));
    let wider = wider.to_string();
    let other_source = format!(
        "github.com/someone-else/plugins//argocd.json@{}",
        "d".repeat(40)
    );
    fetcher.serve(&other_source, &wider);

    // The same source now serves a manifest that asks for more.
    fetcher.serve(ARGOCD_MANIFEST_SOURCE, &wider);
    let (status, body) = call(
        &apps.public,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(argocd("argocd")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("you reviewed"), "{body}");
    fetcher.serve(ARGOCD_MANIFEST_SOURCE, ARGOCD_MANIFEST);

    for body in [
        // A hash no fetch returned.
        with(argocd("argocd"), "manifest_sha256", json!("0".repeat(64))),
        // The reviewed hash, with a source that reads as another manifest.
        with(argocd("argocd"), "source", json!(other_source)),
    ] {
        let (status, msg) = call(
            &apps.public,
            "POST",
            "/v1/orgs/acme/plugins",
            None,
            Some(body.clone()),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}: {msg}");
    }
    assert_eq!(installed(&apps.public, "acme").await, Vec::<String>::new());

    let (status, body) = call(
        &apps.public,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(argocd("argocd")),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    tdb.cleanup().await;
}

/// A manifest that asks for a capability this Scarab does not admit is a
/// 400 at fetch and at install, whoever published it, and names the
/// capability. So is a file that is not a manifest (a write rule).
#[tokio::test]
async fn a_manifest_asking_for_a_capability_not_admitted_is_refused_at_fetch_and_install() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(StaticFetcher::new());
    let apps = apps_with(pg, fetcher.clone());
    for capability in [
        "approve_gates",
        "report_deployments",
        "subscribe_events",
        "offer_actions",
    ] {
        let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
        m["capabilities"]
            .as_array_mut()
            .unwrap()
            .push(json!(capability));
        let manifest = m.to_string();
        let source = format!(
            "github.com/someone-else/plugins//{capability}.json@{}",
            "c".repeat(40)
        );
        fetcher.serve(&source, &manifest);

        let (status, body) = fetch(&apps.public, "acme", &source).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{capability}: {body}");
        assert!(body.to_string().contains("cannot be installed"), "{body}");
        assert!(body.to_string().contains(capability), "{body}");

        let (status, body) = call(
            &apps.public,
            "POST",
            "/v1/orgs/acme/plugins",
            None,
            Some(json!({
                "name": "p",
                "image": image(),
                "source": source,
                "manifest_sha256": manifest_sha256(&manifest),
            })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{capability}: {body}");
    }

    // `contribute_ui` is admitted with the pages it shows, and refused,
    // naming it, without one.
    for (ui, admitted) in [
        (None, false),
        (
            Some(json!([{ "point": "step_panel", "entry": "step.html", "height": 300 }])),
            true,
        ),
    ] {
        let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
        m["capabilities"]
            .as_array_mut()
            .unwrap()
            .push(json!("contribute_ui"));
        if let Some(ui) = ui {
            m["ui"] = ui;
        }
        let source = format!(
            "github.com/someone-else/plugins//ui-{admitted}.json@{}",
            "c".repeat(40)
        );
        fetcher.serve(&source, &m.to_string());
        let (status, body) = fetch(&apps.public, "acme", &source).await;
        if admitted {
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["manifest"]["ui"][0]["point"], "step_panel", "{body}");
            assert_eq!(body["manifest"]["trust_tier"], Value::Null, "{body}");
        } else {
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert!(body.to_string().contains("cannot be installed"), "{body}");
            assert!(body.to_string().contains("contribute_ui"), "{body}");
        }
    }

    let mut m: Value = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    m["connections"][0]["write_rules"] = json!([{ "method": "POST", "path": "/x" }]);
    let source = format!(
        "github.com/someone-else/plugins//writes.json@{}",
        "c".repeat(40)
    );
    fetcher.serve(&source, &m.to_string());
    let (status, body) = fetch(&apps.public, "acme", &source).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("not a plugin manifest"), "{body}");
    let (status, body) = call(
        &apps.public,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(json!({
            "name": "p",
            "image": image(),
            "source": source,
            "manifest_sha256": "0".repeat(64),
        })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");

    assert_eq!(installed(&apps.public, "acme").await, Vec::<String>::new());
    tdb.cleanup().await;
}

/// git-bug 97223c7: no plugin is installed into a `_`-prefixed org —
/// those are Scarab's own credential scopes, not Orgs.
#[tokio::test]
async fn a_plugin_is_not_installed_into_a_reserved_org() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg);
    for org in ["_plugin_connections", "_forge"] {
        let (status, body) = call(
            &apps.public,
            "POST",
            &format!("/v1/orgs/{org}/plugins"),
            None,
            Some(argocd("argocd")),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{org}: {body}");
        assert!(body.to_string().contains("reserved"), "{body}");
        let (_, list) = call(
            &apps.public,
            "GET",
            &format!("/v1/orgs/{org}/plugins"),
            None,
            None,
        )
        .await;
        assert_eq!(list, json!([]), "{org}");
    }
    tdb.cleanup().await;
}

/// An uninstall retires the name: it can never be installed again in the org.
#[tokio::test]
async fn an_uninstall_retires_the_name() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg);
    let token = install(&apps.public, "acme", "argocd").await;
    let (status, uninstalled) = call(
        &apps.public,
        "DELETE",
        "/v1/orgs/acme/plugins/argocd",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{uninstalled}");
    assert_eq!(uninstalled, json!({ "name": "argocd" }));
    let (status, _) = whoami(&apps, Some(&token)).await;
    assert_eq!(
        status,
        StatusCode::UNAUTHORIZED,
        "its token maps to nothing"
    );
    let (status, _) = call(
        &apps.public,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(argocd("argocd")),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "the name is retired");
    tdb.cleanup().await;
}

/// The settings page's URL carries an installation's id: the id reads the
/// installation back in its own org, an id of another org's installation is
/// a 404 there, and so is the id of an uninstalled one.
#[tokio::test]
async fn an_installation_is_read_by_its_id_in_its_own_org_only() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let apps = apps(pg);
    let acme = install(&apps.public, "acme", "argocd").await;
    let globex = install(&apps.public, "globex", "argocd").await;
    let (acme, globex) = (
        acme.trim_start_matches("tok-").to_string(),
        globex.trim_start_matches("tok-").to_string(),
    );
    let get = |org: &'static str, id: String| {
        let app = apps.public.clone();
        async move {
            call(
                &app,
                "GET",
                &format!("/v1/orgs/{org}/plugin-installations/{id}"),
                None,
                None,
            )
            .await
        }
    };

    let (status, one) = get("acme", acme.clone()).await;
    assert_eq!(status, StatusCode::OK, "{one}");
    assert_eq!(one["id"], json!(acme));
    assert_eq!(one["name"], json!("argocd"));
    let (status, _) = get("acme", globex.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another org's id");
    let (status, _) = get("globex", acme.clone()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "another org's id");
    let (status, _) = get("acme", "0000000000".into()).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an id that names nothing");

    let (status, _) = call(
        &apps.public,
        "DELETE",
        "/v1/orgs/acme/plugins/argocd",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = get("acme", acme).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "an uninstalled one");
    tdb.cleanup().await;
}

/// ADR-0074 §7: an installation's storage claim is set at install, changed,
/// cleared and read back over the API, on real Postgres. A shape the runtime
/// could not mount safely is a 400 and stores nothing.
#[tokio::test]
async fn storage_is_set_at_install_changed_and_cleared() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let app = apps(pg).public;
    let plugin = "/v1/orgs/acme/plugins/argocd";
    let storage_uri = format!("{plugin}/storage");

    // A bad claim or mount path refuses the whole install.
    for storage in [
        json!({ "claim": "Not_A_Claim" }),
        json!({ "claim": "argocd-state", "mount_path": "/tmp/state" }),
        json!({ "claim": "argocd-state", "mount_path": "/var/run/secrets" }),
        json!({ "claim": "argocd-state", "mount_path": "/" }),
        json!({ "claim": "argocd-state", "mount_path": "data" }),
    ] {
        let (status, body) = call(
            &app,
            "POST",
            "/v1/orgs/acme/plugins",
            None,
            Some(with(argocd("argocd"), "storage", storage.clone())),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{storage}: {body}");
    }
    let (status, _) = call(&app, "GET", plugin, None, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "nothing was installed");

    // Installed with a claim and the default mount path.
    let (status, body) = call(
        &app,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(with(
            argocd("argocd"),
            "storage",
            json!({ "claim": "argocd-state" }),
        )),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let want = json!({
        "claim": "argocd-state",
        "mount_path": "/data",
        "owner_annotation": "scarab.io/plugin-installation",
        "owner_annotation_value": "acme/argocd",
    });
    assert_eq!(body["storage"], want);
    let (_, body) = call(&app, "GET", plugin, None, None).await;
    assert_eq!(body["storage"], want, "read back from Postgres");

    // Changed: another claim and path.
    let (status, body) = call(
        &app,
        "PUT",
        &storage_uri,
        None,
        Some(json!({ "claim": "argocd-state-v2", "mount_path": "/var/lib/argocd/" })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["storage"]["claim"], "argocd-state-v2");
    assert_eq!(body["storage"]["mount_path"], "/var/lib/argocd");

    // A bad change is refused and changes nothing.
    let (status, _) = call(
        &app,
        "PUT",
        &storage_uri,
        None,
        Some(json!({ "claim": "argocd-state", "mount_path": "/tmp" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (_, body) = call(&app, "GET", plugin, None, None).await;
    assert_eq!(body["storage"]["claim"], "argocd-state-v2");

    // Cleared, and clearing again is a no-op.
    for _ in 0..2 {
        let (status, body) = call(&app, "DELETE", &storage_uri, None, None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["storage"], Value::Null);
    }
    let (_, body) = call(&app, "GET", plugin, None, None).await;
    assert_eq!(body["storage"], Value::Null);
    // The page names the storage removed last, which setting again needs no
    // passkey for (flow audit 0.14.0 L37); the list says the same.
    assert_eq!(body["last_storage"]["claim"], "argocd-state-v2", "{body}");
    assert_eq!(body["last_storage"]["mount_path"], "/var/lib/argocd");
    let (_, list) = call(&app, "GET", "/v1/orgs/acme/plugins", None, None).await;
    assert_eq!(
        list[0]["last_storage"]["claim"], "argocd-state-v2",
        "{list}"
    );

    // No such installation.
    let (status, _) = call(
        &app,
        "PUT",
        "/v1/orgs/acme/plugins/nope/storage",
        None,
        Some(json!({ "claim": "argocd-state" })),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        &app,
        "DELETE",
        "/v1/orgs/acme/plugins/nope/storage",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    tdb.cleanup().await;
}

/// Fetching, installing, listing, killing, suspending a connection and
/// listing open waits need Administer on the Org.
#[tokio::test]
async fn a_member_cannot_fetch_install_list_or_kill() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let scoped = |subject: &str| Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles: vec![],
    };
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("ada-code", scoped("ada"))
            .with_credential("mel-code", scoped("mel")),
    );
    let rbac = Arc::new(InMemoryRbac::new());
    for (subject, role) in [("ada", Role::Admin), ("mel", Role::Member)] {
        rbac.grant(
            &Binding {
                subject: subject.into(),
                scope: Scope::Org("acme".into()),
                role,
            },
            BindingOrigin::Native,
        )
        .await
        .unwrap();
    }
    let app = router(
        state(pg, true)
            .with_auth(auth, Arc::new(InMemorySessions::new()))
            .with_rbac(rbac),
    );
    let session = |credential: &'static str| {
        let app = app.clone();
        async move {
            let (_, body) = call(
                &app,
                "POST",
                "/v1/auth/login",
                None,
                Some(json!({ "credential": credential })),
            )
            .await;
            body["session"].as_str().unwrap().to_string()
        }
    };
    let (ada, mel) = (session("ada-code").await, session("mel-code").await);
    let body = || Some(argocd("argocd"));

    let (status, _) = call(&app, "POST", "/v1/orgs/acme/plugins", Some(&mel), body()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member installs");
    let (status, _) = call(&app, "GET", "/v1/orgs/acme/plugins", Some(&mel), None).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member lists");
    let source = Some(json!({ "source": ARGOCD_MANIFEST_SOURCE }));
    let (status, _) = call(
        &app,
        "POST",
        "/v1/orgs/acme/plugin-fetch",
        Some(&mel),
        source.clone(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member fetches");
    let (status, fetched) = call(
        &app,
        "POST",
        "/v1/orgs/acme/plugin-fetch",
        Some(&ada),
        source,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    let (status, installed) = call(&app, "POST", "/v1/orgs/acme/plugins", Some(&ada), body()).await;
    assert_eq!(status, StatusCode::CREATED, "{installed}");
    assert_eq!(installed["approved_by"], json!("ada"));
    let (status, _) = call(
        &app,
        "POST",
        "/v1/orgs/acme/plugins/argocd/kill",
        Some(&mel),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member kills");
    let (status, _) = call(
        &app,
        "GET",
        &format!(
            "/v1/orgs/acme/plugin-installations/{}",
            installed["id"].as_str().unwrap()
        ),
        Some(&mel),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "a member reads one by id");
    // Suspending needs no step-up, so Administer is its only gate; the
    // open waits name Runs (ADR 0097 §7, §10).
    for (method, path, what) in [
        (
            "POST",
            "/v1/orgs/acme/plugins/argocd/slots/argocd/connections/default/suspend",
            "a member suspends a connection",
        ),
        (
            "GET",
            "/v1/orgs/acme/plugins/argocd/open-waits",
            "a member lists open waits",
        ),
    ] {
        let (status, _) = call(&app, method, path, Some(&mel), None).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{what}");
    }
    tdb.cleanup().await;
}
