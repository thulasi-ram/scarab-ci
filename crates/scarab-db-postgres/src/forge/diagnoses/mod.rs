//! [`DiagnosisStore`] on Postgres (migrations 0133, 0135): Diagnoses, and
//! the one transaction a Repair is.
//!
//! Every write that reads a Diagnosis's precondition takes its locks in one
//! order, the order every other writer of who serves a repository takes
//! them too, so two of them never wait on each other: the Org's advisory
//! lock, then `forge_connections` rows (by id), then the subject's
//! `forge_repos` row, then the Diagnosis rows. A kind takes the part of
//! that order it needs ([`Subject::lock`]): a repository created again only
//! the `forge_repos` row; a move to another connection all of it, so a
//! change to either connection waits for the Repair or is seen by it. Two
//! detections of one subject queue on the subject's row; the partial unique
//! index `diagnoses_one_open` keeps one open row per kind and subject even
//! so.
//!
//! Each kind's precondition, refusals and effect live in its own module.

mod connection_move;
mod recreated;

use async_trait::async_trait;
use scarab_forge::RepoRef;
use sqlx::{Postgres, Row, Transaction};

use scarab_project::repair::{
    ClearedBecause, Diagnosis, DiagnosisFacts, DiagnosisState, DiagnosisStore, Noted, Observation,
    RepairError, RepairHow, RepairRefused,
};

use crate::PostgresDb;

fn err(e: sqlx::Error) -> RepairError {
    RepairError(e.to_string())
}

const COLUMNS: &str = "id, org, facts, state, cleared_because, repaired_by, superseded_by, \
     opened_at, last_seen_at, closed_at";

/// A stored row. A state, reason or facts this binary cannot read is an
/// error, never a default.
fn diagnosis(r: &sqlx::postgres::PgRow) -> Result<Diagnosis, RepairError> {
    let id: String = r.get("id");
    let state: String = r.get("state");
    let facts: serde_json::Value = r.get("facts");
    Ok(Diagnosis {
        facts: serde_json::from_value(facts)
            .map_err(|e| RepairError(format!("diagnosis {id}: facts: {e}")))?,
        state: state
            .parse::<DiagnosisState>()
            .map_err(|e| RepairError(format!("diagnosis {id}: state `{}`", e.0)))?,
        cleared_because: r
            .get::<Option<String>, _>("cleared_because")
            .map(|c| {
                c.parse::<ClearedBecause>()
                    .map_err(|e| RepairError(format!("diagnosis {id}: reason `{}`", e.0)))
            })
            .transpose()?,
        repaired_by: r.get("repaired_by"),
        superseded_by: r.get("superseded_by"),
        org: r.get("org"),
        opened_at: r.get("opened_at"),
        last_seen_at: r.get("last_seen_at"),
        closed_at: r.get("closed_at"),
        id,
    })
}

/// The subject of a Diagnosis about repository `repo`: its `owner/name`,
/// as the binding spells it.
fn repository_subject(repo: &RepoRef) -> String {
    format!("{}/{}", repo.owner, repo.name)
}

/// The kind and subject the facts are stored under: one open Diagnosis per
/// pair.
fn key_of(facts: &DiagnosisFacts) -> (&'static str, String) {
    (facts.kind(), repository_subject(&facts.repo()))
}

/// The binding a Diagnosis is about, as it stands under its row lock.
struct Binding {
    org: String,
    connection_id: String,
    forge_repo_id: Option<i64>,
}

/// Lock and read the `forge_repos` row of `repo`: the subject lock.
async fn lock_binding(
    tx: &mut Transaction<'_, Postgres>,
    repo: &RepoRef,
) -> Result<Option<Binding>, RepairError> {
    let row = sqlx::query(
        "SELECT org, connection_id, forge_repo_id FROM forge_repos
         WHERE owner = $1 AND name = $2 FOR UPDATE",
    )
    .bind(&repo.owner)
    .bind(&repo.name)
    .fetch_optional(&mut **tx)
    .await
    .map_err(err)?;
    Ok(row.map(|r| Binding {
        org: r.get("org"),
        connection_id: r.get("connection_id"),
        forge_repo_id: r.get("forge_repo_id"),
    }))
}

/// What a kind's precondition is read against, locked.
enum Subject {
    Recreated(Option<Binding>),
    Move(Box<connection_move::Locked>),
}

impl Subject {
    /// Take the locks `facts` needs, in the module's order, and read them.
    async fn lock(
        tx: &mut Transaction<'_, Postgres>,
        facts: &DiagnosisFacts,
    ) -> Result<Self, RepairError> {
        Ok(match facts {
            DiagnosisFacts::RepositoryRecreated(f) => {
                Self::Recreated(lock_binding(tx, &f.repo()).await?)
            }
            DiagnosisFacts::ConnectionMove(f) => {
                Self::Move(Box::new(connection_move::lock(tx, f).await?))
            }
        })
    }

    /// The Org the subject is homed in now, when `facts` hold against it
    /// for a new Diagnosis; `None` when they do not ([`Noted::NotHeld`]).
    fn noted_org(&self, facts: &DiagnosisFacts) -> Option<String> {
        match (self, facts) {
            (Self::Recreated(b), DiagnosisFacts::RepositoryRecreated(f)) => {
                recreated::noted_org(b.as_ref(), f)
            }
            (Self::Move(s), DiagnosisFacts::ConnectionMove(f)) => connection_move::noted_org(s, f),
            _ => None,
        }
    }

    /// Why Diagnosis `d` no longer holds against the subject; `None` while
    /// it holds.
    fn judge(&self, d: &Diagnosis) -> Option<ClearedBecause> {
        match (self, &d.facts) {
            (Self::Recreated(b), DiagnosisFacts::RepositoryRecreated(f)) => {
                recreated::no_longer_holds(b.as_ref(), &d.org, f)
            }
            (Self::Move(s), DiagnosisFacts::ConnectionMove(f)) => {
                connection_move::no_longer_holds(s, &d.org, f)
            }
            _ => Some(ClearedBecause::ConditionGone),
        }
    }
}

async fn lock_diagnosis(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
) -> Result<Option<Diagnosis>, RepairError> {
    sqlx::query(&format!(
        "SELECT {COLUMNS} FROM diagnoses WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(err)?
    .as_ref()
    .map(diagnosis)
    .transpose()
}

async fn clear(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    why: ClearedBecause,
    at: i64,
) -> Result<(), RepairError> {
    sqlx::query(
        "UPDATE diagnoses SET state = 'cleared', cleared_because = $2, closed_at = $3
         WHERE id = $1 AND state = 'open'",
    )
    .bind(id)
    .bind(why.to_string())
    .bind(at)
    .execute(&mut **tx)
    .await
    .map_err(err)?;
    Ok(())
}

/// How long a move an org admin asked for stays open unapplied: a day.
const MOVE_OPEN_FOR_MS: i64 = 24 * 60 * 60 * 1000;

#[async_trait]
impl DiagnosisStore for PostgresDb {
    async fn note(&self, facts: &DiagnosisFacts, at: i64) -> Result<Noted, RepairError> {
        let mut tx = self.pool().begin().await.map_err(err)?;
        let subject = Subject::lock(&mut tx, facts).await?;
        let Some(org) = subject.noted_org(facts) else {
            return Ok(Noted::NotHeld);
        };
        let ((kind, subject), fingerprint) = (key_of(facts), facts.fingerprint());
        let open = sqlx::query(
            "SELECT id, fingerprint, org FROM diagnoses
             WHERE kind = $1 AND subject = $2 AND state = 'open' FOR UPDATE",
        )
        .bind(kind)
        .bind(&subject)
        .fetch_optional(&mut *tx)
        .await
        .map_err(err)?;
        if let Some(open) = &open {
            let id: String = open.get("id");
            if open.get::<String, _>("fingerprint") == fingerprint
                && open.get::<String, _>("org") == org
            {
                sqlx::query(
                    "UPDATE diagnoses SET last_seen_at = GREATEST(last_seen_at, $2) WHERE id = $1",
                )
                .bind(&id)
                .bind(at)
                .execute(&mut *tx)
                .await
                .map_err(err)?;
                tx.commit().await.map_err(err)?;
                return Ok(Noted::Seen(id));
            }
        }
        // Another condition of the subject was open: the new one replaces
        // it. The index allows one open row, so it is closed first.
        let replaced: Option<String> = open.as_ref().map(|o| o.get("id"));
        if let Some(old) = &replaced {
            clear(&mut tx, old, ClearedBecause::Superseded, at).await?;
        }
        let id: String = sqlx::query_scalar(
            "INSERT INTO diagnoses (id, kind, org, subject, fingerprint, facts, opened_at,
                                    last_seen_at)
             VALUES ('dg_' || replace(gen_random_uuid()::text, '-', ''), $1, $2, $3, $4, $5,
                     $6, $6)
             RETURNING id",
        )
        .bind(kind)
        .bind(&org)
        .bind(&subject)
        .bind(&fingerprint)
        .bind(serde_json::to_value(facts).map_err(|e| RepairError(e.to_string()))?)
        .bind(at)
        .fetch_one(&mut *tx)
        .await
        .map_err(err)?;
        if let Some(old) = &replaced {
            sqlx::query("UPDATE diagnoses SET superseded_by = $2 WHERE id = $1")
                .bind(old)
                .bind(&id)
                .execute(&mut *tx)
                .await
                .map_err(err)?;
        }
        tx.commit().await.map_err(err)?;
        Ok(Noted::Opened(id))
    }

    async fn observe(
        &self,
        observation: &Observation,
        at: i64,
    ) -> Result<Option<String>, RepairError> {
        let (repo, answered) = match observation {
            Observation::RepositoryId { repo, id } => (repo, Some(*id)),
            Observation::RepositoryGone { repo } => (repo, None),
        };
        let mut tx = self.pool().begin().await.map_err(err)?;
        // The subject lock first, as every other write takes it.
        lock_binding(&mut tx, repo).await?;
        // Cleared only when the forge answered the id the Diagnosis
        // recorded (or no repository): an answer read before the repository
        // was created again must not close the Diagnosis that creation
        // opened.
        let why = match answered {
            Some(_) => ClearedBecause::ConditionGone,
            None => ClearedBecause::RepositoryGone,
        };
        let cleared: Option<String> = sqlx::query_scalar(
            "UPDATE diagnoses SET state = 'cleared', cleared_because = $3, closed_at = $4
             WHERE kind = $1 AND subject = $2 AND state = 'open'
               AND ($5::BIGINT IS NULL OR (facts->>'recorded_id')::BIGINT = $5)
             RETURNING id",
        )
        .bind(recreated::KIND)
        .bind(repository_subject(repo))
        .bind(why.to_string())
        .bind(at)
        .bind(answered.map(|id| id as i64))
        .fetch_optional(&mut *tx)
        .await
        .map_err(err)?;
        tx.commit().await.map_err(err)?;
        Ok(cleared)
    }

    async fn sweep(&self, at: i64) -> Result<Vec<(String, ClearedBecause)>, RepairError> {
        let open: Vec<String> =
            sqlx::query_scalar("SELECT id FROM diagnoses WHERE state = 'open' ORDER BY id")
                .fetch_all(self.pool())
                .await
                .map_err(err)?;
        let mut cleared = Vec::new();
        for id in open {
            let Some(seen) = self.get(&id).await? else {
                continue;
            };
            let mut tx = self.pool().begin().await.map_err(err)?;
            let subject = Subject::lock(&mut tx, &seen.facts).await?;
            let Some(d) = lock_diagnosis(&mut tx, &id).await? else {
                continue;
            };
            if d.state != DiagnosisState::Open {
                continue;
            }
            // A move nobody applied within a day goes: what it checked on
            // the forge is that old.
            let expired = matches!(d.facts, DiagnosisFacts::ConnectionMove(_))
                && d.last_seen_at < at - MOVE_OPEN_FOR_MS;
            let why = subject
                .judge(&d)
                .or(expired.then_some(ClearedBecause::Expired));
            if let Some(why) = why {
                clear(&mut tx, &id, why, at).await?;
                tx.commit().await.map_err(err)?;
                cleared.push((id, why));
            }
        }
        Ok(cleared)
    }

    async fn open_for_repository(&self, repo: &RepoRef) -> Result<Option<Diagnosis>, RepairError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM diagnoses WHERE kind = $1 AND subject = $2 AND state = 'open'"
        ))
        .bind(recreated::KIND)
        .bind(repository_subject(repo))
        .fetch_optional(self.pool())
        .await
        .map_err(err)?
        .as_ref()
        .map(diagnosis)
        .transpose()
    }

    async fn get(&self, id: &str) -> Result<Option<Diagnosis>, RepairError> {
        sqlx::query(&format!("SELECT {COLUMNS} FROM diagnoses WHERE id = $1"))
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(err)?
            .as_ref()
            .map(diagnosis)
            .transpose()
    }

    async fn list(
        &self,
        org: Option<&str>,
        closed_limit: u32,
    ) -> Result<Vec<Diagnosis>, RepairError> {
        let open = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM diagnoses
             WHERE state = 'open' AND ($1::TEXT IS NULL OR org = $1)
             ORDER BY opened_at DESC, id"
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(err)?;
        let closed = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM diagnoses
             WHERE state <> 'open' AND ($1::TEXT IS NULL OR org = $1)
             ORDER BY closed_at DESC, id LIMIT $2"
        ))
        .bind(org)
        .bind(i64::from(closed_limit))
        .fetch_all(self.pool())
        .await
        .map_err(err)?;
        open.iter().chain(closed.iter()).map(diagnosis).collect()
    }

    async fn apply(
        &self,
        id: &str,
        how: &RepairHow,
        event: &scarab_identity::SecurityEvent,
        at: i64,
    ) -> Result<Result<Diagnosis, RepairRefused>, RepairError> {
        // The facts name the subject to lock first; they never change under
        // an id, so reading them before the locks is safe.
        let Some(seen) = self.get(id).await? else {
            return Ok(Err(RepairRefused::NotFound));
        };
        let mut tx = self.pool().begin().await.map_err(err)?;
        let subject = Subject::lock(&mut tx, &seen.facts).await?;
        let Some(d) = lock_diagnosis(&mut tx, id).await? else {
            return Ok(Err(RepairRefused::NotFound));
        };
        if d.state != DiagnosisState::Open {
            return Ok(Err(RepairRefused::NotOpen(Box::new(d))));
        }
        if let Some(why) = subject.judge(&d) {
            clear(&mut tx, id, why, at).await?;
            tx.commit().await.map_err(err)?;
            return Ok(Err(RepairRefused::NoLongerHolds(why)));
        }
        // The kind's refusals and its change to the binding; what it adds
        // to the record.
        let applied = match &d.facts {
            DiagnosisFacts::RepositoryRecreated(f) => recreated::apply(&mut tx, id, f, how).await?,
            DiagnosisFacts::ConnectionMove(f) => {
                connection_move::apply(&mut tx, id, &d.org, f, how).await?
            }
        };
        let detail = match applied {
            Ok(detail) => detail,
            Err(refused) => return Ok(Err(refused)),
        };
        sqlx::query(
            "UPDATE diagnoses SET state = 'repaired', repaired_by = $2, closed_at = $3
             WHERE id = $1",
        )
        .bind(id)
        .bind(&how.by)
        .bind(at)
        .execute(&mut *tx)
        .await
        .map_err(err)?;
        let mut event = event.clone();
        let mut record = serde_json::json!({
            "diagnosis": id,
            "facts": serde_json::to_value(&d.facts).map_err(|e| RepairError(e.to_string()))?,
            "confirmed_on_forge": how.confirmed_on_forge,
        });
        for source in [&detail, &event.detail] {
            if let (Some(extra), Some(out)) = (source.as_object(), record.as_object_mut()) {
                for (k, v) in extra {
                    out.insert(k.clone(), v.clone());
                }
            }
        }
        event.detail = record;
        event.org = Some(d.org.clone());
        crate::step_up::insert_security_event(&mut *tx, &event)
            .await
            .map_err(err)?;
        tx.commit().await.map_err(err)?;
        Ok(Ok(Diagnosis {
            state: DiagnosisState::Repaired,
            repaired_by: Some(how.by.clone()),
            closed_at: Some(at),
            ..d
        }))
    }
}
