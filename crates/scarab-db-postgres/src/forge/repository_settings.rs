//! Everything an org's repositories set for themselves, read at once for the
//! page that compares it with the org's own, and who changed a secret or a cloud
//! identity last. Both are a fixed number of statements, however many
//! repositories there are. A comparison is the server's: this only reads.

use std::collections::BTreeMap;

use sqlx::postgres::PgRow;
use sqlx::Row;

use scarab_policy::store::StoredPolicy;
use scarab_project::{
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, OrgEnvironment,
    OrgEnvironmentError,
};

use crate::environment_governance::{grant_from_row, overlay_from_row, snapshot, GRANTS, OVERLAYS};
use crate::org_environments::{
    org_environment_from_row, org_environment_store_err as store_err, ORG_ENVIRONMENT_COLUMNS,
};
use crate::policies::{policy_from_row, EVALUATED_POLICY_COLUMNS};
use crate::{project_key_sql, PostgresDb};

/// When something was changed and, where it is known, by whom (as stored).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub at: i64,
    pub by: Option<String>,
}

/// A stored setting with its last change.
#[derive(Debug, Clone)]
pub struct Stamped<T> {
    pub value: T,
    pub change: Change,
}

/// A repository that is enabled in an org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredRepository {
    /// As the registry spells it.
    pub project: String,
    /// The forge no longer lets Scarab reach it.
    pub unreachable: bool,
}

/// What limits somebody or something to one repository, which is access and not
/// a setting.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ElsewhereCounts {
    pub roles: i64,
    /// API tokens that work now.
    pub tokens: i64,
    /// Roles of service accounts.
    pub service_account_roles: i64,
}

/// What an org has and what its repositories set, in one snapshot.
pub struct RepositorySettings {
    pub repositories: Vec<StoredRepository>,
    pub environments: Vec<OrgEnvironment>,
    pub overlays: Vec<Stamped<EnvironmentProjectOverlay>>,
    pub grants: Vec<Stamped<EnvironmentProjectPrivilegeGrant>>,
    /// The live Policies, the org's and those of its repositories. `change` is
    /// when what the Policy does for a repository changed last: whom it
    /// matches, whether it denies, or its typed setting.
    pub policies: Vec<Stamped<StoredPolicy>>,
    pub elsewhere: ElsewhereCounts,
}

/// Something whose last change only the security log holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeOf {
    /// `secret.put` or `cloud_identity.update`.
    pub op: &'static str,
    /// The event's target. Matched ignoring ASCII case, but for its last
    /// `exact` characters: a repository's name has no case, the names after it
    /// do.
    pub target: String,
    pub exact: usize,
    /// The secret's scope key. An event that holds another is another secret's
    /// with the same target.
    pub scope: Option<String>,
    /// Whether an event without a scope, from before it was kept, is this one's.
    pub unscoped: Unscoped,
    /// Events before this are of something else that had the name.
    pub since: i64,
}

/// What an event that holds no scope may be taken for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unscoped {
    No,
    Yes,
    UnlessDeleted { environment: String },
}

/// `$1` the org; `$2..$8` the fields of each [`ChangeOf`]. The predicate of
/// `org_security_events_last_change_idx` is repeated word for word.
const LAST_CHANGES: &str = r#"
    SELECT w.i, e.at, e.subject
      FROM unnest($2::text[], $3::text[], $4::int[], $5::text[], $6::bool[], $7::text[],
                  $8::bigint[])
           WITH ORDINALITY AS w (op, target, exact, scope, unscoped, deleted, since, i)
     CROSS JOIN LATERAL (
           SELECT e.at, e.subject
             FROM org_security_events e
            WHERE e.org = $1
              AND lower(e.target COLLATE "C") = lower(w.target COLLATE "C")
              AND e.kind = 'op.completed' AND length(e.target) <= 600
              AND e.op IN ('secret.put', 'cloud_identity.update', 'environment.delete')
              AND e.op = w.op
              AND e.at >= w.since
              AND e.detail ->> 'status' LIKE '2__'
              AND right(e.target, w.exact) = right(w.target, w.exact)
              AND CASE WHEN w.scope IS NULL THEN true
                       WHEN e.detail ? 'secret_scope'
                       THEN lower((e.detail ->> 'secret_scope') COLLATE "C")
                            = lower(w.scope COLLATE "C")
                       ELSE w.unscoped AND (w.deleted IS NULL OR NOT EXISTS (
                            SELECT 1 FROM org_security_events d
                             WHERE d.org = $1
                               AND lower(d.target COLLATE "C") = lower(w.deleted COLLATE "C")
                               AND d.kind = 'op.completed' AND length(d.target) <= 600
                               AND d.op IN ('secret.put', 'cloud_identity.update',
                                            'environment.delete')
                               AND d.op = 'environment.delete'))
                  END
            ORDER BY e.seq DESC
            LIMIT 1) e"#;

/// The change that made each live Policy of `$1` do what it does now: the
/// newest version whose match, mode or setting is not the version's before.
const POLICY_CHANGES: &str = r#"
    SELECT DISTINCT ON (v.policy_id) v.policy_id, v.at, v.author
      FROM (SELECT policy_id, version, at, author,
                   jsonb_build_array(body -> 'match', body -> 'mode', body -> 'setting')
                       IS DISTINCT FROM
                   lag(jsonb_build_array(body -> 'match', body -> 'mode', body -> 'setting'))
                       OVER (PARTITION BY policy_id ORDER BY version)
                   AS changed
              FROM policy_versions
             WHERE policy_id IN (SELECT id FROM policies WHERE org = $1 AND NOT deleted)) v
     WHERE v.changed
     ORDER BY v.policy_id, v.version DESC"#;

fn stamp(row: &PgRow) -> Change {
    Change {
        at: row.get("updated_at"),
        by: Some(row.get("updated_by")),
    }
}

impl PostgresDb {
    /// What `org` has and what its repositories set. `now_ms` is for the
    /// tokens that have not expired.
    pub async fn repository_settings(
        &self,
        org: &str,
        now_ms: i64,
    ) -> Result<RepositorySettings, OrgEnvironmentError> {
        let mut tx = snapshot(self.pool()).await?;
        let mut read = Vec::with_capacity(6);
        let key = project_key_sql("project");
        for sql in [
            format!(
                "SELECT DISTINCT ON ({key}) project, unreachable_since IS NOT NULL AS unreachable \
                   FROM forge_repos WHERE org = $1 ORDER BY {key}, unreachable_since NULLS FIRST"
            ),
            format!("SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1"),
            "SELECT environment, project_pattern FROM environment_project_eligibility \
              WHERE org = $1 ORDER BY environment, project_pattern"
                .to_string(),
            format!(
                "SELECT {}, updated_at, updated_by FROM environment_project_overlays WHERE org = $1",
                OVERLAYS.columns
            ),
            format!(
                "SELECT {}, updated_at, updated_by FROM environment_project_privilege_grants \
                  WHERE org = $1",
                GRANTS.columns
            ),
            format!(
                "SELECT {EVALUATED_POLICY_COLUMNS} FROM policies WHERE org = $1 AND NOT deleted"
            ),
            POLICY_CHANGES.to_string(),
        ] {
            let rows = sqlx::query(&sql)
                .bind(org)
                .fetch_all(&mut *tx)
                .await
                .map_err(store_err)?;
            read.push(rows);
        }
        let (roles, tokens, service_account_roles): (i64, i64, i64) = sqlx::query_as(
            "SELECT (SELECT count(*) FROM rbac_bindings
                      WHERE org = $1 AND project <> '' AND role IS NOT NULL),
                    (SELECT count(*) FROM api_tokens
                      WHERE scope_org = $1 AND scope_project <> '' AND revoked_at IS NULL
                        AND expires_at > $2),
                    (SELECT count(*) FROM service_account_roles r
                       JOIN service_accounts a ON a.principal_id = r.principal_id
                      WHERE a.org = $1 AND r.project <> '')",
        )
        .bind(org)
        .bind(now_ms)
        .fetch_one(&mut *tx)
        .await
        .map_err(store_err)?;
        tx.commit().await.map_err(store_err)?;

        let [repositories, environments, eligibility, overlays, grants, policies, changes]: [Vec<
            PgRow,
        >;
            7] = read.try_into().expect("one result for each statement");
        let mut patterns: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for r in &eligibility {
            patterns
                .entry(r.get("environment"))
                .or_default()
                .push(r.get("project_pattern"));
        }
        let mut changes: BTreeMap<String, Change> = changes
            .iter()
            .map(|r| {
                let change = Change {
                    at: r.get("at"),
                    by: Some(r.get("author")),
                };
                (r.get("policy_id"), change)
            })
            .collect();
        Ok(RepositorySettings {
            repositories: repositories
                .iter()
                .map(|r| StoredRepository {
                    project: r.get("project"),
                    unreachable: r.get("unreachable"),
                })
                .collect(),
            environments: environments
                .iter()
                .map(|r| {
                    let name: String = r.get("name");
                    org_environment_from_row(r, patterns.remove(&name).unwrap_or_default())
                })
                .collect::<Result<_, _>>()?,
            overlays: overlays
                .iter()
                .map(|r| {
                    Ok(Stamped {
                        value: overlay_from_row(r)?,
                        change: stamp(r),
                    })
                })
                .collect::<Result<_, OrgEnvironmentError>>()?,
            grants: grants
                .iter()
                .map(|r| {
                    Ok(Stamped {
                        value: grant_from_row(r)?,
                        change: stamp(r),
                    })
                })
                .collect::<Result<_, OrgEnvironmentError>>()?,
            policies: policies
                .iter()
                .map(|r| {
                    let value = policy_from_row(r)
                        .map_err(|e| OrgEnvironmentError::Store(e.to_string()))?;
                    let change = changes.remove(&value.id).unwrap_or(Change {
                        at: value.created_at,
                        by: None,
                    });
                    Ok(Stamped { value, change })
                })
                .collect::<Result<_, OrgEnvironmentError>>()?,
            elsewhere: ElsewhereCounts {
                roles,
                tokens,
                service_account_roles,
            },
        })
    }

    /// The newest successful change of each of `wanted` in the security log of
    /// `org`, in their order; `None` where the log has none that is certain.
    pub async fn last_changes(
        &self,
        org: &str,
        wanted: &[ChangeOf],
    ) -> Result<Vec<Option<Change>>, OrgEnvironmentError> {
        let mut found = vec![None; wanted.len()];
        if wanted.is_empty() {
            return Ok(found);
        }
        let deleted = |w: &ChangeOf| match &w.unscoped {
            Unscoped::UnlessDeleted { environment } => Some(format!("{org}/{environment}")),
            Unscoped::No | Unscoped::Yes => None,
        };
        let rows = sqlx::query(LAST_CHANGES)
            .bind(org)
            .bind(wanted.iter().map(|w| w.op).collect::<Vec<_>>())
            .bind(wanted.iter().map(|w| w.target.as_str()).collect::<Vec<_>>())
            .bind(
                wanted
                    .iter()
                    .map(|w| i32::try_from(w.exact).unwrap_or(i32::MAX))
                    .collect::<Vec<_>>(),
            )
            .bind(
                wanted
                    .iter()
                    .map(|w| w.scope.as_deref())
                    .collect::<Vec<_>>(),
            )
            .bind(
                wanted
                    .iter()
                    .map(|w| w.unscoped != Unscoped::No)
                    .collect::<Vec<_>>(),
            )
            .bind(wanted.iter().map(deleted).collect::<Vec<_>>())
            .bind(wanted.iter().map(|w| w.since).collect::<Vec<_>>())
            .fetch_all(self.pool())
            .await
            .map_err(store_err)?;
        for r in &rows {
            let i: i64 = r.get("i");
            let slot = usize::try_from(i - 1).ok().and_then(|i| found.get_mut(i));
            if let Some(slot) = slot {
                *slot = Some(Change {
                    at: r.get("at"),
                    by: Some(r.get("subject")),
                });
            }
        }
        Ok(found)
    }
}
