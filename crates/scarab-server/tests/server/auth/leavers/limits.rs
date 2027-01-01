//! `scarab.tokens.maxDays` and `scarab.sessions.maxHours`.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use scarab_server::config::CredentialLimits;
use serde_json::json;
use tower::ServiceExt;

use super::*;

/// The server makes tokens for at most 30 days and sessions of 2 hours. Root
/// has a token from before, made for a year.
/// Kills: a way to mint (your own, the org's, a service account's) that does
/// not know the limit; a refusal that does not say what the most is; a session
/// that outlives the limit, or a cookie the browser keeps longer; and a limit
/// that ends the tokens there are.
#[tokio::test]
async fn new_tokens_and_sessions_last_no_longer_than_the_server_allows() {
    let limits = CredentialLimits {
        token_days: 30,
        session_hours: 2,
    };
    let Some(mut w) = world(&["root"], |st| st.with_credential_limits(limits)).await else {
        return;
    };
    w.run("INSERT INTO rbac_bindings (subject, org, role) VALUES ('root', 'acme', 'owner')")
        .await;
    let old = w.token("root", "acme", Role::Viewer, 365 * DAY).await;
    w.h.open_window(&w.root, &mut w.key).await;
    let account = json!({ "name": "agent", "contact": "root" });
    let accounts = "/v1/orgs/acme/service-accounts";
    let (st, b) = w.root("POST", accounts, Some(account)).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let service = format!("{accounts}/{}/tokens", b["id"].as_str().unwrap());

    let own = json!({ "org": "acme", "name": "CI", "role": "viewer", "used_by": "me" });
    let org = json!({ "name": "CI", "role": "viewer", "used_by": "me" });
    let agent = json!({ "name": "agent", "operations": ["run.read"] });
    for (uri, ask) in [
        ("/v1/me/tokens", own),
        ("/v1/orgs/acme/tokens", org),
        (service.as_str(), agent),
    ] {
        for (days, wanted) in [(31, StatusCode::BAD_REQUEST), (30, StatusCode::CREATED)] {
            let mut ask = ask.clone();
            ask["expires_in_days"] = json!(days);
            let (st, b) = w.root("POST", uri, Some(ask)).await;
            assert_eq!(st, wanted, "{uri}, {days} days: {b}");
            let said = b.to_string();
            assert!(days == 30 || said.contains("from 1 to 30"), "{uri}: {said}");
        }
    }
    let (_, about) = w.h.cookie("GET", "/v1/about", None, &w.root).await;
    assert_eq!(about["max_token_days"], 30);

    let login = Request::post("/v1/auth/login")
        .header("content-type", "application/json")
        .body(Body::from(json!({ "credential": "ada-code" }).to_string()))
        .unwrap();
    let resp = w.h.app.clone().oneshot(login).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    for cookie in resp.headers().get_all(header::SET_COOKIE) {
        let cookie = cookie.to_str().unwrap();
        assert!(cookie.ends_with("; Max-Age=7200"), "{cookie}");
    }
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let signed_in: Value = serde_json::from_slice(&bytes).unwrap();
    let ada = signed_in["session"].as_str().unwrap();
    let me = |value: &str| {
        let (h, value) = (&w.h, value.to_string());
        async move { h.bearer("GET", "/v1/me", None, &value).await.0 }
    };
    w.h.clock.advance(2 * 60 * 60 * 1000 - 1);
    assert_eq!(me(ada).await, StatusCode::OK);
    w.h.clock.advance(1);
    assert_eq!(me(ada).await, StatusCode::UNAUTHORIZED);
    w.h.clock.advance(300 * DAY);
    assert_eq!(me(&old).await, StatusCode::OK, "made before the limit");
    w.tdb.cleanup().await;
}
