//! The challenge of a Plugin endpoint's 401, which is built from the
//! request's path (git-bug 481293e), over the harness of
//! [`super::endpoint_oauth`].

use axum::body::Body;
use axum::http::{Request, StatusCode};

use super::endpoint_oauth::{listing, send, world, ID, PUBLIC};

/// The challenge names the metadata of the path asked for, as it was asked
/// for: a quote, a comma or a line break in a segment stays encoded and adds
/// no parameter to the header.
#[tokio::test]
async fn a_path_segment_cannot_change_the_challenge() {
    let Some(w) = world().await else {
        return;
    };
    for (org, id, path) in [
        ("acme", ID, "mcp"),
        (
            "x%22%2C%20error%3D%22invalid_token%22%2C%20scope%3D%22y",
            ID,
            "mcp",
        ),
        ("acme%0D%0AX-Evil%3A%201", ID, "mcp"),
        ("acme", "%22%5C", "m%22cp/%0Alist"),
        ("a%2Fb", ID, "mcp"),
        ("caf%C3%A9", ID, "mcp"),
    ] {
        let uri = format!("/v1/orgs/{org}/plugin-installations/{id}/endpoints/{path}");
        let req = Request::builder()
            .method("POST")
            .uri(&uri)
            .header("content-type", "application/json")
            .body(Body::from(listing("ok")))
            .unwrap();
        let resp = send(&w.app, req).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri}");
        assert!(resp.headers().get("x-evil").is_none(), "{uri}");
        let challenge = resp.headers().get("www-authenticate");
        assert_eq!(
            challenge.and_then(|v| v.to_str().ok()),
            Some(
                format!(
                    "Bearer resource_metadata=\"{PUBLIC}/.well-known/oauth-protected-resource{uri}\""
                )
                .as_str()
            ),
            "{uri}"
        );
    }
    w.cleanup().await;
}
