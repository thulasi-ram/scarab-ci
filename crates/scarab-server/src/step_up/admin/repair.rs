//! `scarab-server admin repair list` and `apply <id>` (git-bug 38f1443): an
//! operator's Repair, straight at the database, beside `admin grant` and
//! `admin reset-passkeys`.
//!
//! Like them, it never migrates and trusts whoever holds the database
//! credentials.
//!
//! A repository created again: it needs only the database URL and does not
//! read the forge, so it applies the stored facts as they are: the Project
//! must still record the old id, and the new repository's owner must be the
//! connection's known account. When either is unknown it refuses unless the
//! operator passes `--owner-unchecked`; the new id is then marked unproven
//! and never counts as proof of the connection's account. Whether the old
//! repository still exists under another name is not checked; the org
//! Settings page checks it. No webhook is registered: a connection declared
//! in configuration gets it at the server's next start, another one through
//! Register webhook.
//!
//! A move to another connection (git-bug ea2fa30): it reads the forge
//! through the new connection as the org admin's Repair does, with the
//! forge the server builds from its own configuration: it resolves that
//! configuration from the same flags and environment, and opens the secret
//! store with its master keys, so it runs where the server runs. It refuses
//! when the public URL there is loopback (`SCARAB_PUBLIC_URL` not set): a
//! webhook put with it would post where no forge delivers.
//! `--forge-unchecked` applies the move without the forge; the binding is
//! then marked: its reach through the new connection is unproven until the
//! hourly repository check proves it (a token GitHub mints for the
//! repository's id, or, through the new Forgejo connection, the recorded id
//! read and the connection's webhook put on the repository). The mark shows
//! on the Project's Settings tab and in the record; until it is cleared a
//! Forgejo repository's events reach only the old connection's endpoint,
//! which refuses them. A move refused once its Diagnosis is found open is
//! recorded as `repair.refused`; one the Project or the connections
//! changed under is closed too.

use scarab_db_postgres::PostgresDb;
use scarab_identity::security_event_kind as kind;
use std::sync::Arc;

use scarab_project::repair::{
    Diagnosis, DiagnosisFacts, DiagnosisState, DiagnosisStore, RepairHow, RepairRefused,
};

use super::{require_schema, OperatorInfo};
use crate::base::forge::connection_move::{self as moves, MovePorts};
use crate::config::{Cli, Config, RepairCommand};

/// The caller and subject an operator's Repair is recorded as.
pub const OPERATOR_REPAIR_CALLER: &str = "operator:repair";

/// The first migration the commands need (the `diagnoses` table).
pub const REPAIR_MIN_SCHEMA: i64 = 133;

/// The first migration a move needs (its reach mark, migration 0135).
pub const MOVE_MIN_SCHEMA: i64 = 135;

/// How many closed Diagnoses `list --all` shows.
const CLOSED_LISTED: u32 = 50;

/// How `apply` ended, when it did not fail.
#[derive(Debug)]
pub enum OperatorRepair {
    Repaired(Box<Diagnosis>),
    /// Refused; nothing of the Project changed. The text says why.
    Refused(String),
}

/// What the server would read the forge with, opened from its own
/// configuration.
struct ServerForge {
    pg: Arc<PostgresDb>,
    secrets: Arc<dyn scarab_secrets::SecretProvider>,
    registry: Arc<crate::forge::router::RegistryForge>,
    public_url: String,
}

impl ServerForge {
    /// Resolve the server's configuration from `cli` and `env` (its flags
    /// and environment) and open what its forge reads with: the secret store
    /// under its master keys and the forge the server builds from it
    /// ([`RegistryForge::from_config`](crate::forge::router::RegistryForge::from_config)).
    /// Never migrates, never rewraps. Refused when the public URL is loopback
    /// (`SCARAB_PUBLIC_URL` not set here): a webhook put with it would post
    /// where no forge delivers, and the old one would not be found.
    async fn open(
        cli: &Cli,
        env: &dyn Fn(&str) -> Option<String>,
        pg: Arc<PostgresDb>,
        url: &str,
    ) -> Result<Self, String> {
        let config = Config::resolve_from(cli, env).map_err(|e| {
            format!(
                "the server's configuration does not resolve here ({e}): run the command where \
                 the server runs, with its environment"
            )
        })?;
        if crate::base::forge::hooks::is_loopback_callback(&config.public_url) {
            return Err(format!(
                "the public URL here is {}, a loopback address: set SCARAB_PUBLIC_URL to the \
                 server's, the URL the forge posts webhooks to",
                config.public_url
            ));
        }
        let Some(keys) = config.master_keys.clone() else {
            return Err("the server's master keys are not set here (SCARAB_MASTER_KEY)".into());
        };
        let keys = scarab_secrets_postgres::MasterKeySet::new(keys).map_err(|e| e.to_string())?;
        let secrets: Arc<dyn scarab_secrets::SecretProvider> = Arc::new(
            scarab_secrets_postgres::PostgresSecrets::connect(url, keys)
                .await
                .map_err(|e| format!("the secret store could not be opened: {e}"))?,
        );
        let (registry, _) = crate::forge::router::RegistryForge::from_config(
            &config,
            pg.clone(),
            secrets.clone(),
            pg.clone(),
        )?;
        Ok(Self {
            pg,
            secrets,
            registry: Arc::new(registry),
            public_url: config.public_url,
        })
    }

    fn ports(&self) -> MovePorts<'_> {
        MovePorts {
            connections: self.pg.as_ref(),
            github_apps: Some(self.pg.as_ref()),
            adapters: Some(self.registry.as_ref()),
            secrets: Some(self.secrets.as_ref()),
            public_url: &self.public_url,
        }
    }
}

/// Run `command` against the database `cli` names; the process's exit
/// code: 0 done, 1 an error, 2 a usage error, 3 refused (nothing changed).
pub async fn run(cli: &Cli, command: &RepairCommand) -> i32 {
    run_in(cli, command, &|key| std::env::var(key).ok()).await
}

/// [`run`], the server's configuration read from `env` in place of the
/// process environment.
pub async fn run_in(
    cli: &Cli,
    command: &RepairCommand,
    env: &dyn Fn(&str) -> Option<String>,
) -> i32 {
    let Some(url) = cli.database_url.as_deref() else {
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
            forge_unchecked,
        } => {
            let operator = OperatorInfo::current();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or_default();
            let is_move = matches!(
                DiagnosisStore::get(&pg, id).await,
                Ok(Some(Diagnosis {
                    facts: DiagnosisFacts::ConnectionMove(_),
                    ..
                }))
            );
            if is_move {
                if *owner_unchecked {
                    eprintln!(
                        "scarab-server admin repair apply: --owner-unchecked is for a repository \
                         created again; a move compares the owner with both connections' account"
                    );
                    return 2;
                }
                let pg = Arc::new(pg);
                let forge = if *forge_unchecked {
                    None
                } else {
                    match ServerForge::open(cli, env, pg.clone(), url).await {
                        Ok(f) => {
                            println!(
                                "repair: reading the forge with the server's configuration and \
                                 secret store, public URL {}",
                                f.public_url
                            );
                            Some(f)
                        }
                        Err(e) => {
                            eprintln!(
                                "scarab-server admin repair apply: refused, nothing changed: {e}. \
                                 Pass --forge-unchecked to move the Project without the forge; \
                                 its reach through the new connection is then unproven until \
                                 the hourly repository check proves it"
                            );
                            return 3;
                        }
                    }
                };
                let done = apply_move(
                    &pg,
                    id,
                    reason.as_deref(),
                    forge.as_ref().map(ServerForge::ports),
                    &operator,
                    now,
                )
                .await;
                return report_move(done, &operator);
            }
            if *forge_unchecked {
                eprintln!(
                    "scarab-server admin repair apply: --forge-unchecked is for a move; this \
                     command does not read the forge for a repository created again"
                );
                return 2;
            }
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

/// One line of `list`: id, org, state, what was found, and the new
/// repository's owner and creation time as the forge reported them.
pub fn line(d: &Diagnosis) -> String {
    let state = match (d.state, d.cleared_because) {
        (DiagnosisState::Cleared, Some(why)) => format!("cleared ({why})"),
        (s, _) => s.to_string(),
    };
    match &d.facts {
        DiagnosisFacts::RepositoryRecreated(f) => {
            let owner = match (&f.new_owner_login, f.new_owner_id) {
                (Some(login), Some(id)) => format!("{login} ({id})"),
                (Some(login), None) => format!("{login} (id unknown)"),
                (None, Some(id)) => format!("unknown ({id})"),
                (None, None) => "unknown".to_string(),
            };
            format!(
                "{}  {}  {}  {}  owner {}  created {}",
                d.id,
                d.org,
                state,
                d.facts.summary(),
                owner,
                f.new_created_at.as_deref().unwrap_or("unknown")
            )
        }
        DiagnosisFacts::ConnectionMove(f) => format!(
            "{}  {}  {}  {}  account {} ({})",
            d.id,
            d.org,
            state,
            d.facts.summary(),
            f.account_login.as_deref().unwrap_or("unknown"),
            f.account_id
        ),
    }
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
        match &d.facts {
            DiagnosisFacts::RepositoryRecreated(f) => {
                ev.target = Some(format!(
                    "{}/{} id {} -> {}",
                    f.owner, f.name, f.recorded_id, f.new_id
                ));
            }
            DiagnosisFacts::ConnectionMove(_) => {
                return Ok(OperatorRepair::Refused(format!(
                    "Diagnosis `{id}` is a move to another connection: apply it without \
                     --owner-unchecked"
                )))
            }
        }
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
        hook_ready: false,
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
            d.state
        ))),
        Err(RepairRefused::NoLongerHolds(why)) => Ok(OperatorRepair::Refused(format!(
            "the Project no longer matches Diagnosis `{id}` ({why}); it was closed"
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

/// How a move ended, when it did not fail: the Diagnosis and what is left
/// for a person, or why it was refused.
#[derive(Debug)]
pub enum OperatorMove {
    Moved {
        diagnosis: Box<Diagnosis>,
        /// The forge was read (and for Forgejo, the hook put); `false`:
        /// `--forge-unchecked`, the reach is marked unproven.
        confirmed_on_forge: bool,
        follow_up: Vec<String>,
    },
    /// Refused; nothing of the Project changed.
    Refused(String),
}

fn report_move(done: Result<OperatorMove, String>, operator: &OperatorInfo) -> i32 {
    match done {
        Ok(OperatorMove::Moved {
            diagnosis,
            confirmed_on_forge,
            follow_up,
        }) => {
            println!(
                "repair: {} Repaired; recorded as repair.applied (host {}, user {}).",
                diagnosis.facts.summary(),
                operator.host,
                operator.os_user
            );
            if !confirmed_on_forge {
                println!(
                    "repair: the forge was not read: the Project's reach through the new \
                     connection is marked unproven until the hourly repository check proves it."
                );
            }
            for line in follow_up {
                println!("repair: {line}");
            }
            0
        }
        Ok(OperatorMove::Refused(why)) => {
            eprintln!("scarab-server admin repair apply: refused, nothing changed: {why}");
            3
        }
        Err(e) => {
            eprintln!("scarab-server admin repair apply: {e}");
            1
        }
    }
}

/// Apply the move Diagnosis `id`, recorded as `repair.applied` with this
/// host, OS user and `reason`. With `forge` it is confirmed on the forge
/// first, as an org admin's Repair is (for a Forgejo target the new
/// connection's webhook is put on the repository); without it
/// (`--forge-unchecked`) the binding's reach is marked unproven.
pub async fn apply_move(
    db: &PostgresDb,
    id: &str,
    reason: Option<&str>,
    forge: Option<MovePorts<'_>>,
    operator: &OperatorInfo,
    now_ms: i64,
) -> Result<OperatorMove, String> {
    require_schema(
        db,
        MOVE_MIN_SCHEMA,
        "a Project's move to another connection",
    )
    .await?;
    let Some(d) = DiagnosisStore::get(db, id)
        .await
        .map_err(|e| e.to_string())?
    else {
        return Ok(OperatorMove::Refused(format!("no Diagnosis `{id}` exists")));
    };
    let DiagnosisFacts::ConnectionMove(f) = &d.facts else {
        return Ok(OperatorMove::Refused(format!(
            "Diagnosis `{id}` is not a move to another connection"
        )));
    };
    if d.state != DiagnosisState::Open {
        return Ok(OperatorMove::Refused(format!(
            "Diagnosis `{id}` is {} already",
            d.state
        )));
    }
    let mut ev = crate::step_up::event(
        kind::REPAIR_APPLIED,
        OPERATOR_REPAIR_CALLER,
        OPERATOR_REPAIR_CALLER.to_string(),
        Some(d.org.clone()),
        now_ms,
    );
    ev.op = Some(crate::step_up::ops::DIAGNOSIS_REPAIR.id.to_string());
    ev.target = Some(format!(
        "{}/{} id {}: {} -> {}",
        f.owner, f.name, f.forge_repo_id, f.from_connection_id, f.to_connection_id
    ));
    ev.detail = moves::config_detail(db, f).await;
    for (k, v) in [
        ("reason", serde_json::json!(reason)),
        ("host", serde_json::json!(operator.host)),
        ("os_user", serde_json::json!(operator.os_user)),
        ("forge_unchecked", serde_json::json!(forge.is_none())),
    ] {
        ev.detail[k] = v;
    }
    let hook_ready = match forge {
        Some(ports) => match moves::confirm(ports, &d.org, f).await {
            Ok(ready) => ready,
            Err(r) => {
                // A move no longer bound as checked is closed now, as the
                // hourly check would, so it is not offered again.
                if r.code == moves::RefusalCode::DiagnosisStale {
                    if let Err(e) = DiagnosisStore::sweep(db, now_ms).await {
                        tracing::warn!(error = %e, "the open Diagnoses could not be checked");
                    }
                }
                let why = format!("{}: {}", r.code.as_str(), r.message);
                record_refused(db, ev, id, &why, &moves::Settled::default()).await;
                return Ok(OperatorMove::Refused(r.message));
            }
        },
        None => false,
    };
    let how = RepairHow {
        by: OPERATOR_REPAIR_CALLER.to_string(),
        confirmed_on_forge: forge.is_some(),
        owner_unchecked: false,
        hook_ready,
    };
    let applied = db.apply(id, &how, &ev, now_ms).await;
    let settled = match forge {
        Some(ports) => moves::settle(ports, f, hook_ready, matches!(applied, Ok(Ok(_)))).await,
        None => moves::Settled::default(),
    };
    let refused = match applied {
        Ok(Ok(d)) => {
            let mut follow_up = settled.follow_up;
            if let Some(ports) = forge {
                follow_up.extend(moves::left_after(ports, f).await);
            }
            return Ok(OperatorMove::Moved {
                diagnosis: Box::new(d),
                confirmed_on_forge: forge.is_some(),
                follow_up,
            });
        }
        Ok(Err(refused)) => refused,
        Err(e) => {
            record_refused(db, ev, id, &e.to_string(), &settled).await;
            return Err(e.to_string());
        }
    };
    let why = match refused {
        RepairRefused::NotFound => format!("no Diagnosis `{id}` exists"),
        RepairRefused::NotOpen(d) => format!("Diagnosis `{id}` is {} already", d.state),
        RepairRefused::NoLongerHolds(why) => {
            format!("the Project no longer matches Diagnosis `{id}` ({why}); it was closed")
        }
        RepairRefused::Blocked(why) => why,
    };
    record_refused(db, ev, id, &why, &settled).await;
    Ok(OperatorMove::Refused(why))
}

/// Record the operator's move refused once the Diagnosis was found open,
/// with what was done to the webhook put for it (`repair.refused`). Best effort: the
/// command says why on stderr either way.
async fn record_refused(
    db: &PostgresDb,
    mut ev: scarab_identity::SecurityEvent,
    id: &str,
    why: &str,
    settled: &moves::Settled,
) {
    ev.kind = kind::REPAIR_REFUSED.to_string();
    ev.detail["diagnosis"] = serde_json::json!(id);
    ev.detail["reason"] = serde_json::json!(why);
    ev.detail["hook_put"] = serde_json::json!(settled.hook_withdrawn.is_some());
    ev.detail["hook_withdrawn"] = serde_json::json!(settled.hook_withdrawn);
    ev.detail["follow_up"] = serde_json::json!(settled.follow_up);
    if let Err(e) = scarab_identity::OrgSecurityEventLog::append(db, &ev).await {
        tracing::error!(error = %e, diagnosis = %id, "repair.refused could not be recorded");
    }
}
