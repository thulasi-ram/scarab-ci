//! What the retention pass deletes of the outbox: the messages that were sent,
//! of Runs that ended a while ago.

use std::sync::Arc;

use scarab_engine::stores::{LeaseStore, RetentionStore};
use scarab_engine::{Clock, OutboxId};

use super::{RETENTION_LEASE, RETENTION_LEASE_TTL_MS};

/// How long after its Run ended a sent message stays, for whoever looks into
/// what was sent and when.
pub const SENT_OUTBOX_KEPT_MS: i64 = 90 * 24 * 60 * 60 * 1000;

/// How many messages one statement of [`sweep_sent_outbox`] looks at.
pub const SENT_OUTBOX_BATCH: u32 = 1_000;

/// Delete the sent messages of Runs that ended [`SENT_OUTBOX_KEPT_MS`] ago or
/// earlier. Returns how many.
///
/// It walks from the oldest message on, and not until a batch deletes nothing as
/// [`in_batches`](super::in_batches) does: a batch can hold only messages that
/// stay, with old ones behind it. The lease is asked for before each batch.
pub async fn sweep_sent_outbox(
    db: &(impl LeaseStore + RetentionStore + ?Sized),
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u64, String> {
    let mut deleted = 0;
    let mut after = OutboxId(0);
    loop {
        let lease = db
            .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
            .await
            .map_err(|e| e.to_string())?;
        if lease.owner != owner {
            return Ok(deleted);
        }
        let now = clock.now().await;
        let pruned = db
            .prune_sent_outbox(after, now, SENT_OUTBOX_KEPT_MS, SENT_OUTBOX_BATCH)
            .await
            .map_err(|e| e.to_string())?;
        deleted += pruned.deleted;
        match pruned.next {
            Some(next) => after = next,
            None => return Ok(deleted),
        }
    }
}
