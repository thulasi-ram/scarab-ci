//! [`StepUpService`]: the step-up stores, the keys and the relying party,
//! behind the operations the handlers perform. A handler authenticates,
//! authorizes and shapes the response; the order the stores are read and
//! written in, and which event is written when, is decided here.

use std::sync::Arc;

use hmac::{Hmac, Mac};
use sha2::Sha256;

use scarab_identity::{
    ChallengePurpose, ChallengeStore, OrgSecurityEventLog, Passkey, PasskeyStore, SecurityEvent,
    SecurityEventFilter, StepUpStore, WebauthnChallenge, WEBAUTHN_CHALLENGE_TTL_MS,
};
use scarab_secrets::Sealer;
use scarab_webauthn::RelyingParty;

use super::{
    descriptors, random_bytes, random_id, store_err, StepUpRefusalLimiter, DIGEST_KEY_LABEL,
    LINK_KEY_LABEL,
};
use crate::ApiError;

/// Everything enforcement needs: the step-up stores, the KEK sealer (and the
/// digest key derived from it) and the relying party.
pub struct StepUpService {
    pub(super) passkeys: Arc<dyn PasskeyStore>,
    pub(super) challenges: Arc<dyn ChallengeStore>,
    pub(super) confirmations: Arc<dyn StepUpStore>,
    pub(super) events: Arc<dyn OrgSecurityEventLog>,
    /// Seals a StepUpConfirmationRequest's body at rest (ADR-0073 C5).
    pub(super) sealer: Arc<dyn Sealer>,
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

    pub fn rp(&self) -> &RelyingParty {
        &self.rp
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

    /// When this session's window closes, if one is open.
    pub(crate) async fn window_expires_at(
        &self,
        session_hash: &str,
        principal: &str,
        now: i64,
    ) -> Result<Option<i64>, ApiError> {
        self.confirmations
            .window_expiry(session_hash, principal, now)
            .await
            .map_err(store_err)
    }

    /// How many StepUpConfirmationRequests wait in `org`.
    pub(crate) async fn pending_requests_in(&self, org: &str, now: i64) -> Result<u64, ApiError> {
        self.confirmations
            .pending_in_org(org, now)
            .await
            .map_err(store_err)
    }

    /// The log this service writes, for [`AppState`](crate::AppState) to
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
    /// refusal key ([`refusal_key`]: org, subject, caller, operation,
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

    /// Append an event, best-effort: a failure is logged, never fatal.
    pub(crate) async fn record(&self, event: SecurityEvent) {
        if let Err(e) = self.events.append(&event).await {
            tracing::error!(error = %e, kind = %event.kind, "OrgSecurityEventLog append failed");
        }
    }
}
