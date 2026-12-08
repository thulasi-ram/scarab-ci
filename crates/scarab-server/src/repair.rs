//! `scarab-server admin repair list` and `apply <id>` (git-bug 38f1443): an
//! operator's Repair, straight at the database.
//!
//! Like `admin grant`, it needs only the database URL, never migrates, and
//! trusts whoever holds the database credentials. It cannot read the forge,
//! so it applies the stored facts as they are: the Project must still record
//! the old id, and the new repository's owner (when the Diagnosis recorded
//! it) must be the connection's known account. Whether the old repository
//! still exists under another name is not checked; the org Settings page
//! checks it. The new id does not count as read by an admin for the Forgejo
//! account check, and no webhook is registered: a connection declared in
//! configuration gets it at the server's next start, another one through
//! Register webhook.

use scarab_db_postgres::PostgresDb;
use scarab_identity::security_event_kind as kind;
use scarab_project::repair::{Diagnosis, DiagnosisFacts, DiagnosisStore, RepairHow, RepairRefused};

use crate::step_up::admin::OperatorInfo;

/// The caller and subject an operator's Repair is recorded as.
pub const OPERATOR_REPAIR_CALLER: &str = "operator:repair";

/// The first migration the commands need (the `diagnoses` table).
pub const REPAIR_MIN_SCHEMA: i64 = 133;

/// How many closed Diagnoses `list --all` shows.
const CLOSED_LISTED: u32 = 50;

/// How `apply` ended, when it did not fail.
#[derive(Debug)]
pub enum OperatorRepair {
    Repaired(Box<Diagnosis>),
    /// Refused; nothing of the Project changed. The text says why.
    Refused(String),
}

async fn require_schema(db: &PostgresDb) -> Result<(), String> {
    match db
        .schema_version()
        .await
        .map_err(|e| format!("could not read the schema version: {e}"))?
    {
        Some(v) if v >= REPAIR_MIN_SCHEMA => Ok(()),
        Some(v) => Err(format!(
            "the database schema is at migration {v}, older than {REPAIR_MIN_SCHEMA} (the \
             Diagnoses); upgrade the server first — this command never migrates"
        )),
        None => Err("the database has never been migrated; this command never migrates".into()),
    }
}

/// The open Diagnoses (and with `all`, the latest closed ones) of `org`, or
/// of every Org.
pub async fn list(db: &PostgresDb, org: Option<&str>, all: bool) -> Result<Vec<Diagnosis>, String> {
    require_schema(db).await?;
    DiagnosisStore::list(db, org, if all { CLOSED_LISTED } else { 0 })
        .await
        .map_err(|e| e.to_string())
}

/// One line of `list`.
pub fn line(d: &Diagnosis) -> String {
    let state = match (d.state.as_str(), d.cleared_because) {
        ("cleared", Some(why)) => format!("cleared ({})", why.as_str()),
        (s, _) => s.to_string(),
    };
    format!(
        "{}  {}  {}  {}  {}",
        d.id,
        d.org,
        d.facts.kind(),
        state,
        d.facts.summary()
    )
}

/// Apply Diagnosis `id`, recorded as `repair.applied` with this host, OS
/// user and `reason` in the same transaction.
pub async fn apply(
    db: &PostgresDb,
    id: &str,
    reason: Option<&str>,
    operator: &OperatorInfo,
    now_ms: i64,
) -> Result<OperatorRepair, String> {
    require_schema(db).await?;
    let mut ev = crate::step_up::event(
        kind::REPAIR_APPLIED,
        OPERATOR_REPAIR_CALLER,
        OPERATOR_REPAIR_CALLER.to_string(),
        None,
        now_ms,
    );
    ev.op = Some(crate::step_up::ops::DIAGNOSIS_REPAIR.id.to_string());
    if let Some(d) = DiagnosisStore::get(db, id)
        .await
        .map_err(|e| e.to_string())?
    {
        let DiagnosisFacts::RepositoryRecreated(f) = &d.facts;
        ev.target = Some(format!(
            "{}/{} id {} -> {}",
            f.owner, f.name, f.recorded_id, f.new_id
        ));
    }
    ev.detail = serde_json::json!({
        "reason": reason,
        "host": operator.host,
        "os_user": operator.os_user,
    });
    let how = RepairHow {
        by: OPERATOR_REPAIR_CALLER.to_string(),
        confirmed_on_forge: false,
    };
    match db
        .apply(id, &how, &ev, now_ms)
        .await
        .map_err(|e| e.to_string())?
    {
        Ok(d) => Ok(OperatorRepair::Repaired(Box::new(d))),
        Err(RepairRefused::NotFound) => Ok(OperatorRepair::Refused(format!(
            "no Diagnosis `{id}` exists"
        ))),
        Err(RepairRefused::NotOpen(d)) => Ok(OperatorRepair::Refused(format!(
            "Diagnosis `{id}` is {} already",
            d.state.as_str()
        ))),
        Err(RepairRefused::NoLongerHolds(why)) => Ok(OperatorRepair::Refused(format!(
            "the Project no longer matches Diagnosis `{id}` ({}); it was closed",
            why.as_str()
        ))),
        Err(RepairRefused::Blocked(why)) => Ok(OperatorRepair::Refused(why)),
    }
}
