//! The pass that removes the bytes of files an admin has had deleted before their
//! period was over: logs and artifacts. Nobody reads them from the request on, so a
//! pass that fails goes on where it was.

use std::collections::BTreeMap;
use std::sync::Arc;

use scarab_db_postgres::file_deletions::{FileDeletionBegun, FileDeletionWork, Removed};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunFileDeletion, RunFileKind, Timestamp};
use scarab_identity::{security_event_kind as kind, SecurityEvent};
use scarab_storage::{ObjectStore, StorageError};
use sha2::{Digest, Sha256};

use super::{RETENTION_LEASE, RETENTION_LEASE_TTL_MS, SWEEP_BATCH};

/// What this pass deletes. The others wait: nobody reads them, and their bytes stay.
const DELETED_HERE: [RunFileKind; 2] = [RunFileKind::Logs, RunFileKind::Artifacts];

/// How long after the first delete an empty listing says that nothing comes any more. A
/// Run is often cancelled right before: its Pods live on for their grace period, in
/// which the server still stores their artifacts and logs. 5 minutes more for the server
/// that stores the last of them.
const SETTLE_MS: i64 = (scarab_executor_k8s::WORKSPACE_TERMINATION_GRACE_SECS + 5 * 60) * 1000;

/// One pass over the unfinished deletions. Returns how many of them it finished. A
/// replica without the lease does nothing. What fails for one Run is logged and tried
/// again at the next pass, and does not hold up the others.
pub async fn sweep_file_deletions(
    db: &PostgresDb,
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
    let work = db
        .file_deletion_work(&DELETED_HERE, SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    let mut finished = 0;
    for work in &work {
        match delete_files(db, store, work, clock.now().await).await {
            Ok(done) => finished += u32::from(done),
            Err(e) => tracing::warn!(
                run = %work.run.0, kind = work.kind.as_str(), error = %e,
                "early file deletion: not finished; the next pass goes on"
            ),
        }
    }
    Ok(finished)
}

/// Delete what is left of `work`. Whether the whole deletion is finished with it.
///
/// It is finished when a listing finds nothing, [`SETTLE_MS`] or longer after the
/// first delete.
async fn delete_files(
    db: &PostgresDb,
    store: &Arc<dyn ObjectStore>,
    work: &FileDeletionWork,
    now: Timestamp,
) -> Result<bool, String> {
    let begun = db.begin_file_deletion(work, SETTLE_MS, now).await;
    let Some(FileDeletionBegun { indexed, settled }) = begun.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let prefix = format!("{}/{}/", work.kind.as_str(), work.run.0);
    let listed = store.list_objects(&prefix).await;
    let listed = listed.map_err(|e| format!("list {prefix}: {e}"))?;
    // After the listing: while the deletion goes on the Run has no later Attempt, so
    // what was listed is what it covers. A pass that slept past the end, and past a
    // Rerun, stops here.
    if !db
        .file_deletion_goes_on(work)
        .await
        .map_err(|e| e.to_string())?
    {
        return Ok(false);
    }
    if listed.is_empty() && indexed.is_empty() {
        return if settled {
            finish(db, work, now).await
        } else {
            Ok(false)
        };
    }

    let mut sizes: BTreeMap<String, Option<u64>> =
        indexed.into_iter().map(|key| (key, None)).collect();
    sizes.extend(listed.into_iter().map(|o| (o.key, Some(o.size))));
    let (mut gone, mut lines) = (Vec::new(), String::new());
    let (mut objects, mut bytes) = (0, 0);
    let mut failed = None;
    for (key, size) in sizes {
        match store.delete(&key).await {
            Ok(()) | Err(StorageError::NotFound) => {}
            Err(e) => {
                failed = Some(format!("delete {key}: {e}"));
                break;
            }
        }
        // An index can name an object that is not there.
        if let Some(size) = size {
            objects += 1;
            bytes += size;
            lines.push_str(&format!("{key} {size}\n"));
        }
        gone.push(key);
    }
    let digest = if objects == 0 {
        None
    } else {
        let before = db.file_deletion_digest(work).await;
        let mut digest = Sha256::new();
        digest.update(before.map_err(|e| e.to_string())?.unwrap_or_default());
        digest.update(&lines);
        Some(digest.finalize().to_vec())
    };
    let removed = Removed {
        objects,
        bytes,
        digest: digest.as_deref(),
    };
    db.record_files_removed(work, removed, &gone, now)
        .await
        .map_err(|e| e.to_string())?;
    failed.map_or(Ok(false), Err)
}

async fn finish(db: &PostgresDb, work: &FileDeletionWork, now: Timestamp) -> Result<bool, String> {
    let org = db.run_tenant(&work.run).await;
    let org = org.map_err(|e| e.to_string())?.map(|(org, _)| org);
    let event = |deletion: &RunFileDeletion| finished_event(deletion, org.clone(), now);
    let last = db.finish_file_deletion(work, now, &event).await;
    let last = last.map_err(|e| e.to_string())?;
    tracing::info!(
        run = %work.run.0, deletion = %work.id, kind = work.kind.as_str(), all = last,
        "early file deletion: a listing found nothing left"
    );
    Ok(last)
}

fn finished_event(
    deletion: &RunFileDeletion,
    org: Option<String>,
    now: Timestamp,
) -> SecurityEvent {
    let mut event = crate::step_up::event(
        kind::RUN_FILES_DELETION_FINISHED,
        &deletion.requested_by,
        "server:retention".into(),
        org,
        now.0,
    );
    event.target = Some(deletion.run.0.clone());
    let kinds: Vec<serde_json::Value> = deletion
        .kinds
        .iter()
        .map(|k| {
            serde_json::json!({
                "kind": k.kind.as_str(), "objects": k.objects, "bytes": k.bytes, "kept": k.kept,
            })
        })
        .collect();
    event.detail = serde_json::json!({ "deletion": deletion.id, "kinds": kinds });
    event
}
