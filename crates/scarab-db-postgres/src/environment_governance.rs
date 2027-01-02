//! [`EnvironmentGovernanceStore`] on Postgres (ADR-0071 §2, §3, §8, migration
//! 0057): the baseline and eligibility on `org_environments`, the per-Project
//! overlays and privilege grants, and [`deploy_governance`] — the read
//! admission makes.
//!
//! [`deploy_governance`]: EnvironmentGovernanceStore::deploy_governance

use std::sync::LazyLock;

use async_trait::async_trait;
use sqlx::Row;

use scarab_identity::ChangeRecord;
use scarab_project::{
    DeployGovernance, EnvironmentCascadeDeletion, EnvironmentGovernanceChange,
    EnvironmentGovernanceStore, EnvironmentId, EnvironmentNameClaim, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProjectRecord,
    EnvironmentProtectionRules, ImageGrant, NewEnvironmentProjectEligibility,
    NewOrgEnvironmentName, OrgEnvironment, OrgEnvironmentDisplayName, OrgEnvironmentError,
};

use crate::org_environments::{
    baseline_rules_from_row, eligible_project_patterns_of, org_environment_from_row,
    org_environment_store_err, protection_rules_from_row, refuse_chart_environment,
    ORG_ENVIRONMENT_COLUMNS,
};
use crate::security_events::record_change;
use crate::{project_key_sql, PostgresDb};

/// Postgres' `foreign_key_violation`: a governance write naming an
/// Environment that does not exist.
const FOREIGN_KEY_VIOLATION: &str = "23503";

/// Postgres' `unique_violation`: a duplicate whose new name is taken.
const UNIQUE_VIOLATION: &str = "23505";

fn not_found(org: &str, environment: &str) -> OrgEnvironmentError {
    OrgEnvironmentError::NotFound {
        org: org.to_string(),
        environment: environment.to_string(),
    }
}

/// A write error, with a missing parent Environment named as such.
fn write_err(e: sqlx::Error, org: &str, environment: &str) -> OrgEnvironmentError {
    match &e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some(FOREIGN_KEY_VIOLATION) => {
            not_found(org, environment)
        }
        _ => org_environment_store_err(e),
    }
}

/// The wait timer as its column holds it. A wait timer above `i32::MAX`
/// seconds (68 years) is refused rather than clamped: clamping would store a
/// rule nobody set.
fn wait_timer_column(rules: &EnvironmentProtectionRules) -> Result<i32, OrgEnvironmentError> {
    i32::try_from(rules.wait_timer_s).map_err(|_| {
        OrgEnvironmentError::Invalid(format!("wait timer must be at most {} seconds", i32::MAX))
    })
}

/// A per-Project governance table. Its rows are keyed by `(org,
/// environment, project)` and end in `updated_at, updated_by`; the value
/// columns sit between. Every statement on the table is built from that one
/// list, so a value column cannot be written by one statement and left out
/// of another's compare.
///
/// The Project is matched by its key ([`project_key_sql`], flow audit B16):
/// a row stored as `web-api` is `Web-API`'s, and a write for `Web-API`
/// replaces it and stores the name as written. Migration 0126 keeps one row
/// per key.
pub(crate) struct ProjectTable {
    /// The key and value columns, for a `SELECT`.
    pub(crate) columns: String,
    /// Insert, or match nothing when the Project already has a row.
    insert_if_absent: String,
    /// Update when every value column still holds the expected value.
    update_if_unchanged: String,
    /// Insert, or replace the Project's row.
    upsert: String,
}

impl ProjectTable {
    /// Placeholders: the key is `$1..$3`, the new values follow, then
    /// `updated_at` and `updated_by`; `update_if_unchanged` takes the
    /// expected values after those.
    fn new(table: &str, values: &[&str]) -> Self {
        let n = values.len();
        let list = values.join(", ");
        let written = || values.iter().copied().chain(["updated_at", "updated_by"]);
        let placeholders = (1..=n + 5)
            .map(|i| format!("${i}"))
            .collect::<Vec<_>>()
            .join(", ");
        let key = project_key_sql("project");
        let insert = format!(
            "INSERT INTO {table} (org, environment, project, {list}, updated_at, updated_by) \
             VALUES ({placeholders}) ON CONFLICT (org, environment, ({key})) DO"
        );
        let excluded = std::iter::once("project")
            .chain(written())
            .map(|c| format!("{c} = EXCLUDED.{c}"))
            .collect::<Vec<_>>()
            .join(", ");
        let set = std::iter::once("project = $3".to_string())
            .chain(
                written()
                    .enumerate()
                    .map(|(i, c)| format!("{c} = ${}", i + 4)),
            )
            .collect::<Vec<_>>()
            .join(", ");
        let unchanged: String = values
            .iter()
            .enumerate()
            .map(|(i, c)| format!(" AND {c} = ${}", i + n + 6))
            .collect();
        Self {
            columns: format!("org, environment, project, {list}"),
            insert_if_absent: format!("{insert} NOTHING"),
            update_if_unchanged: format!(
                "UPDATE {table} SET {set} \
                 WHERE org = $1 AND environment = $2 AND {key} = {}{unchanged}",
                project_key_sql("$3::text")
            ),
            upsert: format!("{insert} UPDATE SET {excluded}"),
        }
    }
}

type PgQuery<'q> = sqlx::query::Query<'q, sqlx::Postgres, sqlx::postgres::PgArguments>;

/// `environment_project_overlays`: an overlay's rules, minus the approval
/// gate settings, which only a baseline stores.
pub(crate) static OVERLAYS: LazyLock<ProjectTable> = LazyLock::new(|| {
    ProjectTable::new(
        "environment_project_overlays",
        &[
            "approvers",
            "allowed_refs",
            "wait_timer_s",
            "require_reason",
        ],
    )
});

/// Bind `rules` as the values of [`OVERLAYS`], in its column order.
fn bind_overlay_rules<'q>(
    q: PgQuery<'q>,
    rules: &'q EnvironmentProtectionRules,
    wait_timer_s: i32,
) -> PgQuery<'q> {
    q.bind(&rules.approvers)
        .bind(&rules.allowed_refs)
        .bind(wait_timer_s)
        .bind(rules.require_reason)
}

/// One of the [`OVERLAYS`] writes with `overlay`'s key, rules and the
/// update stamp bound.
fn overlay_write<'q>(
    sql: &'q str,
    overlay: &'q EnvironmentProjectOverlay,
    wait_timer_s: i32,
    updated_by: &'q str,
    updated_at: i64,
) -> PgQuery<'q> {
    let q = sqlx::query(sql)
        .bind(&overlay.org)
        .bind(&overlay.environment)
        .bind(&overlay.project);
    bind_overlay_rules(q, &overlay.rules, wait_timer_s)
        .bind(updated_at)
        .bind(updated_by)
}

pub(crate) fn overlay_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<EnvironmentProjectOverlay, OrgEnvironmentError> {
    let org: String = row.get("org");
    let environment: String = row.get("environment");
    let project: String = row.get("project");
    let what = format!("overlay {org}/{environment}/{project}");
    let rules = protection_rules_from_row(row, &what)?;
    Ok(EnvironmentProjectOverlay {
        org,
        environment,
        project,
        rules,
    })
}

/// `environment_project_privilege_grants`.
pub(crate) static GRANTS: LazyLock<ProjectTable> = LazyLock::new(|| {
    ProjectTable::new(
        "environment_project_privilege_grants",
        &["privileged_images", "permit_k8s_overlay"],
    )
});

/// Bind a grant's values (`images` is its whitelist as JSON) as the values
/// of [`GRANTS`], in its column order.
fn bind_grant_values<'q>(
    q: PgQuery<'q>,
    images: &'q serde_json::Value,
    permit_k8s_overlay: bool,
) -> PgQuery<'q> {
    q.bind(images).bind(permit_k8s_overlay)
}

/// One of the [`GRANTS`] writes with `grant`'s key, values and the update
/// stamp bound.
fn grant_write<'q>(
    sql: &'q str,
    grant: &'q EnvironmentProjectPrivilegeGrant,
    images: &'q serde_json::Value,
    updated_by: &'q str,
    updated_at: i64,
) -> PgQuery<'q> {
    let q = sqlx::query(sql)
        .bind(&grant.org)
        .bind(&grant.environment)
        .bind(&grant.project);
    bind_grant_values(q, images, grant.permit_k8s_overlay)
        .bind(updated_at)
        .bind(updated_by)
}

pub(crate) fn grant_from_row(
    row: &sqlx::postgres::PgRow,
) -> Result<EnvironmentProjectPrivilegeGrant, OrgEnvironmentError> {
    let org: String = row.get("org");
    let environment: String = row.get("environment");
    let project: String = row.get("project");
    let privileged_images: Vec<ImageGrant> = serde_json::from_value(
        row.get::<serde_json::Value, _>("privileged_images"),
    )
    .map_err(|e| {
        OrgEnvironmentError::Store(format!(
            "privilege grant {org}/{environment}/{project} holds an unreadable \
                     whitelist: {e}"
        ))
    })?;
    Ok(EnvironmentProjectPrivilegeGrant {
        org,
        environment,
        project,
        privileged_images,
        permit_k8s_overlay: row.get("permit_k8s_overlay"),
    })
}

/// Begin a read-only transaction that sees **one snapshot** for every
/// statement. Under the default READ COMMITTED each statement gets its own,
/// so a governance read racing an admin's eligibility-then-overlay edit could
/// pair the old eligibility with the new overlay — a decision neither state
/// would make. REPEATABLE READ makes the several reads one read.
pub(crate) async fn snapshot(
    pool: &sqlx::PgPool,
) -> Result<sqlx::Transaction<'_, sqlx::Postgres>, OrgEnvironmentError> {
    let mut tx = pool.begin().await.map_err(org_environment_store_err)?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await
        .map_err(org_environment_store_err)?;
    Ok(tx)
}

/// The stored Environment, re-read inside `tx` after a governance write so
/// the caller gets what is now stored.
pub(crate) async fn stored_environment(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    row: &sqlx::postgres::PgRow,
    org: &str,
    environment: &str,
) -> Result<OrgEnvironment, OrgEnvironmentError> {
    let patterns = eligible_project_patterns_of(&mut **tx, org, environment).await?;
    org_environment_from_row(row, patterns)
}

/// Lock and read an Environment's row inside `tx` — the lock every
/// baseline and eligibility write takes — or [`OrgEnvironmentError::NotFound`].
pub(crate) async fn lock_environment(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    environment: &str,
) -> Result<sqlx::postgres::PgRow, OrgEnvironmentError> {
    sqlx::query(&format!(
        "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments
         WHERE org = $1 AND name = $2
         FOR UPDATE"
    ))
    .bind(org)
    .bind(environment)
    .fetch_optional(&mut **tx)
    .await
    .map_err(org_environment_store_err)?
    .ok_or_else(|| not_found(org, environment))
}

/// Read an Environment's row inside `tx` under a share lock, or
/// [`OrgEnvironmentError::NotFound`]. `FOR SHARE`, not `FOR KEY SHARE`: only
/// a share lock conflicts with the row update every eligibility write makes,
/// so the eligibility read after it cannot change before `tx` ends.
async fn share_lock_environment(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    environment: &str,
) -> Result<sqlx::postgres::PgRow, OrgEnvironmentError> {
    sqlx::query(&format!(
        "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments
         WHERE org = $1 AND name = $2
         FOR SHARE"
    ))
    .bind(org)
    .bind(environment)
    .fetch_optional(&mut **tx)
    .await
    .map_err(org_environment_store_err)?
    .ok_or_else(|| not_found(org, environment))
}

/// The advisory lock a claim of an Environment's name holds
/// ([`EnvironmentGovernanceStore::claim_environment_name`]).
pub(crate) fn environment_name_lock_key(org: &str, name: &str) -> String {
    format!("scarab environment name {}:{org}{name}", org.len())
}

/// Eligibility compared as a set: the store returns patterns sorted, a
/// caller may hold them in any order.
fn normalized_eligibility(e: &EnvironmentProjectEligibility) -> EnvironmentProjectEligibility {
    match e {
        EnvironmentProjectEligibility::AllProjects => EnvironmentProjectEligibility::AllProjects,
        EnvironmentProjectEligibility::Projects(p) => {
            let mut p = p.clone();
            p.sort();
            p.dedup();
            EnvironmentProjectEligibility::Projects(p)
        }
    }
}

/// Why a conditional overlay or grant update matched nothing: the
/// Environment is gone, or the row is not what the caller expected.
async fn missed<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    org: &str,
    environment: &str,
) -> OrgEnvironmentError {
    match sqlx::query("SELECT 1 FROM org_environments WHERE org = $1 AND name = $2")
        .bind(org)
        .bind(environment)
        .fetch_optional(ex)
        .await
    {
        Ok(Some(_)) => OrgEnvironmentError::changed_concurrently(),
        Ok(None) => not_found(org, environment),
        Err(e) => org_environment_store_err(e),
    }
}

/// Make `grants` every Project's privilege grant in an Environment, inside
/// `tx`.
pub(crate) async fn replace_privilege_grants(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    environment: &str,
    grants: &[EnvironmentProjectPrivilegeGrant],
    updated_by: &str,
    updated_at: i64,
) -> Result<(), OrgEnvironmentError> {
    sqlx::query(
        "DELETE FROM environment_project_privilege_grants WHERE org = $1 AND environment = $2",
    )
    .bind(org)
    .bind(environment)
    .execute(&mut **tx)
    .await
    .map_err(org_environment_store_err)?;
    for grant in grants {
        let images = serde_json::to_value(&grant.privileged_images)
            .map_err(|e| OrgEnvironmentError::Store(e.to_string()))?;
        grant_write(&GRANTS.upsert, grant, &images, updated_by, updated_at)
            .execute(&mut **tx)
            .await
            .map_err(|e| write_err(e, org, environment))?;
    }
    Ok(())
}

/// Every Project's privilege grant in an Environment, by Project.
pub(crate) async fn privilege_grants_of<'e>(
    ex: impl sqlx::PgExecutor<'e>,
    org: &str,
    environment: &str,
) -> Result<Vec<EnvironmentProjectPrivilegeGrant>, OrgEnvironmentError> {
    sqlx::query(&format!(
        "SELECT {} FROM environment_project_privilege_grants
         WHERE org = $1 AND environment = $2 ORDER BY project",
        GRANTS.columns
    ))
    .bind(org)
    .bind(environment)
    .fetch_all(ex)
    .await
    .map_err(org_environment_store_err)?
    .iter()
    .map(grant_from_row)
    .collect()
}

/// Write an Environment's baseline inside `tx`, and return its row.
pub(crate) async fn write_baseline(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    environment: &str,
    protection: &EnvironmentProtectionRules,
    updated_by: &str,
    updated_at: i64,
) -> Result<sqlx::postgres::PgRow, OrgEnvironmentError> {
    let wait_timer_s = wait_timer_column(protection)?;
    let gate = &protection.approval_gate;
    let column = |v: u32, what: &str| {
        i32::try_from(v).map_err(|_| {
            OrgEnvironmentError::Invalid(format!("{what} must be at most {} seconds", i32::MAX))
        })
    };
    let added_gate_expiry_s = gate
        .added_gate_expiry_s
        .map(|v| column(v, "the added gate's expiry"))
        .transpose()?;
    let required_approvals = gate
        .required_approvals
        .map(|v| column(v, "required approvals"))
        .transpose()?;
    let max_approval_age_s = column(gate.max_approval_age_s, "the maximum approval age")?;
    sqlx::query(&format!(
        "UPDATE org_environments SET
             approvers = $3, allowed_refs = $4, wait_timer_s = $5, require_reason = $6,
             updated_at = $7, updated_by = $8, missing_gate_mode = $9,
             added_gate_expiry_s = $10, required_approvals = $11, max_approval_age_s = $12,
             replace_waiting_runs = $13, self_approval = $14,
             unknown_starter = $15
         WHERE org = $1 AND name = $2
         RETURNING {ORG_ENVIRONMENT_COLUMNS}"
    ))
    .bind(org)
    .bind(environment)
    .bind(&protection.approvers)
    .bind(&protection.allowed_refs)
    .bind(wait_timer_s)
    .bind(protection.require_reason)
    .bind(updated_at)
    .bind(updated_by)
    .bind(gate.missing_gate.as_str())
    .bind(added_gate_expiry_s)
    .bind(required_approvals)
    .bind(max_approval_age_s)
    .bind(gate.replace_waiting_runs.as_str())
    .bind(gate.self_approval.as_str())
    .bind(gate.unknown_starter.as_str())
    .fetch_optional(&mut **tx)
    .await
    .map_err(org_environment_store_err)?
    .ok_or_else(|| not_found(org, environment))
}

/// Write an Environment's eligibility inside `tx`, and return its row.
pub(crate) async fn write_eligibility(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    environment: &str,
    eligibility: &NewEnvironmentProjectEligibility,
    updated_by: &str,
    updated_at: i64,
) -> Result<sqlx::postgres::PgRow, OrgEnvironmentError> {
    // Already trimmed and checked by the write rules: the type says so.
    let (all, patterns): (bool, &[String]) = match &**eligibility {
        EnvironmentProjectEligibility::AllProjects => (true, &[]),
        EnvironmentProjectEligibility::Projects(p) => (false, p),
    };
    // The row update takes the Environment's lock first, so two
    // concurrent replaces serialize and the list ends up as one of them
    // wrote it.
    let row = sqlx::query(&format!(
        "UPDATE org_environments SET eligible_all_projects = $3, updated_at = $4, updated_by = $5
         WHERE org = $1 AND name = $2
         RETURNING {ORG_ENVIRONMENT_COLUMNS}"
    ))
    .bind(org)
    .bind(environment)
    .bind(all)
    .bind(updated_at)
    .bind(updated_by)
    .fetch_optional(&mut **tx)
    .await
    .map_err(org_environment_store_err)?
    .ok_or_else(|| not_found(org, environment))?;
    sqlx::query("DELETE FROM environment_project_eligibility WHERE org = $1 AND environment = $2")
        .bind(org)
        .bind(environment)
        .execute(&mut **tx)
        .await
        .map_err(org_environment_store_err)?;
    sqlx::query(
        "INSERT INTO environment_project_eligibility (org, environment, project_pattern)
         SELECT $1, $2, p FROM unnest($3::text[]) AS p",
    )
    .bind(org)
    .bind(environment)
    .bind(patterns)
    .execute(&mut **tx)
    .await
    .map_err(org_environment_store_err)?;
    Ok(row)
}

/// Who makes a governance change and when, and the event written with it.
#[derive(Clone, Copy)]
struct Stamp<'a> {
    updated_by: &'a str,
    updated_at: i64,
    record: Option<&'a ChangeRecord>,
}

/// The four writes behind
/// [`EnvironmentGovernanceStore::change_environment_governance`], one per
/// kind of change. `expected` is the change's.
impl PostgresDb {
    async fn put_baseline(
        &self,
        org: &str,
        environment: &str,
        protection: &EnvironmentProtectionRules,
        expected: Option<&EnvironmentProtectionRules>,
        stamp: Stamp<'_>,
    ) -> Result<OrgEnvironment, OrgEnvironmentError> {
        let Stamp {
            updated_by,
            updated_at,
            record,
        } = stamp;
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, org, environment).await?;
        if let Some(expected) = expected {
            // ADR-0073 §3: re-read under the row lock the UPDATE below would
            // take anyway, so nothing can change between this compare and
            // the write.
            let row = lock_environment(&mut tx, org, environment).await?;
            if &baseline_rules_from_row(&row, environment)? != expected {
                return Err(OrgEnvironmentError::changed_concurrently());
            }
        }
        let row = write_baseline(
            &mut tx,
            org,
            environment,
            protection,
            updated_by,
            updated_at,
        )
        .await?;
        let stored = stored_environment(&mut tx, &row, org, environment).await?;
        record_change(&mut tx, record)
            .await
            .map_err(org_environment_store_err)?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(stored)
    }

    async fn put_eligibility(
        &self,
        org: &str,
        environment: &str,
        eligibility: &NewEnvironmentProjectEligibility,
        expected: Option<&EnvironmentProjectEligibility>,
        stamp: Stamp<'_>,
    ) -> Result<OrgEnvironment, OrgEnvironmentError> {
        let Stamp {
            updated_by,
            updated_at,
            record,
        } = stamp;
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, org, environment).await?;
        if let Some(expected) = expected {
            // ADR-0073 §3: the Environment row lock is the one every
            // eligibility replace takes first, so the patterns read under it
            // are the ones this write replaces.
            let row = lock_environment(&mut tx, org, environment).await?;
            let stored = stored_environment(&mut tx, &row, org, environment).await?;
            if normalized_eligibility(&stored.eligibility) != normalized_eligibility(expected) {
                return Err(OrgEnvironmentError::changed_concurrently());
            }
        }
        let row = write_eligibility(
            &mut tx,
            org,
            environment,
            eligibility,
            updated_by,
            updated_at,
        )
        .await?;
        let stored = stored_environment(&mut tx, &row, org, environment).await?;
        record_change(&mut tx, record)
            .await
            .map_err(org_environment_store_err)?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(stored)
    }

    async fn put_project_overlay(
        &self,
        overlay: &EnvironmentProjectOverlay,
        expected: Option<Option<&EnvironmentProjectOverlay>>,
        stamp: Stamp<'_>,
    ) -> Result<(), OrgEnvironmentError> {
        let Stamp {
            updated_by,
            updated_at,
            record,
        } = stamp;
        let wait_timer_s = wait_timer_column(&overlay.rules)?;
        match expected {
            None => {}
            // ADR-0073 §3. An absent row cannot be locked, so each expectation
            // is ONE conditional statement instead: insert-if-absent, or
            // update-if-unchanged. Either matches nothing when a concurrent
            // write got there first.
            //
            // A new overlay is only for a Project the Environment admits, and
            // that is checked in this transaction, under a share lock on the
            // Environment's row: an eligibility write updates that row first,
            // so a withdrawal either commits before the check, which then sees
            // it, or waits for this insert to commit.
            Some(None) => {
                let mut tx = self
                    .pool()
                    .begin()
                    .await
                    .map_err(org_environment_store_err)?;
                let row =
                    share_lock_environment(&mut tx, &overlay.org, &overlay.environment).await?;
                let environment =
                    stored_environment(&mut tx, &row, &overlay.org, &overlay.environment).await?;
                if !environment.eligibility.admits(&overlay.project) {
                    return Err(OrgEnvironmentError::Conflict(format!(
                        "`{}` is not eligible for environment `{}`, so it has nothing to tighten",
                        overlay.project, overlay.environment
                    )));
                }
                let inserted = overlay_write(
                    &OVERLAYS.insert_if_absent,
                    overlay,
                    wait_timer_s,
                    updated_by,
                    updated_at,
                )
                .execute(&mut *tx)
                .await
                .map_err(|e| write_err(e, &overlay.org, &overlay.environment))?
                .rows_affected();
                if inserted != 1 {
                    return Err(OrgEnvironmentError::changed_concurrently());
                }
                record_change(&mut tx, record)
                    .await
                    .map_err(org_environment_store_err)?;
                tx.commit().await.map_err(org_environment_store_err)?;
                return Ok(());
            }
            Some(Some(old)) => {
                let old_wait_timer_s = wait_timer_column(&old.rules)?;
                let mut tx = self
                    .pool()
                    .begin()
                    .await
                    .map_err(org_environment_store_err)?;
                let updated = bind_overlay_rules(
                    overlay_write(
                        &OVERLAYS.update_if_unchanged,
                        overlay,
                        wait_timer_s,
                        updated_by,
                        updated_at,
                    ),
                    &old.rules,
                    old_wait_timer_s,
                )
                .execute(&mut *tx)
                .await
                .map_err(org_environment_store_err)?
                .rows_affected();
                if updated != 1 {
                    // Read on this transaction: it holds a connection.
                    return Err(missed(&mut *tx, &overlay.org, &overlay.environment).await);
                }
                record_change(&mut tx, record)
                    .await
                    .map_err(org_environment_store_err)?;
                return tx.commit().await.map_err(org_environment_store_err);
            }
        }
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        overlay_write(
            &OVERLAYS.upsert,
            overlay,
            wait_timer_s,
            updated_by,
            updated_at,
        )
        .execute(&mut *tx)
        .await
        .map_err(|e| write_err(e, &overlay.org, &overlay.environment))?;
        record_change(&mut tx, record)
            .await
            .map_err(org_environment_store_err)?;
        tx.commit().await.map_err(org_environment_store_err)
    }

    async fn put_project_privilege_grant(
        &self,
        grant: &EnvironmentProjectPrivilegeGrant,
        expected: Option<Option<&EnvironmentProjectPrivilegeGrant>>,
        stamp: Stamp<'_>,
    ) -> Result<(), OrgEnvironmentError> {
        let Stamp {
            updated_by,
            updated_at,
            record,
        } = stamp;
        let images = serde_json::to_value(&grant.privileged_images)
            .map_err(|e| OrgEnvironmentError::Store(e.to_string()))?;
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, &grant.org, &grant.environment).await?;
        match expected {
            None => {
                grant_write(&GRANTS.upsert, grant, &images, updated_by, updated_at)
                    .execute(&mut *tx)
                    .await
                    .map_err(|e| write_err(e, &grant.org, &grant.environment))?;
            }
            // ADR-0073 §3, as for overlays: one conditional statement each.
            Some(None) => {
                let inserted = grant_write(
                    &GRANTS.insert_if_absent,
                    grant,
                    &images,
                    updated_by,
                    updated_at,
                )
                .execute(&mut *tx)
                .await
                .map_err(|e| write_err(e, &grant.org, &grant.environment))?
                .rows_affected();
                if inserted != 1 {
                    return Err(OrgEnvironmentError::changed_concurrently());
                }
            }
            Some(Some(old)) => {
                // JSONB equality: the stored whitelist was written from the
                // same type, so equal values are equal documents.
                let old_images = serde_json::to_value(&old.privileged_images)
                    .map_err(|e| OrgEnvironmentError::Store(e.to_string()))?;
                let updated = bind_grant_values(
                    grant_write(
                        &GRANTS.update_if_unchanged,
                        grant,
                        &images,
                        updated_by,
                        updated_at,
                    ),
                    &old_images,
                    old.permit_k8s_overlay,
                )
                .execute(&mut *tx)
                .await
                .map_err(org_environment_store_err)?
                .rows_affected();
                if updated != 1 {
                    // Read on this transaction: it holds a connection.
                    return Err(missed(&mut *tx, &grant.org, &grant.environment).await);
                }
            }
        }
        record_change(&mut tx, record)
            .await
            .map_err(org_environment_store_err)?;
        tx.commit().await.map_err(org_environment_store_err)
    }
}

#[async_trait]
impl EnvironmentGovernanceStore for PostgresDb {
    async fn change_environment_governance(
        &self,
        change: EnvironmentGovernanceChange<'_>,
        updated_by: &str,
        updated_at: i64,
        record: Option<&ChangeRecord>,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError> {
        let stamp = Stamp {
            updated_by,
            updated_at,
            record,
        };
        match change {
            EnvironmentGovernanceChange::Baseline {
                org,
                environment,
                rules,
                expected,
            } => self
                .put_baseline(org, environment, rules, expected, stamp)
                .await
                .map(Some),
            EnvironmentGovernanceChange::Eligibility {
                org,
                environment,
                eligibility,
                expected,
            } => self
                .put_eligibility(org, environment, eligibility, expected, stamp)
                .await
                .map(Some),
            EnvironmentGovernanceChange::ProjectOverlay { overlay, expected } => self
                .put_project_overlay(overlay, expected, stamp)
                .await
                .map(|()| None),
            EnvironmentGovernanceChange::ProjectPrivilegeGrant { grant, expected } => self
                .put_project_privilege_grant(grant, expected, stamp)
                .await
                .map(|()| None),
        }
    }
    async fn org_environment(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError> {
        let mut tx = snapshot(self.pool()).await?;
        let Some(row) = sqlx::query(&format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1 AND name = $2"
        ))
        .bind(org)
        .bind(environment)
        .fetch_optional(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        else {
            return Ok(None);
        };
        let env = stored_environment(&mut tx, &row, org, environment).await?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(Some(env))
    }

    async fn deploy_governance(
        &self,
        org: &str,
        project: &str,
        environment: &str,
    ) -> Result<Option<DeployGovernance>, OrgEnvironmentError> {
        let mut tx = snapshot(self.pool()).await?;
        let Some(row) = sqlx::query(&format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1 AND name = $2"
        ))
        .bind(org)
        .bind(environment)
        .fetch_optional(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        else {
            return Ok(None);
        };
        let env = stored_environment(&mut tx, &row, org, environment).await?;
        let overlay = sqlx::query(&format!(
            "SELECT {} FROM environment_project_overlays
             WHERE org = $1 AND environment = $2 AND {} = {}",
            OVERLAYS.columns,
            project_key_sql("project"),
            project_key_sql("$3::text"),
        ))
        .bind(org)
        .bind(environment)
        .bind(project)
        .fetch_optional(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        .as_ref()
        .map(overlay_from_row)
        .transpose()?;
        let grant = sqlx::query(&format!(
            "SELECT {} FROM environment_project_privilege_grants
             WHERE org = $1 AND environment = $2 AND {} = {}",
            GRANTS.columns,
            project_key_sql("project"),
            project_key_sql("$3::text"),
        ))
        .bind(org)
        .bind(environment)
        .bind(project)
        .fetch_optional(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        .as_ref()
        .map(grant_from_row)
        .transpose()?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(Some(DeployGovernance::new(env, project, overlay, grant)))
    }

    async fn project_environment_governance(
        &self,
        org: &str,
        project: &str,
    ) -> Result<Vec<DeployGovernance>, OrgEnvironmentError> {
        let mut tx = snapshot(self.pool()).await?;
        let rows = sqlx::query(&format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1 ORDER BY name"
        ))
        .bind(org)
        .fetch_all(&mut *tx)
        .await
        .map_err(org_environment_store_err)?;
        let mut overlays: std::collections::HashMap<String, EnvironmentProjectOverlay> =
            std::collections::HashMap::new();
        for row in sqlx::query(&format!(
            "SELECT {} FROM environment_project_overlays
             WHERE org = $1 AND {} = {}",
            OVERLAYS.columns,
            project_key_sql("project"),
            project_key_sql("$2::text"),
        ))
        .bind(org)
        .bind(project)
        .fetch_all(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        {
            let overlay = overlay_from_row(&row)?;
            overlays.insert(overlay.environment.clone(), overlay);
        }
        let mut grants: std::collections::HashMap<String, EnvironmentProjectPrivilegeGrant> =
            std::collections::HashMap::new();
        for row in sqlx::query(&format!(
            "SELECT {} FROM environment_project_privilege_grants
             WHERE org = $1 AND {} = {}",
            GRANTS.columns,
            project_key_sql("project"),
            project_key_sql("$2::text"),
        ))
        .bind(org)
        .bind(project)
        .fetch_all(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        {
            let grant = grant_from_row(&row)?;
            grants.insert(grant.environment.clone(), grant);
        }
        let mut governance = Vec::new();
        for row in &rows {
            let name: String = row.get("name");
            let env = stored_environment(&mut tx, row, org, &name).await?;
            let g =
                DeployGovernance::new(env, project, overlays.remove(&name), grants.remove(&name));
            // Eligibility is a glob the store cannot evaluate in SQL without
            // a second matcher, so the filter runs here, on the one matcher.
            if g.eligible || g.overlay.is_some() || g.privilege_grant.is_some() {
                governance.push(g);
            }
        }
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(governance)
    }

    async fn delete_environment_project_overlay(
        &self,
        org: &str,
        environment: &str,
        project: &str,
    ) -> Result<bool, OrgEnvironmentError> {
        let deleted = sqlx::query(&format!(
            "DELETE FROM environment_project_overlays
                 WHERE org = $1 AND environment = $2 AND {} = {}",
            project_key_sql("project"),
            project_key_sql("$3::text"),
        ))
        .bind(org)
        .bind(environment)
        .bind(project)
        .execute(self.pool())
        .await
        .map_err(org_environment_store_err)?
        .rows_affected();
        Ok(deleted > 0)
    }

    async fn delete_environment_project_privilege_grant(
        &self,
        org: &str,
        environment: &str,
        project: &str,
        record: Option<&ChangeRecord>,
    ) -> Result<bool, OrgEnvironmentError> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, org, environment).await?;
        let deleted = sqlx::query(&format!(
            "DELETE FROM environment_project_privilege_grants
                 WHERE org = $1 AND environment = $2 AND {} = {}",
            project_key_sql("project"),
            project_key_sql("$3::text"),
        ))
        .bind(org)
        .bind(environment)
        .bind(project)
        .execute(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        .rows_affected();
        if deleted == 0 {
            return Ok(false);
        }
        record_change(&mut tx, record)
            .await
            .map_err(org_environment_store_err)?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(true)
    }

    async fn claim_environment_name(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<EnvironmentNameClaim>, OrgEnvironmentError> {
        // A transaction-scoped advisory lock, so every server replica sees
        // the same claim. The key is a 64-bit hash of the org and the name
        // (length-prefixed, so no two pairs share a string); a collision
        // costs a spurious 409, never a lost write. `try` rather than wait:
        // a waiter would hold a pooled connection the holder may need.
        // Releasing rolls the transaction back and waits for it, which
        // frees the lock. A dropped claim drops the transaction, which sqlx
        // rolls back when its connection goes back to the pool, a moment
        // later.
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        // The holder works on other connections and on the secret store while
        // this transaction sends nothing, for as long as its request takes,
        // so the pool's limit on an idle transaction would free the name in
        // the middle of the work. With no limit, the claim of a server that
        // stopped goes when its connection closes, and that of one cut off
        // from the network when Postgres's TCP keepalives give up on it.
        // Until then only claims of this one name are refused: the
        // transaction holds no row, and nothing waits for its lock.
        sqlx::query("SET LOCAL idle_in_transaction_session_timeout = 0")
            .execute(&mut *tx)
            .await
            .map_err(org_environment_store_err)?;
        let key = environment_name_lock_key(org, name);
        let locked: bool =
            sqlx::query_scalar("SELECT pg_try_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(key)
                .fetch_one(&mut *tx)
                .await
                .map_err(org_environment_store_err)?;
        Ok(locked.then(|| {
            EnvironmentNameClaim::released_by(move || async move {
                // A failed rollback leaves a connection sqlx will not reuse;
                // closing it ends the session, which frees the lock too.
                if let Err(e) = tx.rollback().await {
                    tracing::warn!(error = %e, "releasing an environment name claim");
                }
            })
        }))
    }

    async fn duplicate_environment(
        &self,
        org: &str,
        from: &str,
        to: &NewOrgEnvironmentName,
        id: &EnvironmentId,
        display_name: Option<&OrgEnvironmentDisplayName>,
        updated_by: &str,
        updated_at: i64,
    ) -> Result<OrgEnvironment, OrgEnvironmentError> {
        let to: &str = to;
        let display_name: Option<&str> = display_name.map(|d| &**d);
        // Each row is copied whole through `jsonb_populate_record`, with only
        // the key, the Environment's id and the stamps replaced: a baseline, overlay or grant
        // column a later migration adds is copied without this code knowing
        // of it. One transaction: a failure on any table leaves no copy.
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, org, to).await?;
        let taken = |e: sqlx::Error| match &e {
            sqlx::Error::Database(d) if d.code().as_deref() == Some(UNIQUE_VIOLATION) => {
                OrgEnvironmentError::already_exists(org, to)
            }
            _ => org_environment_store_err(e),
        };
        let copied = sqlx::query(
            "INSERT INTO org_environments
             SELECT (jsonb_populate_record(NULL::org_environments, to_jsonb(e) || jsonb_build_object(
                 'name', $3::text, 'display_name', $4::text,
                 'created_at', $5::bigint, 'updated_at', $5::bigint, 'updated_by', $6::text,
                 'id', $7::text))).*
             FROM org_environments e WHERE e.org = $1 AND e.name = $2",
        )
        .bind(org)
        .bind(from)
        .bind(to)
        .bind(display_name)
        .bind(updated_at)
        .bind(updated_by)
        .bind(id.as_str())
        .execute(&mut *tx)
        .await
        .map_err(taken)?
        .rows_affected();
        if copied == 0 {
            return Err(not_found(org, from));
        }
        sqlx::query(
            "INSERT INTO environment_project_eligibility
             SELECT (jsonb_populate_record(NULL::environment_project_eligibility,
                 to_jsonb(x) || jsonb_build_object('environment', $3::text))).*
             FROM environment_project_eligibility x WHERE x.org = $1 AND x.environment = $2",
        )
        .bind(org)
        .bind(from)
        .bind(to)
        .execute(&mut *tx)
        .await
        .map_err(org_environment_store_err)?;
        for table in [
            "environment_project_overlays",
            "environment_project_privilege_grants",
        ] {
            sqlx::query(&format!(
                "INSERT INTO {table}
                 SELECT (jsonb_populate_record(NULL::{table}, to_jsonb(x) || jsonb_build_object(
                     'environment', $3::text, 'updated_at', $4::bigint, 'updated_by', $5::text))).*
                 FROM {table} x WHERE x.org = $1 AND x.environment = $2"
            ))
            .bind(org)
            .bind(from)
            .bind(to)
            .bind(updated_at)
            .bind(updated_by)
            .execute(&mut *tx)
            .await
            .map_err(org_environment_store_err)?;
        }
        let row = sqlx::query(&format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1 AND name = $2"
        ))
        .bind(org)
        .bind(to)
        .fetch_one(&mut *tx)
        .await
        .map_err(org_environment_store_err)?;
        let copy = stored_environment(&mut tx, &row, org, to).await?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(copy)
    }

    async fn delete_environment_cascade(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Option<EnvironmentCascadeDeletion>, OrgEnvironmentError> {
        let mut tx = self
            .pool()
            .begin()
            .await
            .map_err(org_environment_store_err)?;
        refuse_chart_environment(&mut tx, org, environment).await?;
        // The row lock every eligibility write takes first, and one that
        // conflicts with the key-share lock a new overlay or grant row takes
        // on its Environment: a concurrent insert waits for this transaction
        // and then finds no Environment (its foreign key fails).
        match lock_environment(&mut tx, org, environment).await {
            Ok(_) => {}
            Err(OrgEnvironmentError::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(e),
        }
        let mut deleted = EnvironmentCascadeDeletion::default();
        for (table, out) in [
            ("environment_project_overlays", &mut deleted.overlays),
            (
                "environment_project_privilege_grants",
                &mut deleted.privilege_grants,
            ),
        ] {
            *out = sqlx::query_scalar(&format!(
                "DELETE FROM {table} WHERE org = $1 AND environment = $2 RETURNING project"
            ))
            .bind(org)
            .bind(environment)
            .fetch_all(&mut *tx)
            .await
            .map_err(org_environment_store_err)?;
            out.sort();
        }
        // Its eligibility goes with it (ON DELETE CASCADE).
        sqlx::query("DELETE FROM org_environments WHERE org = $1 AND name = $2")
            .bind(org)
            .bind(environment)
            .execute(&mut *tx)
            .await
            .map_err(org_environment_store_err)?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(Some(deleted))
    }

    async fn environment_projects(
        &self,
        org: &str,
        environment: &str,
    ) -> Result<Vec<EnvironmentProjectRecord>, OrgEnvironmentError> {
        let mut tx = snapshot(self.pool()).await?;
        let Some(row) = sqlx::query(&format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments WHERE org = $1 AND name = $2"
        ))
        .bind(org)
        .bind(environment)
        .fetch_optional(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        else {
            return Err(not_found(org, environment));
        };
        let env = stored_environment(&mut tx, &row, org, environment).await?;
        let overlays = sqlx::query(&format!(
            "SELECT {} FROM environment_project_overlays
             WHERE org = $1 AND environment = $2",
            OVERLAYS.columns
        ))
        .bind(org)
        .bind(environment)
        .fetch_all(&mut *tx)
        .await
        .map_err(org_environment_store_err)?
        .iter()
        .map(overlay_from_row)
        .collect::<Result<Vec<_>, _>>()?;
        let grants = privilege_grants_of(&mut *tx, org, environment).await?;
        tx.commit().await.map_err(org_environment_store_err)?;
        Ok(EnvironmentProjectRecord::collect(&env, overlays, grants))
    }
}
