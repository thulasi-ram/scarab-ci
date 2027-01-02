//! `scarab-server admin end-access`: every session and token ends at once, for
//! after a database was restored from a backup. What somebody ended since the
//! backup came back with it.

use scarab_db_postgres::{AccessKind, EndEveryonesAccess, EveryonesAccessEnded, PostgresDb};
use scarab_identity::security_event_kind as kind;

use super::{require_schema, OperatorInfo};
use crate::config::{Cli, EndAccessOnly};
use crate::step_up::event;

/// The migration that added the last column this writes
/// (`sign_ins.client_address`).
const MIN_SCHEMA: i64 = 193;

/// The `caller` of its event, and who the sign-in log says ended each session.
pub const END_ACCESS_CALLER: &str = "operator:end-access";

fn kind_of(only: EndAccessOnly) -> AccessKind {
    match only {
        EndAccessOnly::Sessions => AccessKind::Sessions,
        EndAccessOnly::ApiTokens => AccessKind::ApiTokens,
        EndAccessOnly::ServiceAccountTokens => AccessKind::ServiceAccountTokens,
        EndAccessOnly::ConnectedApps => AccessKind::ConnectedApps,
    }
}

/// End everything people and machines sign in with, or `only` one kind of it,
/// and record `access.operator_ended` (Org-less) with the counts, the host, the
/// OS user and the reason. With `dry_run`, only count.
pub async fn end_access(
    db: &PostgresDb,
    only: Option<EndAccessOnly>,
    reason: &str,
    dry_run: bool,
    operator: &OperatorInfo,
    now_ms: i64,
) -> Result<EveryonesAccessEnded, String> {
    if reason.trim().is_empty() {
        return Err("--reason must say why".into());
    }
    require_schema(db, MIN_SCHEMA, "the columns of the sign-in log").await?;
    let only = only.map(kind_of);
    let recorded = |ended: &EveryonesAccessEnded| {
        let by = END_ACCESS_CALLER;
        let mut ev = event(
            kind::ACCESS_OPERATOR_ENDED,
            by,
            by.to_string(),
            None,
            now_ms,
        );
        ev.op = Some("access.operator_ended".into());
        ev.detail = serde_json::json!({
            "only": only.map(AccessKind::as_str),
            "sessions": ended.sessions,
            "api_tokens": ended.api_tokens,
            "service_account_tokens": ended.service_account_tokens,
            "connected_apps": ended.connected_apps,
            "reason": reason,
            "host": operator.host,
            "os_user": operator.os_user,
        });
        ev
    };
    let end = EndEveryonesAccess {
        only,
        by: END_ACCESS_CALLER,
        at: now_ms,
        dry_run,
        event: &recorded,
    };
    db.end_everyones_access(&end)
        .await
        .map_err(|e| format!("nothing was ended: {e}"))
}

/// `12 sessions, 3 API tokens, …`, one count for each kind that was asked for.
fn counts(ended: &EveryonesAccessEnded, only: Option<EndAccessOnly>) -> String {
    let all = [
        (EndAccessOnly::Sessions, ended.sessions, "session(s)"),
        (EndAccessOnly::ApiTokens, ended.api_tokens, "API token(s)"),
        (
            EndAccessOnly::ServiceAccountTokens,
            ended.service_account_tokens,
            "service account token(s)",
        ),
        (
            EndAccessOnly::ConnectedApps,
            ended.connected_apps,
            "connected app(s)",
        ),
    ];
    all.into_iter()
        .filter(|(kind, ..)| only.is_none_or(|o| o == *kind))
        .map(|(_, n, what)| format!("{n} {what}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The command against the database `cli` names; the process's exit code: 0
/// done, 1 an error, 2 a usage error.
pub async fn run(cli: &Cli, only: Option<EndAccessOnly>, reason: &str, dry_run: bool) -> i32 {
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
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or_default();
    match end_access(&pg, only, reason, dry_run, &operator, now).await {
        Ok(ended) if dry_run => {
            println!(
                "dry run: would end {}. Nothing was changed or recorded.",
                counts(&ended, only)
            );
            0
        }
        Ok(ended) => {
            println!(
                "ended {}; recorded as access.operator_ended (host {}, user {}).\n\
                 Not changed: roles, passkeys, secrets, service accounts themselves, and who was \
                 removed. People can sign in again and make new tokens.",
                counts(&ended, only),
                operator.host,
                operator.os_user
            );
            0
        }
        Err(e) => {
            eprintln!("scarab-server admin end-access: {e}");
            1
        }
    }
}
