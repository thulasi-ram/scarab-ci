//! A crown jewel's body is checked before the passkey is asked for (flow
//! audit 0.14.0 L45): a body its handler would refuse with 400 (an unknown
//! field, a secret name a pipeline cannot reference, an empty value) is 400
//! at once, so an admin is never asked to confirm a write that cannot
//! happen. Real router, step-up enforced, in-memory stores.

use serde_json::json;

use axum::http::StatusCode;

use crate::step_up_harness::*;

#[tokio::test]
async fn a_body_the_handler_refuses_is_400_before_any_passkey() {
    let h = harness();
    let s = h.browser_session(owner("amy")).await;
    for (method, uri, body, says) in [
        (
            "POST",
            "/v1/secrets",
            json!({"org": "acme", "name": "K", "value": "v", "projct": "web"}),
            "projct",
        ),
        (
            "POST",
            "/v1/secrets",
            json!({"org": "acme", "name": "bad name", "value": "v"}),
            "bad name",
        ),
        (
            "POST",
            "/v1/secrets",
            json!({"org": "acme", "name": "K", "value": ""}),
            "empty value",
        ),
        (
            "PUT",
            "/v1/orgs/acme/bindings",
            json!({"subject": "carl", "role": "member", "projct": "web"}),
            "projct",
        ),
        (
            "POST",
            "/v1/orgs/acme/library-trust",
            json!({"source": "github.com/acme/libs//push.yaml", "grnt": "build_sandbox"}),
            "grnt",
        ),
    ] {
        let (st, b) = h.cookie(method, uri, Some(body), &s).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{method} {uri}: {b}");
        assert!(b.to_string().contains(says), "{method} {uri}: {b}");
    }
    // A body of the right shape is still asked about.
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/secrets",
            Some(json!({"org": "acme", "name": "K", "value": "v"})),
            &s,
        )
        .await;
    assert!(is_step_up(st, &b), "{st} {b}");
}
