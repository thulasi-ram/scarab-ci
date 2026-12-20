//! git-bug dfa1b5f: the server's startup check of BuildKit's process
//! sandbox reaches org admins through the Org summary the app banner reads,
//! and nobody else. The check runs the real `K8sExecutor` against a fake
//! kube API server (the true external).

use axum::extract::{RawQuery, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use serde_json::{json, Value};

use scarab_executor_k8s::K8sExecutor;
use scarab_identity::{Role, Scope};
use scarab_server::build_sandbox::check_at_startup;
use scarab_server::config::BuildSandboxWarning;

use crate::step_up_harness::*;

use crate::auth::step_up::events::member;

/// A kube API server whose dry-run create of a Pod answers it without
/// `hostUsers` when `drops` (a cluster with `UserNamespacesSupport` off),
/// or as sent.
async fn fake_kube(drops: bool) -> String {
    async fn create(
        State(drops): State<bool>,
        RawQuery(query): RawQuery,
        Json(mut pod): Json<Value>,
    ) -> (StatusCode, Json<Value>) {
        assert!(
            query.is_some_and(|q| q.contains("dryRun=All")),
            "the check only dry-runs"
        );
        if drops {
            pod["spec"].as_object_mut().unwrap().remove("hostUsers");
        }
        (StatusCode::CREATED, Json(pod))
    }
    let app = Router::new()
        .route("/api/v1/namespaces/{ns}/pods", post(create))
        .with_state(drops);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

/// The executor the server makes with no setting (the sandbox on), against
/// the fake.
fn executor(url: &str) -> K8sExecutor {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let client = kube::Client::try_from(kube::Config::new(url.parse().unwrap())).unwrap();
    K8sExecutor::with_client("scarab-steps", client)
}

/// A check that found the API server drops `hostUsers: false` is on the Org
/// summary, naming the setting; a check that found it kept says nothing;
/// a member who is not an admin cannot read the summary at all.
#[tokio::test]
async fn the_org_summary_carries_the_build_sandbox_warning() {
    for (drops, warned) in [(true, true), (false, false)] {
        let warning = BuildSandboxWarning::default();
        let wired = warning.clone();
        let h = harness_with(move |st| st.with_build_sandbox_warning(wired));
        let (amy, _) = member(&h, "amy", "acme", Role::Owner).await;
        h.grant("carl", Scope::Org("acme".into()), Role::Member)
            .await;
        let carl = h.browser_session(scoped("carl")).await;

        let (st, sum) = h
            .cookie("GET", "/v1/orgs/acme/security/summary", None, &amy)
            .await;
        assert_eq!(st, StatusCode::OK, "{sum}");
        assert_eq!(
            sum["build_sandbox_warning"],
            Value::Null,
            "before the check"
        );

        check_at_startup(&executor(&fake_kube(drops).await), &warning).await;
        let (st, sum) = h
            .cookie("GET", "/v1/orgs/acme/security/summary", None, &amy)
            .await;
        assert_eq!(st, StatusCode::OK, "{sum}");
        if warned {
            let w = sum["build_sandbox_warning"].as_str().expect("a warning");
            assert!(w.contains("`hostUsers: false`"), "{w}");
            assert!(w.contains("cannot run BuildKit's process sandbox"), "{w}");
            assert!(w.contains("scarab.build.processSandbox: \"off\""), "{w}");
        } else {
            assert_eq!(sum["build_sandbox_warning"], json!(null), "{sum}");
        }

        let (st, _) = h
            .cookie("GET", "/v1/orgs/acme/security/summary", None, &carl)
            .await;
        assert_eq!(st, StatusCode::FORBIDDEN);
    }
}
