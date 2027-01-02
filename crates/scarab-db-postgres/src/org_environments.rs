//! [`OrgEnvironmentStore`] on Postgres (ADR-0071, migrations 0054 and 0057):
//! the org-level Environment and — read here, written by the
//! `EnvironmentGovernanceStore` — its baseline protection and eligibility.

use async_trait::async_trait;
use sqlx::Row;

use scarab_org_settings::ItemKey;
use scarab_project::{
    ApprovalGateRules, EnvironmentId, EnvironmentProjectEligibility, EnvironmentProtectionRules,
    MissingGateMode, OrgEnvironment, OrgEnvironmentError, OrgEnvironmentStore, ReplaceWaitingRuns,
    SelfApproval, UnknownStarter, WritePrecondition,
};

use crate::chart_items::{chart_owns, keep_chart_out};
use crate::PostgresDb;

/// A store error as an [`OrgEnvironmentError`]. A deadlock (`40P01`, two
/// admins writing the same rows in opposite orders) and a serialization
/// failure (`40001`, under a non-default isolation level) mean a concurrent
/// write won and nothing was stored: a retryable
/// [`Conflict`](OrgEnvironmentError::Conflict), answered 409, never a 500
/// (git-bug 66cce00).
pub(crate) fn org_environment_store_err(e: sqlx::Error) -> OrgEnvironmentError {
    match &e {
        sqlx::Error::Database(d) if matches!(d.code().as_deref(), Some("40P01" | "40001")) => {
            OrgEnvironmentError::changed_concurrently()
        }
        _ => OrgEnvironmentError::Store(e.to_string()),
    }
}

/// Begin a write of the Environment `name`: refused when the Helm chart owns
/// it, and the chart cannot come to own it before `tx` ends.
pub(crate) async fn refuse_chart_environment(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    name: &str,
) -> Result<(), OrgEnvironmentError> {
    keep_chart_out(tx)
        .await
        .map_err(org_environment_store_err)?;
    let owned = chart_owns(tx, &ItemKey::environment(org, name))
        .await
        .map_err(org_environment_store_err)?;
    if owned {
        return Err(OrgEnvironmentError::OwnedByChart(name.to_string()));
    }
    Ok(())
}

/// Build an [`OrgEnvironment`] from its `org_environments` row (selected with
/// [`ORG_ENVIRONMENT_COLUMNS`]) and its eligibility patterns. A rule the
/// CHECKs should have kept out is a row this binary cannot read — refused,
/// never clamped.
pub(crate) fn org_environment_from_row(
    row: &sqlx::postgres::PgRow,
    eligible_project_patterns: Vec<String>,
) -> Result<OrgEnvironment, OrgEnvironmentError> {
    let name: String = row.get("name");
    let id = EnvironmentId::parse(&row.get::<String, _>("id"))
        .map_err(|_| OrgEnvironmentError::Store(format!("`{name}` holds an unreadable id")))?;
    let protection = baseline_rules_from_row(row, &name)?;
    // The flag wins over any list: the eligibility write clears the list
    // when it sets the flag, so both present is a hand-edited row, and
    // reading it as "all" is what the flag literally says.
    let eligibility = if row.get::<bool, _>("eligible_all_projects") {
        EnvironmentProjectEligibility::AllProjects
    } else {
        EnvironmentProjectEligibility::Projects(eligible_project_patterns)
    };
    Ok(OrgEnvironment {
        id,
        org: row.get("org"),
        name,
        display_name: row.get("display_name"),
        description: row.get("description"),
        protection,
        eligibility,
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
        updated_by: row.get("updated_by"),
    })
}

/// The four protection rules from a row carrying them as columns — an
/// `org_environments` baseline or an `environment_project_overlays` overlay
/// (one shape, ADR-0071 §1, §3) — with the default approval gate settings,
/// which an overlay never has ([`baseline_rules_from_row`] reads a
/// baseline's). `what` names the row in an error.
pub(crate) fn protection_rules_from_row(
    row: &sqlx::postgres::PgRow,
    what: &str,
) -> Result<EnvironmentProtectionRules, OrgEnvironmentError> {
    let wait_timer_s = u32::try_from(row.get::<i32, _>("wait_timer_s")).map_err(|_| {
        OrgEnvironmentError::Store(format!("`{what}` holds an unreadable wait timer"))
    })?;
    Ok(EnvironmentProtectionRules {
        approvers: row.get("approvers"),
        allowed_refs: row.get("allowed_refs"),
        wait_timer_s,
        require_reason: row.get("require_reason"),
        approval_gate: ApprovalGateRules::default(),
    })
}

/// A baseline's rules from its `org_environments` row: the four rules an
/// overlay shares ([`protection_rules_from_row`]) and the approval gate's
/// settings, which only a baseline has (ADR-0078 §3, migration 0079).
pub(crate) fn baseline_rules_from_row(
    row: &sqlx::postgres::PgRow,
    what: &str,
) -> Result<EnvironmentProtectionRules, OrgEnvironmentError> {
    let unreadable =
        |field: &str| OrgEnvironmentError::Store(format!("`{what}` holds an unreadable {field}"));
    let positive = |v: Option<i32>, field: &str| -> Result<Option<u32>, OrgEnvironmentError> {
        v.map(|v| u32::try_from(v).map_err(|_| unreadable(field)))
            .transpose()
    };
    let missing_gate = MissingGateMode::parse(&row.get::<String, _>("missing_gate_mode"))
        .ok_or_else(|| unreadable("missing-gate mode"))?;
    let max_approval_age_s =
        positive(Some(row.get("max_approval_age_s")), "maximum approval age")?.unwrap_or_default();
    let replace_waiting_runs =
        ReplaceWaitingRuns::parse(&row.get::<String, _>("replace_waiting_runs"))
            .ok_or_else(|| unreadable("replace-waiting setting"))?;
    let self_approval = SelfApproval::parse(&row.get::<String, _>("self_approval"))
        .ok_or_else(|| unreadable("self-approval setting"))?;
    let unknown_starter = UnknownStarter::parse(&row.get::<String, _>("unknown_starter"))
        .ok_or_else(|| unreadable("unknown-starter setting"))?;
    Ok(EnvironmentProtectionRules {
        approval_gate: ApprovalGateRules {
            missing_gate,
            added_gate_expiry_s: positive(row.get("added_gate_expiry_s"), "added gate expiry")?,
            required_approvals: positive(row.get("required_approvals"), "required approvals")?,
            max_approval_age_s,
            replace_waiting_runs,
            self_approval,
            unknown_starter,
        },
        ..protection_rules_from_row(row, what)?
    })
}

pub(crate) const ORG_ENVIRONMENT_COLUMNS: &str =
    "id, org, name, display_name, description, created_at, updated_at, updated_by, \
     approvers, allowed_refs, wait_timer_s, require_reason, eligible_all_projects, \
     missing_gate_mode, added_gate_expiry_s, required_approvals, max_approval_age_s, \
     replace_waiting_runs, self_approval, unknown_starter";

/// One Environment's eligible project patterns, sorted, read with `executor`.
pub(crate) async fn eligible_project_patterns_of<'e, E>(
    executor: E,
    org: &str,
    name: &str,
) -> Result<Vec<String>, OrgEnvironmentError>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_scalar(
        "SELECT project_pattern FROM environment_project_eligibility
         WHERE org = $1 AND environment = $2
         ORDER BY project_pattern",
    )
    .bind(org)
    .bind(name)
    .fetch_all(executor)
    .await
    .map_err(org_environment_store_err)
}

#[async_trait]
impl OrgEnvironmentStore for PostgresDb {
    async fn put_org_environment_if(
        &self,
        env: &OrgEnvironment,
        precondition: &WritePrecondition,
    ) -> Result<OrgEnvironment, OrgEnvironmentError> {
        // The server validates too; checking here keeps the store's contract
        // ("refuses an invalid env") true for every caller.
        env.validate()?;
        // `id` and `created_at` are not in the SET: a replace keeps the
        // originals. Nor
        // are the baseline and eligibility (ADR-0071 §1, §2): a create takes
        // the column defaults (permissive, no eligible Project), a replace
        // keeps what is stored — this is the c-min whole-Environment form,
        // which knows nothing of governance and must never reset it by
        // omission.
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, &env.org, &env.name).await?;
        // `If-Match`: the stored Environment, locked, must be the one the
        // caller read; the lock holds until this transaction's write commits.
        if let WritePrecondition::Matches(tags) = precondition {
            let current = sqlx::query(&format!(
                "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments
                 WHERE org = $1 AND name = $2 FOR UPDATE"
            ))
            .bind(&env.org)
            .bind(&env.name)
            .fetch_optional(&mut *tx)
            .await
            .map_err(org_environment_store_err)?;
            let Some(current) = current else {
                return Err(OrgEnvironmentError::PreconditionFailed(format!(
                    "environment `{}` no longer exists; reload",
                    env.name
                )));
            };
            let patterns = eligible_project_patterns_of(&mut *tx, &env.org, &env.name).await?;
            let stored = org_environment_from_row(&current, patterns)?.etag();
            if !tags.iter().any(|t| t == "*" || *t == stored) {
                return Err(OrgEnvironmentError::PreconditionFailed(format!(
                    "environment `{}` changed since it was read; reload and retry",
                    env.name
                )));
            }
        }
        // `If-None-Match: *`: create only.
        let on_conflict = match precondition {
            WritePrecondition::Absent => "DO NOTHING",
            _ => {
                "DO UPDATE SET
                 display_name = EXCLUDED.display_name,
                 description = EXCLUDED.description,
                 updated_at = EXCLUDED.updated_at,
                 updated_by = EXCLUDED.updated_by"
            }
        };
        let stored_row = sqlx::query(&format!(
            "INSERT INTO org_environments
                 (org, name, display_name, description, created_at, updated_at, updated_by, id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
             ON CONFLICT (org, name) {on_conflict}
             RETURNING {ORG_ENVIRONMENT_COLUMNS}"
        ))
        .bind(&env.org)
        .bind(&env.name)
        .bind(&env.display_name)
        .bind(&env.description)
        .bind(env.created_at)
        .bind(env.updated_at)
        .bind(&env.updated_by)
        .bind(env.id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        .ok_or_else(|| {
            OrgEnvironmentError::PreconditionFailed(format!(
                "environment `{}` already exists",
                env.name
            ))
        })?;
        let eligible_project_patterns =
            eligible_project_patterns_of(&mut *tx, &env.org, &env.name).await?;
        tx.commit().await.map_err(org_environment_store_err)?;
        org_environment_from_row(&stored_row, eligible_project_patterns)
    }

    async fn get_org_environment(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError> {
        let sql = format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1 AND name = $2"
        );
        let Some(row) = sqlx::query(&sql)
            .bind(org)
            .bind(name)
            .fetch_optional(self.pool())
            .await
            .map_err(org_environment_store_err)?
        else {
            return Ok(None);
        };
        let eligible_project_patterns =
            eligible_project_patterns_of(self.pool(), org, name).await?;
        org_environment_from_row(&row, eligible_project_patterns).map(Some)
    }

    async fn list_org_environments(
        &self,
        org: &str,
    ) -> Result<Vec<OrgEnvironment>, OrgEnvironmentError> {
        let sql = format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1 ORDER BY name"
        );
        let rows = sqlx::query(&sql)
            .bind(org)
            .fetch_all(self.pool())
            .await
            .map_err(org_environment_store_err)?;
        let mut patterns_by_environment: std::collections::HashMap<String, Vec<String>> =
            std::collections::HashMap::new();
        for r in sqlx::query(
            "SELECT environment, project_pattern FROM environment_project_eligibility
             WHERE org = $1
             ORDER BY environment, project_pattern",
        )
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(org_environment_store_err)?
        {
            patterns_by_environment
                .entry(r.get("environment"))
                .or_default()
                .push(r.get("project_pattern"));
        }
        rows.iter()
            .map(|row| {
                let name: String = row.get("name");
                let patterns = patterns_by_environment.remove(&name).unwrap_or_default();
                org_environment_from_row(row, patterns)
            })
            .collect()
    }

    async fn delete_org_environment(
        &self,
        org: &str,
        name: &str,
    ) -> Result<bool, OrgEnvironmentError> {
        // Its eligibility goes with it (ON DELETE CASCADE). Overlays
        // and grants do NOT (ON DELETE RESTRICT, ADR-0071 §3, §8): a Project's
        // stricter rules and its privileges are never dropped as a side
        // effect, so the delete is refused while any exist. The pre-check
        // names them; the RESTRICT is what holds against a racing write.
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, org, name).await?;
        let holders: Vec<String> = sqlx::query_scalar(
            "SELECT project FROM environment_project_overlays WHERE org = $1 AND environment = $2
             UNION
             SELECT project FROM environment_project_privilege_grants
             WHERE org = $1 AND environment = $2
             ORDER BY 1",
        )
        .bind(org)
        .bind(name)
        .fetch_all(&mut *tx)
        .await
        .map_err(org_environment_store_err)?;
        let in_use = |projects: &[String]| {
            OrgEnvironmentError::InUse(format!(
                "environment `{name}` still has project overlays or privilege grants \
                 ({}); remove them first",
                projects.join(", ")
            ))
        };
        if !holders.is_empty() {
            return Err(in_use(&holders));
        }
        let deleted = sqlx::query("DELETE FROM org_environments WHERE org = $1 AND name = $2")
            .bind(org)
            .bind(name)
            .execute(&mut *tx)
            .await
            .map_err(|e| match &e {
                sqlx::Error::Database(d) if d.code().as_deref() == Some("23503") => {
                    in_use(&["written concurrently".to_string()])
                }
                _ => org_environment_store_err(e),
            })?
            .rows_affected();
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(deleted > 0)
    }
}
