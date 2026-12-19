//! The Upload sweep (ADR-0096 §3): unclaimed Uploads past their expiry, and
//! their objects, are deleted under the retention leader lease.
//!
//! Rows first, objects second: the row's delete is what keeps a Run from
//! claiming the file, and it is atomic per row against a claim
//! ([`UploadStore::take_expired_unclaimed_uploads`]). A crash between the
//! two leaves an object with no row; the bucket's lifecycle rule on
//! `uploads/` (2 days) removes it. A claimed Upload's row is kept for the
//! Run's record, and its object goes by the same rule once the Run has its
//! own copy.

use std::sync::Arc;

use scarab_engine::ports::{UploadStore, UPLOAD_SWEEP_GRACE_MS};
use scarab_engine::stores::LeaseStore;
use scarab_engine::{Clock, Timestamp};
use scarab_storage::{ObjectStore, StorageError};

use super::{RETENTION_LEASE, RETENTION_LEASE_TTL_MS};

/// Uploads deleted per sweep pass; the next pass goes on.
pub const UPLOAD_SWEEP_BATCH: u32 = 500;

/// Delete the unclaimed Uploads that expired more than
/// [`UPLOAD_SWEEP_GRACE_MS`] ago, at most [`UPLOAD_SWEEP_BATCH`] per pass,
/// and their objects. A replica that is not the retention leader deletes
/// nothing. Returns how many Uploads went.
pub async fn sweep_uploads(
    db: &(impl LeaseStore + UploadStore + ?Sized),
    store: &Arc<dyn ObjectStore>,
    clock: &Arc<dyn Clock>,
    owner: &str,
) -> Result<u32, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    let before = Timestamp(clock.now().await.0 - UPLOAD_SWEEP_GRACE_MS);
    let taken = db
        .take_expired_unclaimed_uploads(before, UPLOAD_SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    let mut failed = 0usize;
    for upload in &taken {
        // The row is gone: an object left behind is the lifecycle rule's.
        // No object is fine: a put that never finished stored none.
        match store.delete(&upload.object_key).await {
            Ok(()) | Err(StorageError::NotFound) => {}
            Err(e) => {
                failed += 1;
                tracing::warn!(key = %upload.object_key, error = %e, "upload sweep: could not delete the object");
            }
        }
    }
    if failed > 0 {
        return Err(format!(
            "upload sweep: deleted {} rows, {failed} of their objects could not be deleted \
             (the bucket's lifecycle rule removes them)",
            taken.len()
        ));
    }
    Ok(taken.len() as u32)
}
