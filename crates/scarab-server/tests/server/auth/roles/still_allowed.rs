//! What a person keeps open ends with their access: a log they follow is
//! checked again while it is open. tokio's clock is paused, so the time passes
//! without waiting.

use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use tower::ServiceExt;

use crate::step_up_harness::*;
use scarab_engine::stores::*;
use scarab_engine::{RunId, RunStatus, StepId, Timestamp};
use scarab_identity::{
    ApiTokenStore, PrincipalToken, PrincipalTokenKind, Role, Scope, SessionStore,
};
use scarab_testkit::SeedRoles;

/// What bob loses while the log is open.
enum Loses {
    Session,
    Role,
    Token,
}

/// Bob follows the log of a Step that runs, in acme, where he is a Reader.
/// Kills: a followed log that goes on for as long as the connection is kept
/// after the person signed out, lost the role or had the token revoked; and
/// one that ends while they still have them.
#[tokio::test(start_paused = true)]
async fn a_followed_log_ends_soon_after_the_access_it_was_opened_with() {
    for loses in [Loses::Session, Loses::Role, Loses::Token] {
        let h = harness();
        let run = RunId("r1".into());
        h.db.seed_run(&run, RunStatus::Running);
        h.db.set_run_tenant(&run, "acme", "web").await.unwrap();
        h.db.create_step_run(&run, &StepId("build".into()), None, &[], Timestamp(0))
            .await
            .unwrap();
        let acme = Scope::Org("acme".into());
        h.grant("bob", acme.clone(), Role::Viewer).await;
        let bob = h.browser_session(scoped("bob")).await;
        let uri = "/v1/runs/r1/steps/build/logs";
        let request = match loses {
            Loses::Session | Loses::Role => cookie_req("GET", uri, None, &bob),
            Loses::Token => Request::get(uri)
                .header("authorization", format!("Bearer {}", token(&h).await))
                .body(Body::empty())
                .unwrap(),
        };
        let resp = h.app.clone().oneshot(request).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let mut log = Box::pin(axum::body::to_bytes(resp.into_body(), usize::MAX));
        let open = tokio::time::timeout(Duration::from_secs(300), &mut log).await;
        assert!(open.is_err(), "it ended while bob may read it");

        let now = h.now().await;
        match loses {
            Loses::Session => h.sessions.delete(&bob.id, now).await.unwrap(),
            Loses::Role => h.rbac_store.revoke("bob", &acme).await.unwrap(),
            Loses::Token => {
                assert!(h.tokens.revoke("t1", now, None).await.unwrap());
            }
        }
        let ended = tokio::time::timeout(Duration::from_secs(31), log).await;
        assert!(ended.is_ok(), "it goes on without the access");
    }
}

/// An API token of bob's that reads acme.
async fn token(h: &Harness) -> String {
    let plaintext = "scarab_pat_t1_0123456789abcdef0123456789abcdef";
    let now = h.now().await;
    let row = PrincipalToken {
        id: "t1".into(),
        name: "t1".into(),
        owner_subject: "bob".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Viewer,
        expires_at: now + 24 * 60 * 60 * 1000,
        created_by: "bob".into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    let hash = scarab_identity::api_token_hash(plaintext);
    h.tokens.put(&row, &hash).await.unwrap();
    plaintext.into()
}
