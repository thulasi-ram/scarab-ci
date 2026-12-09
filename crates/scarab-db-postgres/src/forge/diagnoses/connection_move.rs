//! `connection_move`: a Project's move to another connection of its Org on
//! the same forge and account (git-bug ea2fa30).
//!
//! Its subject lock is the whole of the module's order: the Org's advisory
//! lock (the one a bind and an assign take), both connections' rows `FOR
//! SHARE`, then the `forge_repos` row. So a change to either connection
//! (its Org, account, App or installation, or its removal) waits for the
//! Repair, or the Repair waits for it and then sees it. Every fact is
//! checked against rows this transaction holds, so nothing read before it
//! (the forge, the admin's screen) can be stale at the write.

use sqlx::{Postgres, Row, Transaction};

use scarab_project::repair::{
    ClearedBecause, ConnectionMove, RepairError, RepairHow, RepairRefused,
};

use super::{err, lock_binding, Binding};

/// A connection as a move reads it, under its row lock.
pub(super) struct Connection {
    id: String,
    org: Option<String>,
    kind: String,
    base_url: String,
    account_id: Option<i64>,
    installation_id: Option<i64>,
    github_app_id: Option<i64>,
}

/// What a move's facts are checked against.
pub(super) struct Locked {
    binding: Option<Binding>,
    from: Option<Connection>,
    to: Option<Connection>,
}

/// Take a move's locks in the module's order and read them.
pub(super) async fn lock(
    tx: &mut Transaction<'_, Postgres>,
    f: &ConnectionMove,
) -> Result<Locked, RepairError> {
    // Every binding's Org is its owner (the mapping every bind uses), and a
    // bind or an assign of a connection to that Org holds this lock.
    super::super::connections::lock_org(tx, &f.owner)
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
    let mut conns: Vec<Connection> = rows
        .into_iter()
        .map(|r| Connection {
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
    Ok(Locked {
        binding: lock_binding(tx, &f.repo()).await?,
        from,
        to,
    })
}

/// Why the move `f` of Org `org` no longer holds; `None` while it does.
pub(super) fn no_longer_holds(s: &Locked, org: &str, f: &ConnectionMove) -> Option<ClearedBecause> {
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
    let serves =
        |c: &Connection| c.org.as_deref() == Some(org) && c.account_id == Some(f.account_id as i64);
    let same_forge = from.kind == to.kind
        && from.base_url.trim_end_matches('/') == to.base_url.trim_end_matches('/');
    let same_target = to.github_app_id == f.to_github_app_id.map(|a| a as i64)
        && to.installation_id == f.to_installation_id.map(|i| i as i64);
    (!(serves(from) && serves(to) && same_forge && same_target))
        .then_some(ClearedBecause::ConditionGone)
}

/// The Org a new move Diagnosis of `f` is homed in: the binding's, while
/// the move holds.
pub(super) fn noted_org(s: &Locked, f: &ConnectionMove) -> Option<String> {
    let org = s.binding.as_ref()?.org.clone();
    no_longer_holds(s, &org, f).is_none().then_some(org)
}

/// Why the move would do harm though its facts hold; `None` when it would
/// not.
async fn blocked(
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
    .bind(super::recreated::KIND)
    .bind(super::repository_subject(&f.repo()))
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
pub(super) async fn apply(
    tx: &mut Transaction<'_, Postgres>,
    id: &str,
    org: &str,
    f: &ConnectionMove,
    how: &RepairHow,
) -> Result<Result<serde_json::Value, RepairRefused>, RepairError> {
    if let Some(why) = blocked(tx, org, f).await? {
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
