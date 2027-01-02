//! [`StepUpService`]: the step-up stores, the keys and the relying party,
//! behind the operations the handlers perform. A handler authenticates,
//! authorizes and shapes the response; the order the stores are read and
//! written in, and which event is written when, is decided here.

use std::sync::Arc;

use axum::http::StatusCode;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use scarab_identity::{
    security_event_kind as kind, ChallengePurpose, ChallengeStore, ChangeRecord, ConfirmationKind,
    IdentityError, OrgSecurityEventLog, Passkey, PasskeyStore, PasskeyUse, SecurityEvent,
    SecurityEventFilter, StepUpConfirmation, StepUpConfirmationRequest,
    StepUpConfirmationRequestBeginOutcome, StepUpConfirmationRequestPendingCaps,
    StepUpConfirmationRequestRaiseOutcome, StepUpConfirmationRequestState, StepUpStore,
    WebauthnChallenge, STEP_UP_REQUEST_TTL_MS, STEP_UP_WINDOW_MS, WEBAUTHN_CHALLENGE_TTL_MS,
};
use scarab_secrets::Sealer;
use scarab_webauthn::{
    AuthenticationResponseJson, CoseAlgorithm, RegistrationResponseJson, RelyingParty,
    StoredCredential, WebauthnError,
};

use super::{
    ceremony_error, challenge_invalid, descriptors, event, random_bytes, random_id, sent_challenge,
    store_err, webauthn_refused, Mode, StepUpChallengeContext, StepUpRefusalLimiter,
    WebauthnChallengeDto, DIGEST_KEY_LABEL, LINK_KEY_LABEL,
};
use crate::auth::SessionFacts;
use crate::base::error::ApiError;

/// Everything enforcement needs: the step-up stores, the KEK sealer (and the
/// digest key derived from it) and the relying party.
pub struct StepUpService {
    passkeys: Arc<dyn PasskeyStore>,
    challenges: Arc<dyn ChallengeStore>,
    confirmations: Arc<dyn StepUpStore>,
    events: Arc<dyn OrgSecurityEventLog>,
    /// Seals a StepUpConfirmationRequest's body at rest (ADR-0073 C5).
    sealer: Arc<dyn Sealer>,
    digest_key: [u8; 32],
    link_key: [u8; 32],
    rp: RelyingParty,
    refusals: StepUpRefusalLimiter,
}

/// What passkeys a Principal holds, as every decision about them reads it.
#[derive(Debug, Clone)]
pub(crate) enum PasskeyStanding {
    /// None, ever (or since a reset): a first passkey may be enrolled from a
    /// fresh browser login.
    Never,
    /// Some, and every one is flagged as a suspected clone: only an Owner
    /// reset clears the way (git-bug 7c6338f).
    AllFlagged(Vec<Passkey>),
    /// At least one that may be used. `all` includes the flagged ones.
    Usable {
        usable: Vec<Passkey>,
        all: Vec<Passkey>,
    },
}

impl PasskeyStanding {
    fn of(all: Vec<Passkey>) -> Self {
        if all.is_empty() {
            return Self::Never;
        }
        let usable: Vec<Passkey> = all
            .iter()
            .filter(|p| p.clone_suspected_at.is_none())
            .cloned()
            .collect();
        if usable.is_empty() {
            Self::AllFlagged(all)
        } else {
            Self::Usable { usable, all }
        }
    }

    /// Every passkey, flagged or not.
    pub(crate) fn all(&self) -> &[Passkey] {
        match self {
            Self::Never => &[],
            Self::AllFlagged(all) | Self::Usable { all, .. } => all,
        }
    }

    /// The passkeys that may still be used.
    pub(crate) fn usable(&self) -> &[Passkey] {
        match self {
            Self::Usable { usable, .. } => usable,
            Self::Never | Self::AllFlagged(_) => &[],
        }
    }
}

impl StepUpService {
    pub fn new(
        passkeys: Arc<dyn PasskeyStore>,
        challenges: Arc<dyn ChallengeStore>,
        confirmations: Arc<dyn StepUpStore>,
        events: Arc<dyn OrgSecurityEventLog>,
        sealer: Arc<dyn Sealer>,
        rp: RelyingParty,
    ) -> Self {
        let digest_key = sealer.derive_key(DIGEST_KEY_LABEL);
        let link_key = sealer.derive_key(LINK_KEY_LABEL);
        Self {
            passkeys,
            challenges,
            confirmations,
            events,
            sealer,
            digest_key,
            link_key,
            rp,
            refusals: StepUpRefusalLimiter::default(),
        }
    }

    /// `HMAC-SHA256(K_digest, canonical)`: what an action confirmation is
    /// bound to.
    pub fn digest(&self, canonical: &[u8]) -> [u8; 32] {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.digest_key)
            .expect("HMAC accepts any key length");
        mac.update(canonical);
        mac.finalize().into_bytes().into()
    }

    /// The link component of an identity-link flow's state cookie: hex
    /// `HMAC-SHA256(K_link, len‖state ‖ len‖session_hash ‖ len‖provider ‖
    /// len‖expires_at)` (u32 big-endian lengths; `expires_at` in decimal
    /// Unix ms). Bound to the server key, the flow's `state`, the session,
    /// the provider the guarded POST was asked for and the flow's expiry, so
    /// it can be minted only by the guarded link POST, cannot be moved to
    /// another flow, session or provider, and dies with its step-up.
    pub(crate) fn link_binding(
        &self,
        state: &str,
        session_hash: &str,
        provider: &str,
        expires_at: i64,
    ) -> String {
        let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&self.link_key)
            .expect("HMAC accepts any key length");
        let expires_at = expires_at.to_string();
        for part in [state, session_hash, provider, expires_at.as_str()] {
            mac.update(&(part.len() as u32).to_be_bytes());
            mac.update(part.as_bytes());
        }
        mac.finalize()
            .into_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// What passkeys `principal` holds ([`PasskeyStanding`]).
    pub(crate) async fn passkey_standing(
        &self,
        principal: &str,
    ) -> Result<PasskeyStanding, ApiError> {
        let all = self.passkeys.list(principal).await.map_err(store_err)?;
        Ok(PasskeyStanding::of(all))
    }

    /// Which of `admins` hold no usable passkey
    /// ([`admins_without_passkey`](super::admins_without_passkey)).
    pub(crate) async fn admins_without_passkey(
        &self,
        admins: &[String],
    ) -> Result<Vec<String>, ApiError> {
        super::admins_without_passkey(self.passkeys.as_ref(), admins)
            .await
            .map_err(store_err)
    }

    /// `PublicKeyCredentialRequestOptionsJSON` for an assertion over `sent`
    /// by one of `passkeys`.
    pub(crate) fn assertion_options(
        &self,
        sent: &[u8; 32],
        passkeys: &[Passkey],
    ) -> serde_json::Value {
        scarab_webauthn::request_options(&self.rp, sent, &descriptors(passkeys))
    }

    /// The unconsumed, unexpired challenge `id` of this session, left in
    /// place: what a page shows before the challenge is answered.
    pub(crate) async fn peek_challenge(
        &self,
        id: &str,
        session_hash: &str,
        now: i64,
    ) -> Result<Option<WebauthnChallenge>, ApiError> {
        self.challenges
            .peek(id, session_hash, now)
            .await
            .map_err(store_err)
    }

    /// When this session's window closes, if one is open that
    /// [`standing_confirmation`](Self::standing_confirmation) would honour:
    /// a window whose passkey is gone or flagged is not shown as open.
    pub(crate) async fn window_expires_at(
        &self,
        session_hash: &str,
        principal: &str,
        now: i64,
    ) -> Result<Option<i64>, ApiError> {
        let Some((id, expires_at)) = self
            .confirmations
            .live_window(session_hash, principal, now)
            .await
            .map_err(store_err)?
        else {
            return Ok(None);
        };
        Ok(self
            .signed_by_usable_passkey(&id, principal)
            .await?
            .then_some(expires_at))
    }

    /// How many StepUpConfirmationRequests wait in `org`.
    pub(crate) async fn pending_requests_in(&self, org: &str, now: i64) -> Result<u64, ApiError> {
        self.confirmations
            .pending_in_org(org, now)
            .await
            .map_err(store_err)
    }

    /// The log this service writes, for `AppState` to
    /// hand to the other writers of the same log (the leak check, Fork Run
    /// approval).
    pub(crate) fn event_log(&self) -> Arc<dyn OrgSecurityEventLog> {
        self.events.clone()
    }

    /// The events matching `filter`, newest first.
    pub(crate) async fn events(
        &self,
        filter: &SecurityEventFilter,
    ) -> Result<Vec<SecurityEvent>, ApiError> {
        self.events.list(filter).await.map_err(store_err)
    }

    /// The principal's passkeys that may still be used (not flagged as
    /// suspected clones).
    pub(crate) async fn usable_passkeys(&self, principal: &str) -> Result<Vec<Passkey>, ApiError> {
        Ok(self
            .passkeys
            .list(principal)
            .await
            .map_err(store_err)?
            .into_iter()
            .filter(|p| p.clone_suspected_at.is_none())
            .collect())
    }

    /// Mint and store a challenge (TTL 2 minutes, single use, bound to
    /// `(principal, session_hash, purpose)`). Returns the row and the
    /// challenge actually sent to the authenticator:
    /// `action_challenge(nonce, digest)`, so a signature over it commits to
    /// the action.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn mint_challenge(
        &self,
        principal: &str,
        session_hash: &str,
        purpose: ChallengePurpose,
        digest: Option<[u8; 32]>,
        request_id: Option<String>,
        label: Option<String>,
        summary: Option<serde_json::Value>,
        now: i64,
    ) -> Result<(WebauthnChallenge, [u8; 32]), ApiError> {
        let nonce: [u8; 32] = random_bytes();
        let row = WebauthnChallenge {
            id: random_id(),
            principal: principal.to_string(),
            session_hash: session_hash.to_string(),
            purpose,
            nonce: nonce.to_vec(),
            action_digest: digest.map(|d| d.to_vec()),
            request_id,
            label,
            summary,
            created_at: now,
            expires_at: now + WEBAUTHN_CHALLENGE_TTL_MS,
            consumed_at: None,
        };
        self.challenges.put(&row).await.map_err(store_err)?;
        Ok((
            row,
            scarab_webauthn::action_challenge(&nonce, digest.as_ref()),
        ))
    }

    /// Append a `step_up.refused` event, best-effort and rate-limited per
    /// refusal key ([`refusal_key`]: org, subject, actor, operation,
    /// `detail.reason`, `detail.probed_by`) — so one caller
    /// hammering one refusal cannot grow the append-only log, while every
    /// distinct refusal is still on it: at most [`REFUSALS_PER_WINDOW`]
    /// per [`REFUSAL_WINDOW_MS`]; the next one recorded after a suppression
    /// carries how many were dropped (`detail.suppressed_before`).
    pub(crate) async fn record_refusal(&self, event: SecurityEvent) {
        for event in self.refusals.admit(event) {
            self.record(event).await;
        }
    }

    /// Append an event that must be on the log before what it records goes
    /// ahead: the caller refuses on an error.
    pub(crate) async fn record_or_fail(&self, event: &SecurityEvent) -> Result<(), IdentityError> {
        self.events.append(event).await.map(|_| ())
    }

    /// Append an event, best-effort ([`append_best_effort`]).
    pub(crate) async fn record(&self, event: SecurityEvent) {
        append_best_effort(self.events.as_ref(), &event).await;
    }
}

/// Append `event` to `log`, best-effort: what it records is done already, so
/// a failure is logged, with who did what, and counted, and refuses nothing.
pub(crate) async fn append_best_effort(log: &dyn OrgSecurityEventLog, event: &SecurityEvent) {
    if let Err(e) = log.append(event).await {
        crate::base::metrics::record_security_event_lost();
        tracing::error!(
            error = %e,
            event = %event.for_server_log(),
            "the security event log did not take an event"
        );
    }
}

/// Who a ceremony is for, as the service knows them: the Principal, how
/// the events about them name the caller, and the session they act in.
/// [`Actor::of`] makes one from a [`Caller`](crate::auth::Caller); the service never
/// sees a `Caller` (its grant, its roles), so nothing here can decide by
/// them.
#[derive(Debug, Clone)]
pub(crate) struct Actor {
    /// The Principal id.
    pub(crate) subject: String,
    pub(crate) display_name: Option<String>,
    /// The `caller` column of an OrgSecurityEventLog row (`session:cookie`,
    /// `api_token:<id>`, …).
    pub(crate) label: String,
    /// The hash of the session they act in, if any.
    pub(crate) session_hash: Option<String>,
}

/// What a passkey reset removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PasskeyReset {
    pub(crate) removed: u64,
    pub(crate) windows_revoked: u64,
}

/// How many standing confirmations a revoke removed, as an event's detail
/// records it. A revoke that failed is named, so the count of 0 beside it
/// does not read as "there were none".
fn note_revoked(detail: &mut serde_json::Value, key: &str, revoked: &Result<u64, IdentityError>) {
    detail[key] = revoked.as_ref().copied().unwrap_or(0).into();
    if revoked.is_err() {
        detail["revoke_failed"] = true.into();
    }
}

// Challenges, and the passkey lifecycle: enroll, remove, reset. Every path
// that removes or flags a passkey revokes the standing confirmations it
// signed through `revoke_for_passkey` / `revoke_for_principal`, AFTER the
// change (a removal before it too), and writes its event whether or not that
// revoke succeeded.
impl StepUpService {
    /// Consume challenge `id` in this session, for this caller and one of
    /// `purposes`. Returns the row and the challenge that was sent.
    pub(crate) async fn take_challenge(
        &self,
        id: &str,
        actor: &Actor,
        facts: &SessionFacts,
        purposes: &[ChallengePurpose],
        now: i64,
    ) -> Result<(WebauthnChallenge, [u8; 32]), ApiError> {
        let row = self
            .challenges
            .consume(id, &facts.id_hash, now)
            .await
            .map_err(store_err)?
            .ok_or_else(challenge_invalid)?;
        if row.principal != actor.subject || !purposes.contains(&row.purpose) {
            return Err(challenge_invalid());
        }
        let sent = sent_challenge(&row).ok_or_else(challenge_invalid)?;
        Ok((row, sent))
    }

    /// Revoke every standing confirmation (window, unconsumed action)
    /// `passkey_id` signed. With [`revoke_for_principal`](Self::revoke_for_principal),
    /// the only way one is revoked.
    async fn revoke_for_passkey(&self, passkey_id: &str) -> Result<u64, IdentityError> {
        self.confirmations
            .delete_standing_confirmations_for_passkey(passkey_id)
            .await
    }

    /// Revoke every standing confirmation of `principal`.
    async fn revoke_for_principal(&self, principal: &str) -> Result<u64, IdentityError> {
        self.confirmations
            .delete_standing_confirmations_for(principal)
            .await
    }

    /// What follows a passkey being flagged as a suspected clone: revoke
    /// what it signed and record `event` (a `passkey.clone_suspected`; the
    /// count revoked is filled in here). The event is written even when the
    /// revoke fails, and the failure returned after it; the next use of the
    /// flagged passkey revokes again, and until a revoke succeeds
    /// [`standing_confirmation`](Self::standing_confirmation) refuses what
    /// the passkey signed.
    async fn flagged_as_clone(
        &self,
        passkey_id: &str,
        mut event: SecurityEvent,
    ) -> Result<(), ApiError> {
        let revoked = self.revoke_for_passkey(passkey_id).await;
        note_revoked(&mut event.detail, "confirmations_revoked", &revoked);
        self.record(event).await;
        revoked.map(|_| ()).map_err(store_err)
    }

    /// A challenge that, answered, enrolls a passkey labelled `label` for
    /// the caller. `held` are the passkeys they already have (excluded, so
    /// an authenticator is not enrolled twice).
    pub(crate) async fn registration_options(
        &self,
        actor: &Actor,
        facts: &SessionFacts,
        label: String,
        held: &[Passkey],
        now: i64,
    ) -> Result<WebauthnChallengeDto, ApiError> {
        let subject = actor.subject.as_str();
        let (row, sent) = self
            .mint_challenge(
                subject,
                &facts.id_hash,
                ChallengePurpose::Register,
                None,
                None,
                Some(label),
                None,
                now,
            )
            .await?;
        let handle = self
            .passkeys
            .user_handle(subject, random_bytes())
            .await
            .map_err(store_err)?;
        let display = actor
            .display_name
            .clone()
            .unwrap_or_else(|| subject.to_string());
        Ok(WebauthnChallengeDto {
            id: row.id,
            public_key: scarab_webauthn::creation_options(
                &self.rp,
                &handle,
                subject,
                &display,
                &sent,
                &descriptors(held),
            ),
            expires_at: row.expires_at,
        })
    }

    /// Finish enrolling: consume the `register` challenge, verify
    /// `credential` against it, store the passkey and record
    /// `passkey.enrolled`. Logged, or not enrolled: if the event cannot be
    /// written the passkey is removed again (and anything it signed in
    /// between revoked) and the answer is 503.
    pub(crate) async fn enroll(
        &self,
        actor: &Actor,
        facts: &SessionFacts,
        challenge_id: &str,
        credential: serde_json::Value,
        now: i64,
    ) -> Result<Passkey, ApiError> {
        let (row, sent) = self
            .take_challenge(
                challenge_id,
                actor,
                facts,
                &[ChallengePurpose::Register],
                now,
            )
            .await?;
        let resp: RegistrationResponseJson = serde_json::from_value(credential)
            .map_err(|_| webauthn_refused(WebauthnError::MalformedResponse))?;
        let cred = scarab_webauthn::verify_registration(&self.rp, &sent, &resp)
            .map_err(webauthn_refused)?;
        if self
            .passkeys
            .get_by_credential(&cred.credential_id)
            .await
            .map_err(store_err)?
            .is_some()
        {
            return Err(ApiError::Conflict(
                "this passkey is already registered".into(),
            ));
        }
        let subject = actor.subject.clone();
        let first = self.usable_passkeys(&subject).await?.is_empty();
        let passkey = Passkey {
            id: random_id(),
            principal: subject.clone(),
            credential_id: cred.credential_id,
            public_key_cose: cred.public_key_cose,
            alg: cred.alg.id() as i32,
            sign_count: cred.sign_count,
            label: row.label.clone().unwrap_or_else(|| "Passkey".into()),
            transports: cred.transports,
            aaguid: Some(cred.aaguid.to_vec()),
            backup_eligible: cred.backup_eligible,
            backup_state: cred.backup_state,
            created_at: now,
            created_session_hash: facts.id_hash.clone(),
            last_used_at: None,
            clone_suspected_at: None,
            user_handle: None,
        };
        self.passkeys.insert(&passkey).await.map_err(|e| match e {
            IdentityError::Conflict(_) => {
                ApiError::Conflict("this passkey is already registered".into())
            }
            other => store_err(other),
        })?;
        let mut ev = event(
            kind::PASSKEY_ENROLLED,
            &subject,
            actor.label.clone(),
            None,
            now,
        );
        ev.passkey_id = Some(passkey.id.clone());
        ev.session_hash = Some(facts.id_hash.clone());
        ev.target = Some(passkey.label.clone());
        ev.detail = serde_json::json!({
            "label": passkey.label,
            "first": first,
            "alg": passkey.alg,
            "backup_eligible": passkey.backup_eligible,
        });
        if let Err(e) = self.events.append(&ev).await {
            tracing::error!(error = %e, "passkey.enrolled could not be recorded; undoing");
            if let Err(e) = self.passkeys.remove(&subject, &passkey.id, None).await {
                tracing::error!(error = %e, passkey = %passkey.id, "could not undo an unrecorded enrollment");
            }
            // The passkey was usable from the insert until here: a
            // confirmation it signed in between goes with it.
            if let Err(e) = self.revoke_for_passkey(&passkey.id).await {
                tracing::error!(error = %e, passkey = %passkey.id, "could not revoke the step-ups of an undone enrollment");
            }
            return Err(ApiError::Unavailable(
                "the security event log is unavailable, so the passkey was not enrolled".into(),
            ));
        }
        Ok(passkey)
    }

    /// Remove passkey `id` of `principal` and every standing confirmation it
    /// signed, and record `event` with the removal (a `passkey.removed` the
    /// handler built; the passkey and the count revoked are filled in
    /// here). A log that cannot take the event does not stop the removal.
    /// `false`: they hold no such passkey.
    ///
    /// The confirmations are revoked before the removal as well as after: a
    /// revoke that fails first leaves the passkey in place, so a retry
    /// finishes the job (after the removal a retry is a 404). The revoke
    /// after it catches a confirmation an assertion stored in between, which
    /// the event does not count; one stored later revokes itself
    /// ([`confirm`](Self::confirm)).
    pub(crate) async fn remove_passkey(
        &self,
        principal: &str,
        id: &str,
        mut event: SecurityEvent,
    ) -> Result<bool, ApiError> {
        let owned = self
            .passkeys
            .list(principal)
            .await
            .map_err(store_err)?
            .iter()
            .any(|p| p.id == id);
        if !owned {
            return Ok(false);
        }
        let before = self.revoke_for_passkey(id).await.map_err(store_err)?;
        event.passkey_id = Some(id.to_string());
        event.detail["confirmations_revoked"] = before.into();
        if !self
            .passkeys
            .remove(principal, id, Some(&ChangeRecord::best_effort(event)))
            .await
            .map_err(store_err)?
        {
            return Ok(false);
        }
        self.revoke_for_passkey(id).await.map_err(store_err)?;
        Ok(true)
    }

    /// Remove every passkey of `principal` and every standing confirmation
    /// of theirs, and record `event` with the removal (a `passkey.reset` the
    /// handler built; what was removed and revoked is filled in here). A log
    /// that cannot take the event does not stop the reset.
    ///
    /// The confirmations are revoked before the removal as well as after,
    /// as in [`remove_passkey`](Self::remove_passkey). A revoke that fails
    /// first does not stop the removal: the event says so, and when the
    /// second fails too the failure is returned, so a retry revokes.
    pub(crate) async fn reset_passkeys(
        &self,
        principal: &str,
        mut event: SecurityEvent,
    ) -> Result<PasskeyReset, ApiError> {
        let before = self.revoke_for_principal(principal).await;
        note_revoked(&mut event.detail, "windows_revoked", &before);
        let removed = self
            .passkeys
            .remove_all(principal, Some(&ChangeRecord::best_effort(event)))
            .await
            .map_err(store_err)?;
        let late = self
            .revoke_for_principal(principal)
            .await
            .map_err(store_err)?;
        Ok(PasskeyReset {
            removed,
            windows_revoked: before.unwrap_or(0) + late,
        })
    }
}

// Assertions and the confirmations they make.
impl StepUpService {
    /// The confirmation that satisfies an operation of `mode` in this
    /// session, if one stands: a live window (left in place), or the
    /// unconsumed action confirmation for exactly `digest`, which this
    /// consumes — it covers one operation, once.
    ///
    /// A confirmation counts only while the passkey that signed it is still
    /// the principal's and not flagged ([`signed_by_usable_passkey`](Self::signed_by_usable_passkey)).
    /// Otherwise the answer is `None`, as if nothing stood, and the caller is
    /// asked to step up again. Every operation that is let through on a
    /// standing confirmation gets it from here, and
    /// [`window_expires_at`](Self::window_expires_at) shows a window by the
    /// same check.
    pub(crate) async fn standing_confirmation(
        &self,
        session_hash: &str,
        principal: &str,
        mode: Mode,
        digest: &[u8; 32],
        now: i64,
    ) -> Result<Option<String>, ApiError> {
        let found = match mode {
            Mode::Window => self
                .confirmations
                .live_window(session_hash, principal, now)
                .await
                .map_err(store_err)?
                .map(|(id, _)| id),
            Mode::AlwaysAsk => self
                .confirmations
                .consume_action(session_hash, principal, digest, now)
                .await
                .map_err(store_err)?,
        };
        let Some(id) = found else {
            return Ok(None);
        };
        Ok(self
            .signed_by_usable_passkey(&id, principal)
            .await?
            .then_some(id))
    }

    /// Whether confirmation `id` of `principal` was signed by a passkey that
    /// `principal` still holds and that is not flagged as a suspected clone.
    ///
    /// Removing or flagging a passkey revokes what it signed, but that
    /// revoke can fail and leave the row in place. So the passkey is read
    /// again here, each time a standing confirmation is about to be
    /// honoured, and the confirmation is refused whatever became of the
    /// revoke. A refused confirmation's passkey is revoked once more,
    /// best-effort: the refusal does not depend on it.
    ///
    /// A store that cannot be read is an error, never a yes.
    async fn signed_by_usable_passkey(&self, id: &str, principal: &str) -> Result<bool, ApiError> {
        let Some(confirmation) = self
            .confirmations
            .get_confirmation(id)
            .await
            .map_err(store_err)?
        else {
            // Revoked or reaped since it was found.
            return Ok(false);
        };
        let usable = confirmation.principal == principal
            && self
                .passkeys
                .list(principal)
                .await
                .map_err(store_err)?
                .iter()
                .any(|p| p.id == confirmation.passkey_id && p.clone_suspected_at.is_none());
        if usable {
            return Ok(true);
        }
        tracing::warn!(
            confirmation = %id,
            passkey = %confirmation.passkey_id,
            "a standing step-up was signed by a passkey that is gone or flagged; refusing it"
        );
        if let Err(e) = self.revoke_for_passkey(&confirmation.passkey_id).await {
            tracing::error!(
                error = %e,
                passkey = %confirmation.passkey_id,
                "could not revoke the step-ups of a passkey that is gone or flagged"
            );
        }
        Ok(false)
    }

    /// Record a refusal at the ceremony level (git-bug 69e06b5) — a caller
    /// that is not a browser session, an assertion that failed verification, a
    /// request that is not the caller's — as a best-effort, rate-limited
    /// `step_up.refused` (mode `ceremony`). Org-less: it is the caller's own
    /// event. `reason` must never tell a prober more than the response did.
    pub(crate) async fn record_ceremony_refusal(
        &self,
        actor: &Actor,
        reason: &str,
        request_id: Option<&str>,
        now: i64,
    ) {
        self.record_refusal(ceremony_refusal(actor, reason, request_id, now))
            .await;
    }

    /// Verify `credential` as an assertion over `sent` by one of the caller's
    /// OWN passkeys, and accept its signature counter with a compare-and-swap.
    /// A counter that does not move forward flags the passkey (and records
    /// `passkey.clone_suspected`); a flagged passkey is refused for good.
    /// Returns the passkey that signed.
    pub(crate) async fn verify_assertion(
        &self,
        actor: &Actor,
        facts: &SessionFacts,
        sent: &[u8; 32],
        credential: serde_json::Value,
        now: i64,
    ) -> Result<Passkey, ApiError> {
        let owner = actor.subject.clone();
        self.verify_assertion_of(actor, facts, &owner, sent, credential, now)
            .await
    }

    /// [`verify_assertion`] for a passkey of `owner`, who need not be the
    /// caller: an identity merge proves a passkey of the Principal it folds in
    /// (ADR-0079 §2). The checks and the evidence recorded are the same.
    pub(crate) async fn verify_assertion_of(
        &self,
        actor: &Actor,
        facts: &SessionFacts,
        owner: &str,
        sent: &[u8; 32],
        credential: serde_json::Value,
        now: i64,
    ) -> Result<Passkey, ApiError> {
        let verified = self
            .verify_assertion_once(actor, facts, owner, sent, credential, now)
            .await;
        // A failed assertion is a refusal too (git-bug 69e06b5). A suspected
        // clone records its own evidence (`passkey.clone_suspected` on
        // detection, a refusal naming the passkey on each later use); a store
        // failure is not the caller's doing.
        if let Err(ApiError::Coded { code, .. }) = &verified {
            if *code != "clone_suspected" {
                self.record_ceremony_refusal(actor, code, None, now).await;
            }
        }
        verified
    }

    async fn verify_assertion_once(
        &self,
        actor: &Actor,
        facts: &SessionFacts,
        owner: &str,
        sent: &[u8; 32],
        credential: serde_json::Value,
        now: i64,
    ) -> Result<Passkey, ApiError> {
        let subject = owner.to_string();
        let resp: AuthenticationResponseJson = serde_json::from_value(credential)
            .map_err(|_| webauthn_refused(WebauthnError::MalformedResponse))?;
        let raw_id = URL_SAFE_NO_PAD
            .decode(resp.raw_id.as_bytes())
            .map_err(|_| webauthn_refused(WebauthnError::MalformedResponse))?;
        let not_yours = if subject == actor.subject {
            "that passkey is not one of yours".to_string()
        } else {
            format!("that passkey is not one of `{subject}`'s")
        };
        let unknown = || ceremony_error(StatusCode::BAD_REQUEST, "unknown_credential", &not_yours);
        let passkey = self
            .passkeys
            .get_by_credential(&raw_id)
            .await
            .map_err(store_err)?
            .filter(|p| p.principal == subject)
            .ok_or_else(unknown)?;
        let clone_refused = || {
            ceremony_error(
                StatusCode::FORBIDDEN,
                "clone_suspected",
                "this passkey's signature counter went backwards, so it may have been cloned; it \
                 is refused from now on — use another passkey or ask an Owner to reset yours",
            )
        };
        if passkey.clone_suspected_at.is_some() {
            // Every further use of a flagged passkey is evidence (whoever holds
            // the copy keeps trying): a rate-limited refusal naming the passkey
            // (redteam auth-5). The first detection is `passkey.clone_suspected`.
            let mut ev = ceremony_refusal(actor, "clone_suspected", None, now);
            ev.passkey_id = Some(passkey.id.clone());
            self.record_refusal(ev).await;
            // The revoke that followed the flag may have failed: a flagged
            // passkey leaves nothing standing, so it runs again on every use.
            self.revoke_for_passkey(&passkey.id)
                .await
                .map_err(store_err)?;
            return Err(clone_refused());
        }
        let alg = CoseAlgorithm::from_id(i64::from(passkey.alg))
            .ok_or_else(|| webauthn_refused(WebauthnError::StoredCredentialInconsistent))?;
        // A passkey a merge moved here answers with the handle it was created
        // under (git-bug def16bd).
        let handle = match passkey.user_handle.as_deref() {
            Some(h) => <[u8; 32]>::try_from(h)
                .map_err(|_| webauthn_refused(WebauthnError::StoredCredentialInconsistent))?,
            None => self
                .passkeys
                .user_handle(&subject, random_bytes())
                .await
                .map_err(store_err)?,
        };
        let stored = StoredCredential {
            credential_id: passkey.credential_id.clone(),
            public_key_cose: passkey.public_key_cose.clone(),
            alg,
            sign_count: passkey.sign_count,
            backup_eligible: passkey.backup_eligible,
        };
        let passkey_event = |kind: &str, detail: serde_json::Value| {
            let mut ev = event(kind, &subject, actor.label.clone(), None, now);
            ev.passkey_id = Some(passkey.id.clone());
            ev.session_hash = Some(facts.id_hash.clone());
            ev.detail = detail;
            ev
        };
        let clone_event = |detail| passkey_event(kind::PASSKEY_CLONE_SUSPECTED, detail);
        let ok = match scarab_webauthn::verify_assertion(&self.rp, sent, &stored, &handle, &resp) {
            Ok(ok) => ok,
            Err(WebauthnError::CloneSuspected) => {
                self.passkeys
                    .mark_clone(&passkey.id, now)
                    .await
                    .map_err(store_err)?;
                let detail = serde_json::json!({ "stored_count": passkey.sign_count });
                self.flagged_as_clone(&passkey.id, clone_event(detail))
                    .await?;
                return Err(clone_refused());
            }
            Err(e) => return Err(webauthn_refused(e)),
        };
        // A synced passkey whose counter did not move is not taken as a clone
        // (git-bug 7c6338f), but the use is evidence: record it.
        if ok.counter_regressed {
            self.record(passkey_event(
                kind::PASSKEY_COUNTER_REGRESSED,
                serde_json::json!({
                    "stored_count": passkey.sign_count,
                    "presented_count": ok.new_count,
                    "backup_eligible": true,
                }),
            ))
            .await;
        }
        // The counter is accepted with a compare-and-swap against the count it
        // was verified with: a use that lost a race with a concurrent use at
        // another count is recorded, the same count twice is flagged.
        match self
            .passkeys
            .record_use(
                &passkey.id,
                passkey.sign_count,
                ok.new_count,
                ok.backup_state,
                now,
            )
            .await
            .map_err(store_err)?
        {
            PasskeyUse::Recorded => {}
            PasskeyUse::CloneSuspected => {
                let detail = serde_json::json!({
                    "stored_count": passkey.sign_count,
                    "presented_count": ok.new_count,
                });
                self.flagged_as_clone(&passkey.id, clone_event(detail))
                    .await?;
                return Err(clone_refused());
            }
            PasskeyUse::NotFound => return Err(unknown()),
        }
        Ok(passkey)
    }

    /// Store a window or action confirmation `passkey` just signed — only while
    /// that passkey is still the caller's and unflagged. Removal and the clone
    /// flag each revoke (`delete_standing_confirmations_for_passkey`) AFTER they change the passkey, so
    /// re-reading it after the insert closes the race with a concurrent removal
    /// or flag: either their revoke sees this row, or this re-read sees their
    /// change and revokes it here. Never a standing window for a passkey that
    /// is gone or flagged.
    async fn put_confirmation_while_usable(
        &self,
        confirmation: &StepUpConfirmation,
        passkey: &Passkey,
    ) -> Result<(), ApiError> {
        self.confirmations
            .put_confirmation(confirmation)
            .await
            .map_err(store_err)?;
        let usable = self
            .passkeys
            .get_by_credential(&passkey.credential_id)
            .await
            .map_err(store_err)?
            .is_some_and(|p| {
                p.id == passkey.id
                    && p.principal == confirmation.principal
                    && p.clone_suspected_at.is_none()
            });
        if usable {
            return Ok(());
        }
        self.revoke_for_passkey(&passkey.id)
            .await
            .map_err(store_err)?;
        Err(ceremony_error(
            StatusCode::FORBIDDEN,
            "passkey_unusable",
            "that passkey was removed or flagged while it was being used; nothing was confirmed",
        ))
    }

    /// Answer a window or action challenge: consume it, verify
    /// `credential` as an assertion by one of the caller's passkeys, record
    /// `step_up.confirmed` and store the confirmation, which expires
    /// [`STEP_UP_WINDOW_MS`] later and is never extended.
    pub(crate) async fn confirm(
        &self,
        actor: &Actor,
        facts: &SessionFacts,
        challenge_id: &str,
        credential: serde_json::Value,
        now: i64,
    ) -> Result<StepUpConfirmation, ApiError> {
        let subject = actor.subject.clone();
        let (row, sent) = self
            .take_challenge(
                challenge_id,
                actor,
                facts,
                &[ChallengePurpose::Window, ChallengePurpose::Action],
                now,
            )
            .await?;
        let passkey = self
            .verify_assertion(actor, facts, &sent, credential, now)
            .await?;
        let kind_ = match row.purpose {
            ChallengePurpose::Action => ConfirmationKind::Action,
            _ => ConfirmationKind::Window,
        };
        let confirmation = StepUpConfirmation {
            id: random_id(),
            principal: subject.clone(),
            session_hash: facts.id_hash.clone(),
            passkey_id: passkey.id.clone(),
            kind: kind_,
            action_digest: row.action_digest.clone(),
            request_id: None,
            confirmed_at: now,
            // Fixed here and never moved: activity does not extend a window.
            expires_at: now + STEP_UP_WINDOW_MS,
            consumed_at: None,
        };
        // The Org the guard resolved for the operation it was confirmed for, so
        // the confirmation lands in that Org's log and no other.
        let context = StepUpChallengeContext::of(&row);
        let replaces = context
            .as_ref()
            .and_then(|c| c.op.as_deref())
            .and_then(super::ops::by_id)
            .is_some_and(|op| op.digest_without_redacted);
        let mut ev = event(
            kind::STEP_UP_CONFIRMED,
            &subject,
            actor.label.clone(),
            context.as_ref().and_then(|c| c.org.clone()),
            now,
        );
        ev.op = context.as_ref().and_then(|c| c.op.clone());
        ev.target = context
            .as_ref()
            .and_then(|c| c.summary.as_ref())
            .map(|s| s.target.clone());
        ev.confirmation_id = Some(confirmation.id.clone());
        ev.passkey_id = Some(passkey.id.clone());
        ev.session_hash = Some(facts.id_hash.clone());
        ev.detail = serde_json::json!({
            "kind": kind_.as_str(),
            "expires_at": confirmation.expires_at,
            "summary": context.and_then(|c| c.summary),
        });
        // Logged, or not made: a confirmation that cannot be recorded is never
        // stored, so no window or action confirmation exists unlogged.
        if let Err(e) = self.events.append(&ev).await {
            tracing::error!(error = %e, "step_up.confirmed could not be recorded; refusing");
            return Err(ApiError::Unavailable(
                "the security event log is unavailable, so the step-up was not recorded".into(),
            ));
        }
        self.put_confirmation_while_usable(&confirmation, &passkey)
            .await?;
        // An operation whose digest leaves out its redacted fields (the leak
        // check) has one digest for every request in the session: an unspent
        // confirmation would stand for any later one. So a new confirmation
        // replaces the unspent one before it, and the session never holds two.
        if let (ConfirmationKind::Action, true, Some(digest)) =
            (kind_, replaces, confirmation.action_digest.as_deref())
        {
            self.confirmations
                .delete_other_actions(&facts.id_hash, &subject, digest, &confirmation.id)
                .await
                .map_err(store_err)?;
        }
        Ok(confirmation)
    }
}

/// The `step_up.refused` (mode `ceremony`) [`StepUpService::record_ceremony_refusal`]
/// records.
fn ceremony_refusal(
    actor: &Actor,
    reason: &str,
    request_id: Option<&str>,
    now: i64,
) -> SecurityEvent {
    let mut ev = event(
        kind::STEP_UP_REFUSED,
        &actor.subject,
        actor.label.clone(),
        None,
        now,
    );
    ev.session_hash = actor.session_hash.clone();
    if let Some(id) = request_id {
        ev.request_id = Some(id.to_string());
    }
    ev.detail = serde_json::json!({ "mode": "ceremony", "reason": reason });
    ev
}

/// What the KEK seals for a StepUpConfirmationRequest.
#[derive(Serialize, Deserialize)]
struct SealedRequest {
    /// The request body, base64.
    body: String,
    /// A Bearer session requester's session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_id: Option<String>,
    /// The request's Idempotency key. Kept nowhere else and only while the
    /// request waits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    idempotency_key: Option<String>,
}

/// The additional data a request's seal is bound to: its id, so a sealed
/// body cannot be moved to another request.
fn request_aad(id: &str) -> Vec<u8> {
    format!("step-up-request:{id}").into_bytes()
}

/// What [`StepUpService::begin_request`] found.
pub(crate) enum RequestBegin {
    /// It moved pending → executing, here and only here.
    Begun(Box<BegunRequest>),
    NotFound,
    Expired,
    /// Already confirmed: it is in this state.
    NotPending(StepUpConfirmationRequestState),
}

/// A request that is now `executing`: whatever happens next, it must reach
/// [`StepUpService::finish_request`].
pub(crate) struct BegunRequest {
    pub(crate) request: StepUpConfirmationRequest,
    /// The `request`-kind StepUpConfirmation the human made.
    pub(crate) confirmation_id: String,
    /// What to replay, or why nothing may be: the confirmation could not be
    /// stored or recorded, or the sealed body does not open.
    pub(crate) opened: Result<OpenedRequest, String>,
}

/// A request's body as it was raised. No `Debug`: the session id is a
/// bearer credential.
pub(crate) struct OpenedRequest {
    pub(crate) body: Vec<u8>,
    /// A Bearer session requester's session id.
    pub(crate) session_id: Option<String>,
    pub(crate) idempotency_key: Option<String>,
}

/// What the events of a confirmed request say about it, read by the
/// handler from the request's stored summary.
pub(crate) struct RequestEvidence {
    /// Who asked: `API token “ci-bot” (<id>)` or `a CLI session (Bearer)`.
    pub(crate) requested_by: String,
    pub(crate) target: Option<String>,
}

// StepUpConfirmationRequests: raise, read, begin (confirm) and finish.
impl StepUpService {
    /// Seal `body` (with a Bearer session's id and an Idempotency key) into `request` and store it,
    /// counted against the pending caps atomically with the insert.
    pub(crate) async fn raise_request(
        &self,
        mut request: StepUpConfirmationRequest,
        body: &[u8],
        session_id: Option<String>,
        idempotency_key: Option<String>,
        now: i64,
    ) -> Result<StepUpConfirmationRequestRaiseOutcome, ApiError> {
        let plaintext = serde_json::to_vec(&SealedRequest {
            body: STANDARD.encode(body),
            session_id,
            idempotency_key,
        })
        .expect("a sealed request serializes");
        let sealed = self
            .sealer
            .seal(&plaintext, &request_aad(&request.id))
            .map_err(|e| {
                ApiError::Unavailable(format!(
                    "could not seal the confirmation request, so none was raised: {e}"
                ))
            })?;
        request.sealed = Some(sealed);
        self.confirmations
            .raise_request(&request, StepUpConfirmationRequestPendingCaps::DEFAULT, now)
            .await
            .map_err(store_err)
    }

    /// The request `id`, whoever asks: the handler decides who may see it.
    pub(crate) async fn request(
        &self,
        id: &str,
    ) -> Result<Option<StepUpConfirmationRequest>, ApiError> {
        self.confirmations.get_request(id).await.map_err(store_err)
    }

    /// Confirm request `id` for the actor, who answered its challenge with
    /// `passkey`: move it pending → executing exactly once (only while
    /// unexpired), store the `request` confirmation, record
    /// `step_up.confirmed` and `request.confirmed`, and open the sealed
    /// body.
    ///
    /// Logged, or not run: if the confirmation cannot be stored or
    /// `step_up.confirmed` cannot be written, the body is not opened and
    /// [`BegunRequest::opened`] says why. A request that began always comes
    /// back as [`RequestBegin::Begun`], so the handler finishes it.
    pub(crate) async fn begin_request(
        &self,
        id: &str,
        actor: &Actor,
        facts: &SessionFacts,
        passkey: &Passkey,
        evidence: &RequestEvidence,
        now: i64,
    ) -> Result<RequestBegin, ApiError> {
        let confirmation_id = random_id();
        let human = actor.subject.clone();
        let r = match self
            .confirmations
            .begin_execution(id, &human, &confirmation_id, now)
            .await
            .map_err(store_err)?
        {
            StepUpConfirmationRequestBeginOutcome::Begun(r) => *r,
            StepUpConfirmationRequestBeginOutcome::NotFound => return Ok(RequestBegin::NotFound),
            StepUpConfirmationRequestBeginOutcome::Expired => return Ok(RequestBegin::Expired),
            StepUpConfirmationRequestBeginOutcome::NotPending(state) => {
                return Ok(RequestBegin::NotPending(state))
            }
        };
        let confirmation = StepUpConfirmation {
            id: confirmation_id.clone(),
            principal: human.clone(),
            session_hash: facts.id_hash.clone(),
            passkey_id: passkey.id.clone(),
            kind: ConfirmationKind::Request,
            action_digest: Some(r.action_digest.clone()),
            request_id: Some(id.to_string()),
            confirmed_at: now,
            expires_at: now + STEP_UP_WINDOW_MS,
            consumed_at: Some(now),
        };
        let request_event = |kind: &str| {
            let mut ev = event(kind, &human, actor.label.clone(), r.org.clone(), now);
            ev.op = Some(r.op.clone());
            ev.target = evidence.target.clone();
            ev.confirmation_id = Some(confirmation_id.clone());
            ev.request_id = Some(id.to_string());
            ev.passkey_id = Some(passkey.id.clone());
            ev.session_hash = Some(facts.id_hash.clone());
            ev
        };
        // Stored, then logged, or not run. The row is born consumed (it
        // never stands), so it is not re-checked against the passkey as a
        // window or action confirmation is.
        let stored = match self.confirmations.put_confirmation(&confirmation).await {
            Ok(()) => Ok(()),
            Err(e) => {
                tracing::error!(error = %e, request = %id, "the request's confirmation could not be stored; not replaying");
                Err("the confirmation could not be stored, so the request was not run".to_string())
            }
        };
        let logged = match stored {
            Ok(()) => {
                let mut ev = request_event(kind::STEP_UP_CONFIRMED);
                ev.detail = serde_json::json!({
                    "kind": ConfirmationKind::Request.as_str(),
                    "summary": r.summary,
                });
                self.events.append(&ev).await.map(|_| ()).map_err(|e| {
                    tracing::error!(error = %e, request = %id, "step_up.confirmed could not be recorded; not replaying");
                    "the security event log is unavailable, so the request was not run".to_string()
                })
            }
            Err(why) => Err(why),
        };
        let mut ev = request_event(kind::REQUEST_CONFIRMED);
        ev.detail = serde_json::json!({
            "requested_via": r.requester.via(),
            "requested_by": evidence.requested_by,
            "confirmed_by": human,
        });
        self.record(ev).await;

        let opened = logged
            .and_then(|()| {
                r.sealed
                    .as_deref()
                    .ok_or_else(|| "the request has no sealed body".to_string())
            })
            .and_then(|sealed| {
                self.sealer
                    .open(sealed, &request_aad(id))
                    .map_err(|e| format!("the sealed request could not be opened: {e}"))
            })
            .and_then(|plain| {
                serde_json::from_slice::<SealedRequest>(&plain)
                    .map_err(|e| format!("the sealed request is unreadable: {e}"))
            })
            .and_then(|s| {
                let body = STANDARD
                    .decode(s.body.as_bytes())
                    .map_err(|e| format!("the sealed request is unreadable: {e}"))?;
                Ok(OpenedRequest {
                    body,
                    session_id: s.session_id,
                    idempotency_key: s.idempotency_key,
                })
            });
        Ok(RequestBegin::Begun(Box::new(BegunRequest {
            request: r,
            confirmation_id,
            opened,
        })))
    }

    /// Settle an executing request as `state` (executed or failed) and
    /// record `event` (the `request.executed` / `request.failed` the handler
    /// built). The event is written even when the row cannot be settled —
    /// the operation ran or was refused either way — and that failure is
    /// returned after it.
    pub(crate) async fn finish_request(
        &self,
        id: &str,
        state: StepUpConfirmationRequestState,
        result_status: Option<i32>,
        result_summary: &str,
        event: SecurityEvent,
        done: i64,
    ) -> Result<(), ApiError> {
        let finished = self
            .confirmations
            .finish_request(id, state, result_status, Some(result_summary), done)
            .await;
        if let Ok(false) = finished {
            tracing::error!(request = %id, "step-up request was not executing when it finished");
        }
        self.record(event).await;
        finished.map(|_| ()).map_err(store_err)
    }

    /// Settle every request left `executing` for longer than
    /// [`REQUEST_INTERRUPTED_AFTER_MS`]: the handler that replays a confirmed
    /// request was dropped (the client went away, the server stopped) before
    /// it reached [`finish_request`](Self::finish_request), so the row had
    /// no end state and the log no end event. Returns how many it settled.
    ///
    /// Each one is settled as `failed` with a `request.failed` event
    /// (`detail.reason` = `interrupted`, caller [`RETENTION_CALLER`]).
    /// Whether the operation ran is not known, and the result says so.
    ///
    /// The event is written first, then the row is settled: logged, or left
    /// `executing` for the next pass. A request whose outcome is already on
    /// the log is settled to match that event and nothing more is written.
    /// That covers a handler that recorded `request.executed` or
    /// `request.failed` and then could not settle the row, and a pass of
    /// this sweep that wrote its event and then could not.
    ///
    /// A handler gives its replay [`REQUEST_REPLAY_TIMEOUT_MS`], which is
    /// shorter than the bound here, so no handler is still running a request
    /// this settles.
    ///
    /// One request that cannot be settled is logged and the pass goes on to
    /// the next.
    ///
    /// Takes the stores, not a service: the retention sweep holds them and
    /// runs whether or not this process enforces step-up.
    pub async fn settle_interrupted_requests(
        requests: &dyn StepUpStore,
        events: &dyn OrgSecurityEventLog,
        now: i64,
    ) -> Result<u64, IdentityError> {
        let left = requests
            .requests_left_executing(now - REQUEST_INTERRUPTED_AFTER_MS, INTERRUPTED_PER_PASS)
            .await?;
        let mut settled = 0;
        for r in left {
            match settle_interrupted(requests, events, &r, now).await {
                Ok(true) => settled += 1,
                Ok(false) => {
                    tracing::error!(request = %r.id, "a step-up request left executing was settled by something else during the sweep");
                }
                Err(e) => {
                    tracing::error!(error = %e, request = %r.id, "a step-up request left executing could not be settled; the next pass tries again");
                }
            }
        }
        Ok(settled)
    }
}

/// Settle one request left `executing`
/// ([`StepUpService::settle_interrupted_requests`]). `false`: the row was
/// no longer `executing` when it came to be settled.
async fn settle_interrupted(
    requests: &dyn StepUpStore,
    events: &dyn OrgSecurityEventLog,
    r: &StepUpConfirmationRequest,
    now: i64,
) -> Result<bool, IdentityError> {
    if let Some(recorded) = recorded_outcome(events, r).await? {
        let state = if recorded.kind == kind::REQUEST_EXECUTED {
            StepUpConfirmationRequestState::Executed
        } else {
            StepUpConfirmationRequestState::Failed
        };
        let status = recorded.detail["status"]
            .as_i64()
            .and_then(|s| i32::try_from(s).ok());
        let result = recorded.detail["result"].as_str();
        return requests
            .finish_request(&r.id, state, status, result, recorded.at)
            .await;
    }
    let mut ev = event(
        kind::REQUEST_FAILED,
        &r.for_human,
        RETENTION_CALLER.to_string(),
        r.org.clone(),
        now,
    );
    ev.op = Some(r.op.clone());
    ev.target = r.summary["target"].as_str().map(str::to_string);
    ev.confirmation_id = r.confirmation_id.clone();
    ev.request_id = Some(r.id.clone());
    ev.detail = serde_json::json!({
        "status": null,
        "result": INTERRUPTED_RESULT,
        "reason": "interrupted",
        "requested_by": r.summary["requester"].as_str().unwrap_or_default(),
        "confirmed_by": r.confirmed_by,
        "confirmed_at": r.confirmed_at,
    });
    events.append(&ev).await?;
    requests
        .finish_request(
            &r.id,
            StepUpConfirmationRequestState::Failed,
            None,
            Some(INTERRUPTED_RESULT),
            now,
        )
        .await
}

/// How long after its confirmation a request still `executing` is taken as
/// interrupted: [`STEP_UP_REQUEST_TTL_MS`], the bound the store's reap
/// already uses to clear the sealed body of such a row. The handler stops
/// its replay at [`REQUEST_REPLAY_TIMEOUT_MS`], before this, and settles the
/// request itself; a row still `executing` this long has no handler.
pub const REQUEST_INTERRUPTED_AFTER_MS: i64 = STEP_UP_REQUEST_TTL_MS;

/// What the handler keeps of [`REQUEST_INTERRUPTED_AFTER_MS`] to record and
/// settle a replay it stopped: two store writes, given a minute.
const REPLAY_SETTLE_MARGIN_MS: i64 = 60 * 1000;

/// How long a confirmed request's replay may run before its handler stops
/// it and settles the request as failed: 4 minutes,
/// [`REQUEST_INTERRUPTED_AFTER_MS`] less [`REPLAY_SETTLE_MARGIN_MS`]. The
/// handler so settles its own request before the sweep may.
pub const REQUEST_REPLAY_TIMEOUT_MS: i64 = REQUEST_INTERRUPTED_AFTER_MS - REPLAY_SETTLE_MARGIN_MS;

/// The `caller` of an event the retention sweep writes.
pub const RETENTION_CALLER: &str = "system:retention";

/// The `result_summary` of a request settled as interrupted.
const INTERRUPTED_RESULT: &str =
    "interrupted before it finished; whether the operation ran is not known";

/// The most interrupted requests one sweep pass settles. The rest wait for
/// the next pass.
const INTERRUPTED_PER_PASS: u32 = 100;

/// How many events one page of [`recorded_outcome`] reads.
const OUTCOME_PAGE: u32 = 200;

/// The `request.executed` or `request.failed` already on the log for `r`,
/// if its handler wrote one. Those events name the request's human as their
/// subject and are written after the confirmation, so only that part of the
/// log is read.
async fn recorded_outcome(
    events: &dyn OrgSecurityEventLog,
    r: &StepUpConfirmationRequest,
) -> Result<Option<SecurityEvent>, IdentityError> {
    let mut filter = SecurityEventFilter {
        subject: Some(r.for_human.clone()),
        kinds: vec![
            kind::REQUEST_EXECUTED.to_string(),
            kind::REQUEST_FAILED.to_string(),
        ],
        from_at: r.confirmed_at,
        limit: OUTCOME_PAGE,
        ..Default::default()
    };
    loop {
        let page = events.list(&filter).await?;
        if let Some(found) = page
            .iter()
            .find(|e| e.request_id.as_deref() == Some(r.id.as_str()))
        {
            return Ok(Some(found.clone()));
        }
        match page.last() {
            Some(last) if page.len() >= OUTCOME_PAGE as usize => {
                filter.before_seq = Some(last.seq);
            }
            _ => return Ok(None),
        }
    }
}
