//! ADR-0073: a passkey that is removed or flagged leaves no standing
//! step-up, and the removal or flag is on the log — also when the store or
//! the log fails between the two writes. Each test here is one path that
//! used to miss one of the two.

use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use serde_json::json;

use scarab_identity::{
    api_token_hash, ConfirmationKind, IdentityError, OrgSecurityEventLog, PasskeyStore, Role,
    Scope, SecurityEvent, SecurityEventFilter, StepUpConfirmation, StepUpStore,
};
use scarab_webauthn::soft::Counter;

use crate::step_up_harness::*;

fn windows(h: &Harness) -> usize {
    h.mem_step_up()
        .confirmations()
        .iter()
        .filter(|c| c.kind == ConfirmationKind::Window)
        .count()
}

/// A clone flag whose revoke fails used to answer 500 with no
/// `passkey.clone_suspected` on the log, and no later use of the flagged
/// passkey revoked again: its window stood until it expired. Now the event
/// is written whether or not the revoke succeeds, and the next use of the
/// flagged passkey revokes.
#[tokio::test]
async fn a_clone_flag_whose_revoke_fails_is_recorded_and_the_next_use_revokes() {
    let h = harness();
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    h.open_window(&s, &mut soft).await; // count 1
    h.open_window(&s, &mut soft).await; // count 2

    // Two challenges, minted while the passkey is still usable.
    let (_, first) = h.cookie("POST", "/v1/me/step-up/options", None, &s).await;
    let (_, second) = h.cookie("POST", "/v1/me/step-up/options", None, &s).await;

    h.mem_step_up().fail_passkey_revokes(true);
    soft.counter = Counter::Fixed(1);
    let (st, b) = h.answer(&s, &mut soft, &first).await;
    assert!(st.is_server_error(), "{st} {b}");
    let flagged = h.mem_passkeys().list("amy").await.unwrap();
    assert!(flagged[0].clone_suspected_at.is_some());
    let recorded = h.events_of("passkey.clone_suspected");
    assert_eq!(recorded.len(), 1, "the flag is on the log");
    assert_eq!(recorded[0].detail["revoke_failed"], true);
    assert_eq!(windows(&h), 2, "the revoke failed: the windows stand");

    h.mem_step_up().fail_passkey_revokes(false);
    let (st, b) = h.answer(&s, &mut soft, &second).await;
    assert_eq!(
        (st, b["code"].clone()),
        (StatusCode::FORBIDDEN, json!("clone_suspected"))
    );
    assert_eq!(windows(&h), 0, "the next use revoked them");
}

/// An Owner's reset whose revoke fails used to answer 500 after the
/// passkeys were removed and before `passkey.reset` was built: passkeys
/// gone, nothing on the log. Now the reset is recorded with what it
/// removed, and a retry revokes the windows.
#[tokio::test]
async fn an_owner_reset_whose_revoke_fails_is_recorded_and_a_retry_revokes() {
    let failing: Arc<OnceLock<Arc<FailingStepUp>>> = Arc::default();
    let cell = failing.clone();
    let h = harness_on_wrapping(
        Backend::Memory,
        |log| log,
        move |store| {
            let store = FailingStepUp::over(store);
            cell.set(store.clone()).ok().unwrap();
            store
        },
        |st| st,
    );
    let failing = failing.get().unwrap();
    let org = Scope::Org("acme".into());
    h.grant("amy", org.clone(), Role::Owner).await;
    h.grant("bob", org, Role::Admin).await;
    let amy = h.browser_session(scoped("amy")).await;
    let mut amy_key = passkey();
    h.enroll(&amy, &mut amy_key, "amy's key").await;
    let bob = h.browser_session(scoped("bob")).await;
    let mut bob_key = passkey();
    h.enroll(&bob, &mut bob_key, "bob's key").await;
    h.open_window(&bob, &mut bob_key).await;
    let bob_window = || async {
        h.requests
            .window_expiry(&api_token_hash(&bob.id), "bob", h.now().await)
            .await
            .unwrap()
    };

    let uri = "/v1/orgs/acme/members/bob/passkeys/reset";
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_step_up(st, &b, "action");
    h.answer(&amy, &mut amy_key, &b["challenge"]).await;
    failing.fail("delete_standing_confirmations_for", true);
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert!(st.is_server_error(), "{st} {b}");
    assert!(h.passkey_store.list("bob").await.unwrap().is_empty());
    let reset = h.events("passkey.reset").await;
    assert_eq!(reset.len(), 1, "the reset is on the log");
    assert_eq!(reset[0].detail["removed"], 1);
    assert_eq!(reset[0].detail["revoke_failed"], true);
    assert!(bob_window().await.is_some(), "the revoke failed");

    failing.fail("delete_standing_confirmations_for", false);
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_step_up(st, &b, "action");
    h.answer(&amy, &mut amy_key, &b["challenge"]).await;
    let (st, done) = h.cookie("POST", uri, None, &amy).await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["windows_revoked"], 1);
    assert!(bob_window().await.is_none(), "the retry revoked it");
}

/// An event log that refuses `passkey.enrolled` — after storing a window
/// the new passkey signed, as an assertion landing between the insert and
/// the undo would.
struct RefusesEnrollmentAfterAWindow {
    inner: Arc<dyn OrgSecurityEventLog>,
    step_up: Arc<OnceLock<Arc<dyn StepUpStore>>>,
}

#[async_trait::async_trait]
impl OrgSecurityEventLog for RefusesEnrollmentAfterAWindow {
    async fn append(&self, event: &SecurityEvent) -> Result<i64, IdentityError> {
        if event.kind != "passkey.enrolled" {
            return self.inner.append(event).await;
        }
        let window = StepUpConfirmation {
            id: "window-in-the-gap".into(),
            principal: event.subject.clone(),
            session_hash: event.session_hash.clone().unwrap(),
            passkey_id: event.passkey_id.clone().unwrap(),
            kind: ConfirmationKind::Window,
            action_digest: None,
            request_id: None,
            confirmed_at: event.at,
            expires_at: event.at + scarab_identity::STEP_UP_WINDOW_MS,
            consumed_at: None,
        };
        self.step_up
            .get()
            .unwrap()
            .put_confirmation(&window)
            .await?;
        Err(IdentityError::Conflict("the log is down".into()))
    }

    async fn list(
        &self,
        filter: &SecurityEventFilter,
    ) -> Result<Vec<SecurityEvent>, IdentityError> {
        self.inner.list(filter).await
    }

    async fn last_left(
        &self,
        org: &str,
        principals: &[String],
    ) -> Result<std::collections::HashMap<String, i64>, IdentityError> {
        self.inner.last_left(org, principals).await
    }
}

/// An enrollment that cannot be recorded is undone. The undo used to remove
/// the passkey and leave what it had signed since the insert: a window for
/// a passkey that was never enrolled. Now the undo revokes too.
#[tokio::test]
async fn an_undone_enrollment_leaves_no_window_standing() {
    let step_up: Arc<OnceLock<Arc<dyn StepUpStore>>> = Arc::default();
    let (for_log, for_store) = (step_up.clone(), step_up);
    let h = harness_on_wrapping(
        Backend::Memory,
        move |inner| {
            Arc::new(RefusesEnrollmentAfterAWindow {
                inner,
                step_up: for_log,
            })
        },
        move |store| {
            for_store.set(store.clone()).ok().unwrap();
            store
        },
        |st| st,
    );
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    let (st, opts) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration/options",
            Some(json!({ "label": "Laptop" })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{opts}");
    let cred = soft.register(&opts["public_key"], ORIGIN).unwrap();
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration",
            Some(json!({ "challenge_id": opts["id"], "credential": cred })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
    assert!(h.mem_passkeys().list("amy").await.unwrap().is_empty());
    assert_eq!(windows(&h), 0, "the window it signed went with it");
}
