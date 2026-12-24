//! A failed Forgejo answer is reported by a fixed reason, never by its body
//! (flow audit B12), nor by a status other than 401, 403 and 404, nor by
//! the address and reason of a request that got no answer (flow audit L30).
//! An org admin chooses a connection's base URL, and the error text reaches
//! the org page, so any of those would let them read what an address the
//! server can reach answers.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use scarab_forge::{ForgeError, ForgePort, RepoRef};
use scarab_forge_forgejo::ForgejoForge;

const MARKER: &str = "internal-body-marker";

/// A server that answers every request 500 with [`MARKER`] in the body.
async fn failing_forge() -> String {
    forge_answering(StatusCode::INTERNAL_SERVER_ERROR).await
}

/// As [`failing_forge`], with `status`.
async fn forge_answering(status: StatusCode) -> String {
    let app = axum::Router::new().fallback(move || async move {
        (status, format!("{{\"message\":\"{MARKER}\"}}")).into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn assert_status_only(err: ForgeError, case: &str) {
    let msg = err.to_string();
    assert_eq!(
        msg, "forge api error: Forgejo answered with an error",
        "{case}"
    );
    assert!(
        !msg.contains(MARKER),
        "{case}: the error quotes the body: {msg}"
    );
}

#[tokio::test]
async fn a_request_with_no_answer_does_not_name_the_address_or_why() {
    // Nothing listens on port 9 here.
    let forge = ForgejoForge::new("http://127.0.0.1:9", "token");
    let msg = forge.list_accessible_repos().await.unwrap_err().to_string();
    assert!(msg.contains("could not be reached"), "{msg}");
    assert!(!msg.contains("127.0.0.1") && !msg.contains(":9"), "{msg}");
    assert!(!msg.to_lowercase().contains("refused"), "{msg}");
}

#[tokio::test]
async fn a_failed_answer_is_reported_without_its_body() {
    let base = failing_forge().await;
    let forge = ForgejoForge::new(&base, "token");
    let repo = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };

    assert_status_only(
        forge.list_accessible_repos().await.unwrap_err(),
        "list_accessible_repos",
    );
    assert_status_only(
        forge
            .read_file_at_ref(&repo, "main", ".scarab/ci.yaml")
            .await
            .unwrap_err(),
        "read_file_at_ref",
    );
    assert_status_only(
        forge.default_branch(&repo).await.unwrap_err(),
        "default_branch",
    );
    assert_status_only(
        forge
            .register_webhook(
                &repo,
                &scarab_forge::HookRegistration {
                    callback_url: "http://scarab.example/webhooks/forgejo/forgejo-1".into(),
                    secret: Some("s".into()),
                    replaces: Vec::new(),
                },
            )
            .await
            .unwrap_err(),
        "register_webhook",
    );
}

/// Kills: a refusal whose status [`ForgeError::refused_status`] cannot read
/// from this adapter's text, so an admin with a revoked token is told only
/// that the log has the error.
#[tokio::test]
async fn a_refusals_status_is_read_from_its_text() {
    for (status, read) in [
        (401, Some(401)),
        (403, Some(403)),
        (404, Some(404)),
        (500, None),
    ] {
        let base = forge_answering(StatusCode::from_u16(status).unwrap()).await;
        let err = ForgejoForge::new(&base, "token")
            .list_accessible_repos()
            .await
            .unwrap_err();
        assert_eq!(err.refused_status(), read, "{err}");
    }
}
