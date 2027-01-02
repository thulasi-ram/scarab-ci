//! `scarab-server admin end-access`: every session and token ends at once, for
//! after a database was restored from a backup. What somebody ended since the
//! backup came back with it.

use scarab_db_postgres::{EndEveryonesAccess, EveryonesAccessEnded, PostgresDb};
use scarab_identity::{security_event_kind as kind, IdentityError};

use super::{require_schema, OperatorInfo};
use crate::config::Cli;
use crate::step_up::event;

/// The migration that added the last column this writes
/// (`sign_ins.client_address`).
const MIN_SCHEMA: i64 = 193;

/// The `caller` of its event, and who the sign-in log says ended each session.
pub const END_ACCESS_CALLER: &str = "operator:end-access";

/// What [`end_access`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessEndedTwice {
    pub first: EveryonesAccessEnded,
    /// What a server stored while the first ran.
    pub late: EveryonesAccessEnded,
}

/// End everything people and machines sign in with, and record
/// `access.operator_ended` (Org-less) with the counts, the host, the OS user
/// and the reason. With `dry_run`, only count.
///
/// It looks twice. A server that runs may have checked a caller before the
/// first look and store the token it makes for them after it. The second look
/// waits for such a write and ends it too, with an event of its own if there
/// was one.
pub async fn end_access(
    db: &PostgresDb,
    reason: &str,
    dry_run: bool,
    operator: &OperatorInfo,
) -> Result<AccessEndedTwice, String> {
    if reason.trim().is_empty() {
        return Err("--reason must say why, and who runs this".into());
    }
    require_schema(db, MIN_SCHEMA, "the columns of the sign-in log").await?;
    let recorded = |ended: &EveryonesAccessEnded, at: i64| {
        let by = END_ACCESS_CALLER;
        let mut ev = event(kind::ACCESS_OPERATOR_ENDED, by, by.to_string(), None, at);
        ev.op = Some("access.operator_ended".into());
        ev.detail = serde_json::json!({
            "sessions": ended.sessions,
            "api_tokens": ended.api_tokens,
            "service_account_tokens": ended.service_account_tokens,
            "connected_apps": ended.connected_apps,
            "reason": reason,
            "host": operator.host,
            "os_user": operator.os_user,
        });
        Some(ev)
    };
    let none = EveryonesAccessEnded::default();
    let first = db
        .end_everyones_access(&EndEveryonesAccess {
            by: END_ACCESS_CALLER,
            dry_run,
            event: &recorded,
        })
        .await
        .map_err(|e| format!("nothing was ended: {}", said(e)))?;
    if dry_run {
        return Ok(AccessEndedTwice { first, late: none });
    }
    let late = db
        .end_everyones_access(&EndEveryonesAccess {
            by: END_ACCESS_CALLER,
            dry_run,
            event: &|ended, at| (*ended != none).then(|| recorded(ended, at)).flatten(),
        })
        .await
        .map_err(|e| {
            format!(
                "ended {}, and could not look for what was made meanwhile: {}",
                counts(&first),
                said(e)
            )
        })?;
    Ok(AccessEndedTwice { first, late })
}

fn said(e: IdentityError) -> String {
    match e {
        IdentityError::Busy => "a server, or a vacuum, held the sessions or tokens for longer \
                                than 2 seconds. Run it again"
            .into(),
        e => format!("{e}. Run it again"),
    }
}

fn counts(ended: &EveryonesAccessEnded) -> String {
    format!(
        "{} session(s), {} API token(s), {} service account token(s), {} connected app(s)",
        ended.sessions, ended.api_tokens, ended.service_account_tokens, ended.connected_apps
    )
}

/// The command against the database `cli` names; the process's exit code: 0
/// done, 1 an error, 2 a usage error.
pub async fn run(cli: &Cli, reason: &str, dry_run: bool) -> i32 {
    let Some(url) = cli.database_url.as_deref() else {
        eprintln!("scarab-server admin end-access: set --database-url or SCARAB_DATABASE_URL");
        return 2;
    };
    let pg = match PostgresDb::connect(url).await {
        Ok(pg) => pg,
        Err(e) => {
            eprintln!("Error: {e:?}");
            return 1;
        }
    };
    let operator = OperatorInfo::current();
    match end_access(&pg, reason, dry_run, &operator).await {
        Ok(ended) if dry_run => {
            println!(
                "dry run: would end {}. Nothing was changed or recorded.",
                counts(&ended.first)
            );
            0
        }
        Ok(ended) => {
            println!("ended {}", counts(&ended.first));
            if ended.late != EveryonesAccessEnded::default() {
                println!("and, made while it ran, {}", counts(&ended.late));
            }
            println!(
                "Recorded as access.operator_ended (host {}, user {}).\n\
                 Not changed, and back as the backup had them: roles, passkeys, secrets, service \
                 accounts themselves, and people who were removed since. People can sign in again \
                 and make new tokens.",
                operator.host, operator.os_user
            );
            0
        }
        Err(e) => {
            eprintln!("scarab-server admin end-access: {e}");
            1
        }
    }
}
