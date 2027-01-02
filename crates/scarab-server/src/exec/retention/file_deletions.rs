//! The pass over the files that an admin has had deleted before their period was
//! over. It removes the bytes of logs and artifacts and the secrets typed for the Run.
//! Stored outputs and uploaded files go by the expiry of the Depot, which this pass
//! looks after ([`outputs`]). Nobody reads any of them from the request on, so a pass
//! that fails goes on where it was.

mod outputs;

use std::collections::BTreeMap;
use std::sync::Arc;

use scarab_db_postgres::file_deletions::{
    ArtifactRecheck, FileDeletionBegun, FileDeletionWork, Found,
};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::RetentionPeriods;
use scarab_engine::stores::*;
use scarab_engine::{Clock, RunFileDeletion, RunFileKind, Timestamp};
use scarab_identity::{security_event_kind as kind, SecurityEvent};
use scarab_storage::{ObjectStore, StorageError};

use super::{RETENTION_LEASE, RETENTION_LEASE_TTL_MS, SWEEP_BATCH};

/// How long after the first delete an empty listing says that nothing comes any more. A
/// Run is often cancelled right before: its Pods live on for their grace period, in
/// which the server still stores their artifacts and logs. 5 minutes more for the server
/// that stores the last of them.
const SETTLE_MS: i64 = (scarab_executor_k8s::WORKSPACE_TERMINATION_GRACE_SECS + 5 * 60) * 1000;

/// One pass over the unfinished deletions. Returns how many of them it finished. A
/// replica without the lease does nothing. What fails for one Run is logged and tried
/// again at the next pass, and does not hold up the others. `outputs_kept` is how long
/// each Run keeps its stored outputs.
pub async fn sweep_file_deletions(
    db: &PostgresDb,
    store: &Arc<dyn ObjectStore>,
    clock: &Arc<dyn Clock>,
    owner: &str,
    outputs_kept: &RetentionPeriods,
) -> Result<u32, String> {
    let lease = db
        .lease(RETENTION_LEASE, owner, RETENTION_LEASE_TTL_MS)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(0);
    }
    let work = db
        .file_deletion_work(&RunFileKind::ALL, SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?;
    let mut finished = 0;
    for work in &work {
        let now = clock.now().await;
        let over = match work.kind {
            RunFileKind::Logs | RunFileKind::Artifacts => delete_files(db, store, work, now).await,
            RunFileKind::Outputs | RunFileKind::UploadedFiles => {
                outputs::look_after(db, store, work, outputs_kept, now).await
            }
            RunFileKind::SecretInputs => {
                let deleted = db.delete_secret_inputs(work, now).await;
                deleted.map(|()| true).map_err(|e| e.to_string())
            }
        };
        let last = match over {
            Ok(true) => finish(db, work, now).await,
            other => other,
        };
        match last {
            Ok(last) => finished += u32::from(last),
            Err(e) => tracing::warn!(
                run = %work.run.0, kind = work.kind.as_str(), error = %e,
                "early file deletion: not finished; the next pass goes on"
            ),
        }
    }
    for due in db
        .artifact_rechecks(SWEEP_BATCH)
        .await
        .map_err(|e| e.to_string())?
    {
        if let Err(e) = look_again(db, store, &due, clock.now().await).await {
            tracing::warn!(
                run = %due.run.0, error = %e,
                "early file deletion: no second look at the artifacts; the next pass tries again"
            );
        }
    }
    Ok(finished)
}

/// Delete what is left of `work`, logs or artifacts. Whether none is left: a listing
/// finds nothing, [`SETTLE_MS`] or longer after the first delete.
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
    if listed.is_empty() && indexed.is_empty() {
        return Ok(settled);
    }
    let found: Vec<Found> = listed
        .iter()
        .map(|o| Found {
            key: &o.key,
            bytes: o.size,
        })
        .collect();
    // After the listing and before the first delete: while the deletion goes on the Run
    // has no later Attempt, so what was listed is what it covers. A pass that slept
    // past the end, and past a Rerun, stops here.
    let goes_on = db.note_files_found(work, &found, now).await;
    if !goes_on.map_err(|e| e.to_string())? {
        return Ok(false);
    }
    let mut keys = indexed;
    keys.extend(listed.into_iter().map(|o| o.key));
    keys.sort();
    keys.dedup();
    let (gone, failed) = delete_all(store, keys).await;
    if work.kind == RunFileKind::Artifacts {
        let forgotten = db.forget_artifacts(&work.run, &gone).await;
        forgotten.map_err(|e| e.to_string())?;
    }
    failed.map_or(Ok(false), Err)
}

/// Delete `keys` until one fails: those that are gone, and what failed.
async fn delete_all(
    store: &Arc<dyn ObjectStore>,
    keys: Vec<String>,
) -> (Vec<String>, Option<String>) {
    let mut gone = Vec::new();
    for key in keys {
        match store.delete(&key).await {
            Ok(()) | Err(StorageError::NotFound) => gone.push(key),
            Err(e) => return (gone, Some(format!("delete {key}: {e}"))),
        }
    }
    (gone, None)
}

/// Look once more where the Attempts that a finished deletion covers stored their
/// artifacts: a server that hung while it stored one can have done it after the last
/// listing. The Run may have gone on since, so nothing of a later Attempt is touched,
/// nor anything whose key names no Attempt.
async fn look_again(
    db: &PostgresDb,
    store: &Arc<dyn ObjectStore>,
    due: &ArtifactRecheck,
    now: Timestamp,
) -> Result<(), String> {
    let deletions = db.run_file_deletions(&due.run).await;
    let deletions = deletions.map_err(|e| e.to_string())?;
    let covered = deletions.iter().filter(|d| d.id == due.id);
    let mut late: BTreeMap<String, u64> = BTreeMap::new();
    for (step, attempts) in covered.flat_map(|d| &d.attempts) {
        for attempt in attempts {
            let prefix = scarab_executor_k8s::artifact_prefix(&due.run.0, step, attempt);
            let listed = store.list_objects(&prefix).await;
            let listed = listed.map_err(|e| format!("list {prefix}: {e}"))?;
            late.extend(listed.into_iter().map(|o| (o.key, o.size)));
        }
    }
    let bytes: u64 = late.values().sum();
    let (gone, failed) = delete_all(store, late.keys().cloned().collect()).await;
    let forgotten = db.forget_artifacts(&due.run, &gone).await;
    forgotten.map_err(|e| e.to_string())?;
    if let Some(failed) = failed {
        return Err(failed);
    }
    if !gone.is_empty() {
        tracing::warn!(
            run = %due.run.0, deletion = %due.id, objects = gone.len(), bytes,
            "early file deletion: deleted artifacts that were stored after it was finished"
        );
    }
    db.artifacts_rechecked(due, gone.len() as u64, bytes, now)
        .await
        .map_err(|e| e.to_string())
}

/// `work` is done. Whether the whole deletion is finished with it.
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
