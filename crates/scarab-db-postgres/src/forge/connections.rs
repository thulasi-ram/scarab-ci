//! The `ForgeConnectionStore`: forge connections, the orgs they serve, the
//! repos bound to them, and the webhook delivery tries they receive.

use super::given_roles;
use crate::delivery;
use crate::{reg_err, PostgresDb};
use async_trait::async_trait;
use scarab_forge::{
    ConnectionChange, ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind, OrgAssignView,
    OrgGivenRoles, RegistryError, RepoRef, ResolvedRepo,
};
use sqlx::Row;

/// How often [`PostgresDb::hold_connection`] starts over when the connection
/// goes to another Org while it waits.
const HOLD_ATTEMPTS: usize = 3;

impl PostgresDb {
    /// A transaction that holds connection `id`, the Org it serves and
    /// `also`: no other connection of either Org comes or goes until it ends.
    /// `None` when there is no such connection. The Orgs are locked before the
    /// row, as every other writer does, and in one order.
    async fn hold_connection(
        &self,
        id: &str,
        also: Option<&str>,
    ) -> Result<Option<(sqlx::Transaction<'_, sqlx::Postgres>, ForgeConnection)>, RegistryError>
    {
        for _ in 0..HOLD_ATTEMPTS {
            let Some(seen) = self.get_connection(id).await? else {
                return Ok(None);
            };
            let mut tx = self.pool().begin().await.map_err(reg_err)?;
            let orgs: std::collections::BTreeSet<&str> =
                seen.org.as_deref().into_iter().chain(also).collect();
            for org in orgs {
                lock_org(&mut tx, org).await?;
            }
            let held = sqlx::query(
                "SELECT id, kind, base_url, credential_ref, org, installation_id, account_id, account_login
                 FROM forge_connections WHERE id = $1 FOR UPDATE",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(reg_err)?
            .map(connection_from_row)
            .transpose()?;
            match held {
                None => return Ok(None),
                Some(conn) if conn.org == seen.org => return Ok(Some((tx, conn))),
                Some(_) => {}
            }
        }
        Err(RegistryError::Store(format!(
            "connection `{id}` keeps going to another org; try again"
        )))
    }
}

#[async_trait]
impl ForgeConnectionStore for PostgresDb {
    async fn put_connection(&self, conn: &ForgeConnection) -> Result<(), RegistryError> {
        let mut tx = self.pool().begin().await.map_err(reg_err)?;
        put_connection(&mut tx, conn).await?;
        tx.commit().await.map_err(reg_err)
    }

    async fn get_connection(&self, id: &str) -> Result<Option<ForgeConnection>, RegistryError> {
        let row = sqlx::query(
            "SELECT id, kind, base_url, credential_ref, org, installation_id, account_id, account_login
             FROM forge_connections WHERE id = $1",
        )
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(reg_err)?;
        row.map(connection_from_row).transpose()
    }

    async fn settled_base_url(&self, id: &str) -> Result<Option<String>, RegistryError> {
        // A writer of the row holds it to its commit, and this waits for it.
        sqlx::query_scalar("SELECT base_url FROM forge_connections WHERE id = $1 FOR SHARE")
            .bind(id)
            .fetch_optional(self.pool())
            .await
            .map_err(reg_err)
    }

    async fn list_connections(&self) -> Result<Vec<ForgeConnection>, RegistryError> {
        let rows = sqlx::query(
            "SELECT id, kind, base_url, credential_ref, org, installation_id, account_id, account_login
             FROM forge_connections ORDER BY id",
        )
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)?;
        rows.into_iter().map(connection_from_row).collect()
    }

    async fn delete_connection(
        &self,
        id: &str,
        change: ConnectionChange<'_>,
    ) -> Result<(), RegistryError> {
        let Some((mut tx, conn)) = self.hold_connection(id, None).await? else {
            return Ok(());
        };
        // Repo bindings go with it (ON DELETE CASCADE).
        sqlx::query("DELETE FROM forge_connections WHERE id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(reg_err)?;
        if let Some(org) = &conn.org {
            given_roles::end_with_last_connection(&mut tx, org, id, change).await?;
        }
        tx.commit().await.map_err(reg_err)
    }

    async fn given_roles(&self, org: &str) -> Result<OrgGivenRoles, RegistryError> {
        given_roles::of_org(self.pool(), org).await
    }

    async fn note_members_checked(
        &self,
        org: &str,
        failed_at: Option<i64>,
    ) -> Result<(), RegistryError> {
        given_roles::note_checked(self.pool(), org, failed_at).await
    }

    async fn upsert_repo_binding(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        org: &str,
        project: &str,
    ) -> Result<(), RegistryError> {
        let mut tx = self.pool().begin().await.map_err(reg_err)?;
        bind_repo(&mut tx, connection_id, repo, org, project).await?;
        tx.commit().await.map_err(reg_err)
    }

    async fn unbind_repo(&self, connection_id: &str, repo: &RepoRef) -> Result<(), RegistryError> {
        sqlx::query(
            "DELETE FROM forge_repos WHERE connection_id = $1 AND owner = $2 AND name = $3",
        )
        .bind(connection_id)
        .bind(&repo.owner)
        .bind(&repo.name)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(())
    }

    async fn mark_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        at: i64,
    ) -> Result<(), RegistryError> {
        sqlx::query(
            "UPDATE forge_repos SET unreachable_since = COALESCE(unreachable_since, $4)
             WHERE connection_id = $1 AND owner = $2 AND name = $3",
        )
        .bind(connection_id)
        .bind(&repo.owner)
        .bind(&repo.name)
        .bind(at)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(())
    }

    async fn clear_repo_unreachable(
        &self,
        connection_id: &str,
        repo: &RepoRef,
    ) -> Result<(), RegistryError> {
        sqlx::query(
            "UPDATE forge_repos SET unreachable_since = NULL
             WHERE connection_id = $1 AND owner = $2 AND name = $3
               AND unreachable_since IS NOT NULL",
        )
        .bind(connection_id)
        .bind(&repo.owner)
        .bind(&repo.name)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(())
    }

    async fn repos_of(&self, connection_id: &str) -> Result<Vec<RepoRef>, RegistryError> {
        let rows = sqlx::query(
            "SELECT owner, name FROM forge_repos WHERE connection_id = $1 ORDER BY owner, name",
        )
        .bind(connection_id)
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(rows
            .into_iter()
            .map(|r| RepoRef {
                owner: r.get::<String, _>("owner"),
                name: r.get::<String, _>("name"),
            })
            .collect())
    }

    async fn admin_read_repo_ids(
        &self,
        connection_id: &str,
        limit: usize,
    ) -> Result<Vec<(RepoRef, u64)>, RegistryError> {
        let rows = sqlx::query(
            "SELECT owner, name, forge_repo_id FROM forge_repos
             WHERE connection_id = $1 AND forge_repo_id_by_admin
               AND forge_repo_id IS NOT NULL AND unreachable_since IS NULL
             ORDER BY owner, name LIMIT $2",
        )
        .bind(connection_id)
        .bind(i64::try_from(limit).unwrap_or(i64::MAX))
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                let id = u64::try_from(r.get::<i64, _>("forge_repo_id")).ok()?;
                Some((
                    RepoRef {
                        owner: r.get::<String, _>("owner"),
                        name: r.get::<String, _>("name"),
                    },
                    id,
                ))
            })
            .collect())
    }

    async fn set_repo_hook(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        hook: scarab_forge::RepoHook,
    ) -> Result<(), RegistryError> {
        // Every SET expression reads the row as it was: the move time is
        // stamped only on the step from 'shared' to 'own'.
        sqlx::query(&format!(
            "UPDATE forge_repos SET hook = $4,
                 hook_moved_at = CASE WHEN $4 <> 'own' THEN NULL
                                      WHEN hook = 'shared' THEN {NOW_MS}
                                      WHEN hook = 'own' THEN hook_moved_at END
             WHERE connection_id = $1 AND owner = $2 AND name = $3",
            NOW_MS = delivery::NOW_MS,
        ))
        .bind(connection_id)
        .bind(&repo.owner)
        .bind(&repo.name)
        .bind(hook.as_str())
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(())
    }

    async fn record_repo_forge_id(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        forge_repo_id: u64,
        read: ForgeIdRead,
    ) -> Result<Option<u64>, RegistryError> {
        // The right-hand sides read the row as it was before the update.
        let recorded: Option<Option<i64>> = sqlx::query_scalar(
            "UPDATE forge_repos SET forge_repo_id = COALESCE(forge_repo_id, $4),
                 forge_repo_id_by_admin = forge_repo_id_by_admin
                     OR ($5 AND COALESCE(forge_repo_id, $4) = $4
                         AND NOT forge_repo_id_unproven)
             WHERE connection_id = $1 AND owner = $2 AND name = $3
             RETURNING forge_repo_id",
        )
        .bind(connection_id)
        .bind(&repo.owner)
        .bind(&repo.name)
        .bind(forge_repo_id as i64)
        .bind(read == ForgeIdRead::ByAdmin)
        .fetch_optional(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(recorded.flatten().and_then(|id| u64::try_from(id).ok()))
    }

    async fn prove_repo_forge_id(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        forge_repo_id: u64,
    ) -> Result<bool, RegistryError> {
        let cleared = sqlx::query(
            "UPDATE forge_repos SET forge_repo_id_unproven = false
             WHERE connection_id = $1 AND owner = $2 AND name = $3 AND forge_repo_id = $4
               AND forge_repo_id_unproven",
        )
        .bind(connection_id)
        .bind(&repo.owner)
        .bind(&repo.name)
        .bind(forge_repo_id as i64)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(cleared.rows_affected() == 1)
    }

    async fn repos_with_unproven_reach(
        &self,
    ) -> Result<Vec<scarab_forge::UnprovenReach>, RegistryError> {
        let rows = sqlx::query(
            "SELECT connection_id, owner, name, forge_repo_id, reach_unproven_from
             FROM forge_repos
             WHERE reach_unproven_from IS NOT NULL AND forge_repo_id IS NOT NULL
             ORDER BY connection_id, owner, name",
        )
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(rows
            .into_iter()
            .filter_map(|r| {
                Some(scarab_forge::UnprovenReach {
                    connection_id: r.get("connection_id"),
                    repo: RepoRef {
                        owner: r.get("owner"),
                        name: r.get("name"),
                    },
                    forge_repo_id: u64::try_from(r.get::<i64, _>("forge_repo_id")).ok()?,
                    moved_from: r.get("reach_unproven_from"),
                })
            })
            .collect())
    }

    async fn prove_repo_reach(
        &self,
        connection_id: &str,
        repo: &RepoRef,
        forge_repo_id: u64,
    ) -> Result<bool, RegistryError> {
        let cleared = sqlx::query(
            "UPDATE forge_repos SET reach_unproven_from = NULL
             WHERE connection_id = $1 AND owner = $2 AND name = $3 AND forge_repo_id = $4
               AND reach_unproven_from IS NOT NULL",
        )
        .bind(connection_id)
        .bind(&repo.owner)
        .bind(&repo.name)
        .bind(forge_repo_id as i64)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(cleared.rows_affected() == 1)
    }

    async fn repos_with_forge_id(
        &self,
        kind: ForgeKind,
        forge_repo_id: u64,
    ) -> Result<Vec<RepoRef>, RegistryError> {
        let rows = sqlx::query(
            "SELECT r.owner, r.name FROM forge_repos r
             JOIN forge_connections c ON c.id = r.connection_id
             WHERE r.forge_repo_id = $1 AND c.kind = $2
             ORDER BY r.owner, r.name",
        )
        .bind(forge_repo_id as i64)
        .bind(kind.as_str())
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(rows
            .into_iter()
            .map(|r| RepoRef {
                owner: r.get::<String, _>("owner"),
                name: r.get::<String, _>("name"),
            })
            .collect())
    }

    async fn repo_hooks(
        &self,
        connection_id: &str,
    ) -> Result<Vec<(RepoRef, Option<scarab_forge::RepoHook>)>, RegistryError> {
        let rows = sqlx::query(
            "SELECT owner, name, hook FROM forge_repos WHERE connection_id = $1
             ORDER BY owner, name",
        )
        .bind(connection_id)
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)?;
        rows.into_iter()
            .map(|r| {
                let hook = repo_hook(r.get::<Option<String>, _>("hook"))?;
                Ok((
                    RepoRef {
                        owner: r.get::<String, _>("owner"),
                        name: r.get::<String, _>("name"),
                    },
                    hook,
                ))
            })
            .collect()
    }

    async fn repo_count_of(&self, connection_id: &str) -> Result<u64, RegistryError> {
        let n: i64 =
            sqlx::query_scalar("SELECT count(*) FROM forge_repos WHERE connection_id = $1")
                .bind(connection_id)
                .fetch_one(self.pool())
                .await
                .map_err(reg_err)?;
        Ok(n as u64)
    }

    async fn project_named(&self, org: &str, name: &str) -> Result<Option<String>, RegistryError> {
        sqlx::query_scalar(&format!(
            "SELECT project FROM forge_repos
             WHERE org = $1 AND {} = {}
             ORDER BY project <> $2, project COLLATE \"C\"
             LIMIT 1",
            crate::project_key_sql("project"),
            crate::project_key_sql("$2::text"),
        ))
        .bind(org)
        .bind(name)
        .fetch_optional(self.pool())
        .await
        .map_err(reg_err)
    }

    async fn resolve(&self, repo: &RepoRef) -> Result<Option<ResolvedRepo>, RegistryError> {
        let row = sqlx::query(&format!(
            "SELECT c.id, c.kind, c.base_url, c.credential_ref, c.org AS conn_org,
                    c.installation_id, c.account_id, c.account_login, r.org, r.project, r.unreachable_since,
                    r.hook, r.forge_repo_id, r.forge_repo_id_by_admin, r.forge_repo_id_unproven,
                    r.reach_unproven_from,
                    CASE WHEN r.hook = 'own' THEN {NOW_MS} - r.hook_moved_at END AS hook_moved_age_ms
             FROM forge_repos r JOIN forge_connections c ON c.id = r.connection_id
             WHERE r.owner = $1 AND r.name = $2",
            NOW_MS = delivery::NOW_MS,
        ))
        .bind(&repo.owner)
        .bind(&repo.name)
        .fetch_optional(self.pool())
        .await
        .map_err(reg_err)?;
        row.map(|r| {
            Ok(ResolvedRepo {
                org: r.get::<String, _>("org"),
                project: r.get::<String, _>("project"),
                unreachable_since: r.get::<Option<i64>, _>("unreachable_since"),
                hook: repo_hook(r.get::<Option<String>, _>("hook"))?,
                hook_moved_age_ms: r.get::<Option<i64>, _>("hook_moved_age_ms"),
                forge_repo_id: r
                    .get::<Option<i64>, _>("forge_repo_id")
                    .map(u64::try_from)
                    .transpose()
                    .map_err(|_| {
                        RegistryError::Store(format!(
                            "repository `{}/{}` holds a negative forge id",
                            repo.owner, repo.name
                        ))
                    })?,
                forge_repo_id_by_admin: r.get::<bool, _>("forge_repo_id_by_admin"),
                forge_repo_id_unproven: r.get::<bool, _>("forge_repo_id_unproven"),
                reach_unproven_from: r.get::<Option<String>, _>("reach_unproven_from"),
                connection: connection_from_row(r)?,
            })
        })
        .transpose()
    }

    async fn begin_delivery_try(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
        lease_ms: i64,
    ) -> Result<scarab_forge::DeliveryTry, RegistryError> {
        delivery::begin_delivery_try(self.pool(), forge, delivery_id, lease_ms).await
    }

    async fn delivery_record(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
    ) -> Result<Option<scarab_forge::DeliveryRecord>, RegistryError> {
        delivery::delivery_record(self.pool(), forge, delivery_id).await
    }

    async fn pin_delivery(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
        pins: &scarab_forge::DeliveryPins,
    ) -> Result<scarab_forge::DeliveryPins, RegistryError> {
        delivery::pin_delivery(self.pool(), forge, delivery_id, pins).await
    }

    async fn end_delivery_try(
        &self,
        forge: ForgeKind,
        delivery_id: &str,
        token: &str,
        finished: bool,
    ) -> Result<(), RegistryError> {
        delivery::end_delivery_try(self.pool(), forge, delivery_id, token, finished).await
    }

    async fn shared_hook_cutoff(
        &self,
    ) -> Result<Option<scarab_forge::SharedHookCutoff>, RegistryError> {
        // Migration 0125 gave each Forgejo connection its own endpoint; the
        // shared one closes a fixed time after it ran (flow audit M1). A
        // revert deletes its row, so running it again starts a new window.
        let row = sqlx::query(&format!(
            "WITH m AS (
                 SELECT installed_on + make_interval(secs => $1::double precision / 1000) AS closes
                 FROM _sqlx_migrations WHERE version = 125 AND success)
             SELECT (EXTRACT(EPOCH FROM closes) * 1000)::BIGINT AS closes_at,
                    to_char(closes AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI \"UTC\"') AS closes_on,
                    (EXTRACT(EPOCH FROM closes) * 1000)::BIGINT <= {NOW_MS} AS closed
             FROM m",
            NOW_MS = delivery::NOW_MS,
        ))
        .bind(scarab_forge::SHARED_HOOK_GRACE_MS)
        .fetch_optional(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(row.map(|r| scarab_forge::SharedHookCutoff {
            closes_at: r.get::<i64, _>("closes_at"),
            closes_on: r.get::<String, _>("closes_on"),
            closed: r.get::<bool, _>("closed"),
        }))
    }

    async fn last_delivery_at(
        &self,
        forge: ForgeKind,
        ids: &scarab_forge::DeliveryIds,
    ) -> Result<Option<i64>, RegistryError> {
        // An id is one of the prefixes followed by text with no `:`
        // ([`scarab_forge::DeliveryIds::contains`]).
        let row = sqlx::query(
            "SELECT max(at) AS at FROM webhook_deliveries
             WHERE forge = $1
               AND EXISTS (SELECT 1 FROM unnest($2::text[]) AS p(prefix)
                           WHERE starts_with(id, p.prefix)
                             AND strpos(substr(id, length(p.prefix) + 1), ':') = 0)",
        )
        .bind(forge.as_str())
        .bind(ids.prefixes())
        .fetch_one(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(row.get::<Option<i64>, _>("at"))
    }

    /// The `orgs` table (git-bug 19b0a45): an Org outlives its last binding.
    /// The Orgs of bindings are added: during a rolling upgrade a server
    /// built before the `orgs` table binds repos without recording their Org.
    async fn list_orgs(&self) -> Result<Vec<String>, RegistryError> {
        sqlx::query_scalar(
            "SELECT name FROM orgs
             UNION
             SELECT DISTINCT org FROM forge_repos WHERE org NOT LIKE '\\_%'
             ORDER BY 1",
        )
        .fetch_all(self.pool())
        .await
        .map_err(reg_err)
    }

    async fn record_org(&self, org: &str) -> Result<(), RegistryError> {
        if org.is_empty() || scarab_forge::is_reserved_org(org) {
            return Ok(());
        }
        sqlx::query("INSERT INTO orgs (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
            .bind(org)
            .execute(self.pool())
            .await
            .map_err(reg_err)?;
        Ok(())
    }

    async fn set_connection_account(
        &self,
        id: &str,
        account_id: Option<u64>,
        account_login: &str,
    ) -> Result<(), RegistryError> {
        sqlx::query(
            "UPDATE forge_connections
                SET account_id = COALESCE($2, account_id), account_login = $3
              WHERE id = $1",
        )
        .bind(id)
        .bind(account_id.map(|i| i as i64))
        .bind(account_login)
        .execute(self.pool())
        .await
        .map_err(reg_err)?;
        Ok(())
    }

    /// One transaction: the locks of both Orgs, then the connection row
    /// `FOR UPDATE`, then the reads `decide` is asked about, then the write.
    async fn assign_connection_org(
        &self,
        id: &str,
        org: &str,
        change: ConnectionChange<'_>,
        decide: &(dyn for<'v> Fn(&'v OrgAssignView) -> Option<String> + Send + Sync),
    ) -> Result<Result<ForgeConnection, String>, RegistryError> {
        let (mut tx, conn) = self
            .hold_connection(id, Some(org))
            .await?
            .ok_or_else(|| RegistryError::Store(format!("no connection `{id}`")))?;
        let bindings = sqlx::query(
            "SELECT owner, name, org FROM forge_repos WHERE connection_id = $1
             ORDER BY owner, name",
        )
        .bind(id)
        .fetch_all(&mut *tx)
        .await
        .map_err(reg_err)?
        .into_iter()
        .map(|r| {
            (
                RepoRef {
                    owner: r.get::<String, _>("owner"),
                    name: r.get::<String, _>("name"),
                },
                r.get::<String, _>("org"),
            )
        })
        .collect();
        let servers = sqlx::query(
            "SELECT id, kind, base_url, credential_ref, org, installation_id, account_id, account_login
             FROM forge_connections c
             WHERE c.id <> $1
               AND (c.org = $2
                    OR (c.org IS NULL AND EXISTS (
                        SELECT 1 FROM forge_repos r
                         WHERE r.connection_id = c.id AND r.org = $2)))
             ORDER BY id",
        )
        .bind(id)
        .bind(org)
        .fetch_all(&mut *tx)
        .await
        .map_err(reg_err)?
        .into_iter()
        .map(connection_from_row)
        .collect::<Result<Vec<_>, _>>()?;
        let org_exists: bool = sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM orgs WHERE name = $1)
                 OR EXISTS (SELECT 1 FROM forge_repos WHERE org = $1)",
        )
        .bind(org)
        .fetch_one(&mut *tx)
        .await
        .map_err(reg_err)?;
        let view = OrgAssignView {
            conn,
            bindings,
            servers,
            org_exists,
        };
        if let Some(reason) = decide(&view) {
            return Ok(Err(reason));
        }
        // A Forgejo connection's account is the one its org names: a new org
        // is another account, read again from the forge.
        sqlx::query(
            "UPDATE forge_connections
                SET org = $2,
                    account_id = CASE WHEN kind <> 'github' AND org IS DISTINCT FROM $2
                                      THEN NULL ELSE account_id END,
                    account_login = CASE WHEN kind <> 'github' AND org IS DISTINCT FROM $2
                                         THEN NULL ELSE account_login END
              WHERE id = $1",
        )
        .bind(id)
        .bind(org)
        .execute(&mut *tx)
        .await
        .map_err(reg_err)?;
        sqlx::query("INSERT INTO orgs (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
            .bind(org)
            .execute(&mut *tx)
            .await
            .map_err(reg_err)?;
        if let Some(before) = view.conn.org.as_deref().filter(|before| *before != org) {
            given_roles::end_with_last_connection(&mut tx, before, id, change).await?;
        }
        // Something can check its members again; whether it does shows at the
        // next check.
        given_roles::note_checked(&mut *tx, org, None).await?;
        tx.commit().await.map_err(reg_err)?;
        Ok(Ok(scarab_forge::reassigned(view.conn, org)))
    }

    async fn config_owned_connection_ids(&self) -> Result<Vec<String>, RegistryError> {
        let rows =
            sqlx::query("SELECT id FROM forge_connections WHERE owned_by_config ORDER BY id")
                .fetch_all(self.pool())
                .await
                .map_err(reg_err)?;
        Ok(rows.into_iter().map(|r| r.get::<String, _>("id")).collect())
    }
}

/// A stored `forge_repos.hook` (migration 0125).
fn repo_hook(stored: Option<String>) -> Result<Option<scarab_forge::RepoHook>, RegistryError> {
    stored
        .map(|h| {
            scarab_forge::RepoHook::from_str_token(&h)
                .ok_or_else(|| RegistryError::Store(format!("unknown repo hook {h:?}")))
        })
        .transpose()
}

pub(super) fn connection_from_row(
    r: sqlx::postgres::PgRow,
) -> Result<ForgeConnection, RegistryError> {
    let kind = r.get::<String, _>("kind");
    // `resolve` joins the binding's own `org`, so it names the connection's
    // `conn_org`; every other query selects it as `org`.
    let org = match r.try_get::<Option<String>, _>("conn_org") {
        Ok(org) => org,
        Err(_) => r.get::<Option<String>, _>("org"),
    };
    Ok(ForgeConnection {
        id: r.get::<String, _>("id"),
        kind: ForgeKind::from_str_token(&kind)
            .ok_or_else(|| RegistryError::Store(format!("unknown forge kind {kind:?}")))?,
        base_url: r.get::<String, _>("base_url"),
        credential_ref: r.get::<String, _>("credential_ref"),
        org,
        installation_id: r
            .get::<Option<i64>, _>("installation_id")
            .and_then(|i| u64::try_from(i).ok()),
        account_id: r
            .get::<Option<i64>, _>("account_id")
            .and_then(|i| u64::try_from(i).ok()),
        account_login: r.get::<Option<String>, _>("account_login"),
    })
}

/// [`ForgeConnectionStore::put_connection`] inside `tx`.
pub(super) async fn put_connection(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    conn: &ForgeConnection,
) -> Result<(), RegistryError> {
    // The connection's Org enters the Org record (git-bug 19b0a45).
    if let Some(org) = &conn.org {
        sqlx::query("INSERT INTO orgs (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
            .bind(org)
            .execute(&mut **tx)
            .await
            .map_err(reg_err)?;
    }
    // A known account id and login are kept when the writer does not know
    // them (boot provisioning, the connection form): they are facts about
    // the forge account, recorded from an installation delivery (GitHub)
    // or read from the forge with the connection's credential (Forgejo).
    // A Forgejo connection's account is the one its org names, so when
    // its org changes the old account's id and login go with it. Moved
    // to another host (pre-release verification 0.14.0 N2), they are the
    // old host's, so they go with the old URL whatever the kind.
    // Which GitHub App a connection names (its credential reference
    // `github-app:<id>`, git-bug 0765b19) is not changed by a write of
    // an existing connection, either way: only
    // `GithubAppStore::set_connection_github_app` moves it, so a writer
    // that builds the connection without it (boot provisioning, an
    // account refresh) never moves it back to the server's App.
    sqlx::query(
        "INSERT INTO forge_connections
             (id, kind, base_url, credential_ref, org, installation_id, account_id,
              account_login)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
         ON CONFLICT (id) DO UPDATE SET
             kind = EXCLUDED.kind,
             base_url = EXCLUDED.base_url,
             credential_ref = CASE
                 WHEN forge_connections.credential_ref ~ '^github-app:[0-9]{1,18}$'
                      OR EXCLUDED.credential_ref ~ '^github-app:[0-9]{1,18}$'
                 THEN forge_connections.credential_ref
                 ELSE EXCLUDED.credential_ref
             END,
             org = EXCLUDED.org,
             installation_id = EXCLUDED.installation_id,
             account_id = CASE
                 WHEN forge_connections.base_url IS DISTINCT FROM EXCLUDED.base_url
                      OR (EXCLUDED.kind <> 'github'
                          AND forge_connections.org IS DISTINCT FROM EXCLUDED.org)
                 THEN EXCLUDED.account_id
                 ELSE COALESCE(EXCLUDED.account_id, forge_connections.account_id)
             END,
             account_login = CASE
                 WHEN forge_connections.base_url IS DISTINCT FROM EXCLUDED.base_url
                      OR (EXCLUDED.kind <> 'github'
                          AND forge_connections.org IS DISTINCT FROM EXCLUDED.org)
                 THEN EXCLUDED.account_login
                 ELSE COALESCE(EXCLUDED.account_login, forge_connections.account_login)
             END",
    )
    .bind(&conn.id)
    .bind(conn.kind.as_str())
    .bind(&conn.base_url)
    .bind(&conn.credential_ref)
    .bind(&conn.org)
    .bind(conn.installation_id.map(|i| i as i64))
    .bind(conn.account_id.map(|i| i as i64))
    .bind(&conn.account_login)
    .execute(&mut **tx)
    .await
    .map_err(reg_err)?;
    Ok(())
}

/// [`ForgeConnectionStore::upsert_repo_binding`] inside `tx`. Its refusals
/// come from reads and leave `tx` usable, with nothing of this bind written
/// but `org` in the Org list.
pub(super) async fn bind_repo(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    connection_id: &str,
    repo: &RepoRef,
    org: &str,
    project: &str,
) -> Result<(), RegistryError> {
    // Held to commit: an assign of this connection, or of any connection
    // to this Org, waits for the bind, and the bind waits for it. The
    // connection's Org is read under the row lock, so a bind cannot land
    // a repo of another owner on a connection being assigned
    // (git-bug 19b0a45).
    lock_org(tx, org).await?;
    let conn_org: Option<Option<String>> =
        sqlx::query_scalar("SELECT org FROM forge_connections WHERE id = $1 FOR SHARE")
            .bind(connection_id)
            .fetch_optional(&mut **tx)
            .await
            .map_err(reg_err)?;
    if let Some(Some(conn_org)) = conn_org {
        if repo.owner != conn_org || org != conn_org {
            return Err(RegistryError::OrgMismatch {
                connection: connection_id.to_string(),
                connection_org: conn_org,
                owner: repo.owner.clone(),
                name: repo.name.clone(),
            });
        }
    }
    // One spelling per repository in an Org (flow audit L29), checked
    // under that Org's lock: every bind path (the API, configuration, a
    // re-sync) comes here, and the check reads only the Org's own
    // bindings, so two binds of spellings of one repository into one
    // Org run one after the other. Orgs are named exactly: `Acme`'s
    // repositories are not `acme`'s (pre-release review 0.14.0 C-3).
    // Only a binding that does not exist yet is refused: two spellings
    // bound before the refusal stay bindable, so the configuration that
    // declares one of them still applies at each start (C-2).
    let other: Option<(String, String)> = sqlx::query_as(&format!(
        "SELECT owner, name FROM forge_repos
         WHERE org = $3
           AND {name_key} = {asked_key}
           AND NOT (owner = $1 AND name = $2)
           AND NOT EXISTS (SELECT 1 FROM forge_repos WHERE owner = $1 AND name = $2)
         ORDER BY owner COLLATE \"C\", name COLLATE \"C\"
         LIMIT 1",
        name_key = crate::project_key_sql("name"),
        asked_key = crate::project_key_sql("$2::text"),
    ))
    .bind(&repo.owner)
    .bind(&repo.name)
    .bind(org)
    .fetch_optional(&mut **tx)
    .await
    .map_err(reg_err)?;
    if let Some((owner, name)) = other {
        return Err(RegistryError::SpelledOtherwise {
            owner: repo.owner.clone(),
            name: repo.name.clone(),
            bound: format!("{owner}/{name}"),
        });
    }
    sqlx::query("INSERT INTO orgs (name) VALUES ($1) ON CONFLICT (name) DO NOTHING")
        .bind(org)
        .execute(&mut **tx)
        .await
        .map_err(reg_err)?;
    // A re-bind moves the repo only off a connection that does not serve
    // its owner: an unassigned one, or one of another Org that holds it
    // by mistake (git-bug 19b0a45). The guard is the upsert's own
    // `WHERE`, so it is evaluated against the row as it stands when the
    // write happens: two
    // concurrent binds of an unbound repo cannot both win, and a move
    // checked against a stale read cannot slip through.
    let written = sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ($1, $2, $3, $4, $5)
         ON CONFLICT (owner, name) DO UPDATE SET
             connection_id = EXCLUDED.connection_id,
             org = EXCLUDED.org,
             project = EXCLUDED.project,
             unreachable_since = NULL,
             hook = CASE WHEN forge_repos.connection_id = EXCLUDED.connection_id
                         THEN forge_repos.hook END,
             hook_moved_at = CASE WHEN forge_repos.connection_id = EXCLUDED.connection_id
                                  THEN forge_repos.hook_moved_at END
         WHERE forge_repos.connection_id = EXCLUDED.connection_id
            OR NOT EXISTS (
                SELECT 1 FROM forge_connections c
                 WHERE c.id = forge_repos.connection_id AND c.org = forge_repos.owner)",
    )
    .bind(connection_id)
    .bind(&repo.owner)
    .bind(&repo.name)
    .bind(org)
    .bind(project)
    .execute(&mut **tx)
    .await
    .map_err(reg_err)?;
    if written.rows_affected() == 0 {
        let holder: String = sqlx::query_scalar(
            "SELECT connection_id FROM forge_repos WHERE owner = $1 AND name = $2",
        )
        .bind(&repo.owner)
        .bind(&repo.name)
        .fetch_one(&mut **tx)
        .await
        .map_err(reg_err)?;
        return Err(RegistryError::BoundElsewhere {
            owner: repo.owner.clone(),
            name: repo.name.clone(),
            connection: holder,
        });
    }
    Ok(())
}

/// The transaction-scoped advisory lock every change to who serves `org`
/// takes (git-bug 19b0a45): an assign of a connection to it and a bind of a
/// repo into it. They then run one after the other, so a check one of them
/// makes cannot be undone by the other before it writes.
pub(super) async fn lock_org(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
) -> Result<(), RegistryError> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("scarab:org:{org}"))
        .execute(&mut **tx)
        .await
        .map_err(reg_err)?;
    Ok(())
}
