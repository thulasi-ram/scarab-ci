//! The classification of every route (ADR-0073 §3): one [`Op`] per governed
//! route, registered with the route in `crate::serve::routes`, so a route cannot
//! exist without saying whether it needs a step-up.
//!
//! What each class means:
//!
//! - **CrownJewel** — the guard demands a step-up BEFORE the handler runs.
//! - **Conditional** — a crown jewel only when the change loosens; the
//!   handler decides (after loading the current state) and calls
//!   [`GuardCtx::require`](super::GuardCtx::require) or
//!   [`GuardCtx::exempt`](super::GuardCtx::exempt).
//! - **Ceremony** — the passkey ceremony endpoints themselves.
//! - **Exempt** — tightening: never a step-up.
//! - **NotGoverned** — not on ADR-0073 §3's list, with the reason.
//!
//! Every GET is a [`Class::Read`] operation named by the data it exposes
//! ([`RUN_READ`], [`STEP_LOGS_READ`], …), except the debug shell
//! ([`STEP_ATTACH`], [`STEP_DEBUG_POD`]): a WebSocket upgrade that opens a
//! shell in a step Pod.
//!
//! Each operation also says how it is recorded ([`Recorded`]): a new route
//! cannot be added without answering who keeps the record of what it
//! changes.

mod catalog;
mod describe;

// Every governed route's `Op`, by name.
pub use catalog::*;
pub(crate) use describe::before_approval_line;
pub use describe::{
    describe_generic, describe_library_install, describe_library_unyank, describe_secret_match,
    escape_invisible, redact, url_lines, HIDDEN,
};

pub use crate::base::text::is_invisible;

use scarab_identity::Role;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

/// Which confirmation a crown jewel needs (ADR-0073 §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The session's 5-minute window satisfies it.
    Window,
    /// A confirmation bound to THIS action, every time; a window never does.
    AlwaysAsk,
}

impl Mode {
    pub fn as_str(self) -> &'static str {
        match self {
            Mode::Window => "window",
            Mode::AlwaysAsk => "action",
        }
    }
}

/// How a route is governed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Read,
    /// Enforced by the guard before the handler.
    CrownJewel(Mode),
    /// The handler decides with the loosening rules and calls
    /// `GuardCtx::require` / `GuardCtx::exempt`.
    Conditional {
        mode: Mode,
        rule: &'static str,
    },
    /// The step-up/passkey ceremony endpoints themselves.
    Ceremony,
    /// Tightening; never a step-up. The reason.
    Exempt(&'static str),
    /// Not on the crown-jewel list. The reason.
    NotGoverned(&'static str),
}

impl Class {
    /// A short code for tables and tests: `READ`, `CJ-W`, `CJ-A`, `COND-W`,
    /// `COND-A`, `CER`, `EX`, `NG`.
    pub fn code(&self) -> &'static str {
        match self {
            Class::Read => "READ",
            Class::CrownJewel(Mode::Window) => "CJ-W",
            Class::CrownJewel(Mode::AlwaysAsk) => "CJ-A",
            Class::Conditional {
                mode: Mode::Window, ..
            } => "COND-W",
            Class::Conditional {
                mode: Mode::AlwaysAsk,
                ..
            } => "COND-A",
            Class::Ceremony => "CER",
            Class::Exempt(_) => "EX",
            Class::NotGoverned(_) => "NG",
        }
    }

    /// The mode a crown jewel (conditional or not) needs.
    pub fn mode(&self) -> Option<Mode> {
        match self {
            Class::CrownJewel(m) | Class::Conditional { mode: m, .. } => Some(*m),
            _ => None,
        }
    }
}

/// Who keeps the record of what an operation changed: that it was done, by
/// whom and to what. One of them does, never two.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recorded {
    /// The guard: `op.completed` in the OrgSecurityEventLog once the handler
    /// answers, best-effort. A handler that finds nothing to change must say
    /// so ([`GuardCtx::unchanged`](super::GuardCtx::unchanged)), and there is
    /// no row: rows are never deleted, so a request that can be sent again
    /// and again to no effect must not add one each time.
    ByGuard,
    /// The store that makes the change: an OrgSecurityEventLog event in the
    /// change's own transaction.
    InTransaction,
    /// The handler, or the service it calls: an OrgSecurityEventLog event of
    /// its own, in a statement of its own.
    ByHandler,
    /// The Run's log.
    InRunLog,
    /// The sign-in log (`GET /v1/sign-ins`), by the store that starts or ends
    /// the session.
    InSignInLog,
    /// Nobody. The reason.
    No(&'static str),
}

impl Recorded {
    /// A short code for tables and tests: `GUARD`, `TX`, `OWN`, `RUN`,
    /// `SIGN`, `NO`.
    pub fn code(&self) -> &'static str {
        match self {
            Recorded::ByGuard => "GUARD",
            Recorded::InTransaction => "TX",
            Recorded::ByHandler => "OWN",
            Recorded::InRunLog => "RUN",
            Recorded::InSignInLog => "SIGN",
            Recorded::No(_) => "NO",
        }
    }
}

/// Where an operation's Org comes from, for the OrgSecurityEventLog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgOf {
    /// A path parameter.
    Path(&'static str),
    /// A path parameter whose handler acts on the org the server knows by it
    /// when it is typed in another case: the guard records and scopes that
    /// same Org, so the event is in the log of the Org that changed.
    KnownPath(&'static str),
    /// A JSON pointer into the request body.
    Body(&'static str),
    /// A JSON pointer into the request body, trimmed: for a handler that
    /// trims the Org it acts on (the connection writes), so the guard
    /// records and scopes the same Org (flow audit C15).
    BodyTrimmed(&'static str),
    /// A query parameter.
    Query(&'static str),
    /// The org of the plugin endpoint whose canonical URL is the string at
    /// this JSON pointer into the body (an OAuth `resource`); none when it is
    /// not such a URL.
    Resource(&'static str),
    /// The tenant of the run named by the `id` path parameter.
    Run,
    /// The Org of the forge connection named by the `id` path parameter
    /// (git-bug 19b0a45); none for an unassigned connection.
    Connection,
    /// Not bound to one Org.
    None,
}

/// Where an Org-bound operation's Project comes from, when its handler
/// authorizes at that Project rather than at the Org (`rbac_scope(org,
/// Some(project))`). Together with [`OrgOf`] it is the scope an API token's
/// must cover before a request is raised for it ([`Op::project_of`]).
/// [`OrgOf::Run`] needs none: the run's tenant is the whole scope.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectOf {
    /// The handler authorizes at the Org.
    None,
    /// A path parameter.
    Path(&'static str),
    /// A JSON pointer into the request body; present (a string) means the
    /// Project, absent or `null` means the Org.
    Body(&'static str),
    /// A query parameter; present means the Project, absent the Org.
    Query(&'static str),
    /// The Project of the cloud identity of the Org named by the `id` path
    /// parameter, read from the store, when its handler authorizes there:
    /// an identity at Project scope
    /// ([`CloudIdentity::written_in_project`](scarab_cloud_identity::CloudIdentity::written_in_project)).
    /// Any other identity, and an id the Org has none for, is the Org's.
    CloudIdentity,
}

/// What a describe function sees: the request, its body already redacted.
#[derive(Debug, Clone)]
pub struct OpInput {
    pub method: String,
    /// The concrete request path.
    pub path: String,
    /// Path parameters, by name, in pattern order.
    pub params: Vec<(String, String)>,
    /// Query parameters, sorted.
    pub query: Vec<(String, String)>,
    /// The JSON body with [`Op::redact`] applied (`Null` when there is none).
    pub body: Value,
}

impl OpInput {
    pub fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn query_value(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// A string at a JSON pointer of the body, if it is a non-empty string,
    /// number or boolean.
    pub fn body_str(&self, pointer: &str) -> Option<String> {
        match self.body.pointer(pointer)? {
            Value::String(s) if !s.is_empty() => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    /// Resolve one [`Op::target`] source: `path:<name>`, `query:<name>`, or
    /// `body:<json pointer>`.
    fn source(&self, source: &str) -> Option<String> {
        if let Some(name) = source.strip_prefix("path:") {
            self.param(name).map(str::to_string)
        } else if let Some(name) = source.strip_prefix("query:") {
            self.query_value(name)
                .filter(|v| !v.is_empty())
                .map(str::to_string)
        } else if let Some(ptr) = source.strip_prefix("body:") {
            self.body_str(ptr)
        } else {
            None
        }
    }
}

/// What a human is asked to confirm: the server-rendered, redacted
/// description of one operation (shown in the 403, on the confirm page and
/// in the event log).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, utoipa::ToSchema)]
pub struct OpSummary {
    // Stored inside challenge and request contexts: a new field needs
    // `#[serde(default)]`, or the rows written before it no longer read
    // (and `#[schema(required = true)]`, which the default would otherwise
    // drop from the API schema).
    /// What is being done ("Write a secret").
    #[serde(default, deserialize_with = "stored_string")]
    #[schema(required = true)]
    pub operation: String,
    /// What it is done to ("acme/web/prod/DB_PASSWORD").
    #[serde(default, deserialize_with = "stored_string")]
    #[schema(required = true)]
    pub target: String,
    /// What changes, one line each. Redacted fields read `(hidden)`.
    #[serde(default, deserialize_with = "stored_strings")]
    #[schema(required = true)]
    pub changes: Vec<String>,
}

/// A stored string field: any value that is not a string reads as `""`, so
/// one odd key in a stored context blanks only itself.
pub(crate) fn stored_string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => s,
        _ => String::new(),
    })
}

/// [`stored_string`] for an optional field: anything but a string is `None`.
pub(crate) fn stored_opt_string<'de, D: Deserializer<'de>>(
    d: D,
) -> Result<Option<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(s) => Some(s),
        _ => None,
    })
}

/// A stored list of strings: the elements that are strings, in order. A
/// value that is not a list reads as empty.
pub(crate) fn stored_strings<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::Array(a) => a
            .into_iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    })
}

/// Who, besides a human in a browser, an operation can ever be performed by
/// — and so whether a machine caller may raise a StepUpConfirmationRequest
/// for it (ADR-0073 §6). A request its requester could never execute would
/// only ever end `failed`, and would hand a compromised machine a plausible
/// prompt to send its human.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepUpMachineUse {
    /// An API token or a Bearer session may perform it (once confirmed).
    Requestable,
    /// Only a cookie session: the handler refuses every token and Bearer
    /// session (the identity-link flows, like `passkey.add`).
    BrowserOnly,
    /// Never an API token (a token may not mint tokens); a Bearer session
    /// may.
    NotByToken,
}

/// Whether the server writes down who read what an operation shows
/// (`SCARAB_ACCESS_LOG`). Each read operation says which, so a new one cannot
/// be forgotten.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// What was written by people or their code and is not meant for everybody,
    /// or who did what: one line for each read.
    Sensitive,
    /// No line, and why.
    Ordinary(&'static str),
}

/// One governed operation.
#[derive(Debug)]
pub struct Op {
    /// Stable id (`secret.put`), used in events, refusals and requests.
    pub id: &'static str,
    /// Human label (`Write a secret`).
    pub label: &'static str,
    pub class: Class,
    /// Who keeps the record of the change.
    pub recorded: Recorded,
    /// Whether reading it writes a line in the access log.
    pub access: Access,
    /// The ADR-0073 §3 item (or the reason it is not one).
    pub adr: &'static str,
    /// The lowest role that can ever pass the handler's own authorization.
    /// A caller holding no role at least this high anywhere is passed
    /// straight to the handler, which refuses it for its role — so a Viewer
    /// sees "insufficient role", not "step-up required". `None`: every
    /// authenticated caller may (the caller's own passkeys and identities).
    /// Never declare it higher than the handler needs: a caller below it
    /// skips the step-up.
    pub min_role: Option<Role>,
    pub org_of: OrgOf,
    /// The Project its handler authorizes at, if it is Project-level. Never
    /// leave a Project-level handler at [`ProjectOf::None`]: a token scoped
    /// to that Project would be refused a request it could run.
    pub project_of: ProjectOf,
    /// JSON pointers into the body hidden in summaries and events
    /// (`/value`, `/credential`). The digest still covers them, unless
    /// [`Op::digest_without_redacted`] is set.
    pub redact: &'static [&'static str],
    /// Where the summary's target comes from, joined with `/`:
    /// `path:<name>`, `query:<name>`, `body:<json pointer>`.
    pub target: &'static [&'static str],
    pub describe: fn(&Op, &OpInput) -> OpSummary,
    /// Whether a machine caller may raise a request for it.
    pub machine: StepUpMachineUse,
    /// Whether its route takes an `Idempotency-Key`, which a request for it
    /// then keeps until it runs. Any other route ignores the header.
    pub takes_idempotency_key: bool,
    /// The largest body a StepUpConfirmationRequest for it may seal (bytes);
    /// a bigger one raises none (413). Well under the guard's 2 MiB: a
    /// request parks its body, sealed, until it settles or is reaped.
    pub max_request_body: usize,
    /// The action digest is computed over the body with every [`Op::redact`]
    /// pointer replaced by [`HIDDEN`], so a redacted field is never digested
    /// (the pasted text of a leak check). A confirmation then stands for the
    /// request whatever those fields hold; set it only on a browser-only
    /// operation, whose body is never parked or replayed. A session holds at
    /// most one unspent action confirmation for such an operation: a new one
    /// replaces it (`POST /v1/me/step-up`).
    pub digest_without_redacted: bool,
}

/// The operation with id `id`.
pub fn by_id(id: &str) -> Option<&'static Op> {
    ALL.iter().copied().find(|op| op.id == id)
}

/// The only ApiOperations a Plugin's DelegatedCallerHandle may ever use
/// (ADR-0086 §4): a closed list, so a new route is not delegable until it is
/// added here on purpose. Reads of Runs, Steps, logs, workspaces, artifacts,
/// a Run's files and repositories, and the Run writes an agent may make for
/// its caller. Settings, access, security, account, Policy, Environment,
/// token, plugin and library operations, an inline `run.create`, and the
/// snapshot pin are not on it.
pub const DELEGABLE_OPERATIONS: [&str; 11] = [
    "repo.read",
    "run.read",
    "step.logs.read",
    "step.workspace.read",
    "run.artifacts.read",
    "run.files.read",
    "repo.dispatch",
    "step.rerun",
    "step.retry",
    "run.cancel",
    "gate.reject",
];

/// May a Plugin's DelegatedCallerHandle use `op` (ADR-0086 §4)? `Err`
/// says why not. Only an operation on [`DELEGABLE_OPERATIONS`]; and, as a
/// second guard should the list ever name one, never an operation that can
/// need a step-up (a delegated call never raises or satisfies one, so
/// `gate.approve` is never delegable), a passkey ceremony, or a browser-only
/// or not-by-token operation. A manifest whose endpoint `may` names any
/// other is refused at fetch, install and upgrade, and PluginApi serves no
/// route of one.
pub fn delegable(op: &Op) -> Result<(), &'static str> {
    if !DELEGABLE_OPERATIONS.contains(&op.id) {
        return Err("it is not one of the operations a plugin may use for its caller");
    }
    match op.class {
        Class::CrownJewel(_) | Class::Conditional { .. } => {
            return Err("it can need a step-up, which a delegated call never raises or satisfies")
        }
        Class::Ceremony => return Err("it is a passkey ceremony"),
        Class::Read | Class::Exempt(_) | Class::NotGoverned(_) => {}
    }
    match op.machine {
        StepUpMachineUse::BrowserOnly => return Err("only a person in a browser may do it"),
        StepUpMachineUse::NotByToken => return Err("a token may never do it"),
        StepUpMachineUse::Requestable => {}
    }
    Ok(())
}

/// [`Op::max_request_body`] unless an operation says otherwise.
pub const DEFAULT_MAX_REQUEST_BODY: usize = 64 * 1024;

impl Op {
    /// The confirmation it needs.
    pub fn mode(&self) -> Mode {
        self.class.mode().unwrap_or(Mode::Window)
    }

    pub fn summary(&self, input: &OpInput) -> OpSummary {
        (self.describe)(self, input)
    }

    /// Only a human in a browser can ever perform it.
    const fn browser_only(self) -> Op {
        Op {
            machine: StepUpMachineUse::BrowserOnly,
            ..self
        }
    }

    /// An API token can never perform it.
    const fn not_by_token(self) -> Op {
        Op {
            machine: StepUpMachineUse::NotByToken,
            ..self
        }
    }

    /// Its route takes an `Idempotency-Key`.
    const fn with_idempotency_key(self) -> Op {
        Op {
            takes_idempotency_key: true,
            ..self
        }
    }

    /// Its handler authorizes at the Project named by `project`.
    const fn in_project(self, project: ProjectOf) -> Op {
        Op {
            project_of: project,
            ..self
        }
    }

    /// Its summary comes from `describe` instead of [`describe_generic`].
    const fn describe_with(self, describe: fn(&Op, &OpInput) -> OpSummary) -> Op {
        Op { describe, ..self }
    }

    /// A request for it may seal a body of up to `bytes`.
    const fn max_request_body(self, bytes: usize) -> Op {
        Op {
            max_request_body: bytes,
            ..self
        }
    }

    /// Its action digest leaves out the [`Op::redact`] fields
    /// ([`Op::digest_without_redacted`]).
    const fn digest_without_redacted(self) -> Op {
        Op {
            digest_without_redacted: true,
            ..self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    use crate::step_up::ops::catalog::ALL;

    pub(super) fn input(body: Value) -> OpInput {
        OpInput {
            method: "POST".into(),
            path: "/v1/secrets".into(),
            params: vec![],
            query: vec![],
            body,
        }
    }

    /// The operations a machine caller may never raise a request for: the
    /// browser-only flows (the leak check and its limits, what gives a service
    /// account access, and a plugin frame's
    /// session, among them), token
    /// minting for a token (git-bug ff7a014), the
    /// personal token revoke (its handler refuses a token), and assigning a
    /// connection's org, which only a global admin may do and a token never
    /// is (git-bug 19b0a45), as is ending a person's sessions, ending one's own
    /// other sessions (a token has none to keep), and handing Scarab a GitHub App's private key
    /// (git-bug 0765b19).
    #[test]
    fn only_the_browser_flows_token_minting_and_org_assignment_refuse_a_machine() {
        let mut browser_only = Vec::new();
        let mut not_by_token = Vec::new();
        for op in ALL {
            match op.machine {
                StepUpMachineUse::BrowserOnly => browser_only.push(op.id),
                StepUpMachineUse::NotByToken => not_by_token.push(op.id),
                StepUpMachineUse::Requestable => {}
            }
        }
        browser_only.sort_unstable();
        browser_only.dedup();
        assert_eq!(
            browser_only,
            vec![
                "fork_run_approval.put",
                "identity.link",
                "identity.unlink",
                "oauth.authorization_request",
                "oauth.consent",
                "passkey.add",
                "plugin.frame.mint",
                "run.files.delete",
                "secret.match",
                "secret.match_limits",
                "service_account.create",
                "service_account.enable",
                "service_account.role.give",
                "service_account.token.mint",
                "step.attach",
                "step.debug_pod"
            ]
        );
        // An operation whose digest leaves out its redacted fields stands
        // for any request of it once confirmed, so it must never be parked
        // and replayed for a machine caller.
        for op in ALL {
            if op.digest_without_redacted {
                assert_eq!(
                    op.machine,
                    StepUpMachineUse::BrowserOnly,
                    "`{}` leaves its redacted fields out of the digest but is not browser-only",
                    op.id
                );
            }
        }
        not_by_token.sort_unstable();
        assert_eq!(
            not_by_token,
            vec![
                "all_orgs_role.grant",
                "all_orgs_role.revoke",
                "connection.assign_org",
                "github_app.register",
                "github_app.replace_key",
                "oauth.grant.revoke_own",
                "person.remove",
                "person.restore",
                "session.end",
                "session.end_own",
                "token.mint",
                "token.mint_own",
                "token.revoke_own"
            ]
        );
    }
}
