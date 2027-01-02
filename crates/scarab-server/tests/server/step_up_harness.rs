//! Shared harness for the ADR-0073 step-up tests: an `AppState` with login,
//! RBAC, tokens, secrets and **enforced** step-up over the in-memory stores,
//! a `FakeClock`, and a software passkey (the one true external — the
//! authenticator) driving the real ceremony endpoints.

#![allow(dead_code)]

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    Binding, BindingOrigin, ChallengeStore, IdentityError, LoginKind, OrgSecurityEventLog,
    PasskeyStore, Principal, RbacStore, Role, Scope, SecurityEvent, SecurityEventFilter, Session,
    SessionStore, StepUpConfirmation, StepUpConfirmationRequest,
    StepUpConfirmationRequestBeginOutcome, StepUpConfirmationRequestPendingCaps,
    StepUpConfirmationRequestRaiseOutcome, StepUpConfirmationRequestState,
    StepUpConfirmationRequester, StepUpStore,
};
use scarab_server::step_up::StepUpService;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeSecrets, InMemoryApiTokens, InMemoryChallenges, InMemoryDb,
    InMemoryObjectStore, InMemoryPasskeys, InMemoryRbac, InMemorySecurityEvents, InMemorySessions,
    InMemoryStepUp, SeedRoles,
};
use scarab_webauthn::soft::{SoftAlg, SoftPasskey};
use scarab_webauthn::RelyingParty;

/// The public URL the relying party is derived from.
pub const PUBLIC_URL: &str = "https://ci.example.com";
/// The origin a browser on it reports.
pub const ORIGIN: &str = "https://ci.example.com";
/// The clock starts here (a 0 `created_at` would read as "never fresh").
pub const T0: i64 = 1_000_000_000;

pub struct Harness {
    pub app: axum::Router,
    /// The engine `Db` the app serves: a test drives Runs on it.
    pub db: Arc<InMemoryDb>,
    pub clock: Arc<FakeClock>,
    /// The session and token stores the app uses under both backends.
    pub sessions: Arc<InMemorySessions>,
    pub tokens: Arc<InMemoryApiTokens>,
    /// The in-memory stores behind the `dyn` fields below, `None` under
    /// [`Backend::Pg`], where the app never touches them: an assertion
    /// against an empty in-memory store there would pass whatever the app
    /// did. Read them through [`Harness::mem_rbac`] and its siblings.
    pub rbac: Option<Arc<InMemoryRbac>>,
    pub passkeys: Option<Arc<InMemoryPasskeys>>,
    pub step_up: Option<Arc<InMemoryStepUp>>,
    pub events: Option<Arc<InMemorySecurityEvents>>,
    /// The stores the app uses: the in-memory ones above, or Postgres
    /// under [`Backend::Pg`].
    pub rbac_store: Arc<dyn RbacStore>,
    pub passkey_store: Arc<dyn PasskeyStore>,
    pub challenge_store: Arc<dyn ChallengeStore>,
    pub requests: Arc<dyn StepUpStore>,
    pub log: Arc<dyn OrgSecurityEventLog>,
}

const MEMORY_ONLY: &str =
    "an in-memory store of a Backend::Pg harness: the app does not use it; assert through the dyn store";

/// Where the step-up stores (and the role bindings the Org log joins) live.
pub enum Backend {
    Memory,
    /// A migrated Postgres: passkeys, challenges, confirmations, requests,
    /// the event log and the RBAC bindings.
    Pg(Arc<PostgresDb>),
}

/// A signed-in browser (or a Bearer client): the session id and its CSRF.
#[derive(Clone, Debug)]
pub struct Sess {
    pub id: String,
    pub csrf: String,
}

pub fn owner(subject: &str) -> Principal {
    Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles: vec![Role::Owner],
    }
}

pub fn scoped(subject: &str) -> Principal {
    Principal {
        subject: subject.into(),
        handle: String::new(),
        display_name: None,
        roles: vec![],
    }
}

/// A login provider `default` whose install-wide owners are `owners` (never
/// called: only its owners rules are consulted).
pub fn provider_with_owners(owners: &[&str]) -> Arc<scarab_server::oauth::OAuthAuthenticator> {
    Arc::new(scarab_server::oauth::OAuthAuthenticator::new(oauth_config(
        owners,
    )))
}

/// The login provider `default`, on no forge.
pub fn oauth_config(owners: &[&str]) -> scarab_server::config::OAuthConfig {
    scarab_server::config::OAuthConfig {
        client_id: "cid".into(),
        client_secret: "sekret".into(),
        authorize_url: "http://127.0.0.1:9/authorize".into(),
        token_url: "http://127.0.0.1:9/token".into(),
        userinfo_url: "http://127.0.0.1:9/user".into(),
        oidc_issuer: None,
        scopes: String::new(),
        owners: owners.iter().map(|o| o.to_string()).collect(),
        provider_id: "default".into(),
        unqualified_ids: true,
        name: "default".into(),
        forge_url: None,
        login: true,
    }
}

/// An enforcing harness. `extra` adjusts the state before step-up is wired.
pub fn harness_with(extra: impl FnOnce(AppState) -> AppState) -> Harness {
    harness_on(Backend::Memory, extra)
}

/// A harness with step-up off, as `SCARAB_DEV_INSECURE=1` runs it: login and
/// a security event log, and no passkey asked for. With the state its app
/// serves.
pub fn harness_off(extra: impl FnOnce(AppState) -> AppState) -> (Harness, AppState) {
    let log = Arc::new(InMemorySecurityEvents::new());
    let mut off = None;
    let h = harness_with(|st| {
        let st = extra(st);
        off = Some(st.clone().with_security_events(log.clone()));
        st
    });
    let st = off.expect("harness_with adjusts the state once");
    let h = Harness {
        app: router(st.clone()),
        events: Some(log.clone()),
        log,
        ..h
    };
    (h, st)
}

/// [`harness_with`] over `backend`.
pub fn harness_on(backend: Backend, extra: impl FnOnce(AppState) -> AppState) -> Harness {
    harness_on_wrapping_log(backend, |log| log, extra)
}

/// [`harness_on`], with the event log the app writes passed through `wrap`
/// first (a test that needs the log to fail, or to pause at a point).
/// [`Harness::log`] is the wrapped log.
pub fn harness_on_wrapping_log(
    backend: Backend,
    wrap: impl FnOnce(Arc<dyn OrgSecurityEventLog>) -> Arc<dyn OrgSecurityEventLog>,
    extra: impl FnOnce(AppState) -> AppState,
) -> Harness {
    harness_on_wrapping(backend, wrap, |store| store, extra)
}

/// [`harness_on_wrapping_log`], with the step-up store the app uses passed
/// through `wrap_step_up` as well (a test that needs one of its calls to
/// fail: [`FailingStepUp`]). [`Harness::requests`] is the wrapped store.
pub fn harness_on_wrapping(
    backend: Backend,
    wrap: impl FnOnce(Arc<dyn OrgSecurityEventLog>) -> Arc<dyn OrgSecurityEventLog>,
    wrap_step_up: impl FnOnce(Arc<dyn StepUpStore>) -> Arc<dyn StepUpStore>,
    extra: impl FnOnce(AppState) -> AppState,
) -> Harness {
    let db = Arc::new(InMemoryDb::new());
    let clock = Arc::new(FakeClock::new(T0));
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let auth = Arc::new(
        FakeAuthenticator::new()
            .with_credential("amy-code", owner("amy"))
            .with_credential("bob-code", scoped("bob")),
    );
    let sessions = Arc::new(InMemorySessions::new());
    let tokens = Arc::new(InMemoryApiTokens::new());
    #[allow(clippy::type_complexity)]
    let (mem, rbac_store, passkey_store, challenge_store, requests, log): (
        Option<MemStores>,
        Arc<dyn RbacStore>,
        Arc<dyn PasskeyStore>,
        Arc<dyn ChallengeStore>,
        Arc<dyn StepUpStore>,
        Arc<dyn OrgSecurityEventLog>,
    ) = match backend {
        Backend::Memory => {
            let m = MemStores::new();
            m.passkeys.record_changes_in(m.events.clone());
            tokens.record_changes_in(m.events.clone());
            (
                Some(m.clone()),
                m.rbac,
                m.passkeys,
                Arc::new(InMemoryChallenges::new()),
                m.step_up,
                m.events,
            )
        }
        Backend::Pg(pg) => (None, pg.clone(), pg.clone(), pg.clone(), pg.clone(), pg),
    };
    let log = wrap(log);
    let requests = wrap_step_up(requests);
    let rp = RelyingParty::from_public_url(PUBLIC_URL, "Scarab").unwrap();
    let st = AppState::new(db.clone(), clock.clone(), logs)
        .with_auth(auth, sessions.clone())
        .with_rbac(rbac_store.clone())
        .with_api_tokens(tokens.clone())
        .with_secrets(Arc::new(FakeSecrets::new()))
        .with_public_url(PUBLIC_URL);
    let st = extra(st).with_step_up(StepUpService::new(
        passkey_store.clone(),
        challenge_store.clone(),
        requests.clone(),
        log.clone(),
        real_sealer(),
        rp,
    ));
    Harness {
        app: router(st),
        db,
        clock,
        sessions,
        tokens,
        rbac: mem.as_ref().map(|m| m.rbac.clone()),
        passkeys: mem.as_ref().map(|m| m.passkeys.clone()),
        step_up: mem.as_ref().map(|m| m.step_up.clone()),
        events: mem.map(|m| m.events),
        rbac_store,
        passkey_store,
        challenge_store,
        requests,
        log,
    }
}

/// A [`StepUpStore`] over another, in which a test makes one call fail: the
/// store going away between two writes of one operation. Every other call
/// goes through.
pub struct FailingStepUp {
    inner: Arc<dyn StepUpStore>,
    failing: std::sync::Mutex<std::collections::BTreeSet<&'static str>>,
}

impl FailingStepUp {
    pub fn over(inner: Arc<dyn StepUpStore>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            failing: Default::default(),
        })
    }

    /// While `on`, the call named `call` fails: `put_confirmation`,
    /// `delete_standing_confirmations_for` or `finish_request`.
    pub fn fail(&self, call: &'static str, on: bool) {
        let mut failing = self.failing.lock().unwrap();
        if on {
            failing.insert(call);
        } else {
            failing.remove(call);
        }
    }

    fn check(&self, call: &'static str) -> Result<(), IdentityError> {
        if self.failing.lock().unwrap().contains(call) {
            return Err(IdentityError::Conflict(format!(
                "{call}: the store is down"
            )));
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl StepUpStore for FailingStepUp {
    async fn put_confirmation(&self, c: &StepUpConfirmation) -> Result<(), IdentityError> {
        self.check("put_confirmation")?;
        self.inner.put_confirmation(c).await
    }

    async fn get_confirmation(
        &self,
        id: &str,
    ) -> Result<Option<StepUpConfirmation>, IdentityError> {
        self.inner.get_confirmation(id).await
    }

    async fn has_window(&self, s: &str, p: &str, now: i64) -> Result<bool, IdentityError> {
        self.inner.has_window(s, p, now).await
    }

    async fn window_expiry(
        &self,
        s: &str,
        p: &str,
        now: i64,
    ) -> Result<Option<i64>, IdentityError> {
        self.inner.window_expiry(s, p, now).await
    }

    async fn live_window(
        &self,
        s: &str,
        p: &str,
        now: i64,
    ) -> Result<Option<(String, i64)>, IdentityError> {
        self.inner.live_window(s, p, now).await
    }

    async fn consume_action(
        &self,
        s: &str,
        p: &str,
        digest: &[u8],
        now: i64,
    ) -> Result<Option<String>, IdentityError> {
        self.inner.consume_action(s, p, digest, now).await
    }

    async fn delete_other_actions(
        &self,
        s: &str,
        p: &str,
        digest: &[u8],
        keep: &str,
    ) -> Result<u64, IdentityError> {
        self.inner.delete_other_actions(s, p, digest, keep).await
    }

    async fn delete_standing_confirmations_for(&self, p: &str) -> Result<u64, IdentityError> {
        self.check("delete_standing_confirmations_for")?;
        self.inner.delete_standing_confirmations_for(p).await
    }

    async fn delete_standing_confirmations_for_passkey(
        &self,
        id: &str,
    ) -> Result<u64, IdentityError> {
        self.inner
            .delete_standing_confirmations_for_passkey(id)
            .await
    }

    async fn raise_request(
        &self,
        r: &StepUpConfirmationRequest,
        caps: StepUpConfirmationRequestPendingCaps,
        now: i64,
    ) -> Result<StepUpConfirmationRequestRaiseOutcome, IdentityError> {
        self.inner.raise_request(r, caps, now).await
    }

    async fn get_request(
        &self,
        id: &str,
    ) -> Result<Option<StepUpConfirmationRequest>, IdentityError> {
        self.inner.get_request(id).await
    }

    async fn begin_execution(
        &self,
        id: &str,
        by: &str,
        confirmation_id: &str,
        now: i64,
    ) -> Result<StepUpConfirmationRequestBeginOutcome, IdentityError> {
        self.inner
            .begin_execution(id, by, confirmation_id, now)
            .await
    }

    async fn finish_request(
        &self,
        id: &str,
        state: StepUpConfirmationRequestState,
        status: Option<i32>,
        summary: Option<&str>,
        now: i64,
    ) -> Result<bool, IdentityError> {
        self.check("finish_request")?;
        self.inner
            .finish_request(id, state, status, summary, now)
            .await
    }

    async fn requests_left_executing(
        &self,
        confirmed_at_or_before: i64,
        limit: u32,
    ) -> Result<Vec<StepUpConfirmationRequest>, IdentityError> {
        self.inner
            .requests_left_executing(confirmed_at_or_before, limit)
            .await
    }

    async fn pending_count(
        &self,
        r: &StepUpConfirmationRequester,
        now: i64,
    ) -> Result<u64, IdentityError> {
        self.inner.pending_count(r, now).await
    }

    async fn pending_in_org(&self, org: &str, now: i64) -> Result<u64, IdentityError> {
        self.inner.pending_in_org(org, now).await
    }

    async fn reap(&self, now: i64, older_than: i64) -> Result<u64, IdentityError> {
        self.inner.reap(now, older_than).await
    }
}

/// The in-memory stores [`Backend::Memory`] wires in.
#[derive(Clone)]
struct MemStores {
    rbac: Arc<InMemoryRbac>,
    passkeys: Arc<InMemoryPasskeys>,
    step_up: Arc<InMemoryStepUp>,
    events: Arc<InMemorySecurityEvents>,
}

impl MemStores {
    fn new() -> Self {
        let rbac = Arc::new(InMemoryRbac::new());
        Self {
            events: Arc::new(InMemorySecurityEvents::new().with_rbac(rbac.clone())),
            rbac,
            passkeys: Arc::new(InMemoryPasskeys::new()),
            step_up: Arc::new(InMemoryStepUp::new()),
        }
    }
}

/// The production KEK sealer (`PostgresSecrets`), over a lazy pool that
/// never connects: sealing is pure computation, so no database is needed.
pub fn real_sealer() -> Arc<scarab_secrets_postgres::PostgresSecrets> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://unused@localhost/unused")
        .expect("a lazy pool never connects");
    Arc::new(scarab_secrets_postgres::PostgresSecrets::with_keys(
        pool,
        scarab_secrets_postgres::MasterKeySet::new(vec![[7u8; 32]]).unwrap(),
    ))
}

pub fn harness() -> Harness {
    harness_with(|st| st)
}

impl Harness {
    pub async fn now(&self) -> i64 {
        scarab_engine::Clock::now(self.clock.as_ref()).await.0
    }

    /// A session for `principal` whose (browser) login completed now.
    pub async fn browser_session(&self, principal: Principal) -> Sess {
        self.session(principal, LoginKind::Browser).await
    }

    pub async fn session(&self, principal: Principal, login_kind: LoginKind) -> Sess {
        let now = self.now().await;
        let csrf = uuid::Uuid::new_v4().to_string();
        let s = Session {
            id: uuid::Uuid::new_v4().to_string(),
            principal,
            expires_at: now + 24 * 60 * 60 * 1000,
            csrf_hash: scarab_identity::csrf_hash(&csrf),
            created_at: now,
            login_kind,
        };
        self.sessions
            .put(&s, scarab_identity::SignInVia::default())
            .await
            .unwrap();
        Sess { id: s.id, csrf }
    }

    pub async fn grant(&self, subject: &str, scope: Scope, role: Role) {
        self.rbac_store
            .grant(
                &Binding {
                    subject: subject.into(),
                    scope,
                    role,
                },
                BindingOrigin::Native,
            )
            .await
            .unwrap();
    }

    pub async fn send(&self, req: Request<Body>) -> (StatusCode, Value) {
        let resp = self.app.clone().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let v = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, v)
    }

    /// A cookie request with the CSRF double-submit.
    pub async fn cookie(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        s: &Sess,
    ) -> (StatusCode, Value) {
        self.send(cookie_req(method, uri, body, s)).await
    }

    pub async fn bearer(
        &self,
        method: &str,
        uri: &str,
        body: Option<Value>,
        token: &str,
    ) -> (StatusCode, Value) {
        let mut b = Request::builder()
            .method(method)
            .uri(uri)
            .header("authorization", format!("Bearer {token}"));
        if body.is_some() {
            b = b.header("content-type", "application/json");
        }
        self.send(
            b.body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
                .unwrap(),
        )
        .await
    }

    /// Enroll `soft` as a passkey of the session's principal (the session's
    /// login must be fresh, or a window/action already confirmed for a
    /// later passkey). Returns the stored passkey's DTO.
    pub async fn enroll(&self, s: &Sess, soft: &mut SoftPasskey, label: &str) -> Value {
        let (st, opts) = self
            .cookie(
                "POST",
                "/v1/me/passkeys/registration/options",
                Some(json!({ "label": label })),
                s,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{opts}");
        self.finish_enroll(s, soft, &opts).await
    }

    pub async fn finish_enroll(&self, s: &Sess, soft: &mut SoftPasskey, opts: &Value) -> Value {
        let cred = soft.register(&opts["public_key"], ORIGIN).unwrap();
        let (st, dto) = self
            .cookie(
                "POST",
                "/v1/me/passkeys/registration",
                Some(json!({ "challenge_id": opts["id"], "credential": cred })),
                s,
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{dto}");
        dto
    }

    /// Answer `challenge` (`{id, public_key}`, from a 403 or from
    /// `/v1/me/step-up/options`) with `soft`.
    pub async fn answer(
        &self,
        s: &Sess,
        soft: &mut SoftPasskey,
        challenge: &Value,
    ) -> (StatusCode, Value) {
        let cred = soft.assert(&challenge["public_key"], ORIGIN).unwrap();
        self.cookie(
            "POST",
            "/v1/me/step-up",
            Some(json!({ "challenge_id": challenge["id"], "credential": cred })),
            s,
        )
        .await
    }

    /// Open a 5-minute window in `s`.
    pub async fn open_window(&self, s: &Sess, soft: &mut SoftPasskey) -> Value {
        let (st, ch) = self.cookie("POST", "/v1/me/step-up/options", None, s).await;
        assert_eq!(st, StatusCode::OK, "{ch}");
        let (st, conf) = self.answer(s, soft, &ch).await;
        assert_eq!(st, StatusCode::OK, "{conf}");
        conf
    }

    /// Every event of `kind` in the log the app writes (whatever the
    /// backend), oldest first.
    pub async fn events(&self, kind: &str) -> Vec<SecurityEvent> {
        let mut all = self
            .log
            .list(&SecurityEventFilter {
                kinds: vec![kind.to_string()],
                limit: 10_000,
                ..Default::default()
            })
            .await
            .unwrap();
        all.reverse();
        all
    }

    /// The in-memory RBAC store. Panics under [`Backend::Pg`].
    #[track_caller]
    pub fn mem_rbac(&self) -> &Arc<InMemoryRbac> {
        self.rbac.as_ref().expect(MEMORY_ONLY)
    }

    /// The in-memory passkey store. Panics under [`Backend::Pg`].
    #[track_caller]
    pub fn mem_passkeys(&self) -> &Arc<InMemoryPasskeys> {
        self.passkeys.as_ref().expect(MEMORY_ONLY)
    }

    /// The in-memory step-up store. Panics under [`Backend::Pg`].
    #[track_caller]
    pub fn mem_step_up(&self) -> &Arc<InMemoryStepUp> {
        self.step_up.as_ref().expect(MEMORY_ONLY)
    }

    /// The in-memory event log. Panics under [`Backend::Pg`]; use
    /// [`Harness::events`] to read the log on either backend.
    #[track_caller]
    pub fn mem_events(&self) -> &Arc<InMemorySecurityEvents> {
        self.events.as_ref().expect(MEMORY_ONLY)
    }

    /// The in-memory log only ([`Backend::Memory`]).
    #[track_caller]
    pub fn events_of(&self, kind: &str) -> Vec<scarab_identity::SecurityEvent> {
        self.mem_events()
            .all()
            .into_iter()
            .filter(|e| e.kind == kind)
            .collect()
    }
}

pub fn cookie_req(method: &str, uri: &str, body: Option<Value>, s: &Sess) -> Request<Body> {
    let mut b = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", format!("scarab_session={}", s.id))
        .header("x-csrf-token", &s.csrf);
    if body.is_some() {
        b = b.header("content-type", "application/json");
    }
    b.body(body.map_or_else(Body::empty, |v| Body::from(v.to_string())))
        .unwrap()
}

pub fn passkey() -> SoftPasskey {
    SoftPasskey::new(SoftAlg::Es256)
}

/// Is this a `403 step_up_required`?
pub fn is_step_up(status: StatusCode, body: &Value) -> bool {
    status == StatusCode::FORBIDDEN && body["code"] == "step_up_required"
}

#[track_caller]
pub fn assert_step_up(status: StatusCode, body: &Value, mode: &str) {
    assert!(
        is_step_up(status, body),
        "want 403 step_up_required, got {status}: {body}"
    );
    assert_eq!(body["mode"], mode, "{body}");
}
