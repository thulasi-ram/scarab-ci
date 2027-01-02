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

/// An object that a listing of the bucket found.
#[derive(Debug, Clone, Copy)]
pub struct Found<'a> {
    pub key: &'a str,
    pub bytes: u64,
}

/// What the record keeps of a Run whose files are deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeletionFacts {
    pub status: RunStatus,
    /// When it ended, when it has.
    pub updated_at: Timestamp,
    pub approved_gate: bool,
    pub deploy_run: bool,
    /// What goes with its outputs: the Caches with what it saved, the files uploaded for
    /// it, and the secrets typed for it.
    pub caches: u64,
    pub uploaded_files: u64,
    pub secret_inputs: u64,
}

/// A Run that needs a stored output of another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NeedingRun {
    /// Its number in its repository.
    pub number: Option<i64>,
    pub project: String,
    pub id: RunId,
}

/// The stored outputs of a Run that other Runs need.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NeededOutputs {
    /// How many outputs of its Steps.
    pub outputs: u64,
    /// How many of the files it was given.
    pub files: u64,
    /// Up to 5 of those Runs. Only Runs of the Org that asks.
    pub runs: Vec<NeedingRun>,
    /// There are, or may be, more.
    pub more: bool,
    /// When the Runs read here ended, each with its retention profile. `None`: one of
    /// them has not ended or is pinned.
    pub ended: Option<Vec<(Option<String>, i64)>>,
    /// How many of its outputs have files that an earlier Run had stored. Those files
    /// stay there.
    pub from_others: u64,
}

impl NeededOutputs {
    pub fn any(&self) -> bool {
        self.outputs + self.files > 0
    }
}

/// What the Depot still has of a Run's outputs, or of the files it was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputsLeft {
    /// The keys of its drains.
    pub fences: Vec<String>,
    /// How long ago the last listing was taken.
    pub listed_ms_ago: Option<i64>,
    /// How many objects were found until now.
    pub objects: u64,
    /// The Depot has a row of a pack or a record.
    pub stored: bool,
    /// How long ago the Run ended, by Postgres's clock.
    pub ended_ms_ago: i64,
}

/// A finished deletion of artifacts whose place in the bucket is due for one more
/// look.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtifactRecheck {
    pub id: String,
    pub run: RunId,
}

/// How long after a deletion is finished that look is.
const RECHECK_AFTER_MS: i64 = 60 * 60 * 1000;

/// The most Runs a [`NeededOutputs`] names.
const NAMED_RUNS: usize = 5;

/// From now on no other Run comes to need the stored outputs of `run`, and none starts
/// from a Cache it saved.
async fn close_outputs(tx: &mut Tx, run: &RunId) -> Result<(), sqlx::Error> {
    sqlx::query(sql::CLOSE_PACKS)
        .bind(&run.0)
        .bind(sql::CLOSED_TO_BORROWERS)
        .execute(&mut **tx)
        .await?;
    sqlx::query(sql::FORGET_CACHES)
        .bind(&run.0)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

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
                run_status: run_status_from_str(r.get("run_status"))?,
                run_ended_at: Timestamp(r.get("run_ended_at")),
                approved_gate: r.get("approved_gate"),
                deploy_run: r.get("deploy_run"),
                late_objects: r.get::<i64, _>("late_objects") as u64,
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
        .bind(&kinds)
        .execute(&mut *tx)
        .await
        .map_err(identity_err)?;
        if kinds.contains(&RunFileKind::Outputs.as_str()) {
            close_outputs(&mut tx, run).await.map_err(identity_err)?;
        }
        record_change(&mut tx, Some(&ChangeRecord::required((*event).clone())))
            .await
            .map_err(identity_err)?;
        tx.commit().await.map_err(identity_err)?;
        Ok(FileDeletionRequested::Accepted)
    }

    /// What the record would say of `run`, and the Caches that would go. `None`: no
    /// such Run.
    pub async fn file_deletion_facts(&self, run: &RunId) -> Result<Option<DeletionFacts>, DbError> {
        let row = sqlx::query(sql::FACTS)
            .bind(&run.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        row.map(|r| {
            Ok(DeletionFacts {
                status: run_status_from_str(r.get("status"))?,
                updated_at: Timestamp(r.get("updated_at")),
                approved_gate: r.get("approved_gate"),
                deploy_run: r.get("is_deploy_run"),
                caches: r.get::<i64, _>("caches") as u64,
                uploaded_files: r.get::<i64, _>("uploaded_files") as u64,
                secret_inputs: r.get::<i64, _>("secret_inputs") as u64,
            })
        })
        .transpose()
    }

    /// Which Runs need stored outputs of `run`, those of `org` by name, and when
    /// those ended. `None`: Postgres cannot tell now, as `depot
    /// repair-records` is at work or its rows are missing.
    pub async fn outputs_needed(
        &self,
        run: &RunId,
        org: &str,
    ) -> Result<Option<NeededOutputs>, DbError> {
        // The output, the Run that needs it, its number, its Org and repository, its
        // retention profile, and when it ended: `None` when it has not, or is pinned.
        type Borrower = (
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
            Option<i64>,
        );
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        sqlx::query("SET LOCAL statement_timeout = '5s'")
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let row = sqlx::query(sql::BORROWERS)
            .bind(&run.0)
            .bind(NAMED_RUNS as i64 + 1)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        if !row.get::<bool, _>("complete") {
            return Ok(None);
        }
        let borrowers: Vec<Borrower> = serde_json::from_value(row.get("borrowers"))
            .map_err(|e| DbError::Other(format!("the borrowers of a Run: {e}")))?;
        let mut of_output: BTreeMap<&str, usize> = BTreeMap::new();
        let mut named: BTreeSet<(Option<i64>, &str, &str)> = BTreeSet::new();
        let mut more = false;
        for (output, run, number, of, project, ..) in &borrowers {
            *of_output.entry(output).or_default() += 1;
            match project {
                Some(project) if of.as_deref() == Some(org) => {
                    named.insert((*number, project, run));
                }
                _ => more = true,
            }
        }
        more |= named.len() > NAMED_RUNS || of_output.values().any(|n| *n > NAMED_RUNS);
        let ended = |(.., profile, at): &Borrower| Some((profile.clone(), (*at)?));
        Ok(Some(NeededOutputs {
            outputs: row.get::<i64, _>("outputs") as u64,
            files: row.get::<i64, _>("files") as u64,
            ended: borrowers.iter().map(ended).collect(),
            from_others: row.get::<i64, _>("from_others") as u64,
            runs: named
                .into_iter()
                .take(NAMED_RUNS)
                .map(|(number, project, run)| NeedingRun {
                    number,
                    project: project.into(),
                    id: RunId(run.into()),
                })
                .collect(),
            more,
        }))
    }

    /// The unfinished kinds among `kinds` of up to `limit` deletions, the one looked
    /// at longest ago first.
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

    /// Count what a listing `found` of `work`, each object once however often it is
    /// found. Whether `work` is unfinished: then what was listed before this was stored
    /// by an Attempt that the deletion covers, and may be deleted.
    pub async fn note_files_found(
        &self,
        work: &FileDeletionWork,
        found: &[Found<'_>],
        now: Timestamp,
    ) -> Result<bool, DbError> {
        let Some(mut tx) = self.lock_file_deletion(work).await? else {
            return Ok(false);
        };
        let (keys, bytes): (Vec<&str>, Vec<i64>) =
            found.iter().map(|f| (f.key, f.bytes as i64)).unzip();
        sqlx::query(sql::NOTE_FOUND)
            .bind(&work.id)
            .bind(work.kind.as_str())
            .bind(keys)
            .bind(bytes)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query(sql::COUNT_FOUND)
            .bind(&work.id)
            .bind(work.kind.as_str())
            .bind(now.0)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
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
                    "no list of the {} of a Run",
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

    /// Forget the metadata of the artifacts of `run` at `keys`, which are deleted.
    pub async fn forget_artifacts(&self, run: &RunId, keys: &[String]) -> Result<(), DbError> {
        sqlx::query("DELETE FROM artifacts WHERE run_id = $1 AND object_key = ANY($2)")
            .bind(&run.0)
            .bind(keys)
            .execute(self.pool())
            .await
            .map(|_| ())
            .map_err(db_err)
    }

    /// What the Depot has left of `work`, which is about outputs or uploaded files.
    /// `known` are the drains the Run can have made, besides those with a record.
    /// `None`: it is finished.
    pub async fn outputs_left(
        &self,
        work: &FileDeletionWork,
        known: &[String],
    ) -> Result<Option<OutputsLeft>, DbError> {
        let Some(mut tx) = self.lock_file_deletion(work).await? else {
            return Ok(None);
        };
        // A record or a Cache can have come after the request, from a Step that ended
        // with the Run.
        close_outputs(&mut tx, &work.run).await.map_err(db_err)?;
        let row = sqlx::query(sql::OUTPUTS_LEFT)
            .bind(&work.run.0)
            .bind(work.kind == RunFileKind::UploadedFiles)
            .bind(known)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
        let (listed_ms_ago, objects): (Option<i64>, i64) = sqlx::query_as(
            "SELECT (extract(epoch FROM clock_timestamp()) * 1000)::bigint - listed_at, objects
             FROM run_file_deletion_kinds
             WHERE deletion_id = $1 AND kind = $2",
        )
        .bind(&work.id)
        .bind(work.kind.as_str())
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(OutputsLeft {
            fences: row.get("fences"),
            listed_ms_ago,
            objects: objects as u64,
            stored: row.get("stored"),
            ended_ms_ago: row.get("ended_ms_ago"),
        }))
    }

    /// Write down what of `work` other Runs need at `now`.
    pub async fn note_files_kept(
        &self,
        work: &FileDeletionWork,
        needed: &NeededOutputs,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let kept = match work.kind {
            RunFileKind::UploadedFiles => needed.files,
            _ => needed.outputs,
        };
        let runs = needed.runs.iter().filter(|_| kept > 0);
        let runs: Vec<&str> = runs.map(|run| run.id.0.as_str()).collect();
        sqlx::query(
            "UPDATE run_file_deletion_kinds SET kept = $3, needed_by = $4, checked_at = $5
             WHERE deletion_id = $1 AND kind = $2 AND finished_at IS NULL",
        )
        .bind(&work.id)
        .bind(work.kind.as_str())
        .bind(kept as i64)
        .bind(runs)
        .bind(now.0)
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(db_err)
    }

    /// The keys at which the files that `run` was given were staged, before it took
    /// its own copy. Not those of a Run whose creation failed: another Run may claim
    /// them.
    pub async fn staged_uploads(&self, run: &RunId) -> Result<Vec<String>, DbError> {
        sqlx::query_scalar(
            "SELECT object_key FROM uploads u WHERE claimed_by_run = $1
               AND EXISTS (SELECT 1 FROM run_file_inputs i
                           WHERE i.run_id = $1 AND i.upload_id = u.id)",
        )
        .bind(&run.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)
    }

    /// Delete the secrets typed for the Run of `work`. What people see in their place
    /// stays. The Run has ended, so nothing opens one any more.
    pub async fn delete_secret_inputs(
        &self,
        work: &FileDeletionWork,
        now: Timestamp,
    ) -> Result<(), DbError> {
        let Some(mut tx) = self.lock_file_deletion(work).await? else {
            return Ok(());
        };
        let gone: Vec<(String, i64)> = sqlx::query_as(
            "WITH typed AS (
                 SELECT name, octet_length(sealed)::bigint AS bytes FROM run_secret_inputs
                 WHERE run_id = $1 AND sealed IS NOT NULL FOR UPDATE)
             UPDATE run_secret_inputs s SET sealed = NULL
             FROM typed WHERE s.run_id = $1 AND s.name = typed.name
             RETURNING typed.name, typed.bytes",
        )
        .bind(&work.run.0)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let (names, bytes): (Vec<String>, Vec<i64>) = gone.into_iter().unzip();
        sqlx::query(sql::NOTE_FOUND)
            .bind(&work.id)
            .bind(work.kind.as_str())
            .bind(names)
            .bind(bytes)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query(sql::COUNT_FOUND)
            .bind(&work.id)
            .bind(work.kind.as_str())
            .bind(now.0)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    /// Up to `limit` finished deletions of artifacts that are due for one more look.
    pub async fn artifact_rechecks(&self, limit: u32) -> Result<Vec<ArtifactRecheck>, DbError> {
        let rows: Vec<(String, String)> = sqlx::query_as(
            "SELECT deletion_id, run_id FROM run_file_deletion_rechecks
             WHERE checked_at IS NULL
               AND due_at <= (extract(epoch FROM clock_timestamp()) * 1000)::bigint
             ORDER BY due_at LIMIT $1",
        )
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        let due = rows.into_iter().map(|(id, run)| ArtifactRecheck {
            id,
            run: RunId(run),
        });
        Ok(due.collect())
    }

    /// The look of `recheck` is over: it found and deleted `objects` of `bytes`.
    pub async fn artifacts_rechecked(
        &self,
        recheck: &ArtifactRecheck,
        objects: u64,
        bytes: u64,
        now: Timestamp,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE run_file_deletion_rechecks SET checked_at = $2, objects = $3, bytes = $4
             WHERE deletion_id = $1 AND checked_at IS NULL",
        )
        .bind(&recheck.id)
        .bind(now.0)
        .bind(objects as i64)
        .bind(bytes as i64)
        .execute(self.pool())
        .await
        .map(|_| ())
        .map_err(db_err)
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
        if work.kind == RunFileKind::Outputs {
            for statement in sql::FORGET_ROOTS {
                sqlx::query(statement)
                    .bind(&work.run.0)
                    .execute(&mut *tx)
                    .await
                    .map_err(db_err)?;
            }
        }
        sqlx::query(sql::FINISH_KIND)
            .bind(&work.id)
            .bind(work.kind.as_str())
            .bind(now.0)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query("DELETE FROM run_file_deletion_objects WHERE deletion_id = $1 AND kind = $2")
            .bind(&work.id)
            .bind(work.kind.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        if work.kind == RunFileKind::Artifacts {
            sqlx::query(
                "INSERT INTO run_file_deletion_rechecks (deletion_id, run_id, due_at)
                 VALUES ($1, $2, (extract(epoch FROM clock_timestamp()) * 1000)::bigint + $3)",
            )
            .bind(&work.id)
            .bind(&work.run.0)
            .bind(RECHECK_AFTER_MS)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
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
