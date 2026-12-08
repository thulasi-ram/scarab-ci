//! [`DiagnosisStore`] on Postgres (migration 0133): Diagnoses, and the one
//! transaction a Repair is.
//!
//! Every write that reads a Diagnosis's precondition takes the locks in one
//! order, so two of them never wait on each other: the subject's row first
//! (for `repository_recreated`, the `forge_repos` row of `owner/name`), then
//! the Diagnosis rows. Two detections of one subject queue on the subject's
//! row; the partial unique index `diagnoses_one_open` keeps one open row
//! per subject even so.

use async_trait::async_trait;
use scarab_forge::RepoRef;
use sqlx::{Postgres, Row, Transaction};

use scarab_project::repair::{
    ClearedBecause, Diagnosis, DiagnosisFacts, DiagnosisState, DiagnosisStore, Noted, Observation,
    RepairError, RepairHow, RepairRefused, RepositoryRecreated,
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

/// The kind a repository created again is stored under, as the API names
/// it (the facts' serde tag).
const REPOSITORY_RECREATED: &str = "repository_recreated";

/// The subject of a Diagnosis of repository `repo`.
fn repository_subject(repo: &RepoRef) -> String {
    format!("{}/{}", repo.owner, repo.name)
}

/// The kind and subject the facts are stored under: one open Diagnosis per
/// pair.
fn key_of(facts: &DiagnosisFacts) -> (&'static str, String) {
    match facts {
        DiagnosisFacts::RepositoryRecreated(f) => {
            (REPOSITORY_RECREATED, repository_subject(&f.repo()))
        }
    }
}

/// The kind and subject of the Diagnosis an observation is about.
fn observed_key(observation: &Observation) -> (&'static str, String) {
    match observation {
        Observation::RepositoryId { repo, .. } | Observation::RepositoryGone { repo } => {
            (REPOSITORY_RECREATED, repository_subject(repo))
        }
    }
}

/// The binding a `repository_recreated` Diagnosis is about, as it stands.
struct Binding {
    org: String,
    connection_id: String,
    forge_repo_id: Option<i64>,
}

/// Lock and read the `forge_repos` row of `owner/name`: the subject lock.
async fn lock_binding(
    tx: &mut Transaction<'_, Postgres>,
    f: &RepositoryRecreated,
) -> Result<Option<Binding>, RepairError> {
    let row = sqlx::query(
        "SELECT org, connection_id, forge_repo_id FROM forge_repos
         WHERE owner = $1 AND name = $2 FOR UPDATE",
    )
    .bind(&f.owner)
    .bind(&f.name)
    .fetch_optional(&mut **tx)
    .await
    .map_err(err)?;
    Ok(row.map(|r| Binding {
        org: r.get("org"),
        connection_id: r.get("connection_id"),
        forge_repo_id: r.get("forge_repo_id"),
    }))
}

/// Why a `repository_recreated` Diagnosis of `org` no longer holds against
/// `binding`; `None` while it holds.
fn no_longer_holds(
    binding: Option<&Binding>,
    org: &str,
    f: &RepositoryRecreated,
) -> Option<ClearedBecause> {
    let Some(b) = binding else {
        return Some(ClearedBecause::ProjectDisabled);
    };
    if b.org != org || b.connection_id != f.connection_id {
        return Some(ClearedBecause::ProjectMoved);
    }
    (b.forge_repo_id != Some(f.recorded_id as i64)).then_some(ClearedBecause::ConditionGone)
}

/// Lock the subject `facts` is about: the first lock of every write.
async fn lock_subject(
    tx: &mut Transaction<'_, Postgres>,
    facts: &DiagnosisFacts,
) -> Result<Option<Binding>, RepairError> {
    match facts {
        DiagnosisFacts::RepositoryRecreated(f) => lock_binding(tx, f).await,
    }
}

fn judge(binding: Option<&Binding>, d: &Diagnosis) -> Option<ClearedBecause> {
    match &d.facts {
        DiagnosisFacts::RepositoryRecreated(f) => no_longer_holds(binding, &d.org, f),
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

/// Why a Repair of `f` would do harm though its facts hold; `None` when it
/// would not.
async fn blocked(
    tx: &mut Transaction<'_, Postgres>,
    f: &RepositoryRecreated,
    account_id: Option<i64>,
) -> Result<Option<String>, RepairError> {
    // The new id is another Project's repository, renamed on the forge onto
    // this name: it was not created again, and two Projects would be one
    // repository.
    let other = sqlx::query(
        "SELECT r.owner, r.name FROM forge_repos r
         JOIN forge_connections c ON c.id = r.connection_id
         JOIN forge_connections me ON me.id = $1
         WHERE r.forge_repo_id = $2 AND c.kind = me.kind AND c.base_url = me.base_url
           AND NOT (r.owner = $3 AND r.name = $4)
         LIMIT 1",
    )
    .bind(&f.connection_id)
    .bind(f.new_id as i64)
    .bind(&f.owner)
    .bind(&f.name)
    .fetch_optional(&mut **tx)
    .await
    .map_err(err)?;
    if let Some(r) = other {
        let (owner, name): (String, String) = (r.get("owner"), r.get("name"));
        return Ok(Some(format!(
            "repository id {} is the repository of Project {owner}/{name}, renamed on the \
             forge to {}/{}: it was not created again. Rename it back on the forge, or disable \
             {owner}/{name} and enable {}/{} as its own Project",
            f.new_id, f.owner, f.name, f.owner, f.name
        )));
    }
    // A repository owned by another account than the one the connection
    // serves: the org's name may have passed to someone else. Its pushes
    // must not run with the Project's secrets.
    if let (Some(owner), Some(account)) = (f.new_owner_id, account_id) {
        if owner as i64 != account {
            let login = f.new_owner_login.as_deref().unwrap_or("unknown login");
            return Ok(Some(format!(
                "{}/{} on the forge is owned by account {owner} ({login}), not by account \
                 {account}, the one connection `{}` serves. Check who holds the name `{}` on the \
                 forge; disable the Project if it is no longer yours",
                f.owner, f.name, f.connection_id, f.owner
            )));
        }
    }
    Ok(None)
}

#[async_trait]
impl DiagnosisStore for PostgresDb {
    async fn note(&self, facts: &DiagnosisFacts, at: i64) -> Result<Noted, RepairError> {
        let mut tx = self.pool().begin().await.map_err(err)?;
        let binding = lock_subject(&mut tx, facts).await?;
        let org = match (facts, &binding) {
            (DiagnosisFacts::RepositoryRecreated(f), Some(b)) => {
                if b.connection_id != f.connection_id
                    || b.forge_repo_id != Some(f.recorded_id as i64)
                {
                    return Ok(Noted::NotHeld);
                }
                b.org.clone()
            }
            (_, None) => return Ok(Noted::NotHeld),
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
        sqlx::query("SELECT 1 FROM forge_repos WHERE owner = $1 AND name = $2 FOR UPDATE")
            .bind(&repo.owner)
            .bind(&repo.name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(err)?;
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
        .bind(observed_key(observation).0)
        .bind(observed_key(observation).1)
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
            let binding = lock_subject(&mut tx, &seen.facts).await?;
            let Some(d) = lock_diagnosis(&mut tx, &id).await? else {
                continue;
            };
            if d.state != DiagnosisState::Open {
                continue;
            }
            if let Some(why) = judge(binding.as_ref(), &d) {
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
        .bind(REPOSITORY_RECREATED)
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
        // an id, so reading them before the lock is safe.
        let Some(seen) = self.get(id).await? else {
            return Ok(Err(RepairRefused::NotFound));
        };
        let mut tx = self.pool().begin().await.map_err(err)?;
        let binding = lock_subject(&mut tx, &seen.facts).await?;
        let Some(d) = lock_diagnosis(&mut tx, id).await? else {
            return Ok(Err(RepairRefused::NotFound));
        };
        if d.state != DiagnosisState::Open {
            return Ok(Err(RepairRefused::NotOpen(Box::new(d))));
        }
        if let Some(why) = judge(binding.as_ref(), &d) {
            clear(&mut tx, id, why, at).await?;
            tx.commit().await.map_err(err)?;
            return Ok(Err(RepairRefused::NoLongerHolds(why)));
        }
        let DiagnosisFacts::RepositoryRecreated(f) = &d.facts;
        let account_id: Option<i64> =
            sqlx::query_scalar("SELECT account_id FROM forge_connections WHERE id = $1")
                .bind(&f.connection_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(err)?
                .flatten();
        if let Some(why) = blocked(&mut tx, f, account_id).await? {
            return Ok(Err(RepairRefused::Blocked(why)));
        }
        let owner_compared = f.new_owner_id.is_some() && account_id.is_some();
        if !owner_compared && !how.owner_unchecked {
            return Ok(Err(RepairRefused::Blocked(format!(
                "the owner of the new repository {}/{} cannot be compared with the account the \
                 connection serves ({}); nothing was changed",
                f.owner,
                f.name,
                match (f.new_owner_id, account_id) {
                    (None, _) => "the forge did not report the owner",
                    _ => "the connection's account is not known yet",
                }
            ))));
        }
        // Read while a person acted, and owned by the account the connection
        // is known to serve: only then does the new id prove that account
        // for the Forgejo account check (forge_account.rs). The id is marked
        // unproven only when its owner went unchecked: an operator's Repair
        // whose owner matched is no admin read, but nothing about it is in
        // doubt.
        let counts_as_admin_read = how.confirmed_on_forge
            && matches!((f.new_owner_id, account_id), (Some(o), Some(a)) if o as i64 == a);
        let moved = sqlx::query(
            "UPDATE forge_repos SET forge_repo_id = $5, forge_repo_id_by_admin = $6,
                 forge_repo_id_unproven = $7, hook = NULL, hook_moved_at = NULL
             WHERE owner = $1 AND name = $2 AND connection_id = $3 AND forge_repo_id = $4",
        )
        .bind(&f.owner)
        .bind(&f.name)
        .bind(&f.connection_id)
        .bind(f.recorded_id as i64)
        .bind(f.new_id as i64)
        .bind(counts_as_admin_read)
        .bind(!owner_compared)
        .execute(&mut *tx)
        .await
        .map_err(err)?
        .rows_affected();
        if moved != 1 {
            return Err(RepairError(format!(
                "diagnosis {id}: the binding changed under its lock"
            )));
        }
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
        let mut detail = serde_json::json!({
            "diagnosis": id,
            "facts": serde_json::to_value(&d.facts).map_err(|e| RepairError(e.to_string()))?,
            "confirmed_on_forge": how.confirmed_on_forge,
            "counts_as_admin_read": counts_as_admin_read,
            "owner_unchecked": !owner_compared,
        });
        if let (Some(extra), Some(out)) = (event.detail.as_object(), detail.as_object_mut()) {
            for (k, v) in extra {
                out.insert(k.clone(), v.clone());
            }
        }
        event.detail = detail;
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
