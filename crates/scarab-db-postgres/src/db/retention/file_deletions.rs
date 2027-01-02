//! The early deletion of a Run's files: the request, and the steps of the pass
//! that removes them. The request writes a security event in its own transaction,
//! so these are on no port.

use std::collections::{BTreeMap, BTreeSet};

use scarab_engine::{FileDeletionProgress, FileDeletionState, RunFileDeletion, RunFileKind};
use scarab_identity::{ChangeRecord, IdentityError, SecurityEvent};

use super::delete_log_index;
use crate::security_events::record_change;
use crate::sql::file_deletions as sql;
use crate::*;

/// What a person asks for.
#[derive(Debug)]
pub struct NewFileDeletion<'a> {
    pub id: &'a str,
    pub run: &'a RunId,
    pub kinds: &'a [RunFileKind],
    pub reason: &'a str,
    /// The `run.files.deletion_requested` of the person who asks: who, when,
    /// their session and their confirmation are read from it.
    pub event: &'a SecurityEvent,
}

/// What became of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileDeletionRequested {
    Accepted,
    NoSuchRun,
    /// The Run has not ended.
    RunGoesOn,
    Pinned,
    /// Another deletion of the Run is not finished.
    AlreadyDeleting,
}

/// A deletion the pass has work for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDeletionWork {
    pub id: String,
    pub run: RunId,
    pub kind: RunFileKind,
}

/// What a begun delete goes by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileDeletionBegun {
    /// The keys the index named.
    pub indexed: Vec<String>,
    /// The first delete began as long ago as was asked for, by Postgres's clock.
    pub settled: bool,
}

/// What a pass removed of one kind.
#[derive(Debug, Clone, Copy)]
pub struct Removed<'a> {
    pub objects: u64,
    pub bytes: u64,
    /// The digest over the one before and what this pass removed. `None`: it
    /// removed nothing.
    pub digest: Option<&'a [u8]>,
}

/// The stored outputs of a Run that other Runs need.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeededOutputs {
    /// How many of them.
    pub outputs: u64,
    /// Up to 5 of those Runs, each with its number in its repository. Only Runs of
    /// the Org that asks.
    pub runs: Vec<(RunId, Option<i64>)>,
    /// There are, or may be, more.
    pub more: bool,
}

/// The most Runs a [`NeededOutputs`] names.
const NAMED_RUNS: usize = 5;

/// What the lock of a [`FileDeletionWork`] holds.
type Tx = sqlx::Transaction<'static, sqlx::Postgres>;

pub(super) fn deletions_from_rows(
    run: &RunId,
    rows: Vec<sqlx::postgres::PgRow>,
) -> Result<Vec<RunFileDeletion>, DbError> {
    let mut out: Vec<RunFileDeletion> = Vec::new();
    for r in rows {
        let id: String = r.get("id");
        if out.last().is_none_or(|d| d.id != id) {
            let attempts: serde_json::Value = r.get("attempts");
            out.push(RunFileDeletion {
                id,
                run: run.clone(),
                requested_by: r.get("requested_by"),
                requested_at: Timestamp(r.get("requested_at")),
                reason: r.get("reason"),
                attempts: serde_json::from_value(attempts)
                    .map_err(|e| DbError::Other(format!("run_file_deletions.attempts: {e}")))?,
                last_take: r.get("last_take"),
                finished_at: r.get::<Option<i64>, _>("finished_at").map(Timestamp),
                kinds: Vec::new(),
            });
        }
        let Some(deletion) = out.last_mut() else {
            continue;
        };
        deletion.kinds.push(FileDeletionProgress {
            kind: kind_of(&r)?,
            state: FileDeletionState::parse(r.get("state"))
                .ok_or_else(|| DbError::Other("unknown file deletion state".into()))?,
            objects: r.get::<i64, _>("objects") as u64,
            bytes: r.get::<i64, _>("bytes") as u64,
            finished_at: r.get::<Option<i64>, _>("kind_finished_at").map(Timestamp),
            kept: r.get::<i64, _>("kept") as u64,
            needed_by: r
                .get::<Vec<String>, _>("needed_by")
                .into_iter()
                .map(RunId)
                .collect(),
        });
    }
    for deletion in &mut out {
        deletion.kinds.sort_by_key(|k| k.kind);
    }
    Ok(out)
}

fn kind_of(r: &sqlx::postgres::PgRow) -> Result<RunFileKind, DbError> {
    let kind: &str = r.get("kind");
    RunFileKind::parse(kind).ok_or_else(|| DbError::Other(format!("unknown file kind {kind}")))
}

impl PostgresDb {
    /// Write down that the files of an ended Run are to be deleted. From the commit
    /// on nobody reads them, and the Run cannot be rerun, retried or pinned until the
    /// deletion is finished. One transaction holds the Run's row and appends the
    /// event: when that fails, there is no deletion.
    pub async fn request_file_deletion(
        &self,
        new: &NewFileDeletion<'_>,
    ) -> Result<FileDeletionRequested, IdentityError> {
        let NewFileDeletion {
            id,
            run,
            kinds,
            reason,
            event,
        } = new;
        let mut tx = self.pool().begin().await.map_err(identity_err)?;
        sqlx::query("SET LOCAL lock_timeout = '5s'")
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        let found = sqlx::query(sql::LOCK_RUN)
            .bind(&run.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(identity_err)?;
        let Some(found) = found else {
            return Ok(FileDeletionRequested::NoSuchRun);
        };
        if !found.get::<bool, _>("ended") {
            return Ok(FileDeletionRequested::RunGoesOn);
        }
        // A statement of its own: it sees what was committed while this one waited for
        // the Run's row.
        let deleting: bool = sqlx::query_scalar(sql::UNFINISHED_OF_RUN)
            .bind(&run.0)
            .fetch_one(&mut *tx)
            .await
            .map_err(identity_err)?;
        if deleting {
            return Ok(FileDeletionRequested::AlreadyDeleting);
        }
        if found.get::<bool, _>("pinned") {
            return Ok(FileDeletionRequested::Pinned);
        }
        sqlx::query(sql::INSERT)
            .bind(id)
            .bind(&run.0)
            .bind(found.get::<Option<String>, _>("tenant_org"))
            .bind(found.get::<Option<String>, _>("tenant_project"))
            .bind(&event.subject)
            .bind(&event.session_hash)
            .bind(&event.confirmation_id)
            .bind(event.at)
            .bind(reason)
            .bind(found.get::<String, _>("status"))
            .bind(found.get::<i64, _>("updated_at"))
            .bind(found.get::<bool, _>("is_deploy_run"))
            .execute(&mut *tx)
            .await
            .map_err(identity_err)?;
        let kinds: Vec<&str> = kinds.iter().map(|k| k.as_str()).collect();
        sqlx::query(
            "INSERT INTO run_file_deletion_kinds (deletion_id, run_id, kind)
             SELECT $1, $2, k FROM unnest($3::text[]) k",
        )
        .bind(id)
        .bind(&run.0)
        .bind(kinds)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        record_change(&mut tx, Some(&ChangeRecord::required((*event).clone())))
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(FileDeletionRequested::Accepted)
    }

    /// Which Runs need stored outputs of `run`, those of `org` by name. `None`:
    /// Postgres cannot tell now, as `depot repair-records` is at work or its rows
    /// are missing.
    pub async fn outputs_needed(
        &self,
        run: &RunId,
        org: &str,
    ) -> Result<Option<NeededOutputs>, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        sqlx::query("SET LOCAL statement_timeout = '5s'")
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let (complete, rows): (bool, serde_json::Value) = sqlx::query_as(sql::BORROWERS)
            .bind(&run.0)
            .bind(NAMED_RUNS as i64 + 1)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        if !complete {
            return Ok(None);
        }
        // The output, the Run that needs it, its number and its Org.
        type Borrower = (String, String, Option<i64>, Option<String>);
        let rows: Vec<Borrower> = serde_json::from_value(rows)
            .map_err(|e| DbError::Other(format!("the borrowers of a Run: {e}")))?;
        let mut by_output: BTreeMap<&str, usize> = BTreeMap::new();
        let mut named: BTreeSet<(Option<i64>, &str)> = BTreeSet::new();
        let mut more = false;
        for (fence, run, number, of) in &rows {
            *by_output.entry(fence).or_default() += 1;
            if of.as_deref() == Some(org) {
                named.insert((*number, run));
            } else {
                more = true;
            }
        }
        more |= named.len() > NAMED_RUNS || by_output.values().any(|n| *n > NAMED_RUNS);
        Ok(Some(NeededOutputs {
            outputs: by_output.len() as u64,
            runs: named
                .into_iter()
                .take(NAMED_RUNS)
                .map(|(number, run)| (RunId(run.to_string()), number))
                .collect(),
            more,
        }))
    }

    /// The unfinished kinds among `kinds` of up to `limit` deletions, the first one
    /// asked for first.
    pub async fn file_deletion_work(
        &self,
        kinds: &[RunFileKind],
        limit: u32,
    ) -> Result<Vec<FileDeletionWork>, DbError> {
        let kinds: Vec<&str> = kinds.iter().map(|k| k.as_str()).collect();
        let rows = sqlx::query(sql::UNFINISHED)
            .bind(i64::from(limit))
            .bind(kinds)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        rows.iter()
            .map(|r| {
                Ok(FileDeletionWork {
                    id: r.get("id"),
                    run: RunId(r.get("run_id")),
                    kind: kind_of(r)?,
                })
            })
            .collect()
    }

    /// A transaction that holds `work`, `None` once it is finished. Meanwhile, and
    /// until it is, the Run cannot go on.
    async fn lock_file_deletion(&self, work: &FileDeletionWork) -> Result<Option<Tx>, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let held = sqlx::query(sql::LOCK_KIND)
            .bind(&work.id)
            .bind(work.kind.as_str())
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        Ok(held.map(|_| tx))
    }

    /// Whether `work` is unfinished. What was listed before a `true` here was stored
    /// by an Attempt that the deletion covers.
    pub async fn file_deletion_goes_on(&self, work: &FileDeletionWork) -> Result<bool, DbError> {
        Ok(self.lock_file_deletion(work).await?.is_some())
    }

    /// Begin the delete of `work`: for logs, every stream and unit of the Run is
    /// marked as pruned, so a late writer is refused, and the index goes.
    ///
    /// Postgres's clock says whether `settle_ms` have gone by since the first time: a
    /// pass can take long, and the next one can be on a server with another clock.
    ///
    /// `None` when it cannot begin yet, or is finished: a unit of the Run may have
    /// forge tokens that are still to be revoked, and they are in its ledger.
    pub async fn begin_file_deletion(
        &self,
        work: &FileDeletionWork,
        settle_ms: i64,
        now: Timestamp,
    ) -> Result<Option<FileDeletionBegun>, DbError> {
        let Some(mut tx) = self.lock_file_deletion(work).await? else {
            return Ok(None);
        };
        let indexed = match work.kind {
            RunFileKind::Logs => {
                let ledger_left: bool = sqlx::query_scalar(sql::LEDGER_LEFT)
                    .bind(&work.run.0)
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db_err)?;
                if ledger_left {
                    return Ok(None);
                }
                delete_log_index(&mut tx, &work.run, now).await?
            }
            RunFileKind::Artifacts => {
                sqlx::query_scalar("SELECT DISTINCT object_key FROM artifacts WHERE run_id = $1")
                    .bind(&work.run.0)
                    .fetch_all(&mut *tx)
                    .await
                    .map_err(db_err)?
            }
            other => {
                return Err(DbError::Other(format!(
                    "the retention pass deletes no {}",
                    other.as_str()
                )))
            }
        };
        let settled: bool = sqlx::query_scalar(sql::BEGIN_KIND)
            .bind(&work.id)
            .bind(work.kind.as_str())
            .bind(settle_ms)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(FileDeletionBegun { indexed, settled }))
    }

    /// The digest of what was removed of `work` until now.
    pub async fn file_deletion_digest(
        &self,
        work: &FileDeletionWork,
    ) -> Result<Option<Vec<u8>>, DbError> {
        sqlx::query_scalar(
            "SELECT digest FROM run_file_deletion_kinds WHERE deletion_id = $1 AND kind = $2",
        )
        .bind(&work.id)
        .bind(work.kind.as_str())
        .fetch_one(self.pool())
        .await
        .map_err(db_err)
    }

    /// Add what a pass removed of `work` to its record. The metadata of the Run's
    /// artifacts at `gone` goes with it.
    pub async fn record_files_removed(
        &self,
        work: &FileDeletionWork,
        removed: Removed<'_>,
        gone: &[String],
        now: Timestamp,
    ) -> Result<(), DbError> {
        let Some(mut tx) = self.lock_file_deletion(work).await? else {
            return Ok(());
        };
        sqlx::query(
            "UPDATE run_file_deletion_kinds
             SET objects = objects + $3, bytes = bytes + $4, digest = COALESCE($5, digest),
                 checked_at = $6
             WHERE deletion_id = $1 AND kind = $2",
        )
        .bind(&work.id)
        .bind(work.kind.as_str())
        .bind(removed.objects as i64)
        .bind(removed.bytes as i64)
        .bind(removed.digest)
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if work.kind == RunFileKind::Artifacts {
            sqlx::query("DELETE FROM artifacts WHERE run_id = $1 AND object_key = ANY($2)")
                .bind(&work.run.0)
                .bind(gone)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
        }
        tx.commit().await.map_err(db_err)
    }

    /// `work` is done: a listing showed that none of its files is left. With the last
    /// kind the deletion is finished, and `event` makes the security event of that
    /// from it, in this transaction. Whether it was the last.
    pub async fn finish_file_deletion(
        &self,
        work: &FileDeletionWork,
        now: Timestamp,
        event: &(dyn Fn(&RunFileDeletion) -> SecurityEvent + Sync),
    ) -> Result<bool, DbError> {
        let Some(mut tx) = self.lock_file_deletion(work).await? else {
            return Ok(false);
        };
        sqlx::query(
            "UPDATE run_file_deletion_kinds
             SET state = 'finished', checked_at = $3, finished_at = $3
             WHERE deletion_id = $1 AND kind = $2",
        )
        .bind(&work.id)
        .bind(work.kind.as_str())
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let last = sqlx::query(
            "UPDATE run_file_deletions d SET finished_at = $2
             WHERE d.id = $1 AND NOT EXISTS (
                 SELECT 1 FROM run_file_deletion_kinds k
                 WHERE k.deletion_id = d.id AND k.state <> 'finished')",
        )
        .bind(&work.id)
        .bind(now.0)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected()
            > 0;
        if last {
            let rows = sqlx::query(sql::OF_RUN)
                .bind(&work.run.0)
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;
            let all = deletions_from_rows(&work.run, rows)?;
            if let Some(done) = all.iter().find(|d| d.id == work.id) {
                record_change(&mut tx, Some(&ChangeRecord::required(event(done))))
                    .await
                    .map_err(db_err)?;
            }
        }
        tx.commit().await.map_err(db_err)?;
        Ok(last)
    }
}
