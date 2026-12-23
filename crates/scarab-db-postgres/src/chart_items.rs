//! The Environments and Policies the Helm chart owns (ADR-0101, migration
//! 0162): what refuses everyone else's writes to them, the start's apply,
//! the read-only plan `config check` prints, and the acts that bind an
//! approver nobody was yet.
//!
//! One advisory lock orders these writes. A start takes it alone; every
//! write of something the chart may own takes it shared, before any row, and
//! reads `chart_items` under it. So a write commits before a start reads, or
//! sees what the start recorded.

use std::collections::{BTreeSet, HashMap};

use async_trait::async_trait;
use scarab_forge::project_name_key;
use scarab_identity::{
    names_a_group, security_event_kind, ApproverKind, NamedApproverEntry, SecurityEvent,
};
use scarab_org_settings::{
    approver_list, compare, Change, ChangeKind, ChartItem, ChartItemError, ChartItemStore,
    ChartState, Comparison, ItemKey, ItemKind, ItemRecord, KnownApprovers, OrgSettings,
    RecordedApprover, StoredEnvironment, Target, CHART_ACTOR,
};
use scarab_policy::store::{NewPolicy, PolicyChange, PolicyScope, PolicyStoreError};
use scarab_project::{EnvironmentId, NewEnvironmentProjectEligibility, OrgEnvironmentError};
use serde_json::{json, Value};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, Row};

use crate::environment_governance::{
    environment_name_lock_key, privilege_grants_of, replace_privilege_grants, stored_environment,
    write_baseline, write_eligibility,
};
use crate::identity::step_up::insert_security_event;
use crate::org_environments::{org_environment_store_err, ORG_ENVIRONMENT_COLUMNS};
use crate::policies::{insert_policy, policy_from_row, write_version, POLICY_COLUMNS};
use crate::PostgresDb;

type Tx<'t> = sqlx::Transaction<'t, sqlx::Postgres>;

const CHART_LOCK: &str = "scarab:chart-items";

/// How many Pods' last applies are kept. A rollout has a few.
const KEPT_APPLIES: i64 = 500;

/// Why the chart's values were not applied.
#[derive(Debug, thiserror::Error)]
pub enum ChartApplyError {
    /// [`Comparison::refused`] says why. Nothing was written.
    #[error("{}", .0.refused.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))]
    Refused(Box<Comparison>),
    #[error("chart item store: {0}")]
    Store(String),
}

impl From<sqlx::Error> for ChartApplyError {
    fn from(e: sqlx::Error) -> Self {
        Self::Store(e.to_string())
    }
}

impl From<OrgEnvironmentError> for ChartApplyError {
    fn from(e: OrgEnvironmentError) -> Self {
        Self::Store(e.to_string())
    }
}

impl From<PolicyStoreError> for ChartApplyError {
    fn from(e: PolicyStoreError) -> Self {
        Self::Store(e.to_string())
    }
}

/// What a start brings to an apply beside the values.
pub struct ChartApply<'a> {
    pub now_ms: i64,
    pub chart_version: &'a str,
    /// This Pod's name; `None` outside Kubernetes.
    pub pod: Option<&'a str>,
    /// Randomness comes from the caller, as for every id.
    pub new_environment_id: &'a (dyn Fn() -> EnvironmentId + Send + Sync),
}

/// What an apply did.
#[derive(Debug)]
pub enum ChartApplied {
    /// The database is as the values say; the comparison is what it took.
    Written(Box<Comparison>),
    /// This Pod applied these values before, and another Pod has applied
    /// its own since: nothing was written (ADR-0101 §7).
    AnotherPodIsLater,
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

/// Begin a write of the Environment `name`: refused when the chart owns it,
/// and it cannot come to own it before `tx` ends.
pub(crate) async fn refuse_chart_environment(
    tx: &mut Tx<'_>,
    org: &str,
    name: &str,
) -> Result<(), OrgEnvironmentError> {
    keep_chart_out(tx)
        .await
        .map_err(org_environment_store_err)?;
    let owned = chart_owns(tx, &environment_key(org, name))
        .await
        .map_err(org_environment_store_err)?;
    if owned {
        return Err(OrgEnvironmentError::OwnedByChart(name.to_string()));
    }
    Ok(())
}

fn environment_key(org: &str, name: &str) -> ItemKey {
    ItemKey {
        org: org.to_string(),
        kind: ItemKind::Environment,
        project: None,
        name: name.to_string(),
    }
}

const RECORD_COLUMNS: &str = "org, kind, project, name, written, approvers, applied_at";

fn record_from_row(r: &PgRow) -> Result<ItemRecord, sqlx::Error> {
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

/// The one person `name` stands for: an id, an exact login, or the one login
/// that matches ignoring case, merges followed. The rule of
/// [`scarab_identity::resolve_principal`], inside a transaction.
async fn person_named(ex: &mut PgConnection, name: &str) -> Result<Option<String>, sqlx::Error> {
    let rows: Vec<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT id, handle, merged_into FROM principals
          WHERE id = $1 OR lower(handle) = lower($1) ORDER BY handle",
    )
    .bind(name)
    .fetch_all(&mut *ex)
    .await?;
    let exact =
        |by: fn(&(String, String, Option<String>)) -> &String| rows.iter().find(|r| by(r) == name);
    let found = exact(|r| &r.0)
        .or_else(|| exact(|r| &r.1))
        .or(match &rows[..] {
            [one] => Some(one),
            _ => None,
        });
    let Some((id, _, merged)) = found else {
        return Ok(None);
    };
    let (mut id, mut merged) = (id.clone(), merged.clone());
    // The chain is short; the bound keeps a corrupt cycle from spinning.
    for _ in 0..16 {
        let Some(next) = merged else {
            return Ok(Some(id));
        };
        merged = sqlx::query_scalar("SELECT merged_into FROM principals WHERE id = $1")
            .bind(&next)
            .fetch_optional(&mut *ex)
            .await?
            .flatten();
        id = next;
    }
    Ok(None)
}

/// The one group `named` stands for in `org`; `None` when there is none, or
/// teams of two forges have the path.
async fn group_named(
    ex: &mut PgConnection,
    org: &str,
    named: &NamedApproverEntry,
) -> Result<Option<String>, sqlx::Error> {
    let sql = match named.kind {
        ApproverKind::Group => {
            "SELECT id FROM org_groups WHERE org = $1 AND lower(name) = lower($2)"
        }
        _ => "SELECT id FROM forge_groups WHERE org = $1 AND lower(path) = lower($2)",
    };
    let ids: Vec<String> = sqlx::query_scalar(sql)
        .bind(org)
        .bind(&named.name)
        .fetch_all(ex)
        .await?;
    Ok(match &ids[..] {
        [id] => Some(id.clone()),
        _ => None,
    })
}

/// When each of `people` last left each of `orgs` (unix ms).
async fn left_times(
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

/// Everything [`compare`] reads. With `lock`, the Environments' rows are
/// locked: the server's own removal of someone who left waits for `tx`, or
/// is read here.
async fn chart_state(
    tx: &mut Tx<'_>,
    values: &OrgSettings,
    records: Vec<ItemRecord>,
    lock: bool,
) -> Result<ChartState, ChartApplyError> {
    let orgs: Vec<String> = values
        .orgs
        .iter()
        .chain(records.iter().map(|r| &r.key.org))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .cloned()
        .collect();
    let rows = sqlx::query(&format!(
        "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments
          WHERE org = ANY($1) ORDER BY org, name {}",
        if lock { "FOR UPDATE" } else { "" }
    ))
    .bind(&orgs)
    .fetch_all(&mut **tx)
    .await?;
    let mut environments = Vec::with_capacity(rows.len());
    for row in &rows {
        let (org, name): (String, String) = (row.get("org"), row.get("name"));
        environments.push(StoredEnvironment {
            environment: stored_environment(tx, row, &org, &name).await?,
            grants: privilege_grants_of(&mut **tx, &org, &name).await?,
        });
    }
    let policies = sqlx::query(&format!(
        "SELECT {POLICY_COLUMNS} FROM policies WHERE org = ANY($1) AND NOT deleted"
    ))
    .bind(&orgs)
    .fetch_all(&mut **tx)
    .await?
    .iter()
    .map(policy_from_row)
    .collect::<Result<_, _>>()?;

    let mut found = HashMap::new();
    for entry in &values.environments {
        let org = &entry.environment.org;
        for named in &entry.approvers {
            let id = match named.kind {
                ApproverKind::Person => person_named(tx, &named.name).await?,
                _ => group_named(tx, org, named).await?,
            };
            if let Some(id) = id {
                found.insert((org.clone(), named.clone()), id);
            }
        }
    }
    let people: Vec<String> = found
        .values()
        .chain(
            records
                .iter()
                .flat_map(|r| &r.approvers)
                .filter_map(|a| a.id.as_ref()),
        )
        .filter(|id| !names_a_group(id))
        .cloned()
        .collect();
    let left = left_times(tx, &orgs, &people).await?;
    Ok(ChartState {
        environments,
        policies,
        records,
        approvers: KnownApprovers { found, left },
        orgs: sqlx::query_scalar(
            "SELECT name FROM orgs UNION SELECT DISTINCT org FROM forge_repos",
        )
        .fetch_all(&mut **tx)
        .await?,
        projects: sqlx::query_as(
            "SELECT DISTINCT org, project FROM forge_repos WHERE org = ANY($1)",
        )
        .bind(&orgs)
        .fetch_all(&mut **tx)
        .await?,
    })
}

async fn all_records(tx: &mut Tx<'_>) -> Result<Vec<ItemRecord>, sqlx::Error> {
    sqlx::query(&format!(
        "SELECT {RECORD_COLUMNS} FROM chart_items ORDER BY org, kind, project, name"
    ))
    .fetch_all(&mut **tx)
    .await?
    .iter()
    .map(record_from_row)
    .collect()
}

impl PostgresDb {
    /// What [`apply_chart_items`](Self::apply_chart_items) would do with
    /// `values`, from one read-only snapshot: nothing is written or
    /// migrated. `None` when this database cannot be compared: it has no
    /// Scarab tables, or those of a version too old for this one to read.
    /// The chart's records may be missing (a version before them): then the
    /// chart owns nothing yet.
    pub async fn plan_chart_items(
        &self,
        values: &OrgSettings,
        now_ms: i64,
    ) -> Result<Option<Comparison>, ChartApplyError> {
        let mut tx = self.pool().begin().await?;
        sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
            .execute(&mut *tx)
            .await?;
        let readable: bool = sqlx::query_scalar(
            "SELECT count(*) = 3 FROM information_schema.columns
              WHERE table_schema = current_schema()
                AND (table_name, column_name) IN (('org_environments', 'replace_waiting_runs'),
                                                  ('forge_groups', 'path'),
                                                  ('policies', 'source_hash'))",
        )
        .fetch_one(&mut *tx)
        .await?;
        if !readable {
            return Ok(None);
        }
        let recorded: bool = sqlx::query_scalar("SELECT to_regclass('chart_items') IS NOT NULL")
            .fetch_one(&mut *tx)
            .await?;
        let records = if recorded {
            all_records(&mut tx).await?
        } else {
            Vec::new()
        };
        let state = chart_state(&mut tx, values, records, false).await?;
        Ok(Some(compare(values, &state, now_ms)))
    }

    /// Make the database what `values` say, all in one transaction, or
    /// refuse and write nothing. Only what differs is written, so a second
    /// replica or a restart changes nothing.
    pub async fn apply_chart_items(
        &self,
        values: &OrgSettings,
        apply: &ChartApply<'_>,
    ) -> Result<ChartApplied, ChartApplyError> {
        let mut tx = self.pool().begin().await?;
        // First the names' claims, in one order: a delete or a Duplicate
        // that holds one deletes or writes secrets outside its own store's
        // transaction, and must finish before the chart takes the name.
        // They never wait for a second name, and take the chart's lock only
        // after their claim, so nothing here can wait in a circle.
        let mut names: Vec<String> = values
            .environments
            .iter()
            .map(|e| environment_name_lock_key(&e.environment.org, &e.environment.name))
            .collect();
        names.sort();
        for key in names.iter().map(String::as_str) {
            sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
                .bind(key)
                .execute(&mut *tx)
                .await?;
        }
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
            .bind(CHART_LOCK)
            .execute(&mut *tx)
            .await?;
        if !take_turn(&mut tx, values, apply).await? {
            return Ok(ChartApplied::AnotherPodIsLater);
        }
        let records = all_records(&mut tx).await?;
        let state = chart_state(&mut tx, values, records, true).await?;
        let outcome = compare(values, &state, apply.now_ms);
        if !outcome.refused.is_empty() {
            return Err(ChartApplyError::Refused(Box::new(outcome)));
        }
        let writer = Writer { values, apply };
        for change in outcome.changes() {
            writer.write(&mut tx, change).await?;
        }
        for (key, settings) in &outcome.released {
            writer.release(&mut tx, key, settings.as_ref()).await?;
        }
        tx.commit().await?;
        Ok(ChartApplied::Written(Box::new(outcome)))
    }
}

/// Whether this Pod may apply `values`, recorded: not when it applied these
/// same values before and another Pod has applied since.
async fn take_turn(
    tx: &mut Tx<'_>,
    values: &OrgSettings,
    apply: &ChartApply<'_>,
) -> Result<bool, sqlx::Error> {
    let Some(pod) = apply.pod else {
        return Ok(true);
    };
    let stale: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM chart_applies mine JOIN chart_applies later
                            ON later.seq > mine.seq
                         WHERE mine.pod = $1 AND mine.values_hash = $2)",
    )
    .bind(pod)
    .bind(&values.hash)
    .fetch_one(&mut **tx)
    .await?;
    if stale {
        return Ok(false);
    }
    // A new row, so `seq` says who applied last.
    sqlx::query("DELETE FROM chart_applies WHERE pod = $1")
        .bind(pod)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO chart_applies (pod, values_hash, applied_at) VALUES ($1, $2, $3)")
        .bind(pod)
        .bind(&values.hash)
        .bind(apply.now_ms)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "DELETE FROM chart_applies
          WHERE seq <= (SELECT seq FROM chart_applies ORDER BY seq DESC OFFSET $1 LIMIT 1)",
    )
    .bind(KEPT_APPLIES)
    .execute(&mut **tx)
    .await?;
    Ok(true)
}

/// Writes a [`Comparison`]'s items inside the apply's transaction.
struct Writer<'a> {
    values: &'a OrgSettings,
    apply: &'a ChartApply<'a>,
}

impl Writer<'_> {
    async fn write(&self, tx: &mut Tx<'_>, change: &Change) -> Result<(), ChartApplyError> {
        let approvers: &[RecordedApprover] = match &change.target {
            Target::Environment { approvers, .. } => approvers,
            Target::Policy { .. } => &[],
        };
        if change.kind != ChangeKind::Recorded {
            self.write_item(tx, change).await?;
            let kind = match change.kind {
                ChangeKind::TakenOver => security_event_kind::CHART_ITEM_TAKEN_OVER,
                _ => security_event_kind::CHART_ITEM_APPLIED,
            };
            let mut detail = json!({"old": change.old, "new": change.new});
            if !change.edited_outside.is_empty() {
                detail["edited_outside"] = json!(change.edited_outside);
            }
            self.event(tx, kind, &change.key, detail).await?;
        }
        // `applied_at` is when the item changed; a record alone keeps it.
        sqlx::query(
            "INSERT INTO chart_items (org, kind, project, name, written, approvers, applied_at,
                                      chart_version, values_hash)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (org, kind, project, name) DO UPDATE SET
                 written = EXCLUDED.written, approvers = EXCLUDED.approvers,
                 applied_at = CASE WHEN $10 THEN EXCLUDED.applied_at
                                   ELSE chart_items.applied_at END,
                 chart_version = EXCLUDED.chart_version, values_hash = EXCLUDED.values_hash",
        )
        .bind(&change.key.org)
        .bind(change.key.kind.as_str())
        .bind(change.key.project.as_deref().unwrap_or_default())
        .bind(&change.key.name)
        .bind(change.written())
        .bind(json!(approvers))
        .bind(self.apply.now_ms)
        .bind(self.apply.chart_version)
        .bind(&self.values.hash)
        .bind(change.kind != ChangeKind::Recorded)
        .execute(&mut **tx)
        .await?;
        Ok(())
    }

    async fn write_item(&self, tx: &mut Tx<'_>, change: &Change) -> Result<(), ChartApplyError> {
        let now = self.apply.now_ms;
        match &change.target {
            Target::Environment {
                environment: env,
                grants,
                ..
            } => {
                sqlx::query(
                    "INSERT INTO org_environments
                         (org, name, display_name, description, created_at, updated_at, updated_by,
                          id)
                     VALUES ($1, $2, $3, $4, $5, $5, $6, $7)
                     ON CONFLICT (org, name) DO UPDATE SET
                         display_name = EXCLUDED.display_name, description = EXCLUDED.description,
                         updated_at = EXCLUDED.updated_at, updated_by = EXCLUDED.updated_by",
                )
                .bind(&env.org)
                .bind(&env.name)
                .bind(&env.display_name)
                .bind(&env.description)
                .bind(now)
                .bind(CHART_ACTOR)
                .bind((self.apply.new_environment_id)().as_str())
                .execute(&mut **tx)
                .await?;
                write_baseline(tx, &env.org, &env.name, &env.protection, CHART_ACTOR, now).await?;
                let eligibility = NewEnvironmentProjectEligibility::parse(env.eligibility.clone())?;
                write_eligibility(tx, &env.org, &env.name, &eligibility, CHART_ACTOR, now).await?;
                let before = change.old.as_ref().map(|o| &o["privileges"]);
                if before != Some(&change.new["privileges"]) {
                    replace_privilege_grants(tx, &env.org, &env.name, grants, CHART_ACTOR, now)
                        .await?;
                }
            }
            Target::Policy {
                project,
                policy,
                stored,
            } => {
                let reason = format!(
                    "Helm chart {}, values {}",
                    self.apply.chart_version, self.values.hash
                );
                let org = change.key.org.clone();
                match stored {
                    None => {
                        let new = NewPolicy {
                            id: new_id(tx).await?,
                            scope: match project {
                                None => PolicyScope::Org { org },
                                Some(project) => PolicyScope::Project {
                                    org,
                                    project: project.clone(),
                                },
                            },
                            body: (**policy).clone(),
                            source: None,
                            author: CHART_ACTOR.to_string(),
                            reason,
                            step_up_ref: None,
                            at: now,
                        };
                        insert_policy(tx, &new).await?;
                    }
                    Some((id, version)) => {
                        let by = PolicyChange {
                            author: CHART_ACTOR.to_string(),
                            reason,
                            step_up_ref: None,
                            at: now,
                        };
                        write_version(tx, id, *version, Some((policy, None)), &by, true).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn release(
        &self,
        tx: &mut Tx<'_>,
        key: &ItemKey,
        settings: Option<&Value>,
    ) -> Result<(), ChartApplyError> {
        sqlx::query(
            "DELETE FROM chart_items WHERE org = $1 AND kind = $2 AND project = $3 AND name = $4",
        )
        .bind(&key.org)
        .bind(key.kind.as_str())
        .bind(key.project.as_deref().unwrap_or_default())
        .bind(&key.name)
        .execute(&mut **tx)
        .await?;
        let detail = json!({"old": settings, "new": settings});
        self.event(tx, security_event_kind::CHART_ITEM_RELEASED, key, detail)
            .await
    }

    async fn event(
        &self,
        tx: &mut Tx<'_>,
        kind: &str,
        key: &ItemKey,
        mut detail: Value,
    ) -> Result<(), ChartApplyError> {
        detail["item"] = key.kind.as_str().into();
        if let Some(project) = &key.project {
            detail["project"] = project.as_str().into();
        }
        detail["chart_version"] = self.apply.chart_version.into();
        detail["values_hash"] = self.values.hash.as_str().into();
        let event = SecurityEvent {
            seq: 0,
            id: new_id(tx).await?,
            org: Some(key.org.clone()),
            at: self.apply.now_ms,
            kind: kind.to_string(),
            subject: CHART_ACTOR.to_string(),
            caller: CHART_ACTOR.to_string(),
            op: None,
            target: Some(key.name.clone()),
            confirmation_id: None,
            request_id: None,
            passkey_id: None,
            session_hash: None,
            detail,
        };
        insert_security_event(&mut **tx, &event).await?;
        Ok(())
    }
}

/// A random id for a Policy or an event.
async fn new_id(tx: &mut Tx<'_>) -> Result<String, sqlx::Error> {
    sqlx::query_scalar("SELECT gen_random_uuid()::text")
        .fetch_one(&mut **tx)
        .await
}

// ---------------------------------------------------------------------------
// Approvers nobody was yet (ADR-0101 §4)
// ---------------------------------------------------------------------------

/// `org`'s Environment records in which an approver of `kind` waits whose
/// name is `name`, ignoring case.
async fn records_waiting_for(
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

async fn store_approvers(tx: &mut Tx<'_>, record: &ItemRecord) -> Result<(), sqlx::Error> {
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
async fn replace_entry(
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
        let left = left_times(tx, &[org.clone()], &[from.to_string()]).await?;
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

fn item_err(e: sqlx::Error) -> ChartItemError {
    ChartItemError::Store(e.to_string())
}

#[async_trait]
impl ChartItemStore for PostgresDb {
    async fn chart_items(&self, org: &str) -> Result<Vec<ChartItem>, ChartItemError> {
        sqlx::query(&format!(
            "SELECT {RECORD_COLUMNS} FROM chart_items WHERE org = $1"
        ))
        .bind(org)
        .fetch_all(self.pool())
        .await
        .map_err(item_err)?
        .iter()
        .map(|r| record_from_row(r).map_err(item_err))
        .collect()
    }

    async fn chart_item(&self, key: &ItemKey) -> Result<Option<ChartItem>, ChartItemError> {
        sqlx::query(&format!(
            "SELECT {RECORD_COLUMNS} FROM chart_items
              WHERE org = $1 AND kind = $2 AND project = $3 AND name = $4"
        ))
        .bind(&key.org)
        .bind(key.kind.as_str())
        .bind(
            key.project
                .as_deref()
                .map(project_name_key)
                .unwrap_or_default(),
        )
        .bind(&key.name)
        .fetch_optional(self.pool())
        .await
        .map_err(item_err)?
        .map(|r| record_from_row(&r).map_err(item_err))
        .transpose()
    }

    async fn waiting_for(
        &self,
        org: &str,
        approver: &NamedApproverEntry,
    ) -> Result<Vec<String>, ChartItemError> {
        let mut conn = self.pool().acquire().await.map_err(item_err)?;
        Ok(records_waiting_for(&mut conn, org, approver)
            .await
            .map_err(item_err)?
            .into_iter()
            .map(|r| r.key.name)
            .collect())
    }

    async fn confirm_person(
        &self,
        org: &str,
        environment: &str,
        approver: &NamedApproverEntry,
        principal: &str,
        now_ms: i64,
        event: &SecurityEvent,
    ) -> Result<(), ChartItemError> {
        let mut tx = self.pool().begin().await.map_err(item_err)?;
        keep_chart_out(&mut tx).await.map_err(item_err)?;
        let row = sqlx::query(&format!(
            "SELECT {RECORD_COLUMNS} FROM chart_items
              WHERE org = $1 AND kind = 'environment' AND name = $2 FOR UPDATE"
        ))
        .bind(org)
        .bind(environment)
        .fetch_optional(&mut *tx)
        .await
        .map_err(item_err)?
        .ok_or(ChartItemError::NotFound)?;
        let mut record = record_from_row(&row).map_err(item_err)?;
        let env_row = sqlx::query(&format!(
            "SELECT {ORG_ENVIRONMENT_COLUMNS} FROM org_environments
              WHERE org = $1 AND name = $2 FOR UPDATE"
        ))
        .bind(org)
        .bind(environment)
        .fetch_optional(&mut *tx)
        .await
        .map_err(item_err)?
        .ok_or(ChartItemError::NotFound)?;
        let mut rules = crate::org_environments::baseline_rules_from_row(&env_row, environment)
            .map_err(|e| ChartItemError::Store(e.to_string()))?;

        // The name must still stand for the person the admin was shown.
        if person_named(&mut tx, &approver.name)
            .await
            .map_err(item_err)?
            .as_deref()
            != Some(principal)
        {
            return Err(ChartItemError::Conflict(format!(
                "`{}` is not the person you were shown any more; reload and look again",
                approver.name
            )));
        }
        let people: Vec<String> = record
            .approvers
            .iter()
            .filter_map(|a| a.id.clone())
            .collect();
        let left = left_times(&mut tx, &[org.to_string()], &people)
            .await
            .map_err(item_err)?;
        let left_at = |id: &str| left.get(&(org.to_string(), id.to_string())).copied();
        let entry = record
            .approvers
            .iter_mut()
            .find(|a| a.kind == ApproverKind::Person && a.name == approver.name)
            .ok_or(ChartItemError::NotFound)?;
        if entry.id.is_some() && !entry.left(&rules.approvers, left_at) {
            return Err(ChartItemError::Conflict(format!(
                "`{}` is confirmed already",
                approver.name
            )));
        }
        entry.id = Some(principal.to_string());
        entry.bound_at = now_ms;
        store_approvers(&mut tx, &record).await.map_err(item_err)?;
        let waiting = approver.waiting();
        let listed = replace_entry(&mut tx, org, environment, &waiting, principal, now_ms)
            .await
            .map_err(item_err)?;
        if !listed {
            // They had left and no entry held their place.
            rules.approvers = approver_list(
                &record.approvers,
                &rules.approval_gate,
                &rules.approvers,
                left_at,
            );
            write_baseline(&mut tx, org, environment, &rules, CHART_ACTOR, now_ms)
                .await
                .map_err(|e| ChartItemError::Store(e.to_string()))?;
        }
        insert_security_event(&mut *tx, event)
            .await
            .map_err(item_err)?;
        tx.commit().await.map_err(item_err)
    }
}
