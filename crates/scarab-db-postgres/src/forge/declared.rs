//! The `DeclaredConnectionStore`: the `connections:` block, compared with
//! the registry and written in one transaction (git-bug 1231d53).

use std::collections::{BTreeMap, BTreeSet};

use async_trait::async_trait;
use scarab_forge::{
    DeclaredApplied, DeclaredConnection, DeclaredConnectionStore, DeclaredPlan, NotApplied,
    RegisteredConnection, RegistryError, RepoRef, WebhookSecretStore,
};
use sqlx::Row;

use super::connections::{bind_repo, connection_from_row, put_connection};
use crate::{reg_err, PostgresDb};

type Tx<'t> = sqlx::Transaction<'t, sqlx::Postgres>;

/// The rows a block is compared with. With `lock`, they are locked: a bind
/// to one of them, or an assign of it, waits for `tx` or is read here.
async fn registered(
    tx: &mut Tx<'_>,
    declared: &[DeclaredConnection],
    lock: bool,
) -> Result<Vec<RegisteredConnection>, RegistryError> {
    let ids: Vec<&str> = declared.iter().map(|d| d.id.as_str()).collect();
    let rows = sqlx::query(&format!(
        "SELECT id, kind, base_url, credential_ref, org, installation_id, account_id,
                account_login, owned_by_config
         FROM forge_connections WHERE owned_by_config OR id = ANY($1) ORDER BY id {}",
        if lock { "FOR UPDATE" } else { "" }
    ))
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(reg_err)?;
    // A second statement: under the locks it sees every bind that finished.
    let mut bound: BTreeMap<String, Vec<(RepoRef, String)>> = BTreeMap::new();
    for r in sqlx::query(
        "SELECT connection_id, owner, name, org FROM forge_repos
         WHERE connection_id = ANY($1) ORDER BY owner, name",
    )
    .bind(&ids)
    .fetch_all(&mut **tx)
    .await
    .map_err(reg_err)?
    {
        let repo = RepoRef {
            owner: r.get("owner"),
            name: r.get("name"),
        };
        bound
            .entry(r.get("connection_id"))
            .or_default()
            .push((repo, r.get("org")));
    }
    rows.into_iter()
        .map(|r| {
            let owned_by_config = r.get("owned_by_config");
            let connection = connection_from_row(r)?;
            Ok(RegisteredConnection {
                owned_by_config,
                bound: bound.remove(&connection.id).unwrap_or_default(),
                connection,
            })
        })
        .collect()
}

async fn set_owned_by_config(tx: &mut Tx<'_>, id: &str, owned: bool) -> Result<(), RegistryError> {
    sqlx::query("UPDATE forge_connections SET owned_by_config = $2 WHERE id = $1")
        .bind(id)
        .bind(owned)
        .execute(&mut **tx)
        .await
        .map_err(reg_err)?;
    Ok(())
}

#[async_trait]
impl DeclaredConnectionStore for PostgresDb {
    async fn plan_declared(
        &self,
        declared: &[DeclaredConnection],
    ) -> Result<DeclaredPlan, RegistryError> {
        let mut tx = self.pool().begin().await.map_err(reg_err)?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await
            .map_err(reg_err)?;
        let registered = registered(&mut tx, declared, false).await?;
        Ok(DeclaredPlan::new(declared, &registered))
    }

    async fn apply_declared(
        &self,
        declared: &[DeclaredConnection],
        secrets: &dyn WebhookSecretStore,
    ) -> Result<Result<DeclaredApplied, NotApplied>, RegistryError> {
        let mut tx = self.pool().begin().await.map_err(reg_err)?;
        // The locks the other writers take, in their order: the Orgs', the
        // Orgs' rows, then the connections'. The table's keeps a connection
        // from being made under a declared id between the comparison and the
        // write; readers do not wait for it.
        let orgs: BTreeSet<&str> = declared.iter().map(|d| d.org.as_str()).collect();
        for org in orgs {
            crate::identity::lock_org(&mut tx, org)
                .await
                .map_err(reg_err)?;
            sqlx::query("INSERT INTO orgs (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
                .bind(org)
                .execute(&mut *tx)
                .await
                .map_err(reg_err)?;
        }
        sqlx::query("LOCK TABLE forge_connections IN SHARE ROW EXCLUSIVE MODE")
            .execute(&mut *tx)
            .await
            .map_err(reg_err)?;
        let plan = DeclaredPlan::new(declared, &registered(&mut tx, declared, true).await?);
        if !plan.refused.is_empty() {
            return Ok(Err(NotApplied::Refused(plan.refused)));
        }
        sqlx::query(
            "UPDATE forge_repos SET hook = NULL, hook_moved_at = NULL, forge_repo_id = NULL,
                 forge_repo_id_by_admin = false, forge_repo_id_unproven = false
             WHERE connection_id = ANY($1)",
        )
        .bind(&plan.rehosted)
        .execute(&mut *tx)
        .await
        .map_err(reg_err)?;
        for id in &plan.released {
            set_owned_by_config(&mut tx, id, false).await?;
        }
        let mut done = DeclaredApplied {
            plan,
            ..DeclaredApplied::default()
        };
        for d in declared {
            put_connection(&mut tx, &d.row()).await?;
            set_owned_by_config(&mut tx, &d.id, true).await?;
            for repo in &d.repos {
                // Org = owner, Project = name, as on every other bind path.
                let answer = bind_repo(&mut tx, &d.id, repo, &repo.owner, &repo.name).await;
                done.note_bind(repo, answer)?;
            }
        }
        // Last, and still under the locks: the secret store is not part of
        // `tx`, and what is deleted there does not come back with a
        // rollback.
        for id in &done.plan.rehosted {
            if let Err(message) = secrets.delete_webhook_secret(id).await {
                let id = id.clone();
                return Ok(Err(NotApplied::OldSecret { id, message }));
            }
        }
        tx.commit().await.map_err(reg_err)?;
        Ok(Ok(done))
    }
}
