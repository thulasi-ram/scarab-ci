//! A failed Forgejo answer is reported by its status, never by its body
//! (flow audit B12). An org admin chooses a connection's base URL, and the
//! error text reaches the org page, so a body quoted in the error would let
//! them read whatever the address answers.

use axum::http::StatusCode;
use axum::response::IntoResponse;
use scarab_forge::{ForgeError, ForgePort, RepoRef};
use scarab_forge_forgejo::ForgejoForge;

const MARKER: &str = "internal-body-marker";

/// A server that answers every request 500 with [`MARKER`] in the body.
async fn failing_forge() -> String {
    let app = axum::Router::new().fallback(|| async {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("{{\"message\":\"{MARKER}\"}}"),
        )
            .into_response()
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn assert_status_only(err: ForgeError, case: &str) {
    let msg = err.to_string();
    assert!(msg.contains("500"), "{case}: no status in {msg}");
    assert!(
        !msg.contains(MARKER),
        "{case}: the error quotes the body: {msg}"
    );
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
