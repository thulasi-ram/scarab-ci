//! An org's OAuth loopback-redirect switch (ADR-0086 §7): turning it on
//! lets apps on people's computers connect and needs a step-up; turning it
//! off, or a request that changes nothing, does not. The path's org is
//! read as the Org list spells it, and each change is recorded.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_forge::ForgeConnectionStore;
use scarab_identity::{OAuthGrant, OAuthStore, Role, Scope};
use scarab_testkit::{InMemoryDb, InMemoryOAuth};

use crate::step_up_harness::*;

use super::{assert_ok, signed_in_admin};

const SWITCH: &str = "/v1/orgs/acme/oauth/loopback-redirects";

fn oauth_harness() -> Harness {
    harness_with(|st| {
        st.with_oauth_server(
            Arc::new(scarab_testkit::InMemoryOAuth::new()),
            vec![9u8; 32],
        )
    })
}

#[tokio::test]
async fn turning_loopback_redirects_on_needs_a_step_up_and_off_does_not() {
    let h = oauth_harness();
    let (s, mut soft) = signed_in_admin(&h).await;
    let put = |allowed: bool| {
        let (h, s) = (&h, &s);
        async move {
            h.cookie("PUT", SWITCH, Some(json!({ "allowed": allowed })), s)
                .await
        }
    };

    // On by default: asking for on changes nothing and asks nothing.
    let (st, b) = put(true).await;
    assert_ok(st, &b);
    assert_eq!(b, json!({ "allowed": true }));

    // Off tightens: no passkey.
    let (st, b) = put(false).await;
    assert_ok(st, &b);
    assert_eq!(b, json!({ "allowed": false }));

    // On loosens: a step-up, and the switch stays off until it is given.
    let (st, b) = put(true).await;
    assert_step_up(st, &b, "window");
    assert_eq!(b["op"], "oauth.loopback_redirects.put", "{b}");
    let (st, b) = h.cookie("GET", SWITCH, None, &s).await;
    assert_ok(st, &b);
    assert_eq!(b, json!({ "allowed": false }));
    h.open_window(&s, &mut soft).await;
    let (st, b) = put(true).await;
    assert_ok(st, &b);
    assert_eq!(b, json!({ "allowed": true }));
}

#[tokio::test]
async fn a_member_neither_reads_nor_sets_the_loopback_redirect_switch() {
    let h = oauth_harness();
    h.grant("mia", Scope::Org("acme".into()), Role::Member)
        .await;
    let s = h.browser_session(scoped("mia")).await;
    for (method, body) in [
        ("GET", None),
        ("PUT", Some(json!({ "allowed": false }))),
        ("PUT", Some(json!({ "allowed": true }))),
    ] {
        let (st, b) = h.cookie(method, SWITCH, body, &s).await;
        assert_eq!(
            (st, b),
            (
                StatusCode::FORBIDDEN,
                Value::String("insufficient role".into())
            ),
            "{method}"
        );
    }
}

/// A live grant of `org` whose redirect was a loopback one.
fn loopback_grant(id: &str, org: &str) -> OAuthGrant {
    OAuthGrant {
        id: id.into(),
        org: org.into(),
        installation_id: "0000000001".into(),
        endpoint_path: None,
        resource: format!(
            "https://ci.example.com/v1/orgs/{org}/plugin-installations/0000000001/endpoints/mcp"
        ),
        client_id: "https://claude.ai/oauth/claude-code-client-metadata".into(),
        client_host: "claude.ai".into(),
        principal_subject: "amy".into(),
        operations: vec!["run.read".into()],
        role: Role::Member,
        created_at: 0,
        last_used_at: 0,
        expires_at: i64::MAX,
        generation: 0,
        rotated_at: None,
        access_token_id: None,
        retried: false,
        revoked_at: None,
        revoked_reason: None,
        loopback_redirect: Some(true),
    }
}

/// `/v1/orgs/ACME/…` sets the switch of the Org list's `acme`, and the
/// change is recorded in its security events with the grants it revoked;
/// an org the list does not have is 404.
#[tokio::test]
async fn the_switch_is_the_listed_org_s_and_each_change_is_recorded() {
    let oauth = Arc::new(InMemoryOAuth::new());
    let registry = Arc::new(InMemoryDb::new());
    registry.record_org("acme").await.unwrap();
    let h = harness_with({
        let (oauth, registry) = (oauth.clone(), registry.clone());
        move |st| {
            st.with_oauth_server(oauth, vec![9u8; 32])
                .with_forge_connections(registry)
        }
    });
    oauth.record_changes_in(h.mem_events().clone());
    let (s, _soft) = signed_in_admin(&h).await;
    assert!(oauth
        .put_oauth_grant(&loopback_grant("g1", "acme"))
        .await
        .unwrap());

    let (st, b) = h
        .cookie(
            "PUT",
            "/v1/orgs/ACME/oauth/loopback-redirects",
            Some(json!({ "allowed": false })),
            &s,
        )
        .await;
    assert_ok(st, &b);
    assert!(!oauth.loopback_redirects_allowed("acme").await.unwrap());
    assert!(oauth.loopback_redirects_allowed("ACME").await.unwrap());
    let g1 = oauth.oauth_grant("g1").await.unwrap().unwrap();
    assert!(g1.revoked_at.is_some());

    let events = h.events("oauth.loopback_redirects.changed").await;
    assert_eq!(events.len(), 1, "{events:?}");
    let ev = &events[0];
    assert_eq!(ev.org.as_deref(), Some("acme"));
    assert_eq!(ev.op.as_deref(), Some("oauth.loopback_redirects.put"));
    assert!(ev.session_hash.is_some(), "{ev:?}");
    assert_eq!(
        ev.detail,
        json!({ "old": true, "new": false, "grants_revoked": 1 })
    );

    for (method, body) in [("GET", None), ("PUT", Some(json!({ "allowed": false })))] {
        let (st, b) = h
            .cookie(method, "/v1/orgs/globex/oauth/loopback-redirects", body, &s)
            .await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{method}: {b}");
    }
}
