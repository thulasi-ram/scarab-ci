//! What an early deletion does about a Run's stored outputs and the files it was
//! given. The expiry pass of the Depot ([`crate::depot::depot_expiry`]) and its
//! reclaimer delete the bytes. This counts them, writes down which of them other Runs
//! need, and says when none is left.

use std::collections::BTreeSet;
use std::sync::Arc;

use scarab_db_postgres::file_deletions::{FileDeletionWork, Found, OutputsLeft};
use scarab_db_postgres::PostgresDb;
use scarab_engine::stores::*;
use scarab_engine::{DbError, RunFileKind, Timestamp};
use scarab_storage::{ObjectStore, StorageError};
use scarab_workspace_client::{drain_fence_key, run_file_fence_step, RUN_FILE_FENCE_ATTEMPT};

use crate::depot::workspaced::{
    FENCE_RESIDUE_TTL_SECS, PACK_RECLAIM_STALE_SECS, PACK_RECLAIM_SWEEP_SECS,
};

/// A listing takes a request for each Attempt, and the reclaimer, which it waits for,
/// scans once an hour.
const LIST_EVERY_MS: i64 = PACK_RECLAIM_SWEEP_SECS as i64 * 1000;

/// The Attempt in the fence of a debug Pod's token.
const DEBUG_ATTEMPT: &str = "debug";

/// Look after `work`, which is about outputs or uploaded files. Whether none is left:
/// the Depot has no row of one, no workspace token of the Run is good any more, so
/// nothing stores another, and a listing finds nothing.
pub(super) async fn look_after(
    db: &PostgresDb,
    store: &Arc<dyn ObjectStore>,
    work: &FileDeletionWork,
    now: Timestamp,
) -> Result<bool, String> {
    let known = fences_of(db, work).await.map_err(|e| e.to_string())?;
    let left = db.outputs_left(work, &known).await;
    let Some(left) = left.map_err(|e| e.to_string())? else {
        return Ok(false);
    };
    let over = !left.stored && worth_a_look(&left);
    let listed_lately = left.listed_ms_ago.is_some_and(|ago| ago < LIST_EVERY_MS);
    if left.listed_ms_ago.is_none() || (over && !listed_lately) {
        let mut found = Vec::new();
        for fence in &left.fences {
            let prefix = format!("packs/{fence}/");
            let listed = store.list_objects(&prefix).await;
            found.extend(listed.map_err(|e| format!("list {prefix}: {e}"))?);
        }
        if over && found.is_empty() {
            delete_staged(db, store, work, now).await?;
            return Ok(true);
        }
        let found: Vec<Found> = found
            .iter()
            .map(|o| Found {
                key: &o.key,
                bytes: o.size,
            })
            .collect();
        let goes_on = db.note_files_found(work, &found, now).await;
        if !goes_on.map_err(|e| e.to_string())? {
            return Ok(false);
        }
    }
    delete_staged(db, store, work, now).await?;
    let org = db.run_tenant(&work.run).await.map_err(|e| e.to_string())?;
    let org = org.map(|(org, _)| org).unwrap_or_default();
    let needed = db.outputs_needed(&work.run, &org).await;
    // What Postgres cannot tell now stays as it was written down before.
    if let Some(needed) = needed.map_err(|e| e.to_string())? {
        let noted = db.note_files_kept(work, &needed, now).await;
        noted.map_err(|e| e.to_string())?;
    }
    Ok(false)
}

/// Whether a listing could find nothing by now. The reclaimer deletes an object that no
/// row names once it is [`PACK_RECLAIM_STALE_SECS`] old: until then each listing of one
/// that was found says the same.
fn worth_a_look(left: &OutputsLeft) -> bool {
    let after = if left.objects > 0 {
        PACK_RECLAIM_STALE_SECS
    } else {
        FENCE_RESIDUE_TTL_SECS
    };
    left.ended_ms_ago > after * 1000
}

/// The fences under which the Run can have stored files of this kind. A record names
/// its own, but a failed Attempt leaves packs without one, and the
/// shell of a debug Pod could.
async fn fences_of(db: &PostgresDb, work: &FileDeletionWork) -> Result<Vec<String>, DbError> {
    let run = &work.run.0;
    if work.kind == RunFileKind::UploadedFiles {
        let given = db.run_file_roots(&work.run).await?;
        let fence = |param: &str, path: &str| {
            drain_fence_key(
                run,
                &run_file_fence_step(param, path),
                RUN_FILE_FENCE_ATTEMPT,
            )
        };
        return Ok(given.iter().map(|f| fence(&f.param, &f.path)).collect());
    }
    let deletions = db.run_file_deletions(&work.run).await?;
    let fences: BTreeSet<String> = deletions
        .iter()
        .filter(|d| d.id == work.id)
        .flat_map(|d| &d.attempts)
        .flat_map(|(step, attempts)| {
            let fence = move |a: &str| drain_fence_key(run, step, a);
            attempts
                .iter()
                .map(String::as_str)
                .chain([DEBUG_ATTEMPT])
                .map(fence)
        })
        .collect();
    Ok(fences.into_iter().collect())
}

/// Delete the files as they were staged for the Run, which has its own copies, when
/// `work` is about uploaded files.
async fn delete_staged(
    db: &PostgresDb,
    store: &Arc<dyn ObjectStore>,
    work: &FileDeletionWork,
    now: Timestamp,
) -> Result<(), String> {
    if work.kind != RunFileKind::UploadedFiles {
        return Ok(());
    }
    let staged = db.staged_uploads(&work.run).await;
    for key in staged.map_err(|e| e.to_string())? {
        let listed = store.list_objects(&key).await;
        let listed = listed.map_err(|e| format!("list {key}: {e}"))?;
        let Some(object) = listed.iter().find(|o| o.key == key) else {
            continue;
        };
        let found = Found {
            key: &key,
            bytes: object.size,
        };
        let goes_on = db.note_files_found(work, &[found], now).await;
        if !goes_on.map_err(|e| e.to_string())? {
            return Ok(());
        }
        match store.delete(&key).await {
            Ok(()) | Err(StorageError::NotFound) => {}
            Err(e) => return Err(format!("delete {key}: {e}")),
        }
    }
    Ok(())
}
