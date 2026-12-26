//! What the Helm chart owns (ADR-0101, migration 0162), as the stores of
//! Environments, Policies and groups read it before they write: which items
//! are the chart's, and the approvers nobody was yet. `chart_apply` writes
//! the items themselves.
//!
//! One advisory lock orders these writes. A start takes it alone; every
//! write of something the chart may own takes it shared, before any row, and
//! reads `chart_items` under it. So a write commits before a start reads, or
//! sees what the start recorded.

use std::collections::HashMap;

use scarab_identity::{security_event_kind, NamedApproverEntry};
use scarab_org_settings::{ItemKey, ItemKind, ItemRecord, RecordedApprover, CHART_ACTOR};
use serde_json::json;
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

type Tx<'t> = sqlx::Transaction<'t, sqlx::Postgres>;

const CHART_LOCK: &str = "scarab:chart-items";

/// The start's side of the lock: alone until `tx` ends.
pub(crate) async fn lock_chart_items(tx: &mut Tx<'_>) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(CHART_LOCK)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Hold off every start's apply until `tx` ends. The first statement of a
/// write that may touch a chart item.
pub(crate) async fn keep_chart_out(tx: &mut Tx<'_>) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT pg_advisory_xact_lock_shared(hashtextextended($1, 0))")
        .bind(CHART_LOCK)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Whether the chart owns `key`. True for as long as `tx` runs when it took
/// [`keep_chart_out`].
pub(crate) async fn chart_owns(tx: &mut Tx<'_>, key: &ItemKey) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM chart_items
                         WHERE org = $1 AND kind = $2 AND project = $3 AND name = $4)",
    )
    .bind(&key.org)
    .bind(key.kind.as_str())
    .bind(key.project.as_deref().unwrap_or_default())
    .bind(&key.name)
    .fetch_one(&mut **tx)
    .await
}

pub(crate) const RECORD_COLUMNS: &str = "org, kind, project, name, written, approvers, applied_at";

pub(crate) fn record_from_row(r: &PgRow) -> Result<ItemRecord, sqlx::Error> {
    let kind: String = r.get("kind");
    let project: String = r.get("project");
    Ok(ItemRecord {
        key: ItemKey {
            org: r.get("org"),
            kind: ItemKind::parse(&kind)
                .ok_or_else(|| sqlx::Error::Decode(format!("chart item kind `{kind}`").into()))?,
            project: (!project.is_empty()).then_some(project),
            name: r.get("name"),
        },
        written: r.get("written"),
        approvers: serde_json::from_value(r.get("approvers"))
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        applied_at: r.get("applied_at"),
    })
}

/// When each of `people` last left each of `orgs` (unix ms).
pub(crate) async fn left_times(
    ex: &mut PgConnection,
    orgs: &[String],
    people: &[String],
) -> Result<HashMap<(String, String), i64>, sqlx::Error> {
    if people.is_empty() {
        return Ok(HashMap::new());
    }
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT org, subject, max(at) FROM org_security_events
          WHERE subject = ANY($1) AND org = ANY($2) AND starts_with(kind, $3)
          GROUP BY org, subject",
    )
    .bind(people)
    .bind(orgs)
    .bind(security_event_kind::LEFT_ORG_PREFIX)
    .fetch_all(ex)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(org, subject, at)| ((org, subject), at))
        .collect())
}

// ---------------------------------------------------------------------------
// Approvers nobody was yet (ADR-0101 §4)
// ---------------------------------------------------------------------------

/// `org`'s Environment records in which an approver of `kind` waits whose
/// name is `name`, ignoring case.
pub(crate) async fn records_waiting_for(
    ex: &mut PgConnection,
    org: &str,
    named: &NamedApproverEntry,
) -> Result<Vec<ItemRecord>, sqlx::Error> {
    let records = sqlx::query(&format!(
        "SELECT {RECORD_COLUMNS} FROM chart_items
          WHERE org = $1 AND kind = 'environment' ORDER BY name"
    ))
    .bind(org)
    .fetch_all(ex)
    .await?
    .iter()
    .map(record_from_row)
    .collect::<Result<Vec<_>, _>>()?;
    Ok(records
        .into_iter()
        .filter(|r| r.approvers.iter().any(|a| waits_as(a, named)))
        .collect())
}

fn waits_as(a: &RecordedApprover, named: &NamedApproverEntry) -> bool {
    a.id.is_none() && a.kind == named.kind && a.name.to_lowercase() == named.name.to_lowercase()
}

/// Bind `id`, a group that has just come to be called `named`, wherever an
/// approver of that name waits in `org`, and return those Environments.
/// `tx` took [`keep_chart_out`].
pub(crate) async fn bind_waiting_group(
    tx: &mut Tx<'_>,
    org: &str,
    named: &NamedApproverEntry,
    id: &str,
    now_ms: i64,
) -> Result<Vec<String>, sqlx::Error> {
    let mut bound = Vec::new();
    for mut record in records_waiting_for(tx, org, named).await? {
        let mut entries = Vec::new();
        for a in record.approvers.iter_mut().filter(|a| waits_as(a, named)) {
            entries.push(a.named().waiting());
            a.id = Some(id.to_string());
            a.bound_at = now_ms;
        }
        store_approvers(tx, &record).await?;
        for entry in entries {
            replace_entry(tx, org, &record.key.name, &entry, id, now_ms).await?;
        }
        bound.push(record.key.name);
    }
    Ok(bound)
}

pub(crate) async fn store_approvers(
    tx: &mut Tx<'_>,
    record: &ItemRecord,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE chart_items SET approvers = $3
          WHERE org = $1 AND kind = 'environment' AND name = $2",
    )
    .bind(&record.key.org)
    .bind(&record.key.name)
    .bind(json!(record.approvers))
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Put `id` where an Environment's approvers have `entry`, listed once.
/// Whether the list has `id` now.
pub(crate) async fn replace_entry(
    tx: &mut Tx<'_>,
    org: &str,
    environment: &str,
    entry: &str,
    id: &str,
    now_ms: i64,
) -> Result<bool, sqlx::Error> {
    let listed: Option<bool> = sqlx::query_scalar(
        "UPDATE org_environments SET updated_at = $5, updated_by = $6, approvers = (
             SELECT COALESCE(array_agg(a ORDER BY first_seen), '{}')
             FROM (SELECT a, min(i) AS first_seen
                   FROM unnest(array_replace(approvers, $3, $4)) WITH ORDINALITY u(a, i)
                   GROUP BY a) once)
          WHERE org = $1 AND name = $2 RETURNING $4 = ANY(approvers)",
    )
    .bind(org)
    .bind(environment)
    .bind(entry)
    .bind(id)
    .bind(now_ms)
    .bind(CHART_ACTOR)
    .fetch_optional(&mut **tx)
    .await?;
    Ok(listed.unwrap_or_default())
}

/// The records' side of folding Principal `from` into `into`, before the
/// approver lists are rewritten. Where `from` left the org and is off the
/// list, the approver waits again: `into` would come back under a new id.
pub(crate) async fn merge_recorded_approvers(
    tx: &mut Tx<'_>,
    from: &str,
    into: &str,
) -> Result<(), sqlx::Error> {
    keep_chart_out(tx).await?;
    let rows = sqlx::query(&format!(
        "SELECT {RECORD_COLUMNS} FROM chart_items
          WHERE approvers @> jsonb_build_array(jsonb_build_object('id', $1::text))"
    ))
    .bind(from)
    .fetch_all(&mut **tx)
    .await?;
    for row in &rows {
        let mut record = record_from_row(row)?;
        let (org, name) = (record.key.org.clone(), record.key.name.clone());
        let list: Vec<String> = sqlx::query_scalar(
            "SELECT unnest(approvers) FROM org_environments WHERE org = $1 AND name = $2",
        )
        .bind(&org)
        .bind(&name)
        .fetch_all(&mut **tx)
        .await?;
        let left = left_times(tx, std::slice::from_ref(&org), &[from.to_string()]).await?;
        let left_at = |id: &str| left.get(&(org.clone(), id.to_string())).copied();
        for a in &mut record.approvers {
            if a.id.as_deref() == Some(from) {
                a.id = (!a.left(&list, left_at)).then(|| into.to_string());
            }
        }
        store_approvers(tx, &record).await?;
    }
    Ok(())
}
