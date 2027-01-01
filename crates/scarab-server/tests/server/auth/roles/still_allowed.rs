//! What a person keeps open ends with their access: a log they follow is
//! checked again while it is open. tokio's clock is paused, so the time passes
//! without waiting; every store is in memory, since a paused clock runs out the
//! timeouts of real I/O.

use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use futures::Future;
use tower::ServiceExt;

use crate::step_up_harness::*;
use scarab_engine::stores::*;
use scarab_engine::{Attempt, AttemptId, AttemptOutcome, RunId, RunStatus, StepId, Timestamp};
use scarab_identity::{
    ApiTokenStore, PrincipalToken, PrincipalTokenKind, ProviderIdentity, Role, Scope,
    SecurityEvent, ServiceAccount, ServiceAccountError, ServiceAccountRole, ServiceAccountStore,
    SessionStore,
};
use scarab_testkit::{InMemoryIdentities, SeedRoles};

const LOG: &str = "/v1/runs/r1/steps/build/logs";

/// The Step `build` of a Run of acme, with an attempt that runs: the log of a
/// Step without one ends at once.
async fn running_step(h: &Harness) {
    let (run, step) = (RunId("r1".into()), StepId("build".into()));
    h.db.seed_run(&run, RunStatus::Running);
    h.db.set_run_tenant(&run, "acme", "web").await.unwrap();
    h.db.create_step_run(&run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    let attempt = Attempt {
        id: AttemptId("a1".into()),
        started_at: Timestamp(0),
        failure: None,
        failure_detail: None,
        outcome: AttemptOutcome::Running,
        exit_code: None,
        allowed_failure: false,
    };
    h.db.record_attempt(&run, &step, &attempt).await.unwrap();
}

type Log = Pin<Box<dyn Future<Output = Result<Bytes, axum::Error>>>>;

async fn follow(h: &Harness, request: Request<Body>) -> Log {
    let resp = h.app.clone().oneshot(request).await.unwrap();
    let status = resp.status();
    let body = axum::body::to_bytes(resp.into_body(), usize::MAX);
    if status != StatusCode::OK {
        panic!("{status}: {:?}", body.await);
    }
    Box::pin(body)
}

async fn ends_within(log: &mut Log, secs: u64) -> bool {
    tokio::time::timeout(Duration::from_secs(secs), log)
        .await
        .is_ok()
}

/// What the log is opened with, and what of it goes while it is open.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Loses {
    Session,
    Role,
    Token,
    ServiceAccount,
    RoleOfServiceAccount,
}

/// Bob, a Reader of acme, follows the log of a Step that runs; then a service
/// account of acme does.
/// Kills: a followed log that goes on for as long as the connection is kept
/// after the person signed out, lost the role or had the token revoked, or the
/// account was disabled or lost its role; and one that ends while they still
/// have them.
#[tokio::test(start_paused = true)]
async fn a_followed_log_ends_soon_after_the_access_it_was_opened_with() {
    for loses in [
        Loses::Session,
        Loses::Role,
        Loses::Token,
        Loses::ServiceAccount,
        Loses::RoleOfServiceAccount,
    ] {
        let accounts = Arc::new(OneServiceAccount::reader_of_acme());
        let store = accounts.clone();
        let h = harness_with(|st| st.with_service_accounts(store));
        running_step(&h).await;
        let acme = Scope::Org("acme".into());
        h.grant("bob", acme.clone(), Role::Viewer).await;
        let bob = h.browser_session(scoped("bob")).await;
        let request = match loses {
            Loses::Session | Loses::Role => cookie_req("GET", LOG, None, &bob),
            Loses::Token => with_token(&h, "bob", PrincipalTokenKind::Issued).await,
            Loses::ServiceAccount | Loses::RoleOfServiceAccount => {
                with_token(&h, "bot", PrincipalTokenKind::Service).await
            }
        };
        let mut log = follow(&h, request).await;
        assert!(!ends_within(&mut log, 300).await, "{loses:?}: too early");

        let now = h.now().await;
        match loses {
            Loses::Session => h.sessions.delete(&bob.id, now).await.unwrap(),
            Loses::Role => h.rbac_store.revoke("bob", &acme).await.unwrap(),
            Loses::Token => {
                assert!(h.tokens.revoke("t1", now, None).await.unwrap());
            }
            Loses::ServiceAccount => accounts.0.lock().unwrap().disabled_at = Some(now),
            Loses::RoleOfServiceAccount => accounts.0.lock().unwrap().roles.clear(),
        }
        assert!(ends_within(&mut log, 31).await, "{loses:?}: it goes on");
    }
}

/// Whether amy is still on the owners list cannot be read for a while, and she
/// signs out meanwhile.
/// Kills: a database that is away for a moment and ends every open log.
#[tokio::test(start_paused = true)]
async fn a_failed_check_ends_nothing_and_the_next_one_decides() {
    let identities = Arc::new(InMemoryIdentities::new());
    let account = ProviderIdentity {
        provider: "default".into(),
        external_id: "1".into(),
        handle: "amy".into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    identities.seed("amy", &account);
    let store = identities.clone();
    let h = harness_with(|st| {
        st.with_identities(store)
            .with_oauth_login(provider_with_owners(&["amy"]))
    });
    running_step(&h).await;
    let amy = h.browser_session(owner("amy")).await;
    let mut log = follow(&h, cookie_req("GET", LOG, None, &amy)).await;
    identities.fail_reads(true);
    assert!(!ends_within(&mut log, 300).await, "a failed check ends it");
    identities.fail_reads(false);
    h.sessions.delete(&amy.id, h.now().await).await.unwrap();
    assert!(ends_within(&mut log, 31).await);
}

/// A request for the log with a token of `owner` that reads acme.
async fn with_token(h: &Harness, owner: &str, kind: PrincipalTokenKind) -> Request<Body> {
    let prefix = match kind {
        PrincipalTokenKind::Service => scarab_identity::SERVICE_ACCOUNT_TOKEN_PREFIX,
        _ => scarab_identity::API_TOKEN_PREFIX,
    };
    let plaintext = format!("{prefix}t1_0123456789abcdef0123456789abcdef");
    let now = h.now().await;
    let row = PrincipalToken {
        id: "t1".into(),
        name: "t1".into(),
        owner_subject: owner.into(),
        scope: Scope::Org("acme".into()),
        role: Role::Viewer,
        expires_at: now + 24 * 60 * 60 * 1000,
        created_by: "bob".into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind,
        // A service account's token names what it may use.
        operations: (kind == PrincipalTokenKind::Service).then(|| vec!["step.logs.read".into()]),
        audience: None,
        oauth_client: None,
    };
    h.tokens
        .put(&row, &row.stored_hash(&plaintext))
        .await
        .unwrap();
    Request::get(LOG)
        .header("authorization", format!("Bearer {plaintext}"))
        .body(Body::empty())
        .unwrap()
}

/// A store with the service account `bot` of acme. The real one is Postgres,
/// which a paused clock rules out.
struct OneServiceAccount(Mutex<ServiceAccount>);

impl OneServiceAccount {
    fn reader_of_acme() -> Self {
        Self(Mutex::new(ServiceAccount {
            id: "bot".into(),
            org: "acme".into(),
            name: "bot".into(),
            contact: "bob".into(),
            created_by: "bob".into(),
            created_at: 0,
            disabled_at: None,
            deleted_at: None,
            roles: vec![ServiceAccountRole {
                project: None,
                role: Role::Viewer,
                given_by: "bob".into(),
                given_at: 0,
            }],
        }))
    }
}

#[async_trait::async_trait]
impl ServiceAccountStore for OneServiceAccount {
    async fn service_account(
        &self,
        id: &str,
    ) -> Result<Option<ServiceAccount>, ServiceAccountError> {
        let account = self.0.lock().unwrap().clone();
        Ok(Some(account).filter(|a| a.id == id))
    }

    async fn service_accounts(&self, _: &str) -> Result<Vec<ServiceAccount>, ServiceAccountError> {
        unimplemented!()
    }

    async fn create_service_account(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &SecurityEvent,
    ) -> Result<ServiceAccount, ServiceAccountError> {
        unimplemented!()
    }

    async fn set_service_account_contact(
        &self,
        _: &str,
        _: &str,
        _: &str,
        _: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        unimplemented!()
    }

    async fn give_service_account_role(
        &self,
        _: &str,
        _: &str,
        _: &ServiceAccountRole,
        _: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        unimplemented!()
    }

    async fn remove_service_account_role(
        &self,
        _: &str,
        _: &str,
        _: Option<&str>,
        _: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        unimplemented!()
    }

    async fn set_service_account_disabled(
        &self,
        _: &str,
        _: &str,
        _: bool,
        _: &SecurityEvent,
    ) -> Result<bool, ServiceAccountError> {
        unimplemented!()
    }

    async fn delete_service_account(
        &self,
        _: &str,
        _: &str,
        _: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        unimplemented!()
    }

    async fn put_service_account_token(
        &self,
        _: &PrincipalToken,
        _: &str,
        _: &SecurityEvent,
    ) -> Result<(), ServiceAccountError> {
        unimplemented!()
    }
}
