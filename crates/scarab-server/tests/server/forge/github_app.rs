//! Feature acceptance for the GitHub App's own checks on the connections
//! surface: the preflight that compares the App's permissions and events
//! with what Scarab needs, and the App's install page the Add forge
//! connection dialog links to. The harness is the connections one.

use std::sync::Arc;

use axum::http::StatusCode;
use tower::ServiceExt;

use scarab_forge::{ForgeAdapters, ForgeConnection, ForgeError, ForgePort};
use scarab_identity::{Binding, BindingOrigin, Role, Scope};
use scarab_testkit::{FakeForge, SeedRoles};

use super::connections::{
    authed, body_bytes, harness, harness_with_adapters, login, Harness, DEV_PUBLIC_URL,
};

// ---------------------------------------------------------------------------
// App preflight (git-bug 90644c6): diff the App's granted permissions and
// subscribed events against what Scarab needs.
//
// Both misconfigurations this covers fail SILENTLY today — an App with no event
// subscription still delivers `installation`/`installation_repositories`, so the
// connection registers itself and /v1/repos looks healthy while no run ever
// triggers; an App without `statuses:write` 403s every status post while the run
// goes green. Neither produces an error anyone sees, so the tests assert the gap
// is NAMED, not merely that some health bit flipped.
// ---------------------------------------------------------------------------

/// A GitHub App configured the way the docs say.
const HEALTHY_PERMISSIONS: &[(&str, &str)] = &[
    ("metadata", "read"),
    ("contents", "read"),
    ("statuses", "write"),
    ("pull_requests", "write"),
    ("deployments", "write"),
    ("members", "read"),
];
const HEALTHY_EVENTS: &[&str] = &["push", "pull_request", "release", "issue_comment"];

async fn preflight(h: &Harness, session: &str) -> serde_json::Value {
    let resp = h
        .app
        .clone()
        .oneshot(authed("GET", "/v1/connections/gh/preflight", session))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    serde_json::from_str(&body_bytes(resp).await).unwrap()
}

/// The `(kind, name)` pairs the preflight reports as missing.
fn gaps(report: &serde_json::Value) -> Vec<(String, String)> {
    report["missing"]
        .as_array()
        .unwrap()
        .iter()
        .map(|g| {
            (
                g["kind"].as_str().unwrap().to_string(),
                g["name"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

#[tokio::test]
async fn preflight_passes_a_fully_configured_app() {
    let h = harness(
        &[("acme", "web")],
        Arc::new(FakeForge::new().with_capabilities(HEALTHY_PERMISSIONS, HEALTHY_EVENTS)),
        true,
    )
    .await;
    let root = login(&h.app, "root-code").await;

    let report = preflight(&h, &root).await;
    assert_eq!(report["status"], "ok");
    assert_eq!(report["checked"], true);
    assert!(report["unavailable_reason"].is_null());
    assert_eq!(gaps(&report), Vec::<(String, String)>::new());
    // What it saw is reported too, so an operator can compare against the App
    // settings page — as names and levels, never as anything that authenticates.
    assert!(report["subscribed_events"]
        .as_array()
        .unwrap()
        .iter()
        .any(|e| e == "push"));
    assert!(report["granted_permissions"]
        .as_array()
        .unwrap()
        .iter()
        .any(|p| p["name"] == "statuses" && p["level"] == "write"));

    // The list points at the check rather than performing it — a live forge
    // round-trip per row on every render of Settings is not a health readout.
    let conns: serde_json::Value = serde_json::from_str(
        &body_bytes(
            h.app
                .clone()
                .oneshot(authed("GET", "/v1/connections", &root))
                .await
                .unwrap(),
        )
        .await,
    )
    .unwrap();
    assert_eq!(conns[0]["supports_preflight"], true);
}

#[tokio::test]
async fn preflight_names_the_trigger_events_an_unsubscribed_app_is_missing() {
    // The App is granted everything and subscribed to NOTHING. Every other
    // signal in the product says healthy: the installation registered itself,
    // the credential resolves, /v1/repos lists the Project. No push will ever
    // start a run.
    let h = harness(
        &[("acme", "web")],
        Arc::new(FakeForge::new().with_capabilities(HEALTHY_PERMISSIONS, &[])),
        true,
    )
    .await;
    let root = login(&h.app, "root-code").await;

    let report = preflight(&h, &root).await;
    assert_eq!(report["status"], "degraded");
    assert_eq!(report["checked"], true);
    let missing = report["missing"].as_array().unwrap();
    let required_events: Vec<&str> = missing
        .iter()
        .filter(|g| g["severity"] == "required")
        .map(|g| g["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        required_events,
        vec!["push", "pull_request"],
        "the two events without which nothing ever triggers"
    );
    assert!(
        missing.iter().all(|g| g["kind"] == "event"),
        "permissions are fine — only the subscription is not"
    );
    // Each gap says what silently breaks, not just what is absent.
    let push = missing.iter().find(|g| g["name"] == "push").unwrap();
    assert!(
        push["why"]
            .as_str()
            .unwrap()
            .contains("no push starts a run"),
        "{push}"
    );
}

#[tokio::test]
async fn preflight_reports_an_app_that_cannot_post_statuses() {
    // Same App, minus `statuses`. Runs will go green and the forge will never
    // show a check — the 403 happens deep in the status pipeline where nobody
    // is looking.
    let without_statuses: Vec<(&str, &str)> = HEALTHY_PERMISSIONS
        .iter()
        .copied()
        .filter(|(name, _)| *name != "statuses")
        .collect();
    let h = harness(
        &[("acme", "web")],
        Arc::new(FakeForge::new().with_capabilities(&without_statuses, HEALTHY_EVENTS)),
        true,
    )
    .await;
    let root = login(&h.app, "root-code").await;

    let report = preflight(&h, &root).await;
    assert_eq!(report["status"], "degraded");
    assert_eq!(
        gaps(&report),
        vec![("permission".to_string(), "statuses".to_string())]
    );
    assert_eq!(report["missing"][0]["level"], "write");
    assert_eq!(report["missing"][0]["severity"], "required");
}

#[tokio::test]
async fn preflight_says_unknown_rather_than_healthy_when_it_cannot_look() {
    // The default FakeForge cannot introspect — the Forgejo/fixed-token
    // situation. "I could not check" must never render as "you are fine", and
    // the requirement list is still worth showing so the operator knows what to
    // configure by hand.
    let h = harness(&[("acme", "web")], Arc::new(FakeForge::new()), true).await;
    let root = login(&h.app, "root-code").await;

    let report = preflight(&h, &root).await;
    assert_eq!(report["status"], "unknown");
    assert_eq!(report["checked"], false);
    assert!(report["unavailable_reason"]
        .as_str()
        .unwrap()
        .contains("cannot report"));
    assert_eq!(gaps(&report), Vec::<(String, String)>::new());
    let required: Vec<&str> = report["required"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["name"].as_str().unwrap())
        .collect();
    assert!(
        required.contains(&"statuses") && required.contains(&"push"),
        "{required:?}"
    );
}

#[tokio::test]
async fn preflight_never_returns_credential_material_and_needs_administer() {
    let h = harness(
        &[("acme", "web")],
        Arc::new(FakeForge::new().with_capabilities(HEALTHY_PERMISSIONS, HEALTHY_EVENTS)),
        true,
    )
    .await;
    let root = login(&h.app, "root-code").await;

    let raw = body_bytes(
        h.app
            .clone()
            .oneshot(authed("GET", "/v1/connections/gh/preflight", &root))
            .await
            .unwrap(),
    )
    .await;
    assert!(
        !raw.contains("super-secret-pem") && !raw.contains("BEGIN PRIVATE KEY"),
        "credential material leaked into the preflight payload: {raw}"
    );

    // Org-level act, same gate as the rest of the surface.
    let viewer = login(&h.app, "viewer-code").await;
    let resp = h
        .app
        .clone()
        .oneshot(authed("GET", "/v1/connections/gh/preflight", &viewer))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // An unknown connection is a 404, not an "unknown" report.
    let resp = h
        .app
        .clone()
        .oneshot(authed("GET", "/v1/connections/nope/preflight", &root))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn preflight_of_a_connection_whose_credential_is_gone_says_so_without_asking_the_forge() {
    // No credential = nothing to authenticate with. Reporting the App as
    // healthy because a fake answered would be the exact lie this endpoint
    // exists to stop.
    let h = harness(
        &[("acme", "web")],
        Arc::new(FakeForge::new().with_capabilities(HEALTHY_PERMISSIONS, HEALTHY_EVENTS)),
        false,
    )
    .await;
    let root = login(&h.app, "root-code").await;

    let report = preflight(&h, &root).await;
    assert_eq!(report["status"], "unknown");
    assert!(report["unavailable_reason"]
        .as_str()
        .unwrap()
        .contains("does not resolve"));
}

// ---------------------------------------------------------------------------
// The GitHub App's install page, for the Add forge connection dialog: a GitHub
// connection is added by installing the App, and only the server can ask
// GitHub which App it runs.
// ---------------------------------------------------------------------------

/// A server whose GitHub App is `app` (`None` = token mode, no App).
struct GithubAppAdapters(Option<Arc<FakeForge>>);

#[async_trait::async_trait]
impl ForgeAdapters for GithubAppAdapters {
    async fn adapter_for_connection(
        &self,
        _conn: &ForgeConnection,
    ) -> Result<Arc<dyn ForgePort>, ForgeError> {
        Err(ForgeError::Api("not used here".into()))
    }

    async fn github_app(&self) -> Result<Option<Arc<dyn ForgePort>>, ForgeError> {
        Ok(self.0.clone().map(|f| f as Arc<dyn ForgePort>))
    }
}

async fn github_app_info(
    app: Option<Arc<FakeForge>>,
    code: &str,
) -> (StatusCode, serde_json::Value) {
    let h = harness_with_adapters(
        DEV_PUBLIC_URL,
        &[],
        Arc::new(FakeForge::new()),
        true,
        Some(Arc::new(GithubAppAdapters(app))),
    )
    .await;
    if code == "orgadmin-code" {
        h.rbac
            .grant(
                &Binding {
                    subject: "orgadmin".into(),
                    scope: Scope::Org("acme".into()),
                    role: Role::Admin,
                },
                BindingOrigin::Native,
            )
            .await
            .unwrap();
    }
    let session = login(&h.app, code).await;
    let resp = h
        .app
        .clone()
        .oneshot(authed("GET", "/v1/forges/github/app", &session))
        .await
        .unwrap();
    let status = resp.status();
    let body = body_bytes(resp).await;
    (
        status,
        serde_json::from_str(&body).unwrap_or(serde_json::Value::Null),
    )
}

#[tokio::test]
async fn the_github_app_install_page_comes_from_the_app_record() {
    let app = FakeForge::new().with_app_page("https://github.com/apps/scarab-ci");
    let (status, body) = github_app_info(Some(Arc::new(app)), "orgadmin-code").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["app_mode"], true);
    assert_eq!(
        body["install_url"],
        "https://github.com/apps/scarab-ci/installations/new"
    );
    assert!(body["unavailable_reason"].is_null());
}

#[tokio::test]
async fn without_a_github_app_there_is_no_install_page() {
    let (status, body) = github_app_info(None, "root-code").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["app_mode"], false);
    assert!(body["install_url"].is_null());
}

#[tokio::test]
async fn an_app_github_cannot_describe_says_why() {
    // An App whose `GET /app` fails: still App mode, no link, and a reason.
    let (status, body) = github_app_info(Some(Arc::new(FakeForge::new())), "root-code").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["app_mode"], true);
    assert!(body["install_url"].is_null());
    assert!(body["unavailable_reason"].is_string());
}

#[tokio::test]
async fn the_github_app_install_page_needs_administer() {
    let app = FakeForge::new().with_app_page("https://github.com/apps/scarab-ci");
    let (status, _) = github_app_info(Some(Arc::new(app)), "viewer-code").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Every connection's adapter is this one.
struct OneAdapter(Arc<dyn ForgePort>);

#[async_trait::async_trait]
impl ForgeAdapters for OneAdapter {
    async fn adapter_for_connection(
        &self,
        _conn: &ForgeConnection,
    ) -> Result<Arc<dyn ForgePort>, ForgeError> {
        Ok(self.0.clone())
    }
}

/// An org admin whose token or key the forge refuses is told so, on the
/// pick-list and on the preflight, and never reads the forge's body. Kills:
/// a revoked token answered with "an operator finds the error", and the body
/// quoted by either route.
#[tokio::test]
async fn a_refused_credential_is_named_and_the_forges_body_is_not_shown() {
    let forge = axum::Router::new().fallback(|| async {
        (
            StatusCode::UNAUTHORIZED,
            r#"{"message":"internal-body-marker"}"#,
        )
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, forge).await.unwrap() });
    let forgejo = scarab_forge_forgejo::ForgejoForge::new(&base, "revoked");
    let github = scarab_forge_github::GithubForge::app(scarab_forge_github::GithubApp {
        app_id: "7".into(),
        private_key_pem: super::github_apps::pem().into(),
    })
    .with_base_url(&base);

    let adapters: [(Arc<dyn ForgePort>, &str, StatusCode); 2] = [
        (
            Arc::new(forgejo),
            "/v1/connections/gh/available-repos",
            StatusCode::BAD_REQUEST,
        ),
        (
            Arc::new(github),
            "/v1/connections/gh/preflight",
            StatusCode::OK,
        ),
    ];
    for (adapter, uri, status) in adapters {
        let h = harness_with_adapters(
            DEV_PUBLIC_URL,
            &[],
            Arc::new(FakeForge::new()),
            true,
            Some(Arc::new(OneAdapter(adapter))),
        )
        .await;
        let root = login(&h.app, "root-code").await;
        let resp = h
            .app
            .clone()
            .oneshot(authed("GET", uri, &root))
            .await
            .unwrap();
        assert_eq!(resp.status(), status, "{uri}");
        let body = body_bytes(resp).await;
        assert!(
            body.contains("the forge answered 401: it refused the connection's credential"),
            "{uri}: {body}"
        );
        assert!(!body.contains("internal-body-marker"), "{uri}: {body}");
    }
}

/// An org admin whose connection has no credential reads that, not that the
/// server has no adapter. Kills: the adapter's own reason dropped.
#[tokio::test]
async fn a_connection_with_no_credential_says_so_on_the_org_page() {
    let adapters = scarab_server::forge::router::RegistryForge::new(
        Arc::new(scarab_testkit::InMemoryDb::new()),
        Arc::new(scarab_testkit::FakeSecrets::new()),
        None,
        None,
    );
    let h = harness_with_adapters(
        DEV_PUBLIC_URL,
        &[],
        Arc::new(FakeForge::new()),
        false,
        Some(Arc::new(adapters)),
    )
    .await;
    let root = login(&h.app, "root-code").await;
    let resp = h
        .app
        .clone()
        .oneshot(authed("GET", "/v1/orgs/acme/repos", &root))
        .await
        .unwrap();
    let page: serde_json::Value = serde_json::from_str(&body_bytes(resp).await).unwrap();
    let reason = page["unlisted"][0]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("credential of connection `gh` is unavailable"),
        "{page}"
    );
}
