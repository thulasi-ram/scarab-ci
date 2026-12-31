//! The secret input sweep (ADR 0108): the values people typed for a Run are
//! deleted once its pack period is over, unless the Run is pinned, and what
//! people see in their place is kept.

use std::sync::Arc;

use scarab_engine::ports::{RetentionPeriods, SecretInputStore};
use scarab_engine::stores::LeaseStore;
use scarab_engine::Clock;

use super::{RETENTION_LEASE, RETENTION_LEASE_TTL_MS, SWEEP_BATCH};

/// Delete the secret inputs of the Runs that are due, at most
/// [`SWEEP_BATCH`] Runs per pass. A replica that is not the retention leader
/// changes nothing. Returns how many values were deleted.
pub async fn sweep_secret_inputs(
    db: &(impl LeaseStore + SecretInputStore + ?Sized),
    clock: &Arc<dyn Clock>,
    owner: &str,
    periods: &RetentionPeriods,
) -> Result<u64, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    let now = clock.now().await;
    let runs = db
        .runs_with_due_secret_inputs(now, periods, SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    let mut deleted = 0;
    for run in runs {
        deleted += db
            .delete_due_secret_inputs(&run, now, periods)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(deleted)
}
