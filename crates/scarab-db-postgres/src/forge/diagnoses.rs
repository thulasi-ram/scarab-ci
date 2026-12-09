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
//! Each kind's precondition, refusals and effect have a section below:
//! `repository_recreated` (git-bug 38f1443) and `connection_move` (git-bug
//! ea2fa30).

use async_trait::async_trait;
use scarab_forge::RepoRef;
use sqlx::{Postgres, Row, Transaction};

use scarab_project::repair::{
    ClearedBecause, ConnectionMove, Diagnosis, DiagnosisFacts, DiagnosisState, DiagnosisStore,
    Noted, Observation, RepairError, RepairHow, RepairRefused, RepositoryRecreated,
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

/// What a Diagnosis's precondition is read against: its facts and the
/// rows they name, locked.
enum Subject<'f> {
    Recreated(&'f RepositoryRecreated, Option<Binding>),
    Move(&'f ConnectionMove, Box<MoveLocked>),
}

impl<'f> Subject<'f> {
    /// Take the locks `facts` needs, in the module's order, and read them.
    async fn lock(
        tx: &mut Transaction<'_, Postgres>,
        facts: &'f DiagnosisFacts,
    ) -> Result<Self, RepairError> {
        Ok(match facts {
            DiagnosisFacts::RepositoryRecreated(f) => {
                Self::Recreated(f, lock_binding(tx, &f.repo()).await?)
            }
            DiagnosisFacts::ConnectionMove(f) => Self::Move(f, Box::new(lock_move(tx, f).await?)),
        })
    }

    /// The Org the subject is homed in now, when the facts hold against it
    /// for a new Diagnosis; `None` when they do not ([`Noted::NotHeld`]).
    fn noted_org(&self) -> Option<String> {
        match self {
            Self::Recreated(f, b) => recreated_noted_org(b.as_ref(), f),
            Self::Move(f, s) => move_noted_org(s, f),
        }
    }

    /// Why the Diagnosis of `org`, last seen at `last_seen_at`, no longer
    /// holds at `at`; `None` while it holds.
    fn judge(&self, org: &str, last_seen_at: i64, at: i64) -> Option<ClearedBecause> {
        match self {
            Self::Recreated(f, b) => recreated_no_longer_holds(b.as_ref(), org, f),
            Self::Move(f, s) => move_no_longer_holds(s, org, f, last_seen_at, at),
        }
    }

    /// The kind's refusals and its change to the binding, whose facts hold
    /// under the locks; what the record adds.
    async fn apply(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        id: &str,
        org: &str,
        how: &RepairHow,
    ) -> Result<Result<serde_json::Value, RepairRefused>, RepairError> {
        match self {
            Self::Recreated(f, _) => apply_recreated(tx, id, f, how).await,
            Self::Move(f, _) => apply_move(tx, id, org, f, how).await,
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

// --- repository_recreated: a repository deleted on the forge and created
// again under a Project's name. Its subject lock is the `forge_repos` row
// alone; its Repair makes the new repository the Project.

/// The kind as stored and as the API names it (the facts' serde tag).
const RECREATED: &str = "repository_recreated";

/// The Org a new Diagnosis of `f` is homed in: the binding's, while it is
/// bound through the connection and records the old id.
fn recreated_noted_org(binding: Option<&Binding>, f: &RepositoryRecreated) -> Option<String> {
    let b = binding?;
    (b.connection_id == f.connection_id && b.forge_repo_id == Some(f.recorded_id as i64))
        .then(|| b.org.clone())
}

/// Why a `repository_recreated` Diagnosis of `org` no longer holds against
/// `binding`; `None` while it holds.
fn recreated_no_longer_holds(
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

/// Why a Repair of `f` would do harm though its facts hold; `None` when it
/// would not.
async fn recreated_blocked(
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

/// The Repair of `f`, whose facts hold under the locks: refused with
/// nothing written, or the binding records the new id. The answer is what
/// the record adds.
async fn apply_recreated(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    f: &RepositoryRecreated,
    how: &RepairHow,
) -> Result<Result<serde_json::Value, RepairRefused>, RepairError> {
    let account_id: Option<i64> =
        sqlx::query_scalar("SELECT account_id FROM forge_connections WHERE id = $1")
            .bind(&f.connection_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(err)?
            .flatten();
    if let Some(why) = recreated_blocked(tx, f, account_id).await? {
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
    // is known to serve: only then does the new id prove that account for
    // the Forgejo account check (forge_account.rs). The id is marked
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
    .execute(&mut **tx)
    .await
    .map_err(err)?
    .rows_affected();
    if moved != 1 {
        return Err(RepairError(format!(
            "diagnosis {id}: the binding changed under its lock"
        )));
    }
    Ok(Ok(serde_json::json!({
        "counts_as_admin_read": counts_as_admin_read,
        "owner_unchecked": !owner_compared,
    })))
}

// --- connection_move: a Project's move to another connection of its Org on
// the same forge and account.
//
// Its subject lock is the whole of the module's order: the Org's advisory
// lock (the one a bind and an assign take), both connections' rows `FOR
// SHARE`, then the `forge_repos` row. So a change to either connection
// (its Org, account, App or installation, or its removal) waits for the
// Repair, or the Repair waits for it and then sees it. Every fact is
// checked against rows this transaction holds, so nothing read before it
// (the forge, the admin's screen) can be stale at the write.

/// A connection as a move reads it, under its row lock.
struct MoveConnection {
    id: String,
    org: Option<String>,
    kind: String,
    base_url: String,
    account_id: Option<i64>,
    installation_id: Option<i64>,
    github_app_id: Option<i64>,
}

/// What a move's facts are checked against.
struct MoveLocked {
    binding: Option<Binding>,
    from: Option<MoveConnection>,
    to: Option<MoveConnection>,
}

/// Take a move's locks in the module's order and read them.
async fn lock_move(
    tx: &mut Transaction<'_, Postgres>,
    f: &ConnectionMove,
) -> Result<MoveLocked, RepairError> {
    // Every binding's Org is its owner (the mapping every bind uses), and a
    // bind or an assign of a connection to that Org holds this lock.
    super::connections::lock_org(tx, &f.owner)
        .await
        .map_err(|e| RepairError(e.to_string()))?;
    let rows = sqlx::query(
        "SELECT id, org, kind, base_url, account_id, installation_id, github_app_id
         FROM forge_connections WHERE id = ANY($1) ORDER BY id FOR SHARE",
    )
    .bind(vec![
        f.from_connection_id.clone(),
        f.to_connection_id.clone(),
    ])
    .fetch_all(&mut **tx)
    .await
    .map_err(err)?;
    let mut conns: Vec<MoveConnection> = rows
        .into_iter()
        .map(|r| MoveConnection {
            id: r.get("id"),
            org: r.get("org"),
            kind: r.get("kind"),
            base_url: r.get("base_url"),
            account_id: r.get("account_id"),
            installation_id: r.get("installation_id"),
            github_app_id: r.get("github_app_id"),
        })
        .collect();
    let mut take = |id: &str| {
        conns
            .iter()
            .position(|c| c.id == id)
            .map(|i| conns.remove(i))
    };
    let from = take(&f.from_connection_id);
    let to = take(&f.to_connection_id);
    Ok(MoveLocked {
        binding: lock_binding(tx, &f.repo()).await?,
        from,
        to,
    })
}

/// How long a move an org admin asked for stays open unapplied: a day.
const MOVE_OPEN_FOR_MS: i64 = 24 * 60 * 60 * 1000;

/// Why the move `f` of Org `org`, last seen at `last_seen_at`, no longer
/// holds at `at`; `None` while it does. A move nobody applied within a day
/// is expired: what it checked on the forge is that old.
fn move_no_longer_holds(
    s: &MoveLocked,
    org: &str,
    f: &ConnectionMove,
    last_seen_at: i64,
    at: i64,
) -> Option<ClearedBecause> {
    let Some(b) = &s.binding else {
        return Some(ClearedBecause::ProjectDisabled);
    };
    // The Org's lock was taken by the owner's name: a binding homed in
    // another Org than its owner is not one a move holds the right lock for.
    if b.org != org || b.org != f.owner || b.connection_id != f.from_connection_id {
        return Some(ClearedBecause::ProjectMoved);
    }
    if b.forge_repo_id != Some(f.forge_repo_id as i64) {
        return Some(ClearedBecause::ConditionGone);
    }
    let (Some(from), Some(to)) = (&s.from, &s.to) else {
        return Some(ClearedBecause::ConditionGone);
    };
    let serves = |c: &MoveConnection| {
        c.org.as_deref() == Some(org) && c.account_id == Some(f.account_id as i64)
    };
    let same_forge = from.kind == to.kind
        && from.base_url.trim_end_matches('/') == to.base_url.trim_end_matches('/');
    let same_target = to.github_app_id == f.to_github_app_id.map(|a| a as i64)
        && to.installation_id == f.to_installation_id.map(|i| i as i64);
    if !(serves(from) && serves(to) && same_forge && same_target) {
        return Some(ClearedBecause::ConditionGone);
    }
    (last_seen_at < at - MOVE_OPEN_FOR_MS).then_some(ClearedBecause::Expired)
}

/// The Org a new move Diagnosis of `f` is homed in: the binding's, while
/// the move holds. A move being noted is seen now, so it is not expired.
fn move_noted_org(s: &MoveLocked, f: &ConnectionMove) -> Option<String> {
    let org = s.binding.as_ref()?.org.clone();
    move_no_longer_holds(s, &org, f, 0, 0)
        .is_none()
        .then_some(org)
}

/// Why the move would do harm though its facts hold; `None` when it would
/// not.
async fn move_blocked(
    tx: &mut Transaction<'_, Postgres>,
    org: &str,
    f: &ConnectionMove,
) -> Result<Option<String>, RepairError> {
    // The name answers another repository than the one the Project
    // records: moving would carry that open question to the new connection
    // and lose its record. It is repaired (or cleared) first.
    let recreated: Option<String> = sqlx::query_scalar(
        "SELECT id FROM diagnoses WHERE kind = $1 AND subject = $2 AND state = 'open'",
    )
    .bind(RECREATED)
    .bind(repository_subject(&f.repo()))
    .fetch_optional(&mut **tx)
    .await
    .map_err(err)?;
    if let Some(id) = recreated {
        return Ok(Some(format!(
            "{}/{} has an open Diagnosis of a repository created again on the forge ({id}): \
             repair it or let it clear first, then ask for the move again",
            f.owner, f.name
        )));
    }
    // The target's registered App: the Org's own, with a webhook GitHub
    // confirmed. Read without a lock, after the connection rows, as a
    // registration's writers expect.
    if let Some(app) = f.to_github_app_id {
        let row = sqlx::query("SELECT org, hook_confirmed FROM github_apps WHERE app_id = $1")
            .bind(app as i64)
            .fetch_optional(&mut **tx)
            .await
            .map_err(err)?;
        let why = match row {
            None => Some(format!("GitHub App {app} is not registered on this server")),
            Some(r) if r.get::<String, _>("org") != org => Some(format!(
                "GitHub App {app} is registered for another Org; connection `{}` cannot serve \
                 `{org}`'s Projects",
                f.to_connection_id
            )),
            Some(r) if !r.get::<bool, _>("hook_confirmed") => Some(format!(
                "GitHub has not confirmed the webhook of App {app}: its deliveries would not \
                 verify. Rotate the App's webhook secret in Settings > GitHub Apps, then ask \
                 for the move again"
            )),
            Some(_) => None,
        };
        if why.is_some() {
            return Ok(why);
        }
    }
    Ok(None)
}

/// The move `f` of Org `org`, whose facts hold under the locks: refused
/// with nothing written, or the binding is bound through the target
/// connection, keeping its repository id. The answer is what the record
/// adds.
async fn apply_move(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    org: &str,
    f: &ConnectionMove,
    how: &RepairHow,
) -> Result<Result<serde_json::Value, RepairRefused>, RepairError> {
    if let Some(why) = move_blocked(tx, org, f).await? {
        return Ok(Err(RepairRefused::Blocked(why)));
    }
    let changed = |n: u64| {
        (n == 1).then_some(()).ok_or_else(|| {
            RepairError(format!(
                "diagnosis {id}: the binding changed under its lock"
            ))
        })
    };
    // The 0131 trigger clears what the binding recorded of the connection
    // it leaves (its hook, its id and their marks) ...
    changed(
        sqlx::query(
            "UPDATE forge_repos SET connection_id = $4, unreachable_since = NULL
             WHERE owner = $1 AND name = $2 AND connection_id = $3 AND forge_repo_id = $5",
        )
        .bind(&f.owner)
        .bind(&f.name)
        .bind(&f.from_connection_id)
        .bind(&f.to_connection_id)
        .bind(f.forge_repo_id as i64)
        .execute(&mut **tx)
        .await
        .map_err(err)?
        .rows_affected(),
    )?;
    // ... and the binding records it again: the same repository, read
    // through the new connection. Its owner is the account both connections
    // serve, compared under the locks, so the id is not unproven. A move the
    // forge did not confirm marks the reach unproven instead, until a proof
    // through the new connection clears it.
    changed(
        sqlx::query(
            "UPDATE forge_repos SET forge_repo_id = $4, forge_repo_id_by_admin = $5,
                 forge_repo_id_unproven = false, hook = $6, hook_moved_at = NULL,
                 reach_unproven_from = $7
             WHERE owner = $1 AND name = $2 AND connection_id = $3 AND forge_repo_id IS NULL",
        )
        .bind(&f.owner)
        .bind(&f.name)
        .bind(&f.to_connection_id)
        .bind(f.forge_repo_id as i64)
        .bind(how.confirmed_on_forge)
        .bind(
            how.hook_ready
                .then_some(scarab_forge::RepoHook::Own.as_str()),
        )
        .bind((!how.confirmed_on_forge).then(|| f.from_connection_id.clone()))
        .execute(&mut **tx)
        .await
        .map_err(err)?
        .rows_affected(),
    )?;
    Ok(Ok(serde_json::json!({
        "counts_as_admin_read": how.confirmed_on_forge,
        "owner_unchecked": false,
        "reach_unproven": !how.confirmed_on_forge,
        "hook_ready": how.hook_ready,
    })))
}

#[async_trait]
impl DiagnosisStore for PostgresDb {
    async fn note(&self, facts: &DiagnosisFacts, at: i64) -> Result<Noted, RepairError> {
        let mut tx = self.pool().begin().await.map_err(err)?;
        let subject = Subject::lock(&mut tx, facts).await?;
        let Some(org) = subject.noted_org() else {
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
        .bind(RECREATED)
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
            if let Some(why) = subject.judge(&d.org, d.last_seen_at, at) {
                clear(&mut tx, &id, why, at).await?;
                tx.commit().await.map_err(err)?;
                cleared.push((id, why));
            }
        }
        Ok(cleared)
    }

    async fn open_recreated_for(&self, repo: &RepoRef) -> Result<Option<Diagnosis>, RepairError> {
        sqlx::query(&format!(
            "SELECT {COLUMNS} FROM diagnoses WHERE kind = $1 AND subject = $2 AND state = 'open'"
        ))
        .bind(RECREATED)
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
        if let Some(why) = subject.judge(&d.org, d.last_seen_at, at) {
            clear(&mut tx, id, why, at).await?;
            tx.commit().await.map_err(err)?;
            return Ok(Err(RepairRefused::NoLongerHolds(why)));
        }
        let applied = subject.apply(&mut tx, id, &d.org, how).await?;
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
        crate::identity::step_up::insert_security_event(&mut *tx, &event)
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
