//! [`PolicyStore`] on Postgres (ADR-0075 §9, §11; migration 0070).
//!
//! A write takes the Policy row `FOR UPDATE`, compares its version with the
//! one the caller read, and writes the row and a `policy_versions` row in one
//! transaction. Names are unique per scope among live Policies, held by a
//! partial unique index; a unique violation on it is
//! [`PolicyStoreError::NameTaken`]. That index compares a Project's name
//! exactly, so a create or rename also checks the name among the Policies
//! of every spelling of the Project (flow audit B16). A `step.admit` decision is held to one
//! per Attempt by another partial unique index; a violation there is
//! [`PolicyStoreError::Conflict`].
//!
//! `policies.source` is read back only while `source_hash` equals the row's
//! `content_hash` (migration 0120): a server from before that migration
//! updates the body and leaves the source, which is then stale.

use async_trait::async_trait;
use serde_json::Value;
use sqlx::postgres::PgRow;
use sqlx::Row;

use scarab_policy::decision::{DecisionOutcome, PolicyDecision, PolicyResult};
use scarab_policy::policy::{Checkpoint, Policy};
use scarab_policy::store::{
    decision_page_limit, DecisionCursor, DecisionFilter, DecisionRecord, NewPolicy, PolicyChange,
    PolicyDecisionCounts, PolicyScope, PolicyStore, PolicyStoreError, PolicyVersion,
    RunCreationClaim, RunCreationRow, StoredPolicy,
};

use scarab_org_settings::ItemKey;

use crate::chart_items::{chart_owns, keep_chart_out};
use crate::PostgresDb;

/// SQLSTATE `unique_violation`.
const UNIQUE_VIOLATION: &str = "23505";
const NAME_INDEX: &str = "policies_scope_name_live_idx";

fn store_err(e: sqlx::Error) -> PolicyStoreError {
    PolicyStoreError::Store(e.to_string())
}

/// The name of the unique index `e` violated, if it is a unique violation.
fn violated_index(e: &sqlx::Error) -> Option<String> {
    match e {
        sqlx::Error::Database(d) if d.code().as_deref() == Some(UNIQUE_VIOLATION) => {
            Some(d.constraint().unwrap_or_default().to_string())
        }
        _ => None,
    }
}

fn to_i64(n: u64) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn to_u64(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

pub(crate) const POLICY_COLUMNS: &str = "id, org, project, name, version, body, content_hash, \
     CASE WHEN source_hash = content_hash THEN source END AS source, deleted, created_at, \
     updated_at";

/// [`POLICY_COLUMNS`] without the YAML source, for the Policies an
/// evaluation reads: it never shows the text, which can be 64 KiB each.
pub(crate) const EVALUATED_POLICY_COLUMNS: &str =
    "id, org, project, name, version, body, content_hash, \
     NULL::text AS source, deleted, created_at, updated_at";

/// A `policies` row back into the domain. A body this binary cannot read is
/// reported, never defaulted.
pub(crate) fn policy_from_row(r: &PgRow) -> Result<StoredPolicy, PolicyStoreError> {
    let id: String = r.get("id");
    let body: Policy = serde_json::from_value(r.get::<Value, _>("body"))
        .map_err(|e| PolicyStoreError::Store(format!("policy {id}: unreadable body: {e}")))?;
    let org: String = r.get("org");
    let scope = match r.get::<Option<String>, _>("project") {
        None => PolicyScope::Org { org },
        Some(project) => PolicyScope::Project { org, project },
    };
    Ok(StoredPolicy {
        scope,
        name: r.get("name"),
        version: to_u64(r.get("version")),
        body,
        content_hash: r.get("content_hash"),
        source: r.get("source"),
        deleted: r.get("deleted"),
        created_at: r.get("created_at"),
        updated_at: r.get("updated_at"),
        id,
    })
}

fn version_from_row(r: &PgRow) -> Result<PolicyVersion, PolicyStoreError> {
    let policy_id: String = r.get("policy_id");
    let version = to_u64(r.get("version"));
    let body: Policy = serde_json::from_value(r.get::<Value, _>("body")).map_err(|e| {
        PolicyStoreError::Store(format!(
            "policy {policy_id} version {version}: unreadable body: {e}"
        ))
    })?;
    Ok(PolicyVersion {
        policy_id,
        version,
        body,
        content_hash: r.get("content_hash"),
        source: r.get("source"),
        author: r.get("author"),
        reason: r.get("reason"),
        step_up_ref: r.get("step_up_ref"),
        deleted: r.get("deleted"),
        at: r.get("at"),
    })
}

const DECISION_COLUMNS: &str = "id, org, project, run_id, step_id, attempt, checkpoint, \
     schema_version, input, policy_set_digest, outcome, messages, results, at";

fn decision_from_row(r: &PgRow) -> Result<DecisionRecord, PolicyStoreError> {
    let id: String = r.get("id");
    let unreadable = |what: &str, e: String| {
        PolicyStoreError::Store(format!("decision {id}: unreadable {what}: {e}"))
    };
    let checkpoint: String = r.get("checkpoint");
    let checkpoint = Checkpoint::parse(&checkpoint)
        .ok_or_else(|| unreadable("checkpoint", checkpoint.clone()))?;
    let results: Vec<PolicyResult> = serde_json::from_value(r.get::<Value, _>("results"))
        .map_err(|e| unreadable("results", e.to_string()))?;
    let outcome = match r.get::<String, _>("outcome").as_str() {
        "allow" => DecisionOutcome::Allow,
        "deny" => DecisionOutcome::Deny {
            messages: serde_json::from_value(r.get::<Value, _>("messages"))
                .map_err(|e| unreadable("messages", e.to_string()))?,
        },
        other => return Err(unreadable("outcome", other.to_string())),
    };
    let attempt: Option<i64> = r.get("attempt");
    let schema_version: i32 = r.get("schema_version");
    Ok(DecisionRecord {
        org: r.get("org"),
        project: r.get("project"),
        run_id: r.get("run_id"),
        step_id: r.get("step_id"),
        attempt: attempt.map(|a| u32::try_from(a).unwrap_or(u32::MAX)),
        decision: PolicyDecision {
            checkpoint,
            schema_version: u32::try_from(schema_version).unwrap_or(0),
            input: r.get("input"),
            policy_set_digest: r.get("policy_set_digest"),
            results,
            outcome,
        },
        at: r.get("at"),
        id,
    })
}

fn body_json(body: &Policy) -> Result<Value, PolicyStoreError> {
    serde_json::to_value(body).map_err(|e| PolicyStoreError::Invalid(e.to_string()))
}

/// [`PolicyStoreError::NameTaken`] when a live Policy of `org`, at the
/// Project whose name has the key of `project` (or at the org when `None`),
/// other than `except`, is named `name`. The unique index compares the
/// Project's name exactly, and a Project's Policies are read by its key
/// (flow audit B16): `deny-prod` stored at `web-api` must refuse another
/// `deny-prod` at `Web-API`. A transaction-scoped advisory lock on the key
/// and name serializes two writes of one name under two spellings.
async fn name_free_by_key(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    org: &str,
    project: Option<&str>,
    name: &str,
    except: Option<&str>,
) -> Result<(), PolicyStoreError> {
    let key = project.map(scarab_forge::project_name_key);
    let lock_key = key.as_deref().unwrap_or("");
    // Lengths first, so no two (org, key, name) give one text.
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!(
            "policies-name:{}:{}:{org}{lock_key}{name}",
            org.len(),
            lock_key.len()
        ))
        .execute(&mut **tx)
        .await
        .map_err(store_err)?;
    let taken: bool = sqlx::query_scalar(&format!(
        "SELECT EXISTS (SELECT 1 FROM policies \
           WHERE org = $1 AND name = $3 AND NOT deleted \
             AND id IS DISTINCT FROM $4 \
             AND (project IS NULL AND $2::text IS NULL OR {} = $2::text))",
        crate::project_key_sql("project"),
    ))
    .bind(org)
    .bind(key.as_deref())
    .bind(name)
    .bind(except)
    .fetch_one(&mut **tx)
    .await
    .map_err(store_err)?;
    if taken {
        return Err(PolicyStoreError::NameTaken(name.to_string()));
    }
    Ok(())
}

/// Locks a live Policy, checks its version, and writes `body` and its
/// `source` as the next version, inside `tx`; `None` deletes, keeping the
/// last body and source. Refused for a Policy the Helm chart owns, unless
/// the chart writes it (`by_chart`).
pub(crate) async fn write_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    expected_version: u64,
    body: Option<(&Policy, Option<&str>)>,
    change: &PolicyChange,
    by_chart: bool,
) -> Result<StoredPolicy, PolicyStoreError> {
    let row = sqlx::query(&format!(
        "SELECT {POLICY_COLUMNS} FROM policies WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(store_err)?;
    let Some(row) = row else {
        return Err(PolicyStoreError::NotFound);
    };
    let current = policy_from_row(&row)?;
    if current.deleted {
        return Err(PolicyStoreError::NotFound);
    }
    let owned = !by_chart
        && (chart_owns_policy(tx, &current.scope, &current.name).await?
            || match body {
                Some((body, _)) => chart_owns_policy(tx, &current.scope, &body.name).await?,
                None => false,
            });
    if owned {
        return Err(PolicyStoreError::OwnedByChart(current.name));
    }
    if current.version != expected_version {
        return Err(PolicyStoreError::Conflict);
    }
    let deleted = body.is_none();
    let (body, source) = body.unwrap_or((&current.body, current.source.as_deref()));
    if body.name != current.name {
        name_free_by_key(
            tx,
            current.scope.org(),
            current.scope.project(),
            &body.name,
            Some(id),
        )
        .await?;
    }
    let json = body_json(body)?;
    let hash = body.content_hash();
    let version = current.version + 1;
    let updated = sqlx::query(&format!(
        "UPDATE policies SET name = $2, checkpoint = $3, version = $4, body = $5, \
         content_hash = $6, deleted = $7, updated_at = $8, source = $9, \
         source_hash = $6 WHERE id = $1 \
         RETURNING {POLICY_COLUMNS}"
    ))
    .bind(id)
    .bind(&body.name)
    .bind(body.checkpoint.as_str())
    .bind(to_i64(version))
    .bind(&json)
    .bind(&hash)
    .bind(deleted)
    .bind(change.at)
    .bind(source)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| match violated_index(&e) {
        Some(ix) if ix == NAME_INDEX => PolicyStoreError::NameTaken(body.name.clone()),
        _ => store_err(e),
    })?;
    let content = VersionContent {
        body: &json,
        hash: &hash,
        source,
    };
    insert_version(tx, id, version, &content, change, deleted).await?;
    policy_from_row(&updated)
}

impl PostgresDb {
    /// [`write_version`] by a person, in its own transaction.
    async fn write_version_recorded(
        &self,
        id: &str,
        expected_version: u64,
        body: Option<(&Policy, Option<&str>)>,
        change: &PolicyChange,
    ) -> Result<StoredPolicy, PolicyStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        keep_chart_out(&mut tx).await.map_err(store_err)?;
        let stored = write_version(&mut tx, id, expected_version, body, change, false).await?;
        tx.commit().await.map_err(store_err)?;
        Ok(stored)
    }
}

/// Whether the Helm chart owns the Policy `name` of `scope`.
async fn chart_owns_policy(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    scope: &PolicyScope,
    name: &str,
) -> Result<bool, PolicyStoreError> {
    chart_owns(tx, &ItemKey::policy(scope.org(), scope.project(), name))
        .await
        .map_err(store_err)
}

/// What a version row stores of the Policy: its body as JSON, the body's
/// content hash, and the YAML it was saved from.
struct VersionContent<'a> {
    body: &'a Value,
    hash: &'a str,
    source: Option<&'a str>,
}

async fn insert_version(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: &str,
    version: u64,
    content: &VersionContent<'_>,
    change: &PolicyChange,
    deleted: bool,
) -> Result<(), PolicyStoreError> {
    sqlx::query(
        "INSERT INTO policy_versions \
         (policy_id, version, body, content_hash, author, reason, step_up_ref, deleted, at, \
          source) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
    )
    .bind(id)
    .bind(to_i64(version))
    .bind(content.body)
    .bind(content.hash)
    .bind(&change.author)
    .bind(&change.reason)
    .bind(&change.step_up_ref)
    .bind(deleted)
    .bind(change.at)
    .bind(content.source)
    .execute(&mut **tx)
    .await
    .map_err(store_err)?;
    Ok(())
}

/// Writes a new Policy and its first version inside `tx`.
pub(crate) async fn insert_policy(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    new: &NewPolicy,
) -> Result<StoredPolicy, PolicyStoreError> {
    let body = &new.body;
    let json = body_json(body)?;
    let hash = body.content_hash();
    name_free_by_key(tx, new.scope.org(), new.scope.project(), &body.name, None).await?;
    let row = sqlx::query(&format!(
        "INSERT INTO policies \
         (id, org, project, name, checkpoint, version, body, content_hash, deleted, \
          created_at, updated_at, source, source_hash) \
         VALUES ($1, $2, $3, $4, $5, 1, $6, $7, false, $8, $8, $9, $7) \
         RETURNING {POLICY_COLUMNS}"
    ))
    .bind(&new.id)
    .bind(new.scope.org())
    .bind(new.scope.project())
    .bind(&body.name)
    .bind(body.checkpoint.as_str())
    .bind(&json)
    .bind(&hash)
    .bind(new.at)
    .bind(&new.source)
    .fetch_one(&mut **tx)
    .await
    .map_err(|e| match violated_index(&e) {
        Some(ix) if ix == NAME_INDEX => PolicyStoreError::NameTaken(body.name.clone()),
        Some(_) => PolicyStoreError::Conflict,
        None => store_err(e),
    })?;
    let change = PolicyChange {
        author: new.author.clone(),
        reason: new.reason.clone(),
        step_up_ref: new.step_up_ref.clone(),
        at: new.at,
    };
    let content = VersionContent {
        body: &json,
        hash: &hash,
        source: new.source.as_deref(),
    };
    insert_version(tx, &new.id, 1, &content, &change, false).await?;
    policy_from_row(&row)
}

#[async_trait]
impl PolicyStore for PostgresDb {
    async fn create(&self, new: &NewPolicy) -> Result<StoredPolicy, PolicyStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        keep_chart_out(&mut tx).await.map_err(store_err)?;
        if chart_owns_policy(&mut tx, &new.scope, &new.body.name).await? {
            return Err(PolicyStoreError::OwnedByChart(new.body.name.clone()));
        }
        let stored = insert_policy(&mut tx, new).await?;
        tx.commit().await.map_err(store_err)?;
        Ok(stored)
    }

    async fn update(
        &self,
        id: &str,
        expected_version: u64,
        body: &Policy,
        source: Option<&str>,
        change: &PolicyChange,
    ) -> Result<StoredPolicy, PolicyStoreError> {
        self.write_version_recorded(id, expected_version, Some((body, source)), change)
            .await
    }

    async fn delete(
        &self,
        id: &str,
        expected_version: u64,
        change: &PolicyChange,
    ) -> Result<StoredPolicy, PolicyStoreError> {
        self.write_version_recorded(id, expected_version, None, change)
            .await
    }

    async fn get(&self, id: &str) -> Result<Option<StoredPolicy>, PolicyStoreError> {
        let row = sqlx::query(&format!(
            "SELECT {POLICY_COLUMNS} FROM policies WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        row.as_ref().map(policy_from_row).transpose()
    }

    async fn list(&self, scope: &PolicyScope) -> Result<Vec<StoredPolicy>, PolicyStoreError> {
        let rows = sqlx::query(&format!(
            "SELECT {POLICY_COLUMNS} FROM policies \
             WHERE org = $1 AND NOT deleted \
               AND (project IS NULL AND $2::text IS NULL OR {} = {}) \
             ORDER BY name COLLATE \"C\"",
            crate::project_key_sql("project"),
            crate::project_key_sql("$2::text"),
        ))
        .bind(scope.org())
        .bind(scope.project())
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter().map(policy_from_row).collect()
    }

    async fn list_in_org(&self, org: &str) -> Result<Vec<StoredPolicy>, PolicyStoreError> {
        let rows = sqlx::query(&format!(
            "SELECT {POLICY_COLUMNS} FROM policies \
             WHERE org = $1 AND NOT deleted \
             ORDER BY project COLLATE \"C\" NULLS FIRST, name COLLATE \"C\""
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter().map(policy_from_row).collect()
    }

    async fn versions(&self, id: &str) -> Result<Vec<PolicyVersion>, PolicyStoreError> {
        let rows = sqlx::query(
            "SELECT policy_id, version, body, content_hash, source, author, reason, \
             step_up_ref, deleted, at FROM policy_versions WHERE policy_id = $1 \
             ORDER BY version",
        )
        .bind(id)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter().map(version_from_row).collect()
    }

    async fn version(
        &self,
        id: &str,
        version: u64,
    ) -> Result<Option<PolicyVersion>, PolicyStoreError> {
        let row = sqlx::query(
            "SELECT policy_id, version, body, content_hash, source, author, reason, \
             step_up_ref, deleted, at FROM policy_versions WHERE policy_id = $1 \
             AND version = $2",
        )
        .bind(id)
        .bind(to_i64(version))
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        row.as_ref().map(version_from_row).transpose()
    }

    async fn effective(
        &self,
        org: &str,
        project: Option<&str>,
        checkpoint: Checkpoint,
    ) -> Result<Vec<StoredPolicy>, PolicyStoreError> {
        let rows = sqlx::query(&format!(
            "SELECT {EVALUATED_POLICY_COLUMNS} FROM policies \
             WHERE org = $1 AND checkpoint = $2 AND NOT deleted \
               AND (project IS NULL OR {} = {}) \
             ORDER BY project IS NOT NULL, name COLLATE \"C\"",
            crate::project_key_sql("project"),
            crate::project_key_sql("$3::text"),
        ))
        .bind(org)
        .bind(checkpoint.as_str())
        .bind(project)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter().map(policy_from_row).collect()
    }

    async fn record_decision(&self, record: &DecisionRecord) -> Result<String, PolicyStoreError> {
        insert_decision(self.pool(), record).await?;
        Ok(record.id.clone())
    }

    async fn record_run_create_decision(
        &self,
        record: &DecisionRecord,
        run: &RunCreationRow,
    ) -> Result<(String, bool), PolicyStoreError> {
        let mut tx = self.pool().begin().await.map_err(store_err)?;
        // The webhook delivery outcome first (ADR-0083 §2): a key another
        // try recorded leaves nothing of this write, the decision included.
        if let RunCreationClaim::Delivery(d) = &run.claim {
            let claim = crate::delivery::RunClaim::of_policy_row(d, run.created_at);
            if !crate::delivery::claim_delivery_run(&mut tx, &claim, &run.run_id)
                .await
                .map_err(store_err)?
            {
                tx.rollback().await.map_err(store_err)?;
                return Err(PolicyStoreError::DeliveryClaimed);
            }
        }
        insert_decision(&mut *tx, record).await?;
        let start = match &run.claim {
            RunCreationClaim::StartKey { key, request } => Some(scarab_engine::RunStartKey {
                key: key.clone(),
                request: request.clone(),
            }),
            RunCreationClaim::Nothing | RunCreationClaim::Delivery(_) => None,
        };
        let inserted = crate::insert_creating_run(
            &mut tx,
            &run.run_id,
            run.ir_version,
            run.event_schema_version,
            start.as_ref(),
            run.created_at,
        )
        .await
        .map_err(store_err)?;
        // A key another Run holds leaves nothing of this write either.
        let refused = match inserted {
            crate::RunRowInsert::Written => None,
            crate::RunRowInsert::KeyHeld => Some(PolicyStoreError::StartKeyHeld),
            crate::RunRowInsert::KeysUnenforced => Some(PolicyStoreError::StartKeysUnenforced),
        };
        if let Some(refused) = refused {
            tx.rollback().await.map_err(store_err)?;
            return Err(refused);
        }
        tx.commit().await.map_err(store_err)?;
        Ok((record.id.clone(), true))
    }

    async fn decision(&self, id: &str) -> Result<Option<DecisionRecord>, PolicyStoreError> {
        let row = sqlx::query(&format!(
            "SELECT {DECISION_COLUMNS} FROM policy_decisions WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(self.pool())
        .await
        .map_err(store_err)?;
        row.as_ref().map(decision_from_row).transpose()
    }

    async fn decisions_for_run(
        &self,
        run_id: &str,
    ) -> Result<Vec<DecisionRecord>, PolicyStoreError> {
        let rows = sqlx::query(&format!(
            "SELECT {DECISION_COLUMNS} FROM policy_decisions WHERE run_id = $1 ORDER BY at, id"
        ))
        .bind(run_id)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter().map(decision_from_row).collect()
    }

    async fn org_decisions(
        &self,
        org: &str,
        limit: usize,
        before: Option<&DecisionCursor>,
    ) -> Result<Vec<DecisionRecord>, PolicyStoreError> {
        let limit = decision_page_limit(limit) as i64;
        let rows = sqlx::query(&format!(
            "SELECT {DECISION_COLUMNS} FROM policy_decisions \
             WHERE org = $1 AND ($3::BIGINT IS NULL OR (at, id) < ($3, $4)) \
             ORDER BY at DESC, id DESC LIMIT $2"
        ))
        .bind(org)
        .bind(limit)
        .bind(before.map(|c| c.at))
        .bind(before.map(|c| c.id.as_str()))
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter().map(decision_from_row).collect()
    }

    async fn filtered_org_decisions(
        &self,
        org: &str,
        limit: usize,
        before: Option<&DecisionCursor>,
        filter: &DecisionFilter,
    ) -> Result<Vec<DecisionRecord>, PolicyStoreError> {
        let limit = decision_page_limit(limit) as i64;
        // `results @> [{"policy_id": …}]`: a result for that Policy, matched
        // or not, as `DecisionFilter::selects` reads it.
        let rows = sqlx::query(&format!(
            "SELECT {DECISION_COLUMNS} FROM policy_decisions \
             WHERE org = $1 AND ($3::BIGINT IS NULL OR (at, id) < ($3, $4)) \
             AND ($5::TEXT IS NULL OR checkpoint = $5) \
             AND ($6::TEXT IS NULL OR results @> jsonb_build_array(jsonb_build_object('policy_id', $6::TEXT))) \
             AND ($7::BIGINT IS NULL OR at >= $7) \
             ORDER BY at DESC, id DESC LIMIT $2"
        ))
        .bind(org)
        .bind(limit)
        .bind(before.map(|c| c.at))
        .bind(before.map(|c| c.id.as_str()))
        .bind(filter.checkpoint.map(Checkpoint::as_str))
        .bind(filter.policy_id.as_deref())
        .bind(filter.since)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        rows.iter().map(decision_from_row).collect()
    }

    async fn org_decision_counts(
        &self,
        org: &str,
        since: i64,
    ) -> Result<Vec<PolicyDecisionCounts>, PolicyStoreError> {
        // One row per Policy, counted as `count_decisions` counts: a failed
        // rule denies when its Policy was enforced, and is a would-deny in
        // audit mode.
        let rows = sqlx::query(
            "SELECT r->>'policy_id' AS policy_id, \
               count(*) FILTER (WHERE r->'outcome'->>'kind' <> 'not_matched') AS matched, \
               count(*) FILTER (WHERE r->'outcome'->>'kind' = 'denied' \
                 OR (r->'outcome'->>'kind' = 'error' AND r->>'mode' = 'enforce')) AS denied, \
               count(*) FILTER (WHERE r->'outcome'->>'kind' = 'would_deny' \
                 OR (r->'outcome'->>'kind' = 'error' AND r->>'mode' = 'audit')) AS would_deny \
             FROM policy_decisions d CROSS JOIN LATERAL jsonb_array_elements(d.results) r \
             WHERE d.org = $1 AND d.at >= $2 \
             GROUP BY 1 \
             HAVING count(*) FILTER (WHERE r->'outcome'->>'kind' <> 'not_matched') > 0 \
             ORDER BY 1",
        )
        .bind(org)
        .bind(since)
        .fetch_all(self.pool())
        .await
        .map_err(store_err)?;
        Ok(rows
            .iter()
            .map(|r| PolicyDecisionCounts {
                policy_id: r.get("policy_id"),
                matched: r.get::<i64, _>("matched") as u64,
                denied: r.get::<i64, _>("denied") as u64,
                would_deny: r.get::<i64, _>("would_deny") as u64,
            })
            .collect())
    }
}

/// One `policy_decisions` row. [`PolicyStoreError::Conflict`] when the
/// `step.admit` index or the primary key says it is recorded already.
pub(crate) async fn insert_decision<'e, E>(
    executor: E,
    record: &DecisionRecord,
) -> Result<(), PolicyStoreError>
where
    E: sqlx::PgExecutor<'e>,
{
    let d = &record.decision;
    let results =
        serde_json::to_value(&d.results).map_err(|e| PolicyStoreError::Invalid(e.to_string()))?;
    let outcome = match d.outcome {
        DecisionOutcome::Allow => "allow",
        DecisionOutcome::Deny { .. } => "deny",
    };
    sqlx::query(&format!(
        "INSERT INTO policy_decisions ({DECISION_COLUMNS}) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)"
    ))
    .bind(&record.id)
    .bind(&record.org)
    .bind(&record.project)
    .bind(&record.run_id)
    .bind(&record.step_id)
    .bind(record.attempt.map(i64::from))
    .bind(d.checkpoint.as_str())
    .bind(i32::try_from(d.schema_version).unwrap_or(i32::MAX))
    .bind(&d.input)
    .bind(&d.policy_set_digest)
    .bind(outcome)
    .bind(serde_json::json!(d.messages()))
    .bind(&results)
    .bind(record.at)
    .execute(executor)
    .await
    .map_err(|e| match violated_index(&e) {
        // The step.admit index, or the primary key: recorded already.
        Some(_) => PolicyStoreError::Conflict,
        None => store_err(e),
    })?;
    Ok(())
}
