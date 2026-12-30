//! `DELETE /v1/principals/{id}/sessions`: a global administrator signs somebody
//! out everywhere, with a passkey.

use axum::http::StatusCode;
use scarab_identity::{Role, Scope};
use serde_json::{json, Value};

use super::signed_in_admin;
use crate::step_up_harness::*;

const OF_BOB: &str = "/v1/principals/bob/sessions";

/// Kills: a session ended before the passkey, or without one; an org's Owner
/// who is asked for a passkey, or let through; a confirmation that does not say
/// who is signed out; a cookie request without the CSRF token; and a passkey
/// asked of a person who ends their own other sessions.
#[tokio::test]
async fn ending_somebody_s_sessions_needs_a_global_administrator_and_a_passkey() {
    let h = harness();
    let (amy, mut soft) = signed_in_admin(&h).await;
    h.grant("eve", Scope::Org("acme".into()), Role::Owner).await;
    let eve = h.browser_session(scoped("eve")).await;
    let here = h.browser_session(scoped("bob")).await;
    let phone = h.browser_session(scoped("bob")).await;
    let signed_in = |s: &Sess| {
        let (h, s) = (&h, s.clone());
        async move { h.cookie("GET", "/v1/me", None, &s).await.0 == StatusCode::OK }
    };
    let ended_rows = || {
        let log = h.sessions.sign_ins().into_iter();
        log.filter(|r| r.kind == "ended").collect::<Vec<_>>()
    };

    let (st, body) = h.cookie("DELETE", OF_BOB, None, &eve).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{body}");
    assert!(!is_step_up(st, &body), "asked for a passkey: {body}");
    let (st, body) = h.cookie("DELETE", OF_BOB, None, &amy).await;
    assert_step_up(st, &body, "window");
    let changes: &Value = &body["summary"]["changes"];
    assert_eq!(*changes, json!(["sign out bob (bob) everywhere"]), "{body}");
    assert!(signed_in(&here).await && signed_in(&phone).await);
    assert!(ended_rows().is_empty());

    h.open_window(&amy, &mut soft).await;
    let forged = Sess {
        csrf: "guessed".into(),
        ..amy.clone()
    };
    for uri in [OF_BOB, "/v1/me/sessions/others"] {
        let (st, _) = h.cookie("DELETE", uri, None, &forged).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{uri}");
    }
    let mine = "/v1/me/sessions/others";
    let (st, body) = h.cookie("DELETE", mine, None, &here).await;
    assert_eq!((st, body), (StatusCode::OK, json!({ "ended": 1 })));
    assert!(signed_in(&here).await && !signed_in(&phone).await);

    let (st, body) = h.cookie("DELETE", OF_BOB, None, &amy).await;
    assert_eq!((st, body), (StatusCode::OK, json!({ "ended": 1 })));
    assert!(!signed_in(&here).await && signed_in(&amy).await && signed_in(&eve).await);
    let by: Vec<_> = ended_rows().into_iter().map(|r| r.ended_by).collect();
    assert_eq!(by, [Some("bob".to_string()), Some("amy".to_string())]);
}
