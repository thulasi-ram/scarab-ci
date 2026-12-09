//! `repository_recreated`: a repository deleted on the forge and created
//! again under a Project's name (git-bug 38f1443). Its subject lock is the
//! `forge_repos` row alone; its Repair makes the new repository the
//! Project.

use sqlx::{Postgres, Row, Transaction};

use scarab_project::repair::{
    ClearedBecause, RepairError, RepairHow, RepairRefused, RepositoryRecreated,
};

use super::{err, Binding};

/// The kind as stored and as the API names it (the facts' serde tag).
pub(super) const KIND: &str = "repository_recreated";

/// The Org a new Diagnosis of `f` is homed in: the binding's, while it is
/// bound through the connection and records the old id.
pub(super) fn noted_org(binding: Option<&Binding>, f: &RepositoryRecreated) -> Option<String> {
    let b = binding?;
    (b.connection_id == f.connection_id && b.forge_repo_id == Some(f.recorded_id as i64))
        .then(|| b.org.clone())
}

/// Why a `repository_recreated` Diagnosis of `org` no longer holds against
/// `binding`; `None` while it holds.
pub(super) fn no_longer_holds(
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

/// The Repair of `f`, whose facts hold under the locks: refused with
/// nothing written, or the binding records the new id. The answer is what
/// the record adds.
pub(super) async fn apply(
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
    if let Some(why) = blocked(tx, f, account_id).await? {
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
