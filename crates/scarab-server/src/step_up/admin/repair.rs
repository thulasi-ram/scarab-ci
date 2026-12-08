//! `scarab-server admin repair list` and `apply <id>` (git-bug 38f1443): an
//! operator's Repair, straight at the database, beside `admin grant` and
//! `admin reset-passkeys`.
//!
//! Like them, it needs only the database URL, never migrates, and trusts
//! whoever holds the database credentials. It cannot read the forge, so it
//! applies the stored facts as they are: the Project must still record the
//! old id, and the new repository's owner must be the connection's known
//! account. When either is unknown it refuses unless the operator passes
//! `--owner-unchecked`; the new id is then marked unproven and never counts
//! as proof of the connection's account. Whether the old repository still
//! exists under another name is not checked; the org Settings page checks
//! it. No webhook is registered: a connection declared in configuration
//! gets it at the server's next start, another one through Register
//! webhook.

use scarab_db_postgres::PostgresDb;
use scarab_identity::security_event_kind as kind;
use scarab_project::repair::{Diagnosis, DiagnosisFacts, DiagnosisStore, RepairHow, RepairRefused};

use super::{require_schema, OperatorInfo};
use crate::config::RepairCommand;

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

/// Run `command` against the database at `database_url`; the process's
/// exit code: 0 done, 1 an error, 2 a usage error, 3 refused (nothing
/// changed).
pub async fn run(database_url: Option<&str>, command: &RepairCommand) -> i32 {
    let Some(url) = database_url else {
        eprintln!("scarab-server admin repair: set --database-url or SCARAB_DATABASE_URL");
        return 2;
    };
    let pg = match PostgresDb::connect(url).await {
        Ok(pg) => pg,
        Err(e) => {
            eprintln!("scarab-server admin repair: could not connect to the database: {e}");
            return 1;
        }
    };
    match command {
        RepairCommand::List { org, all } => match list(&pg, org.as_deref(), *all).await {
            Ok(found) if found.is_empty() => {
                println!("repair: no Diagnoses.");
                0
            }
            Ok(found) => {
                for d in &found {
                    println!("{}", line(d));
                }
                0
            }
            Err(e) => {
                eprintln!("scarab-server admin repair list: {e}");
                1
            }
        },
        RepairCommand::Apply {
            id,
            reason,
            owner_unchecked,
        } => {
            let operator = OperatorInfo::current();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_default();
            match apply(&pg, id, reason.as_deref(), *owner_unchecked, &operator, now).await {
                Ok(OperatorRepair::Repaired(d)) => {
                    println!(
                        "repair: {} Repaired; recorded as repair.applied (host {}, user {}). No \
                         webhook was registered: for a Forgejo connection declared in \
                         configuration the server's next start registers it, for another one \
                         press Register webhook on the repository's Settings tab. This command \
                         did not check whether the old repository still exists under another \
                         name.",
                        d.facts.summary(),
                        operator.host,
                        operator.os_user
                    );
                    0
                }
                Ok(OperatorRepair::Refused(why)) => {
                    eprintln!("scarab-server admin repair apply: refused, nothing changed: {why}");
                    3
                }
                Err(e) => {
                    eprintln!("scarab-server admin repair apply: {e}");
                    1
                }
            }
        }
    }
}

/// The open Diagnoses (and with `all`, the latest closed ones) of `org`, or
/// of every Org.
pub async fn list(db: &PostgresDb, org: Option<&str>, all: bool) -> Result<Vec<Diagnosis>, String> {
    require_schema(db, REPAIR_MIN_SCHEMA, "the Diagnoses").await?;
    DiagnosisStore::list(db, org, if all { CLOSED_LISTED } else { 0 })
        .await
        .map_err(|e| e.to_string())
}

/// One line of `list`: id, org, kind, state, what was found, and the new
/// repository's owner and creation time as the forge reported them.
pub fn line(d: &Diagnosis) -> String {
    let state = match (d.state.as_str(), d.cleared_because) {
        ("cleared", Some(why)) => format!("cleared ({})", why.as_str()),
        (s, _) => s.to_string(),
    };
    let DiagnosisFacts::RepositoryRecreated(f) = &d.facts;
    let owner = match (&f.new_owner_login, f.new_owner_id) {
        (Some(login), Some(id)) => format!("{login} ({id})"),
        (Some(login), None) => format!("{login} (id unknown)"),
        (None, Some(id)) => format!("unknown ({id})"),
        (None, None) => "unknown".to_string(),
    };
    format!(
        "{}  {}  {}  {}  {}  owner {}  created {}",
        d.id,
        d.org,
        d.facts.key().kind,
        state,
        d.facts.summary(),
        owner,
        f.new_created_at.as_deref().unwrap_or("unknown")
    )
}

/// Apply Diagnosis `id`, recorded as `repair.applied` with this host, OS
/// user, `reason` and whether the owner went unchecked, in the same
/// transaction. `owner_unchecked`: apply even when the new repository's
/// owner cannot be compared with the connection's account.
pub async fn apply(
    db: &PostgresDb,
    id: &str,
    reason: Option<&str>,
    owner_unchecked: bool,
    operator: &OperatorInfo,
    now_ms: i64,
) -> Result<OperatorRepair, String> {
    require_schema(db, REPAIR_MIN_SCHEMA, "the Diagnoses").await?;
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
        owner_unchecked,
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
        Err(RepairRefused::Blocked(why)) if why.contains("cannot be compared") => {
            Ok(OperatorRepair::Refused(format!(
                "{why}. Pass --owner-unchecked to apply it anyway; the new id then never counts \
                 as proof of the connection's account"
            )))
        }
        Err(RepairRefused::Blocked(why)) => Ok(OperatorRepair::Refused(why)),
    }
}
