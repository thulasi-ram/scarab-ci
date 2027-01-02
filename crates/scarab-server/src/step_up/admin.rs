//! Passkey resets (ADR-0073 §10): the two ways a human who lost every
//! passkey gets back in. Either way every passkey of theirs is removed, every
//! standing step-up (window, unconsumed action confirmation) revoked, and the
//! reset recorded; their next enrollment is a "first passkey" again, so it
//! needs a fresh browser login.
//!
//! - **An Owner's reset** — `POST /v1/orgs/{org}/members/{id}/passkeys/reset`,
//!   the always-ask crown jewel `passkey.reset`. The caller must be Owner of
//!   the Org, the target a member of it — and, because a passkey is not
//!   Org-scoped, the caller must be Owner of EVERY Org the target belongs to
//!   (or a bootstrap owner): an Owner of a small Org must not be able to
//!   strip the passkeys of an admin of a bigger one.
//! - **The operator's break-glass** — `scarab-server admin reset-passkeys
//!   --principal …`, against the database directly ([`reset_passkeys`]),
//!   for when no Owner can step up. No route reaches it, and the `scarab`
//!   CLI has no such command: it needs the database credentials.
//!
//! The operator grant ([`grant_role`], `scarab-server admin grant`) lives
//! here too: the same shape (database credentials only, never migrates,
//! recorded with host, OS user and reason), for seeding a fresh install's
//! first members without a browser.

use serde::Serialize;
use utoipa::ToSchema;

use scarab_db_postgres::{BindingRow, PostgresDb};
use scarab_identity::{
    security_event_kind as kind, Binding, OrgSecurityEventLog, PasskeyStore, Role, Scope,
    StepUpStore,
};

use super::event;
use crate::config::Cli;

/// `scarab-server admin end-access`, for after a restore.
pub mod end_access;
/// `scarab-server admin repair` (git-bug 38f1443).
pub mod repair;

/// Refuse a database whose schema is older than migration `min` (which
/// adds `what`), or that was never migrated: these commands never migrate.
pub(crate) async fn require_schema(db: &PostgresDb, min: i64, what: &str) -> Result<(), String> {
    match db
        .schema_version()
        .await
        .map_err(|e| format!("could not read the schema version: {e}"))?
    {
        Some(v) if v >= min => Ok(()),
        Some(v) => Err(format!(
            "the database schema is at migration {v}, older than {min} ({what}); upgrade the \
             server first — this command never migrates"
        )),
        None => Err("the database has never been migrated; this command never migrates".into()),
    }
}

/// The first migration the break-glass needs (the OrgSecurityEventLog).
pub const BREAK_GLASS_MIN_SCHEMA: i64 = 62;

/// The `caller` an operator break-glass is recorded as.
pub const BREAK_GLASS_CALLER: &str = "operator:break-glass";

/// What a passkey reset removed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct PasskeyResetDto {
    /// The id of the Principal whose passkeys were reset.
    pub subject: String,
    /// Its handle.
    pub handle: String,
    /// How many passkeys were removed.
    pub removed: u64,
    /// How many standing step-up confirmations (windows, unconsumed action
    /// confirmations) were revoked.
    pub windows_revoked: u64,
}

/// Who ran the break-glass, from the machine it ran on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorInfo {
    pub host: String,
    pub os_user: String,
}

impl OperatorInfo {
    /// The host name and OS user of this process (best-effort: `unknown`).
    pub fn current() -> Self {
        let host = std::env::var("HOSTNAME")
            .ok()
            .filter(|h| !h.trim().is_empty())
            .or_else(|| {
                std::fs::read_to_string("/etc/hostname")
                    .ok()
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
            })
            .or_else(|| {
                std::process::Command::new("uname")
                    .arg("-n")
                    .output()
                    .ok()
                    .and_then(|o| String::from_utf8(o.stdout).ok())
                    .map(|h| h.trim().to_string())
                    .filter(|h| !h.is_empty())
            })
            .unwrap_or_else(|| "unknown".into());
        let os_user = ["USER", "LOGNAME", "USERNAME"]
            .iter()
            .find_map(|k| std::env::var(k).ok().filter(|v| !v.trim().is_empty()))
            .unwrap_or_else(|| "unknown".into());
        Self { host, os_user }
    }
}

/// The operator break-glass (ADR-0073 §10): remove every passkey of
/// `principal` (merged ids followed to the live Principal), revoke its
/// standing step-ups, and record `passkey.break_glass_reset` (Org-less,
/// caller `operator:break-glass`, with the host, OS user and reason).
///
/// Refuses a database whose schema predates the event log — it never
/// migrates one — and an id no Principal was ever minted for.
pub async fn reset_passkeys(
    db: &PostgresDb,
    principal: &str,
    reason: Option<&str>,
    operator: &OperatorInfo,
    now_ms: i64,
) -> Result<PasskeyResetDto, String> {
    require_schema(db, BREAK_GLASS_MIN_SCHEMA, "the security event log").await?;
    let record = scarab_identity::resolve_principal_record(db, principal)
        .await
        .map_err(|e| format!("could not resolve `{principal}`: {e}"))?
        .ok_or_else(|| format!("no principal `{principal}` exists"))?;
    let (subject, handle) = (record.id, record.handle);
    // Logged first, or not done: the reset is recorded with what it is
    // about to remove, and nothing is removed if it cannot be recorded.
    let held = PasskeyStore::list(db, &subject)
        .await
        .map_err(|e| format!("could not list the passkeys of `{subject}`: {e}"))?
        .len() as u64;
    let mut ev = event(
        kind::PASSKEY_BREAK_GLASS_RESET,
        &subject,
        BREAK_GLASS_CALLER.to_string(),
        None,
        now_ms,
    );
    ev.op = Some("passkey.break_glass_reset".into());
    ev.target = Some(subject.clone());
    // The record names the Principal by id only (ADR-0080): what the
    // operator typed may be a handle, which is personal data.
    ev.detail = serde_json::json!({
        "reason": reason,
        "host": operator.host,
        "os_user": operator.os_user,
        "removed": held,
    });
    OrgSecurityEventLog::append(db, &ev).await.map_err(|e| {
        format!(
            "the reset could not be recorded in the security event log, so nothing was \
             removed: {e}"
        )
    })?;
    let removed = PasskeyStore::remove_all(db, &subject, None)
        .await
        .map_err(|e| format!("could not remove the passkeys of `{subject}`: {e}"))?;
    let windows_revoked = StepUpStore::delete_standing_confirmations_for(db, &subject)
        .await
        .map_err(|e| format!("could not revoke the step-ups of `{subject}`: {e}"))?;
    Ok(PasskeyResetDto {
        subject,
        handle,
        removed,
        windows_revoked,
    })
}

/// The `caller` an operator grant is recorded as.
pub const OPERATOR_GRANT_CALLER: &str = "operator:grant";

/// How a [`grant_role`] error about a principal that does not exist starts:
/// `scarab-server admin grant` exits 3 on it, so a script can tell "has not
/// signed in yet" from a failure.
pub const NO_PRINCIPAL: &str = "no principal";

/// What [`grant_role`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OperatorGrant {
    /// The principal already held exactly this role in the Org as a native
    /// binding: nothing written, nothing recorded.
    /// `subject`, in every variant: the Principal's handle (ADR-0080).
    Unchanged { subject: String },
    /// The binding was written and recorded. `previous` is the Org-scope row
    /// it replaced, if any: a role, a revoked row (role `None`), or a role a
    /// forge import gave (origin `import`, now `native`).
    Granted {
        subject: String,
        previous: Option<BindingRow>,
    },
    /// `--if-absent`, and the principal has a binding row in the Org (at the
    /// Org or at a Project, revoked rows included): nothing written, nothing
    /// recorded. `rows` is what is there.
    Exists {
        subject: String,
        rows: Vec<BindingRow>,
    },
}

/// The operator grant (`scarab-server admin grant`): give `subject` `role`
/// in `org` as a native binding, for seeding a fresh install's first members
/// without a browser. Records `binding.operator_grant` in the Org's security
/// event log (caller `operator:grant`, with the host, OS user and reason) in
/// the same transaction as the binding: both land or neither does.
///
/// Without `if_absent` the role is set exactly: a higher role is lowered, a
/// revoked binding is restored, and a role a forge import gave becomes a
/// native binding (so a later forge sync cannot remove it). A principal that
/// already holds exactly `role` as a native binding is
/// [`Unchanged`](OperatorGrant::Unchanged), and nothing is recorded.
///
/// With `if_absent` it writes only when the principal has no binding row in
/// the Org at all: not at the Org scope, not at any Project, not a revoked
/// one. Otherwise it is [`Exists`](OperatorGrant::Exists) and nothing is
/// written: a seed script run again never undoes what an Owner changed.
///
/// Refuses an unknown role, an invalid org name, a database whose schema
/// predates the event log (it never migrates), and an id no Principal was
/// ever minted for — granting to one would hand the role to whoever next
/// signs in with that id (ADR-0069 §3).
#[allow(clippy::too_many_arguments)]
pub async fn grant_role(
    db: &PostgresDb,
    org: &str,
    subject: &str,
    role: &str,
    if_absent: bool,
    reason: Option<&str>,
    operator: &OperatorInfo,
    now_ms: i64,
) -> Result<OperatorGrant, String> {
    let Some(role) = Role::parse(role) else {
        return Err(format!(
            "unknown role `{role}` (want viewer, member, admin or owner)"
        ));
    };
    if let Some(problem) = crate::base::orgs::org_name_problem(org) {
        return Err(problem);
    }
    require_schema(db, BREAK_GLASS_MIN_SCHEMA, "the security event log").await?;
    let record = scarab_identity::resolve_principal_record(db, subject)
        .await
        .map_err(|e| format!("could not resolve `{subject}`: {e}"))?
        .ok_or_else(|| {
            format!(
                "{NO_PRINCIPAL} `{subject}` exists: they must sign in to Scarab once before \
                 a role can name them"
            )
        })?;
    // Rows are keyed by the id; what this returns and prints is the handle
    // (ADR-0080).
    let (resolved, handle) = (record.id, record.handle);
    let rows = || async {
        db.binding_rows(&resolved, org)
            .await
            .map_err(|e| format!("could not read the bindings of `{resolved}` in `{org}`: {e}"))
    };
    let existing = rows().await?;
    if if_absent && !existing.is_empty() {
        return Ok(OperatorGrant::Exists {
            subject: handle,
            rows: existing,
        });
    }
    let name = Role::as_str;
    let previous = existing.into_iter().find(|r| r.project.is_empty());
    if let Some(p) = &previous {
        if p.role.as_deref() == Some(name(role)) && p.origin == "native" {
            return Ok(OperatorGrant::Unchanged { subject: handle });
        }
    }
    let mut ev = event(
        kind::BINDING_OPERATOR_GRANT,
        &resolved,
        OPERATOR_GRANT_CALLER.to_string(),
        Some(org.to_string()),
        now_ms,
    );
    ev.op = Some("binding.operator_grant".into());
    ev.target = Some(resolved.clone());
    ev.detail = serde_json::json!({
        "role": name(role),
        "previous": previous.as_ref().and_then(|p| p.role.clone()),
        "previous_origin": previous.as_ref().map(|p| p.origin.clone()),
        "if_absent": if_absent,
        "reason": reason,
        "host": operator.host,
        "os_user": operator.os_user,
    });
    let binding = Binding {
        subject: resolved.clone(),
        scope: Scope::Org(org.to_string()),
        role,
    };
    let written = db
        .operator_grant(&ev, &binding, if_absent)
        .await
        .map_err(|e| {
            format!(
                "could not grant `{handle}` {} in `{org}`; nothing was granted or \
                 recorded: {e}",
                name(role)
            )
        })?;
    if !written {
        // A row appeared between the read and the write (an Owner acted in
        // the UI meanwhile): leave it, as `--if-absent` promises.
        return Ok(OperatorGrant::Exists {
            rows: rows().await?,
            subject: handle,
        });
    }
    Ok(OperatorGrant::Granted {
        subject: handle,
        previous,
    })
}

/// `scarab-server admin reset-passkeys` ([`reset_passkeys`]) against the
/// database `cli` names; the process's exit code: 0 done, 1 an error, 2 a
/// usage error.
pub async fn run_reset_passkeys(cli: &Cli, principal: &str, reason: Option<&str>) -> i32 {
    let Some(url) = cli.database_url.as_deref() else {
        eprintln!("scarab-server admin reset-passkeys: set --database-url or SCARAB_DATABASE_URL");
        return 2;
    };
    // What `main` printed when this returned through its `?`.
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
    match reset_passkeys(&pg, principal, reason, &operator, now).await {
        Ok(done) => {
            println!(
                "break-glass: removed {} passkey(s) of `{}` and revoked {} standing \
                 step-up confirmation(s); recorded as passkey.break_glass_reset \
                 (host {}, user {}). Their next passkey needs a fresh browser login.",
                done.removed, done.handle, done.windows_revoked, operator.host, operator.os_user
            );
            0
        }
        Err(e) => {
            eprintln!("scarab-server admin reset-passkeys: {e}");
            1
        }
    }
}

/// `scarab-server admin grant` ([`grant_role`]) against the database `cli`
/// names; the process's exit code: 0 done or nothing to change, 1 an
/// error, 2 a usage error, 3 the principal has not signed in yet.
pub async fn run_grant(
    cli: &Cli,
    org: &str,
    subject: &str,
    role: &str,
    if_absent: bool,
    reason: Option<&str>,
) -> i32 {
    let Some(url) = cli.database_url.as_deref() else {
        eprintln!("scarab-server admin grant: set --database-url or SCARAB_DATABASE_URL");
        return 2;
    };
    // What `main` printed when this returned through its `?`.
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
    match grant_role(&pg, org, subject, role, if_absent, reason, &operator, now).await {
        Ok(OperatorGrant::Unchanged { subject }) => {
            println!("grant: `{subject}` already holds {role} in {org}; nothing changed.");
            0
        }
        Ok(OperatorGrant::Granted { subject, previous }) => {
            let was = match &previous {
                None => "no role".to_string(),
                Some(p) => match (&p.role, p.origin.as_str()) {
                    (None, _) => "revoked".to_string(),
                    (Some(r), "import") => format!("{r}, from a forge import"),
                    (Some(r), _) => r.clone(),
                },
            };
            println!(
                "grant: `{subject}` now holds {role} in {org} (was {was}); recorded as \
                 binding.operator_grant (host {}, user {}).",
                operator.host, operator.os_user
            );
            0
        }
        Ok(OperatorGrant::Exists { subject, rows }) => {
            let held: Vec<String> = rows
                .iter()
                .map(|r| {
                    let scope = if r.project.is_empty() {
                        org.to_string()
                    } else {
                        format!("{org}/{}", r.project)
                    };
                    match &r.role {
                        Some(role) => format!("{role} in {scope} ({})", r.origin),
                        None => format!("revoked in {scope}"),
                    }
                })
                .collect();
            println!(
                "grant: `{subject}` already has a binding in {org}: {}; --if-absent, so \
                 nothing changed.",
                held.join(", ")
            );
            0
        }
        Err(e) => {
            eprintln!("scarab-server admin grant: {e}");
            // 3: the principal has not signed in yet — a caller can
            // tell that apart from a failure and ask them to.
            if e.starts_with(NO_PRINCIPAL) {
                3
            } else {
                1
            }
        }
    }
}
