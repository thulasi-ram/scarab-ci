//! In-memory step-up stores (ADR-0073) for hermetic server tests, with the
//! Postgres adapter's semantics: a challenge and an action confirmation are
//! consumed at most once and never after expiry or from another session; the
//! signature counter is a compare-and-swap that flags a clone; a request
//! begins execution once, only while pending and unexpired, and drops its
//! sealed body when it settles; the event log only appends.
//!
//! Each store is one lock, so every "atomic" here is trivially so.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_identity::{
    ChallengeStore, ChangeRecord, ConfirmationKind, IdentityError, OrgSecurityEventLog, Passkey,
    PasskeyStore, PasskeyUse, RbacStore, SecurityEvent, SecurityEventFilter, StepUpConfirmation,
    StepUpConfirmationRequest, StepUpConfirmationRequestBeginOutcome,
    StepUpConfirmationRequestPendingCaps, StepUpConfirmationRequestRaiseOutcome,
    StepUpConfirmationRequestState, StepUpConfirmationRequester, StepUpStore, WebauthnChallenge,
    WhenUnrecorded,
};

/// Where an in-memory store writes the event of a change it makes, as the
/// Postgres store does in the change's transaction. A store no test wired
/// drops the event.
#[derive(Default)]
pub(crate) struct ChangeLog {
    log: Mutex<Option<Arc<InMemorySecurityEvents>>>,
}

impl ChangeLog {
    pub(crate) fn wire(&self, log: Arc<InMemorySecurityEvents>) {
        *self.log.lock().unwrap() = Some(log);
    }

    /// Write `record`'s event. The store calls it under the lock that guards
    /// the change, before a change it must refuse when this fails.
    pub(crate) fn write(&self, record: Option<&ChangeRecord>) -> Result<(), IdentityError> {
        let log = self.log.lock().unwrap();
        let (Some(record), Some(log)) = (record, log.as_ref()) else {
            return Ok(());
        };
        match (log.append_now(&record.event), record.when_unrecorded) {
            (Err(e), WhenUnrecorded::RefuseChange) => Err(e),
            (Err(_), WhenUnrecorded::KeepChange) | (Ok(_), _) => Ok(()),
        }
    }
}

// ---------------------------------------------------------------------------
// Passkeys
// ---------------------------------------------------------------------------

#[derive(Default)]
struct PasskeysState {
    /// id → passkey.
    passkeys: BTreeMap<String, Passkey>,
    /// principal → user handle.
    handles: HashMap<String, [u8; 32]>,
}

/// An in-memory [`PasskeyStore`].
#[derive(Default)]
pub struct InMemoryPasskeys {
    state: Mutex<PasskeysState>,
    changes: ChangeLog,
}

impl InMemoryPasskeys {
    pub fn new() -> Self {
        Self::default()
    }

    /// Write the event of each removal to `log`.
    pub fn record_changes_in(&self, log: Arc<InMemorySecurityEvents>) {
        self.changes.wire(log);
    }
}

#[async_trait]
impl PasskeyStore for InMemoryPasskeys {
    async fn list(&self, principal: &str) -> Result<Vec<Passkey>, IdentityError> {
        let state = self.state.lock().unwrap();
        let mut out: Vec<Passkey> = state
            .passkeys
            .values()
            .filter(|p| p.principal == principal)
            .cloned()
            .collect();
        out.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    async fn get_by_credential(
        &self,
        credential_id: &[u8],
    ) -> Result<Option<Passkey>, IdentityError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .passkeys
            .values()
            .find(|p| p.credential_id == credential_id)
            .cloned())
    }

    async fn user_handle(
        &self,
        principal: &str,
        fresh: [u8; 32],
    ) -> Result<[u8; 32], IdentityError> {
        Ok(*self
            .state
            .lock()
            .unwrap()
            .handles
            .entry(principal.to_string())
            .or_insert(fresh))
    }

    async fn insert(&self, passkey: &Passkey) -> Result<(), IdentityError> {
        let mut state = self.state.lock().unwrap();
        if state.passkeys.contains_key(&passkey.id)
            || state
                .passkeys
                .values()
                .any(|p| p.credential_id == passkey.credential_id)
        {
            return Err(IdentityError::Conflict(
                "this passkey is already registered".into(),
            ));
        }
        state.passkeys.insert(passkey.id.clone(), passkey.clone());
        Ok(())
    }

    async fn record_use(
        &self,
        id: &str,
        read_count: u32,
        new_count: u32,
        backup_state: bool,
        now_ms: i64,
    ) -> Result<PasskeyUse, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let Some(p) = state.passkeys.get_mut(id) else {
            return Ok(PasskeyUse::NotFound);
        };
        let forward = p.sign_count < new_count || (new_count == 0 && p.sign_count == 0);
        let lost_race = new_count > read_count && p.sign_count != new_count;
        if p.clone_suspected_at.is_none() && (forward || lost_race || p.backup_eligible) {
            p.sign_count = p.sign_count.max(new_count);
            p.backup_state = backup_state;
            p.last_used_at = Some(now_ms);
            Ok(PasskeyUse::Recorded)
        } else {
            p.clone_suspected_at.get_or_insert(now_ms);
            Ok(PasskeyUse::CloneSuspected)
        }
    }

    async fn mark_clone(&self, id: &str, now_ms: i64) -> Result<bool, IdentityError> {
        let mut state = self.state.lock().unwrap();
        Ok(match state.passkeys.get_mut(id) {
            Some(p) => {
                p.clone_suspected_at.get_or_insert(now_ms);
                true
            }
            None => false,
        })
    }

    async fn remove(
        &self,
        principal: &str,
        id: &str,
        record: Option<&ChangeRecord>,
    ) -> Result<bool, IdentityError> {
        let mut state = self.state.lock().unwrap();
        if state
            .passkeys
            .get(id)
            .is_some_and(|p| p.principal == principal)
        {
            self.changes.write(record)?;
            state.passkeys.remove(id);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    async fn remove_all(
        &self,
        principal: &str,
        record: Option<&ChangeRecord>,
    ) -> Result<u64, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let held = state.passkeys.values();
        let removed = held.filter(|p| p.principal == principal).count() as u64;
        let record = record.map(|r| r.noting("removed", removed.into()));
        self.changes.write(record.as_ref())?;
        state.passkeys.retain(|_, p| p.principal != principal);
        Ok(removed)
    }

    async fn principals_with_passkeys(
        &self,
        subjects: &[String],
    ) -> Result<BTreeSet<String>, IdentityError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .passkeys
            .values()
            .filter(|p| p.clone_suspected_at.is_none() && subjects.contains(&p.principal))
            .map(|p| p.principal.clone())
            .collect())
    }
}

// ---------------------------------------------------------------------------
// Challenges
// ---------------------------------------------------------------------------

/// An in-memory [`ChallengeStore`].
#[derive(Default)]
pub struct InMemoryChallenges {
    challenges: Mutex<HashMap<String, WebauthnChallenge>>,
}

impl InMemoryChallenges {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ChallengeStore for InMemoryChallenges {
    async fn put(&self, challenge: &WebauthnChallenge) -> Result<(), IdentityError> {
        let mut rows = self.challenges.lock().unwrap();
        if rows.contains_key(&challenge.id) {
            return Err(IdentityError::Conflict(format!(
                "challenge `{}` already exists",
                challenge.id
            )));
        }
        rows.insert(challenge.id.clone(), challenge.clone());
        Ok(())
    }

    async fn consume(
        &self,
        id: &str,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<Option<WebauthnChallenge>, IdentityError> {
        let mut rows = self.challenges.lock().unwrap();
        let Some(c) = rows.get_mut(id) else {
            return Ok(None);
        };
        if c.session_hash != session_hash || c.consumed_at.is_some() || c.expires_at <= now_ms {
            return Ok(None);
        }
        c.consumed_at = Some(now_ms);
        Ok(Some(c.clone()))
    }

    async fn peek(
        &self,
        id: &str,
        session_hash: &str,
        now_ms: i64,
    ) -> Result<Option<WebauthnChallenge>, IdentityError> {
        let rows = self.challenges.lock().unwrap();
        Ok(rows
            .get(id)
            .filter(|c| {
                c.session_hash == session_hash && c.consumed_at.is_none() && c.expires_at > now_ms
            })
            .cloned())
    }

    async fn reap_expired(&self, now_ms: i64) -> Result<u64, IdentityError> {
        let mut rows = self.challenges.lock().unwrap();
        let before = rows.len();
        rows.retain(|_, c| c.expires_at > now_ms);
        Ok((before - rows.len()) as u64)
    }
}

// ---------------------------------------------------------------------------
// Confirmations and requests
// ---------------------------------------------------------------------------

#[derive(Default)]
struct StepUpState {
    confirmations: Vec<StepUpConfirmation>,
    requests: HashMap<String, StepUpConfirmationRequest>,
}

/// A test's hook run as the next [`StepUpStore::put_confirmation`] starts.
type PutConfirmationHook = Box<dyn FnOnce() + Send>;

/// An in-memory [`StepUpStore`].
#[derive(Default)]
pub struct InMemoryStepUp {
    state: Mutex<StepUpState>,
    failing_passkey_revokes: AtomicBool,
    before_put_confirmation: Mutex<Option<PutConfirmationHook>>,
}

impl InMemoryStepUp {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fault injection: while `on`, every `delete_standing_confirmations_for_passkey` fails, so a
    /// test can prove a half-done passkey removal can be finished by a retry.
    pub fn fail_passkey_revokes(&self, on: bool) {
        self.failing_passkey_revokes.store(on, Ordering::SeqCst);
    }

    /// Run `hook` as the next `put_confirmation` starts — after the
    /// assertion was verified, before the confirmation is stored — so a test
    /// can construct a removal or clone flag landing in exactly that gap.
    pub fn before_next_put_confirmation(&self, hook: impl FnOnce() + Send + 'static) {
        *self.before_put_confirmation.lock().unwrap() = Some(Box::new(hook));
    }

    /// Every confirmation recorded, in insert order (a test's view).
    pub fn confirmations(&self) -> Vec<StepUpConfirmation> {
        self.state.lock().unwrap().confirmations.clone()
    }

    /// Every request recorded, in no particular order (a test's view).
    pub fn requests(&self) -> Vec<StepUpConfirmationRequest> {
        self.state
            .lock()
            .unwrap()
            .requests
            .values()
            .cloned()
            .collect()
    }
}

fn requester_matches(
    r: &StepUpConfirmationRequest,
    requester: &StepUpConfirmationRequester,
) -> bool {
    &r.requester == requester
}

#[async_trait]
impl StepUpStore for InMemoryStepUp {
    async fn put_confirmation(
        &self,
        confirmation: &StepUpConfirmation,
    ) -> Result<(), IdentityError> {
        let hook = self.before_put_confirmation.lock().unwrap().take();
        if let Some(hook) = hook {
            hook();
        }
        let mut state = self.state.lock().unwrap();
        if state.confirmations.iter().any(|c| c.id == confirmation.id) {
            return Err(IdentityError::Conflict(format!(
                "confirmation `{}` already exists",
                confirmation.id
            )));
        }
        state.confirmations.push(confirmation.clone());
        Ok(())
    }

    async fn get_confirmation(
        &self,
        id: &str,
    ) -> Result<Option<StepUpConfirmation>, IdentityError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .confirmations
            .iter()
            .find(|c| c.id == id)
            .cloned())
    }

    async fn has_window(
        &self,
        session_hash: &str,
        principal: &str,
        now_ms: i64,
    ) -> Result<bool, IdentityError> {
        Ok(self
            .window_expiry(session_hash, principal, now_ms)
            .await?
            .is_some())
    }

    async fn window_expiry(
        &self,
        session_hash: &str,
        principal: &str,
        now_ms: i64,
    ) -> Result<Option<i64>, IdentityError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .confirmations
            .iter()
            .filter(|c| {
                c.kind == ConfirmationKind::Window
                    && c.session_hash == session_hash
                    && c.principal == principal
                    && c.expires_at > now_ms
            })
            .map(|c| c.expires_at)
            .max())
    }

    async fn live_window(
        &self,
        session_hash: &str,
        principal: &str,
        now_ms: i64,
    ) -> Result<Option<(String, i64)>, IdentityError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .confirmations
            .iter()
            .filter(|c| {
                c.kind == ConfirmationKind::Window
                    && c.session_hash == session_hash
                    && c.principal == principal
                    && c.expires_at > now_ms
            })
            .max_by(|a, b| a.expires_at.cmp(&b.expires_at).then(b.id.cmp(&a.id)))
            .map(|c| (c.id.clone(), c.expires_at)))
    }

    async fn consume_action(
        &self,
        session_hash: &str,
        principal: &str,
        digest: &[u8],
        now_ms: i64,
    ) -> Result<Option<String>, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let pick = state
            .confirmations
            .iter_mut()
            .filter(|c| {
                c.kind == ConfirmationKind::Action
                    && c.session_hash == session_hash
                    && c.principal == principal
                    && c.action_digest.as_deref() == Some(digest)
                    && c.consumed_at.is_none()
                    && c.expires_at > now_ms
            })
            .min_by(|a, b| a.confirmed_at.cmp(&b.confirmed_at).then(a.id.cmp(&b.id)));
        Ok(pick.map(|c| {
            c.consumed_at = Some(now_ms);
            c.id.clone()
        }))
    }

    async fn delete_other_actions(
        &self,
        session_hash: &str,
        principal: &str,
        digest: &[u8],
        keep: &str,
    ) -> Result<u64, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let before = state.confirmations.len();
        state.confirmations.retain(|c| {
            !(c.kind == ConfirmationKind::Action
                && c.session_hash == session_hash
                && c.principal == principal
                && c.action_digest.as_deref() == Some(digest)
                && c.consumed_at.is_none()
                && c.id != keep)
        });
        Ok((before - state.confirmations.len()) as u64)
    }

    async fn delete_standing_confirmations_for(
        &self,
        principal: &str,
    ) -> Result<u64, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let before = state.confirmations.len();
        state.confirmations.retain(|c| {
            !(c.principal == principal
                && (c.kind == ConfirmationKind::Window
                    || (c.kind == ConfirmationKind::Action && c.consumed_at.is_none())))
        });
        Ok((before - state.confirmations.len()) as u64)
    }

    async fn delete_standing_confirmations_for_passkey(
        &self,
        passkey_id: &str,
    ) -> Result<u64, IdentityError> {
        if self.failing_passkey_revokes.load(Ordering::SeqCst) {
            return Err(IdentityError::Conflict(
                "the step-up store is unreachable (injected)".into(),
            ));
        }
        let mut state = self.state.lock().unwrap();
        let before = state.confirmations.len();
        state.confirmations.retain(|c| {
            !(c.passkey_id == passkey_id
                && (c.kind == ConfirmationKind::Window
                    || (c.kind == ConfirmationKind::Action && c.consumed_at.is_none())))
        });
        Ok((before - state.confirmations.len()) as u64)
    }

    async fn raise_request(
        &self,
        request: &StepUpConfirmationRequest,
        caps: StepUpConfirmationRequestPendingCaps,
        now_ms: i64,
    ) -> Result<StepUpConfirmationRequestRaiseOutcome, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let live = |r: &&StepUpConfirmationRequest| {
            r.state == StepUpConfirmationRequestState::Pending && r.expires_at > now_ms
        };
        let by_requester = state
            .requests
            .values()
            .filter(live)
            .filter(|r| requester_matches(r, &request.requester))
            .count() as u64;
        if by_requester >= caps.per_requester {
            return Ok(StepUpConfirmationRequestRaiseOutcome::RequesterFull {
                pending: by_requester,
            });
        }
        let for_human = state
            .requests
            .values()
            .filter(live)
            .filter(|r| r.for_human == request.for_human)
            .count() as u64;
        if for_human >= caps.per_human {
            return Ok(StepUpConfirmationRequestRaiseOutcome::HumanFull { pending: for_human });
        }
        if state.requests.contains_key(&request.id) {
            return Err(IdentityError::Conflict(format!(
                "request `{}` already exists",
                request.id
            )));
        }
        state.requests.insert(request.id.clone(), request.clone());
        Ok(StepUpConfirmationRequestRaiseOutcome::Raised)
    }

    async fn get_request(
        &self,
        id: &str,
    ) -> Result<Option<StepUpConfirmationRequest>, IdentityError> {
        Ok(self.state.lock().unwrap().requests.get(id).cloned())
    }

    async fn begin_execution(
        &self,
        id: &str,
        confirmed_by: &str,
        confirmation_id: &str,
        now_ms: i64,
    ) -> Result<StepUpConfirmationRequestBeginOutcome, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let Some(r) = state.requests.get_mut(id) else {
            return Ok(StepUpConfirmationRequestBeginOutcome::NotFound);
        };
        if r.state != StepUpConfirmationRequestState::Pending {
            return Ok(StepUpConfirmationRequestBeginOutcome::NotPending(r.state));
        }
        if r.expires_at <= now_ms {
            return Ok(StepUpConfirmationRequestBeginOutcome::Expired);
        }
        r.state = StepUpConfirmationRequestState::Executing;
        r.confirmed_by = Some(confirmed_by.to_string());
        r.confirmation_id = Some(confirmation_id.to_string());
        r.confirmed_at = Some(now_ms);
        Ok(StepUpConfirmationRequestBeginOutcome::Begun(Box::new(
            r.clone(),
        )))
    }

    async fn finish_request(
        &self,
        id: &str,
        state: StepUpConfirmationRequestState,
        result_status: Option<i32>,
        result_summary: Option<&str>,
        now_ms: i64,
    ) -> Result<bool, IdentityError> {
        if !state.is_terminal() {
            return Err(IdentityError::Conflict(format!(
                "a step-up request can only finish as executed or failed, not {}",
                state.as_str()
            )));
        }
        let mut guard = self.state.lock().unwrap();
        let Some(r) = guard.requests.get_mut(id) else {
            return Ok(false);
        };
        if r.state != StepUpConfirmationRequestState::Executing {
            return Ok(false);
        }
        r.state = state;
        r.result_status = result_status;
        r.result_summary = result_summary.map(str::to_string);
        r.executed_at = Some(now_ms);
        r.sealed = None;
        Ok(true)
    }

    async fn requests_left_executing(
        &self,
        confirmed_at_or_before_ms: i64,
        limit: u32,
    ) -> Result<Vec<StepUpConfirmationRequest>, IdentityError> {
        let state = self.state.lock().unwrap();
        let mut left: Vec<StepUpConfirmationRequest> = state
            .requests
            .values()
            .filter(|r| {
                r.state == StepUpConfirmationRequestState::Executing
                    && r.confirmed_at
                        .is_some_and(|t| t <= confirmed_at_or_before_ms)
            })
            .cloned()
            .collect();
        left.sort_by(|a, b| a.confirmed_at.cmp(&b.confirmed_at).then(a.id.cmp(&b.id)));
        left.truncate(limit as usize);
        Ok(left)
    }

    async fn pending_count(
        &self,
        requester: &StepUpConfirmationRequester,
        now_ms: i64,
    ) -> Result<u64, IdentityError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .requests
            .values()
            .filter(|r| {
                requester_matches(r, requester)
                    && r.state == StepUpConfirmationRequestState::Pending
                    && r.expires_at > now_ms
            })
            .count() as u64)
    }

    async fn pending_in_org(&self, org: &str, now_ms: i64) -> Result<u64, IdentityError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .requests
            .values()
            .filter(|r| {
                r.org.as_deref() == Some(org)
                    && r.state == StepUpConfirmationRequestState::Pending
                    && r.expires_at > now_ms
            })
            .count() as u64)
    }

    async fn reap(&self, now_ms: i64, older_than_ms: i64) -> Result<u64, IdentityError> {
        let mut state = self.state.lock().unwrap();
        let before = state.confirmations.len() + state.requests.len();
        state.confirmations.retain(|c| c.expires_at > now_ms);
        let stuck = now_ms - scarab_identity::STEP_UP_REQUEST_TTL_MS;
        for r in state.requests.values_mut() {
            let expired =
                r.state == StepUpConfirmationRequestState::Pending && r.expires_at <= now_ms;
            let left_executing = r.state == StepUpConfirmationRequestState::Executing
                && r.confirmed_at.is_some_and(|t| t <= stuck);
            if expired || left_executing {
                r.sealed = None;
            }
        }
        state.requests.retain(|_, r| {
            let settled_long_ago =
                r.state.is_terminal() && r.executed_at.is_some_and(|t| t < older_than_ms);
            let expired_long_ago =
                r.state == StepUpConfirmationRequestState::Pending && r.expires_at < older_than_ms;
            let stuck_long_ago = r.state == StepUpConfirmationRequestState::Executing
                && r.confirmed_at.is_some_and(|t| t < older_than_ms);
            !(settled_long_ago || expired_long_ago || stuck_long_ago)
        });
        Ok((before - state.confirmations.len() - state.requests.len()) as u64)
    }
}

// ---------------------------------------------------------------------------
// OrgSecurityEventLog
// ---------------------------------------------------------------------------

/// An in-memory, append-only [`OrgSecurityEventLog`]. The Org view needs Org
/// membership: wire the same [`RbacStore`] the server reads
/// ([`with_rbac`](Self::with_rbac)); without one, an Org view holds only
/// that Org's own events.
#[derive(Default)]
pub struct InMemorySecurityEvents {
    events: Mutex<Vec<SecurityEvent>>,
    rbac: Option<Arc<dyn RbacStore>>,
    failing: AtomicBool,
}

impl InMemorySecurityEvents {
    pub fn new() -> Self {
        Self::default()
    }

    /// Resolve Org membership (for Org-less events) through `rbac`.
    pub fn with_rbac(mut self, rbac: Arc<dyn RbacStore>) -> Self {
        self.rbac = Some(rbac);
        self
    }

    /// Fault injection: while `on`, every append fails (an unreachable log),
    /// so a test can prove what must not happen unlogged does not.
    pub fn fail_appends(&self, on: bool) {
        self.failing.store(on, Ordering::SeqCst);
    }

    /// [`append`](OrgSecurityEventLog::append), for a store that holds its
    /// own lock.
    fn append_now(&self, event: &SecurityEvent) -> Result<i64, IdentityError> {
        if self.failing.load(Ordering::SeqCst) {
            return Err(IdentityError::Conflict(
                "the security event log is unreachable (injected)".into(),
            ));
        }
        let mut events = self.events.lock().unwrap();
        if events.iter().any(|e| e.id == event.id) {
            return Err(IdentityError::Conflict(format!(
                "security event `{}` already exists",
                event.id
            )));
        }
        let seq = events.len() as i64 + 1;
        events.push(SecurityEvent {
            seq,
            ..event.clone()
        });
        Ok(seq)
    }

    /// Every event, oldest first (a test's view).
    pub fn all(&self) -> Vec<SecurityEvent> {
        self.events.lock().unwrap().clone()
    }
}

#[async_trait]
impl OrgSecurityEventLog for InMemorySecurityEvents {
    async fn append(&self, event: &SecurityEvent) -> Result<i64, IdentityError> {
        self.append_now(event)
    }

    async fn list(&self, f: &SecurityEventFilter) -> Result<Vec<SecurityEvent>, IdentityError> {
        // Membership first, outside the events lock.
        let members: BTreeSet<String> = match (&f.org, &self.rbac) {
            (Some(org), Some(rbac)) => rbac
                .bindings(org)
                .await?
                .into_iter()
                .map(|(b, _)| b.subject)
                .collect(),
            _ => BTreeSet::new(),
        };
        let events = self.events.lock().unwrap();
        Ok(events
            .iter()
            .rev()
            .filter(|e| match &f.org {
                None => true,
                Some(org) => {
                    e.org.as_deref() == Some(org.as_str())
                        || (e.org.is_none()
                            && scarab_identity::security_event_kind::ORG_VISIBLE_ORGLESS
                                .contains(&e.kind.as_str())
                            && members.contains(&e.subject))
                }
            })
            .filter(|e| {
                f.subject
                    .as_ref()
                    .is_none_or(|s| &e.subject == s || f.subject_aliases.contains(&e.subject))
            })
            .filter(|e| f.kinds.is_empty() || f.kinds.contains(&e.kind))
            .filter(|e| f.before_seq.is_none_or(|b| e.seq < b))
            .filter(|e| f.from_at.is_none_or(|t| e.at >= t))
            .filter(|e| f.to_at.is_none_or(|t| e.at < t))
            .filter(|e| match &f.target_contains {
                None => true,
                Some(t) => {
                    (f.org.is_none() || e.org.is_some())
                        && e.target
                            .as_deref()
                            .unwrap_or_default()
                            .to_lowercase()
                            .contains(&t.to_lowercase())
                }
            })
            .take(f.limit.max(1) as usize)
            .cloned()
            .collect())
    }

    async fn last_left(
        &self,
        org: &str,
        principals: &[String],
    ) -> Result<std::collections::HashMap<String, i64>, IdentityError> {
        let mut last = std::collections::HashMap::new();
        for e in self.events.lock().unwrap().iter() {
            if e.org.as_deref() == Some(org)
                && e.kind
                    .starts_with(scarab_identity::security_event_kind::LEFT_ORG_PREFIX)
                && principals.contains(&e.subject)
            {
                let at = last.entry(e.subject.clone()).or_insert(e.at);
                *at = (*at).max(e.at);
            }
        }
        Ok(last)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_identity::{ChallengePurpose, STEP_UP_WINDOW_MS};

    fn passkey(id: &str, count: u32) -> Passkey {
        Passkey {
            id: id.into(),
            principal: "amy".into(),
            credential_id: id.as_bytes().to_vec(),
            public_key_cose: vec![],
            alg: -7,
            sign_count: count,
            label: id.into(),
            transports: vec![],
            aaguid: None,
            backup_eligible: false,
            backup_state: false,
            created_at: 0,
            created_session_hash: "s".into(),
            last_used_at: None,
            clone_suspected_at: None,
            user_handle: None,
        }
    }

    /// The fakes the server suite runs on hold the Postgres contract
    /// (`crates/scarab-db-postgres/tests/db/identity/step_up.rs` pins the SQL).
    #[tokio::test]
    async fn the_fakes_keep_single_use_expiry_and_the_counter_cas() {
        let pk = InMemoryPasskeys::new();
        pk.insert(&passkey("p1", 0)).await.unwrap();
        assert!(pk.insert(&passkey("p1", 0)).await.is_err());
        assert_eq!(
            pk.record_use("p1", 0, 0, false, 1).await.unwrap(),
            PasskeyUse::Recorded
        );
        assert_eq!(
            pk.record_use("p1", 0, 4, false, 2).await.unwrap(),
            PasskeyUse::Recorded
        );
        assert_eq!(
            pk.record_use("p1", 4, 4, false, 3).await.unwrap(),
            PasskeyUse::CloneSuspected
        );
        assert_eq!(
            pk.record_use("p1", 4, 9, false, 4).await.unwrap(),
            PasskeyUse::CloneSuspected,
            "flagged forever"
        );
        // A lost race (verified against 4, landing after 6) is recorded and
        // the counter stays at 6; a synced passkey's regression is recorded
        // (git-bug 7c6338f).
        pk.insert(&passkey("p2", 4)).await.unwrap();
        assert_eq!(
            pk.record_use("p2", 4, 6, false, 5).await.unwrap(),
            PasskeyUse::Recorded
        );
        assert_eq!(
            pk.record_use("p2", 4, 5, false, 6).await.unwrap(),
            PasskeyUse::Recorded
        );
        assert_eq!(
            pk.record_use("p2", 4, 6, false, 7).await.unwrap(),
            PasskeyUse::CloneSuspected,
            "the same count twice is a replay"
        );
        pk.insert(&Passkey {
            backup_eligible: true,
            ..passkey("p3", 7)
        })
        .await
        .unwrap();
        assert_eq!(
            pk.record_use("p3", 7, 0, true, 8).await.unwrap(),
            PasskeyUse::Recorded
        );
        assert_eq!(pk.user_handle("amy", [1; 32]).await.unwrap(), [1; 32]);
        assert_eq!(pk.user_handle("amy", [2; 32]).await.unwrap(), [1; 32]);

        let ch = InMemoryChallenges::new();
        let c = WebauthnChallenge {
            id: "c".into(),
            principal: "amy".into(),
            session_hash: "s".into(),
            purpose: ChallengePurpose::Window,
            nonce: vec![0; 32],
            action_digest: None,
            request_id: None,
            label: None,
            summary: None,
            created_at: 0,
            expires_at: 100,
            consumed_at: None,
        };
        ch.put(&c).await.unwrap();
        assert!(ch.consume("c", "other", 1).await.unwrap().is_none());
        assert!(
            ch.consume("c", "s", 100).await.unwrap().is_none(),
            "expired"
        );
        assert!(ch.consume("c", "s", 99).await.unwrap().is_some());
        assert!(
            ch.consume("c", "s", 99).await.unwrap().is_none(),
            "single use"
        );

        let su = InMemoryStepUp::new();
        let conf = |id: &str, kind, digest: Option<Vec<u8>>| StepUpConfirmation {
            id: id.into(),
            principal: "amy".into(),
            session_hash: "s".into(),
            passkey_id: "p1".into(),
            kind,
            action_digest: digest,
            request_id: None,
            confirmed_at: 0,
            expires_at: STEP_UP_WINDOW_MS,
            consumed_at: None,
        };
        su.put_confirmation(&conf("w", ConfirmationKind::Window, None))
            .await
            .unwrap();
        assert_eq!(
            su.consume_action("s", "amy", &[1; 32], 1).await.unwrap(),
            None
        );
        su.put_confirmation(&conf("a", ConfirmationKind::Action, Some(vec![1; 32])))
            .await
            .unwrap();
        assert_eq!(
            su.consume_action("s", "amy", &[1; 32], 1).await.unwrap(),
            Some("a".into())
        );
        assert_eq!(
            su.consume_action("s", "amy", &[1; 32], 2).await.unwrap(),
            None
        );
        assert!(su
            .has_window("s", "amy", STEP_UP_WINDOW_MS - 1)
            .await
            .unwrap());
        assert!(!su.has_window("s", "amy", STEP_UP_WINDOW_MS).await.unwrap());
    }
}
