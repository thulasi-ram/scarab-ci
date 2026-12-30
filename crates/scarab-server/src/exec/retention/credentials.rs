//! What the retention pass deletes of the credentials that ended: login
//! sessions, and API tokens with their Idempotency keys.

use std::sync::Arc;

use scarab_engine::stores::LeaseStore;
use scarab_engine::Clock;
use scarab_identity::{ApiTokenStore, SessionStore};

use super::in_batches;

/// How long an API token stays in its lists after it expired or was revoked,
/// whichever came first. Then [`sweep_ended_tokens`] deletes it. One that never
/// expires and that nobody revoked has not ended.
pub const ENDED_TOKEN_KEPT_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// How long an Idempotency key keeps a request sent again from minting a second
/// token, once its own is deleted. Longer than a token can live (365 days) and
/// then stay in its lists.
const MINT_KEY_KEPT_MS: i64 = 400 * 24 * 60 * 60 * 1000;

/// How many rows one statement of these sweeps deletes.
pub const CREDENTIAL_SWEEP_BATCH: u32 = 1_000;

/// Delete the login sessions that have expired, in batches until none is left.
/// They leave no sign-in record. Returns how many.
pub async fn sweep_expired_sessions(
    db: &dyn LeaseStore,
    sessions: &dyn SessionStore,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    in_batches(db, clock, owner, CREDENTIAL_SWEEP_BATCH, |now, limit| {
        sessions.delete_expired_sessions(now, limit)
    })
    .await
}

/// Delete the API tokens, an app's OAuth access tokens among them, that ended
/// [`ENDED_TOKEN_KEPT_MS`] ago or earlier, in batches until none is left. Then
/// the Idempotency keys that are past their own time and whose token is gone.
/// Returns how many tokens.
pub async fn sweep_ended_tokens(
    db: &dyn LeaseStore,
    tokens: &dyn ApiTokenStore,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    let deleted = in_batches(db, clock, owner, CREDENTIAL_SWEEP_BATCH, |now, limit| {
        tokens.delete_ended_tokens(now, ENDED_TOKEN_KEPT_MS, limit)
    })
    .await?;
    in_batches(db, clock, owner, CREDENTIAL_SWEEP_BATCH, |now, limit| {
        tokens.delete_old_mint_keys(now, MINT_KEY_KEPT_MS, limit)
    })
    .await?;
    Ok(deleted)
}
