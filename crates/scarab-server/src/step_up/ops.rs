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

/// Where an operation's Org comes from, for the OrgSecurityEventLog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrgOf {
    /// A path parameter.
    Path(&'static str),
    /// A JSON pointer into the request body.
    Body(&'static str),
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

/// One governed operation.
#[derive(Debug)]
pub struct Op {
    /// Stable id (`secret.put`), used in events, refusals and requests.
    pub id: &'static str,
    /// Human label (`Write a secret`).
    pub label: &'static str,
    pub class: Class,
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
/// added here on purpose. Reads of Runs, Steps, logs, workspaces, artifacts
/// and repositories, and the Run writes an agent may make for its caller.
/// Settings, access, security, account, Policy, Environment, token, plugin
/// and library operations, an inline `run.create`, and the snapshot pin are
/// not on it.
pub const DELEGABLE_OPERATIONS: [&str; 10] = [
    "repo.read",
    "run.read",
    "step.logs.read",
    "step.workspace.read",
    "run.artifacts.read",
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

/// How long one rendered value may be in a summary line before it is shown
/// as head…tail.
const MAX_CHANGE_VALUE: usize = 200;
/// How much of each end of a long value is shown.
const CHANGE_VALUE_END: usize = 96;

/// The default description: the label; the target from [`Op::target`]; one
/// `field = value` line per body leaf (nested objects flattened to
/// `a.b = c`, sorted, redacted fields already `(hidden)`; a key that is not
/// plain `[A-Za-z0-9_-]+` is quoted, so `{"a.b": x}` and `{"a": {"b": y}}`
/// never render under one path); for a URL value — however the handler's
/// WHATWG parser would accept it spelled — the URL as the handler will use
/// it, in full, and a `field host = …` line in its ASCII (punycode) form; and
/// one `?key = value` line per query parameter the target does not already
/// name. Every value is escaped ([`escape_invisible`]) so no control, bidi or
/// invisible character reaches the human, and a long value keeps its end
/// visible (a URL is never cut).
pub fn describe_generic(op: &Op, input: &OpInput) -> OpSummary {
    let target: Vec<String> = op.target.iter().filter_map(|s| input.source(s)).collect();
    let mut changes = Vec::new();
    if let Value::Object(map) = &input.body {
        flatten(map, "", &mut changes);
    }
    let named: Vec<&str> = op
        .target
        .iter()
        .filter_map(|s| s.strip_prefix("query:"))
        .collect();
    for (k, v) in &input.query {
        if !named.contains(&k.as_str()) {
            leaf_lines(&format!("?{}", render_key(k)), v, &mut changes);
        }
    }
    OpSummary {
        operation: op.label.to_string(),
        target: escape_invisible(&target.join("/")),
        changes,
    }
}

/// The first 12 characters of a content hash, as refusals name a version.
fn short_hash(h: &str) -> String {
    h.chars().take(12).collect()
}

/// `library.install`: the library by its Pipeline name and the org,
/// `lib:acme::scarab-libs::deploy-helm in acme`, and the version change first
/// (`version = 5d1e0c7a9b3f → 0c4e7b2a91f5`), then the grants the new version
/// gets from its source's trust when `carry_grants` names any
/// (`grants carried to this version = forge_credentials`), then
/// the full hashes. The handler puts a `fetched at = main → 1a2b3c4` line
/// (for an upgrade, `fetched at = v1.1.0 → 9f8e7d6 to v1.2.0 → 1a2b3c4`)
/// right after the version change, read from the stored version
/// (`GuardCtx::require_noting`).
pub fn describe_library_install(op: &Op, input: &OpInput) -> OpSummary {
    let generic = describe_generic(op, input);
    let (Some(org), Some(name)) = (input.param("org"), input.body_str("/name")) else {
        return generic;
    };
    let new = input.body_str("/content_hash").unwrap_or_default();
    let version = match input.body_str("/replaces") {
        Some(old) => format!("version = {} → {}", short_hash(&old), short_hash(&new)),
        None => format!("version = {} (nothing installed before)", short_hash(&new)),
    };
    let mut changes = vec![escape_invisible(&version)];
    if let Some(Value::Array(grants)) = input.body.pointer("/carry_grants") {
        if !grants.is_empty() {
            let names: Vec<String> = grants
                .iter()
                .map(|g| {
                    g.as_str()
                        .map(str::to_string)
                        .unwrap_or_else(|| g.to_string())
                })
                .collect();
            changes.push(escape_invisible(&format!(
                "grants carried to this version = {}",
                names.join(", ")
            )));
        }
    }
    changes.extend(generic.changes);
    OpSummary {
        operation: generic.operation,
        target: escape_invisible(&format!("lib:{name} in {org}")),
        changes,
    }
}

/// `library.unyank`: the version and the org, `version 5d1e0c7a9b3f in acme`.
pub fn describe_library_unyank(op: &Op, input: &OpInput) -> OpSummary {
    let generic = describe_generic(op, input);
    let (Some(org), Some(hash)) = (input.param("org"), input.param("hash")) else {
        return generic;
    };
    OpSummary {
        operation: generic.operation,
        target: escape_invisible(&format!("version {} in {org}", short_hash(hash))),
        changes: vec![escape_invisible(&format!("content_hash = {hash}"))],
    }
}

/// `secret.match`: the org only. The pasted text is never part of a
/// summary, not even redacted: nothing about it is shown, stored with the
/// request or written to an event.
pub fn describe_secret_match(op: &Op, input: &OpInput) -> OpSummary {
    OpSummary {
        operation: op.label.to_string(),
        target: escape_invisible(input.param("org").unwrap_or_default()),
        changes: Vec::new(),
    }
}

/// One line per leaf of `map`, keys sorted, under `prefix`.
fn flatten(map: &serde_json::Map<String, Value>, prefix: &str, out: &mut Vec<String>) {
    let mut keys: Vec<&String> = map.keys().collect();
    keys.sort();
    for k in keys {
        let key = format!("{prefix}{}", render_key(k));
        match &map[k] {
            Value::Object(inner) if !inner.is_empty() => flatten(inner, &format!("{key}."), out),
            Value::String(s) => leaf_lines(&key, s, out),
            other => out.push(format!("{key} = {}", long_value(&other.to_string()))),
        }
    }
}

/// One path segment of a flattened key: bare when it is `[A-Za-z0-9_-]+`,
/// else quoted (`"a.b"`, with `\` and `"` escaped) — so a key holding the
/// `.` separator, a space (`"base_url host"`) or a leading `?` can never
/// pass for a nested path, a host line or a query line.
fn render_key(k: &str) -> String {
    let bare = !k.is_empty()
        && k.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if bare {
        k.to_string()
    } else {
        format!("\"{}\"", escape_invisible(k).replace('"', "\\\""))
    }
}

/// The line(s) for one string value: a URL in full plus its host, anything
/// else head…tail when long.
fn leaf_lines(key: &str, v: &str, out: &mut Vec<String>) {
    // What `normalize_connection_base_url` (and any WHATWG consumer) would
    // accept: surrounding whitespace trimmed, the scheme in any case.
    let trimmed = v.trim();
    if let Ok(url) = reqwest::Url::parse(trimmed) {
        if matches!(url.scheme(), "http" | "https") {
            let host = url.host_str().unwrap_or_default();
            let mut notes = Vec::new();
            if !url.username().is_empty() || url.password().is_some() {
                notes.push("URL carries userinfo");
            }
            if host.split('.').any(|l| l.starts_with("xn--")) {
                notes.push("internationalized host: check every character");
            }
            let note = if notes.is_empty() {
                String::new()
            } else {
                format!(" ({})", notes.join("; "))
            };
            out.push(format!("{key} = {}", escape_invisible(url.as_str())));
            out.push(format!("{key} host = {}{note}", escape_invisible(host)));
            return;
        }
    }
    let lower = trimmed.get(..8).unwrap_or(trimmed).to_ascii_lowercase();
    if lower.starts_with("http://") || lower.starts_with("https://") {
        // Not a URL the parser accepts (so no handler will use it), but it
        // reads like one: still never cut, and its host still shown.
        out.push(format!("{key} = {}", escape_invisible(v)));
        let (host, userinfo) = url_host(trimmed);
        let note = if userinfo {
            " (URL carries userinfo)"
        } else {
            ""
        };
        out.push(format!("{key} host = {}{note}", escape_invisible(host)));
    } else {
        out.push(format!("{key} = {}", long_value(v)));
    }
}

/// The host of an `http(s)://` URL (the authority after its last `@`, port
/// stripped) and whether the authority carries userinfo. Parsed by hand: the
/// fallback for a URL-looking value the WHATWG parser refuses.
pub(crate) fn url_host(url: &str) -> (&str, bool) {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let (host_port, userinfo) = match authority.rsplit_once('@') {
        Some((_, h)) => (h, true),
        None => (authority, false),
    };
    let host = if host_port.starts_with('[') {
        host_port.find(']').map_or(host_port, |i| &host_port[..=i])
    } else {
        host_port.split(':').next().unwrap_or_default()
    };
    (host, userinfo)
}

/// `v` escaped; over [`MAX_CHANGE_VALUE`] characters, its first and last
/// [`CHANGE_VALUE_END`] characters and its length — the end of a value is
/// where a padded host or a swapped suffix would hide.
fn long_value(v: &str) -> String {
    let n = v.chars().count();
    if n <= MAX_CHANGE_VALUE {
        return escape_invisible(v);
    }
    let head: String = v.chars().take(CHANGE_VALUE_END).collect();
    let tail: String = v.chars().skip(n - CHANGE_VALUE_END).collect();
    format!(
        "{}…{} ({} bytes)",
        escape_invisible(&head),
        escape_invisible(&tail),
        v.len()
    )
}

/// Does `c` render as nothing, or rearrange or break the text around it?
/// Every control (Cc), format (Cf), line- and paragraph-separator (Zl, Zp)
/// character, plus the other default-ignorable code points (variation
/// selectors, Hangul fillers, the combining grapheme joiner) — enumerated by
/// hand (Unicode 15.1) rather than pulling in a Unicode-properties crate.
/// The CLI's `sanitize` mirrors this set.
pub fn is_invisible(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{00AD}'
                | '\u{034F}'
                | '\u{0600}'..='\u{0605}'
                | '\u{061C}'
                | '\u{06DD}'
                | '\u{070F}'
                | '\u{0890}'..='\u{0891}'
                | '\u{08E2}'
                | '\u{115F}'..='\u{1160}'
                | '\u{17B4}'..='\u{17B5}'
                | '\u{180B}'..='\u{180F}'
                | '\u{200B}'..='\u{200F}'
                | '\u{2028}'..='\u{202E}'
                | '\u{2060}'..='\u{206F}'
                | '\u{3164}'
                | '\u{FE00}'..='\u{FE0F}'
                | '\u{FEFF}'
                | '\u{FFA0}'
                | '\u{FFF0}'..='\u{FFFB}'
                | '\u{110BD}'
                | '\u{110CD}'
                | '\u{13430}'..='\u{1343F}'
                | '\u{1BCA0}'..='\u{1BCA3}'
                | '\u{1D173}'..='\u{1D17A}'
                | '\u{E0000}'..='\u{E0FFF}'
        )
}

/// `s` with every [`is_invisible`] character written as `\u{XXXX}` and every
/// `\` as `\\` — so the escaping is unambiguous (a literal `\u{202E}` typed
/// by a user reads `\\u{202E}`, never like the real character) and what the
/// human reads is what runs.
pub fn escape_invisible(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if c == '\\' {
            out.push_str("\\\\");
        } else if is_invisible(c) {
            out.push_str(&format!("\\u{{{:04X}}}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// The marker a redacted field reads as.
pub const HIDDEN: &str = "(hidden)";

/// `body` with every pointer of `redact` replaced by [`HIDDEN`].
pub fn redact(body: &Value, redact: &[&str]) -> Value {
    let mut out = body.clone();
    for ptr in redact {
        if let Some(v) = out.pointer_mut(ptr) {
            *v = Value::String(HIDDEN.into());
        }
    }
    out
}

#[allow(clippy::too_many_arguments)]
const fn op(
    id: &'static str,
    label: &'static str,
    class: Class,
    adr: &'static str,
    min_role: Option<Role>,
    org_of: OrgOf,
    redact: &'static [&'static str],
    target: &'static [&'static str],
) -> Op {
    Op {
        id,
        label,
        class,
        adr,
        min_role,
        org_of,
        project_of: ProjectOf::None,
        redact,
        target,
        describe: describe_generic,
        machine: StepUpMachineUse::Requestable,
        max_request_body: DEFAULT_MAX_REQUEST_BODY,
        digest_without_redacted: false,
    }
}

const ADMIN: Option<Role> = Some(Role::Admin);
const MEMBER: Option<Role> = Some(Role::Member);
const VIEWER: Option<Role> = Some(Role::Viewer);
const ANYONE: Option<Role> = None;
const W: Mode = Mode::Window;
const A: Mode = Mode::AlwaysAsk;

// --- reads ------------------------------------------------------------------
//
// ADR-0086 §5: every GET names the ApiOperation of the data it exposes. The
// ids are a public contract: a token's operation list, and later OAuth
// consent and a Plugin endpoint's `may`, name them. Renaming one breaks
// every token that lists it.

/// A read operation: never governed by step-up.
const fn read(id: &'static str, label: &'static str) -> Op {
    op(
        id,
        label,
        Class::Read,
        "reads are never governed; ADR-0086 §5 names each by the data it exposes",
        ANYONE,
        OrgOf::None,
        &[],
        &[],
    )
}

/// Health, version, metrics, the OpenAPI document and sign-in settings:
/// the routes that need no Principal.
pub static SERVER_READ: Op = read(
    "server.read",
    "Read the server's health, version and sign-in settings",
);
/// The caller's own account: profile, identities, passkeys, own tokens, own
/// security events and the StepUpConfirmationRequests it raised.
pub static ACCOUNT_READ: Op = read("account.read", "Read your own account");
/// Repositories, their refs, Pipelines with their typed inputs, and
/// schedules.
pub static REPO_READ: Op = read(
    "repo.read",
    "Read repositories, refs, Pipelines and schedules",
);
/// Runs and Steps: status, events, the step graph, results, what an Attempt
/// consumed, refused deliveries, pending gate waits and a Run's Policy
/// decisions.
pub static RUN_READ: Op = read("run.read", "Read Runs and Steps");
/// The logs of Steps and of their service containers.
pub static STEP_LOGS_READ: Op = read("step.logs.read", "Read Step logs");
/// A Step's workspace files.
pub static STEP_WORKSPACE_READ: Op = read("step.workspace.read", "Read a Step's workspace files");
/// A Run's artifacts: the list and the files.
pub static RUN_ARTIFACTS_READ: Op = read("run.artifacts.read", "Read a Run's artifacts");
/// Role bindings, members, Principal search and the org's API tokens.
pub static ACCESS_READ: Op = read("access.read", "Read role bindings, members and API tokens");
/// Security events, their summary, leak check limits and a plugin's broker
/// journal.
pub static SECURITY_READ: Op = read("security.read", "Read security events");
/// Secret names and where each is set. Never a value: no route returns one.
pub static SECRET_NAMES_READ: Op = read("secret.names.read", "Read secret names");
/// Environments, Policies and their decisions, libraries, plugins, forge
/// connections and the org's Fork Run approval setting.
pub static SETTINGS_READ: Op = read(
    "settings.read",
    "Read Environments, Policies, libraries, plugins and connections",
);

// --- not governed -----------------------------------------------------------

pub static AUTH_LOGIN: Op = op(
    "auth.login",
    "Log in",
    Class::NotGoverned("authentication; a login never counts as a step-up"),
    "§1",
    ANYONE,
    OrgOf::None,
    &["/credential", "/code_verifier"],
    &[],
);
pub static AUTH_LOGOUT: Op = op(
    "auth.logout",
    "Log out",
    Class::NotGoverned("ends the session"),
    "-",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);
pub static RUN_CREATE: Op = op(
    "run.create",
    "Create a run",
    Class::NotGoverned("dispatching a run is off the list"),
    "§3 not on the list",
    MEMBER,
    OrgOf::None,
    &[],
    &[],
);
pub static STEP_RERUN: Op = op(
    "step.rerun",
    "Rerun a step",
    Class::NotGoverned("a run write"),
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);
pub static STEP_RETRY: Op = op(
    "step.retry",
    "Retry a step",
    Class::NotGoverned("re-asks its gates, never releases one"),
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);
pub static SNAPSHOTS_PIN: Op = op(
    "run.snapshots_pin",
    "Pin a run's snapshots",
    Class::NotGoverned("extends retention"),
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id"],
);
pub static GATE_RELEASE: Op = op(
    "gate.release_external",
    "Release an external or plugin gate",
    Class::NotGoverned(
        "the external-gate HMAC token is the approval (ADR-0034), or a plugin's scarab-api \
         token answers a gate that names it (ADR-0076 §7); a machine, no session",
    ),
    "§5",
    ANYONE,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);
pub static STEP_RESULTS: Op = op(
    "step.results_ingest",
    "Ingest step results",
    Class::NotGoverned("the sidecar's fence token (ADR-0042)"),
    "-",
    ANYONE,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);
pub static ENV_LEGACY_PUT: Op = op(
    "environment.legacy_put",
    "Write a per-repo environment",
    Class::NotGoverned("retired, always 410 (ADR-0071)"),
    "-",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &[],
);
pub static ENV_LEGACY_DELETE: Op = op(
    "environment.legacy_delete",
    "Delete a per-repo environment",
    Class::NotGoverned("retired, always 410 (ADR-0071)"),
    "-",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &[],
);
pub static CONNECTION_RESYNC: Op = op(
    "connection.resync",
    "Resync a forge connection",
    // Moves this org's Projects off connections that do not serve it through
    // the same store call as `connection.bind_repo`, so it is governed the
    // same way (else it is a bulk bypass of that crown jewel).
    Class::CrownJewel(W),
    "§3 ForgeConnection edits (AMBIG)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id"],
);
pub static CONNECTION_WEBHOOK: Op = op(
    "connection.webhook_register",
    "Register a repo webhook",
    Class::NotGoverned("idempotent re-registration for an already-bound repo"),
    "§3 ForgeConnection edits (AMBIG)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id", "path:owner", "path:name"],
);
pub static SECRET_CELL_SILENCE: Op = op(
    "secret_matrix.silence",
    "Silence a secret-matrix cell",
    Class::NotGoverned("an advisory annotation"),
    "-",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
);
pub static SECRET_CELL_UNSILENCE: Op = op(
    "secret_matrix.unsilence",
    "Unsilence a secret-matrix cell",
    Class::NotGoverned("an advisory annotation"),
    "-",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
);
pub static DISPATCH: Op = op(
    "repo.dispatch",
    "Dispatch a pipeline",
    Class::NotGoverned("dispatching a Deploy Run is off the list; its Environment governs it"),
    "§3 not on the list",
    MEMBER,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
);
pub static WEBHOOK_GITHUB: Op = op(
    "webhook.github",
    "GitHub webhook delivery",
    Class::NotGoverned("an HMAC-verified machine delivery"),
    "-",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);
pub static WEBHOOK_FORGEJO: Op = op(
    "webhook.forgejo",
    "Forgejo webhook delivery",
    Class::NotGoverned("an HMAC-verified machine delivery"),
    "-",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

// --- exempt (tightening) ----------------------------------------------------

pub static TOKEN_REVOKE: Op = op(
    "token.revoke",
    "Revoke an API token",
    Class::Exempt("revocation tightens"),
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);
pub static TOKEN_REVOKE_OWN: Op = op(
    "token.revoke_own",
    "Revoke one of your API tokens",
    Class::Exempt("revocation tightens"),
    "§3 not on the list",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:id"],
)
// Its handler checks ownership only, so it refuses a token: a leaked
// read-only token must not revoke its owner's other tokens.
.not_by_token();
pub static RUN_CANCEL: Op = op(
    "run.cancel",
    "Cancel a run",
    Class::Exempt("cancelling a Run"),
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id"],
);
pub static GATE_REJECT: Op = op(
    "gate.reject",
    "Reject a gate",
    Class::Exempt("a reject can only fail a Gate, never release one"),
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);
pub static PRIVILEGE_GRANT_DELETE: Op = op(
    "environment.privilege_grant.delete",
    "Withdraw a privilege grant",
    Class::Exempt("withdrawing a grant tightens"),
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
);
pub static PLUGIN_UNINSTALL: Op = op(
    "plugin.uninstall",
    "Uninstall a plugin",
    Class::Exempt("uninstall"),
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);
pub static PLUGIN_KILL: Op = op(
    "plugin.kill",
    "Kill a plugin",
    Class::Exempt("the kill switch"),
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);
pub static PLUGIN_CONNECTION_DELETE: Op = op(
    "plugin_connection.delete",
    "Remove a plugin connection",
    Class::Exempt("removes an outbound channel"),
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "path:slot"],
);

pub static PLUGIN_STORAGE_DELETE: Op = op(
    "plugin.storage.delete",
    "Stop mounting a plugin's storage",
    Class::Exempt("the plugin loses access to the claim; the claim and its data stay"),
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);

// --- crown jewels, the window satisfies them ---------------------------------

pub static IDENTITY_LINK: Op = op(
    "identity.link",
    "Link a login identity",
    Class::CrownJewel(W),
    "§3 identity links",
    ANYONE,
    OrgOf::None,
    &[],
    &["body:/provider"],
)
.browser_only();
pub static IDENTITY_UNLINK: Op = op(
    "identity.unlink",
    "Unlink a login identity",
    Class::CrownJewel(W),
    "§3 identity links (AMBIG)",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:provider"],
)
.browser_only();
pub static BINDING_PUT: Op = op(
    "binding.put",
    "Change a role binding",
    Class::CrownJewel(W),
    "§3 role changes",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/project", "body:/subject"],
);
pub static BINDING_DELETE: Op = op(
    "binding.delete",
    "Revoke a role binding",
    Class::CrownJewel(W),
    "§3 role changes (AMBIG: a revoke is a lock-out vector)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "query:project", "query:subject"],
);
pub static BINDINGS_IMPORT: Op = op(
    "binding.import",
    "Import role bindings from the forge",
    Class::CrownJewel(W),
    "§3 role changes",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
)
.in_project(ProjectOf::Path("repo"));
pub static SECRET_PUT: Op = op(
    "secret.put",
    "Write a secret",
    Class::CrownJewel(W),
    "§3 secret writes",
    ADMIN,
    OrgOf::Body("/org"),
    &["/value"],
    &["body:/org", "body:/repo", "body:/environment", "body:/name"],
)
.in_project(ProjectOf::Body("/repo"))
// A secret value (a certificate chain, a kubeconfig) may be bigger.
.max_request_body(256 * 1024);
pub static SECRET_DELETE: Op = op(
    "secret.delete",
    "Delete a secret",
    Class::CrownJewel(W),
    "§3 secret writes; irreversible destruction",
    ADMIN,
    OrgOf::Query("org"),
    &[],
    &["query:org", "query:repo", "query:environment", "query:name"],
)
.in_project(ProjectOf::Query("repo"));
pub static SECRET_MATCH: Op = op(
    "secret.match",
    "Check a value against secrets",
    // Every check asks for a passkey confirmation of its own; a window
    // opened for another operation does not count. Conditional only so the
    // handler asks after it has checked the request (role, size, the org's
    // limits), so a refused check costs no confirmation.
    Class::Conditional {
        mode: A,
        rule: "always, once the request is checked",
    },
    "§3 secret reads: compares pasted text with every stored value of the org",
    ADMIN,
    OrgOf::Path("org"),
    &["/text"],
    &["path:org"],
)
.describe_with(describe_secret_match)
// Only a human in a browser: no API token or Bearer session may check, so
// no request is raised and no body is parked or sealed.
.browser_only()
// The pasted text is not digested either: the confirmation's challenge
// commits to the org and the operation only.
.digest_without_redacted();
pub static LEAK_CHECK_LIMITS_PUT: Op = op(
    "secret.match_limits",
    "Change the org's leak check limits",
    // Every change asks for a passkey confirmation of its own. Conditional
    // so the summary can show the old and the new limits, which only the
    // handler knows; a request that changes nothing is exempt.
    Class::Conditional {
        mode: A,
        rule: "always, unless the request changes nothing",
    },
    "§3 not on the list: the limits on secret.match (owner decision 2026-11-25)",
    Some(Role::Owner),
    OrgOf::Path("org"),
    &[],
    &["path:org"],
)
.browser_only();
pub static FORK_RUN_APPROVAL_PUT: Op = op(
    "fork_run_approval.put",
    "Change the org's Fork Run approval setting",
    // A change that gates fewer Runs of fork code (`all` → `agent_started`,
    // `all` → `off`, `agent_started` → `off`) asks for a passkey
    // confirmation of its own. One that gates more, or a request that
    // changes nothing, is exempt.
    Class::Conditional {
        mode: A,
        rule: "the new setting gates fewer Runs of fork code",
    },
    "ADR-0086 §9: loosening the setting needs a step-up",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
)
// Only a human in a browser: no API token, Bearer session or app acting
// for someone may change it, so no request is raised for a machine.
.browser_only();
pub static ENVIRONMENT_DELETE: Op = op(
    "environment.delete",
    "Delete an Environment",
    Class::CrownJewel(W),
    "§3 irreversible destruction",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);
pub static ENVIRONMENT_DUPLICATE: Op = op(
    "environment.duplicate",
    "Duplicate an Environment",
    Class::CrownJewel(W),
    "§3 secret writes; EnvironmentProjectEligibility (copies both)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);
pub static OVERLAY_DELETE: Op = op(
    "environment.overlay.delete",
    "Delete a project's Environment overlay",
    Class::CrownJewel(W),
    "§3 Environment loosening (back to the baseline)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
)
.in_project(ProjectOf::Path("project"));
pub static PLUGIN_ENABLE: Op = op(
    "plugin.enable",
    "Re-enable a killed plugin",
    Class::CrownJewel(W),
    "§3 plugin install (AMBIG: the inverse of the kill switch)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);
pub static CONNECTION_CREATE: Op = op(
    "connection.create",
    "Add a forge connection",
    Class::CrownJewel(W),
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Body("/org"),
    &["/credential"],
    &["body:/org", "body:/kind", "body:/base_url"],
);
pub static CONNECTION_DELETE: Op = op(
    "connection.delete",
    "Delete a forge connection",
    Class::CrownJewel(W),
    "§3 ForgeConnection edits; Project deletion",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id"],
);
pub static CONNECTION_ASSIGN_ORG: Op = op(
    "connection.assign_org",
    "Assign a forge connection to an org",
    Class::CrownJewel(W),
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Body("/org"),
    &[],
    &["path:id", "body:/org"],
)
// Global admins only, and a token is never global (git-bug 19b0a45): a
// request a token raised could only ever be confirmed into a 403.
.not_by_token();
pub static CONNECTION_BIND_REPO: Op = op(
    "connection.bind_repo",
    "Bind a repository",
    Class::CrownJewel(W),
    "§3 ForgeConnection edits (AMBIG)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id", "body:/owner", "body:/name"],
);
pub static CONNECTION_UNBIND_REPO: Op = op(
    "connection.unbind_repo",
    "Unbind a repository (delete its Project)",
    Class::CrownJewel(W),
    "§3 irreversible destruction (Project)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id", "path:owner", "path:name"],
);
// The debug shell (git-bug 606102b): a WebSocket GET, governed like a write.
// A shell into a step Pod reads its environment and acts with its
// credentials. A WebSocket upgrade cannot be held and replayed, so no
// machine caller can raise a request for it: browser sessions only.
pub static STEP_ATTACH: Op = op(
    "step.attach",
    "Open a shell in a running step's Pod",
    Class::CrownJewel(W),
    "§3 a shell into a step Pod (git-bug 606102b)",
    ADMIN,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
)
.browser_only();
pub static STEP_DEBUG_POD: Op = op(
    "step.debug_pod",
    "Open a shell in a fresh Pod of a step",
    Class::CrownJewel(W),
    "§3 a shell into a step Pod (git-bug 606102b)",
    ADMIN,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
)
.browser_only();

// Deleting a snapshot pin shortens how long a Run's snapshots are kept: a
// loosening, so a step-up (git-bug 9bbaa1d). Pinning extends it and is not
// governed.
pub static SNAPSHOTS_UNPIN: Op = op(
    "run.snapshots_unpin",
    "Unpin a run's snapshots",
    Class::CrownJewel(W),
    "§3 shortening retention (git-bug 9bbaa1d)",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id"],
);

// --- crown jewels, always ask ------------------------------------------------

// Any human may mint a personal token up to the role they hold in its scope
// (git-bug a4cb94f), so the lowest role the handler accepts is Viewer.
pub static TOKEN_MINT: Op = op(
    "token.mint",
    "Create an API token",
    Class::CrownJewel(A),
    "§3/§4 API token creation",
    VIEWER,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/project", "body:/name"],
)
.not_by_token();
pub static TOKEN_MINT_OWN: Op = op(
    "token.mint_own",
    "Create a personal API token",
    Class::CrownJewel(A),
    "§3/§4 API token creation",
    VIEWER,
    OrgOf::Body("/org"),
    &[],
    &["body:/org", "body:/project", "body:/name"],
)
.not_by_token();
// The endpoint extension point (ADR-0086 §1): a caller's own `oauth` token
// for that endpoint authenticates it, never a session or an issued token.
pub static PLUGIN_ENDPOINT: Op = op(
    "plugin.endpoint",
    "Call a plugin's endpoint",
    Class::NotGoverned(
        "the caller's oauth token for this endpoint is the authority, held to the operations \
         it was granted; nothing it does can raise or satisfy a step-up",
    ),
    "ADR-0086 §1-§2",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id", "path:endpoint_path"],
);
// The OAuth authorization server (ADR-0086 §7).
pub static OAUTH_AUTHORIZATION_REQUEST: Op = op(
    "oauth.authorization_request",
    "Check an OAuth authorization request",
    Class::NotGoverned("reads the client's metadata and describes the request; grants nothing"),
    "ADR-0086 §7",
    ANYONE,
    OrgOf::None,
    &[],
    &["body:/client_id", "body:/resource"],
)
.browser_only();
// Every consent asks for a passkey of its own, bound to this client, this
// endpoint and these operations (the digest covers the whole body).
pub static OAUTH_CONSENT: Op = op(
    "oauth.consent",
    "Connect an app to a plugin endpoint",
    Class::CrownJewel(A),
    "ADR-0086 §7: granting a token is a crown jewel, as minting one is",
    VIEWER,
    OrgOf::Resource("/resource"),
    &[],
    &["body:/client_id", "body:/resource"],
)
.browser_only();
pub static OAUTH_TOKEN: Op = op(
    "oauth.token",
    "Exchange an OAuth code or refresh secret",
    Class::NotGoverned("the code verifier or the refresh secret is the credential; a machine call"),
    "ADR-0086 §7",
    ANYONE,
    OrgOf::None,
    &["/code", "/code_verifier", "/refresh_token"],
    &[],
);
pub static OAUTH_GRANT_REVOKE_OWN: Op = op(
    "oauth.grant.revoke_own",
    "Disconnect one of your connected apps",
    Class::Exempt("revocation tightens"),
    "ADR-0086 §7",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:id"],
)
// Its handler checks ownership only, so it refuses a token.
.not_by_token();
pub static OAUTH_CLIENT_METADATA_HOST_ADD: Op = op(
    "oauth.client_metadata_host.add",
    "Allow a host to serve OAuth client metadata",
    Class::CrownJewel(W),
    "ADR-0086 §7: adding a host loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:host"],
);
pub static OAUTH_CLIENT_METADATA_HOST_REMOVE: Op = op(
    "oauth.client_metadata_host.remove",
    "Stop allowing a host to serve OAuth client metadata",
    Class::Exempt("removing a host tightens"),
    "ADR-0086 §7",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:host"],
);
pub static PLUGIN_FETCH: Op = op(
    "plugin.fetch",
    "Fetch a plugin manifest to review",
    Class::NotGoverned("reads a manifest for review; installs nothing"),
    "ADR-0072 §1-2",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
);
pub static PLUGIN_UPGRADE_FETCH: Op = op(
    "plugin.upgrade_fetch",
    "Fetch a plugin manifest to review an upgrade",
    Class::NotGoverned("reads a manifest and compares it with the installed one; changes nothing"),
    "ADR-0072 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);
pub static PLUGIN_INSTALL: Op = op(
    "plugin.install",
    "Install a plugin",
    Class::CrownJewel(A),
    "§3/§4 plugin install",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/name"],
);
pub static PLUGIN_CONNECTION_PUT: Op = op(
    "plugin_connection.put",
    "Set a plugin connection",
    Class::CrownJewel(A),
    "§3/§4 PluginConnection create/edit and its destination",
    ADMIN,
    OrgOf::Path("org"),
    &["/credential"],
    &["path:org", "path:name", "path:slot"],
);
// The second half of a link that folds in a Principal holding passkeys
// (ADR-0079 §2): the request is itself a passkey ceremony, answered by a
// passkey of the folded Principal, like `step_up.confirm`.
pub static IDENTITY_MERGE_CONFIRM: Op = op(
    "identity.merge_confirm",
    "Confirm an identity merge with the merged account's passkey",
    Class::Ceremony,
    "§3 identity links; ADR-0079 §2",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);
pub static PASSKEY_REMOVE: Op = op(
    "passkey.remove",
    "Remove a passkey",
    Class::CrownJewel(A),
    "§2/§4 passkey removal",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:id"],
);
pub static PASSKEY_RESET: Op = op(
    "passkey.reset",
    "Reset a member's passkeys",
    Class::CrownJewel(A),
    "§2/§4 passkey reset (an Owner's; the operator break-glass has no route)",
    Some(Role::Owner),
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:subject"],
);

// --- conditional (the handler decides) ---------------------------------------

pub static GATE_APPROVE: Op = op(
    "gate.approve",
    "Approve a gate",
    Class::Conditional {
        mode: W,
        rule: "the run's Environment has approvers, or an API token approves (any gate)",
    },
    "§3 approvals on Gates of Environments with approvers; ADR-0086 §6: a token never \
     approves a gate by itself",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);
pub static ENVIRONMENT_PUT: Op = op(
    "environment.put",
    "Write an Environment",
    Class::NotGoverned(
        "a name, a display name and a description; the deployment sources it once governed \
         (E3) went with ADR-0074",
    ),
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);
pub static ELIGIBILITY_PUT: Op = op(
    "environment.eligibility.put",
    "Change an Environment's eligible projects",
    Class::Conditional {
        mode: W,
        rule: "E2: widens eligibility",
    },
    "§3 EnvironmentProjectEligibility",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);
pub static PROTECTION_PUT: Op = op(
    "environment.protection.put",
    "Change an Environment's protection rules",
    Class::Conditional {
        mode: W,
        rule: "E1: loosens the protection rules",
    },
    "§3 protection rules",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);
pub static OVERLAY_PUT: Op = op(
    "environment.overlay.put",
    "Change a project's Environment overlay",
    Class::Conditional {
        mode: W,
        rule: "E1 (+ gate deadline): loosens the overlay",
    },
    "§3 protection rules (overlay)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
)
.in_project(ProjectOf::Path("project"));
pub static PRIVILEGE_GRANT_PUT: Op = op(
    "environment.privilege_grant.put",
    "Change a project's privilege grant",
    Class::Conditional {
        mode: W,
        rule: "E4: widens the privilege whitelist",
    },
    "§3 privilege whitelist",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
);
pub static PLUGIN_UPGRADE: Op = op(
    "plugin.upgrade",
    "Upgrade a plugin",
    Class::Conditional {
        mode: A,
        rule: "the image is not the installed one (a new digest is new code), or the new \
               manifest asks for a capability, connection slot, auth scheme, read rule or gate \
               the installed one did not, or stops naming its image or names another; a \
               same-or-narrower manifest on the installed image is exempt",
    },
    "§3 plugin upgrade (ADR-0072 §8, §10: a new digest is new code; only a narrowing on the \
     same digest is exempt)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "body:/image"],
);
pub static PLUGIN_STORAGE_PUT: Op = op(
    "plugin.storage.put",
    "Set a plugin's storage",
    Class::Conditional {
        mode: W,
        rule: "moves existing storage to another claim or mount path; adding storage to an \
               installation that has none is exempt",
    },
    "§3 ADR-0074 §7 plugin storage (AMBIG: closest to a plugin upgrade)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "body:/claim"],
);
pub static PASSKEY_ADD: Op = op(
    "passkey.add",
    "Add a passkey",
    Class::Conditional {
        mode: A,
        rule: "a later passkey is always-ask; the first needs a fresh browser login instead",
    },
    "§2/§4 passkey add after the first",
    ANYONE,
    OrgOf::None,
    &[],
    &["body:/label"],
)
.browser_only();

// --- the ceremony endpoints ----------------------------------------------------

pub static PASSKEY_REGISTRATION: Op = op(
    "passkey.registration",
    "Finish enrolling a passkey",
    Class::Ceremony,
    "§2 (consumes the challenge minted under the passkey.add rule)",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);
pub static STEP_UP_OPTIONS: Op = op(
    "step_up.options",
    "Begin a step-up",
    Class::Ceremony,
    "§4",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);
pub static STEP_UP_CONFIRM: Op = op(
    "step_up.confirm",
    "Confirm a step-up",
    Class::Ceremony,
    "§4",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);
pub static STEP_UP_REQUEST_OPTIONS: Op = op(
    "step_up.request_options",
    "Begin confirming a step-up request",
    Class::Ceremony,
    "§6 (only the request's own human, in a browser)",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);
pub static STEP_UP_REQUEST_CONFIRM: Op = op(
    "step_up.request_confirm",
    "Confirm a step-up request",
    Class::Ceremony,
    "§6 (only the request's own human, in a browser; the replay is guarded as the op itself)",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

// --- Policies (ADR-0075 §10) ------------------------------------------------
//
// Op ids say `policy.*`, never a checkpoint name: `run.create` is already the
// id of POST /v1/runs.

pub static POLICY_CREATE: Op = op(
    "policy.create",
    "Add an org Policy",
    Class::Exempt("adding a Policy tightens"),
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/policy/name"],
);
pub static POLICY_UPDATE: Op = op(
    "policy.update",
    "Change an org Policy",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: any change to an enforced Policy; none to an audit-mode one",
    },
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);
pub static POLICY_DELETE: Op = op(
    "policy.delete",
    "Delete an org Policy",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: deleting an enforced Policy; not an audit-mode one",
    },
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);
pub static PROJECT_POLICY_CREATE: Op = op(
    "project_policy.create",
    "Add a Project typed setting",
    Class::Exempt("adding a Policy tightens"),
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "body:/policy/name"],
)
.in_project(ProjectOf::Path("project"));
pub static PROJECT_POLICY_UPDATE: Op = op(
    "project_policy.update",
    "Change a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: any change to an enforced Policy; none to an audit-mode one",
    },
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "path:id"],
)
.in_project(ProjectOf::Path("project"));
pub static PROJECT_POLICY_DELETE: Op = op(
    "project_policy.delete",
    "Delete a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: deleting an enforced Policy; not an audit-mode one",
    },
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "path:id"],
)
.in_project(ProjectOf::Path("project"));
pub static POLICY_TEST: Op = op(
    "policy.test",
    "Test Policies",
    Class::NotGoverned("evaluates without enforcing or recording"),
    "ADR-0075 §9",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);
pub static POLICY_CHECK: Op = op(
    "policy.check",
    "Check a draft org Policy",
    Class::NotGoverned("compiles a draft; saves nothing"),
    "ADR-0075 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);
pub static POLICY_REPLAY: Op = op(
    "policy.replay",
    "Replay a draft Policy over recorded decisions",
    Class::NotGoverned("evaluates without enforcing or recording"),
    "ADR-0075 §9",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static LIBRARY_FETCH: Op = op(
    "library.fetch",
    "Fetch a library version to review",
    Class::NotGoverned("stores a version for review; installs nothing"),
    "ADR-0076 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
);
pub static LIBRARY_INSTALL: Op = op(
    "library.install",
    "Install or upgrade a library",
    // Every install asks; conditional only so the handler asks after it has
    // checked the request (git-bug 9c54b46: a wrong `carry_grants` is a 400
    // that costs no confirmation).
    Class::Conditional {
        mode: W,
        rule: "always, once the request is checked",
    },
    "ADR-0076 §4: installing and upgrading loosen",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/name", "body:/content_hash"],
)
.describe_with(describe_library_install);
pub static LIBRARY_REMOVE: Op = op(
    "library.remove",
    "Remove a library",
    Class::Exempt("removing a library tightens"),
    "ADR-0076 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);
pub static LIBRARY_YANK: Op = op(
    "library.yank",
    "Yank a library version",
    Class::Exempt("yanking tightens"),
    "ADR-0076 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/content_hash"],
);
pub static LIBRARY_UNYANK: Op = op(
    "library.unyank",
    "Lift a library yank",
    Class::CrownJewel(W),
    "ADR-0076 §6: un-yanking loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:hash"],
)
.describe_with(describe_library_unyank);
pub static LIBRARY_TRUST: Op = op(
    "library.trust",
    "Trust a library source with forge credentials",
    Class::CrownJewel(W),
    "ADR-0076 §9: trusting a source loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
);
pub static LIBRARY_UNTRUST: Op = op(
    "library.untrust",
    "Stop trusting a library source",
    Class::Exempt("removing trust tightens"),
    "ADR-0076 §9",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

/// Every operation declared here, in declaration order. `crate::serve::routes`
/// registers each route with one of them; its tests hold this list and the
/// route table to the same set, so an operation cannot be declared without
/// a route, or registered without being here.
pub static ALL: [&Op; 105] = [
    &SERVER_READ,
    &ACCOUNT_READ,
    &REPO_READ,
    &RUN_READ,
    &STEP_LOGS_READ,
    &STEP_WORKSPACE_READ,
    &RUN_ARTIFACTS_READ,
    &ACCESS_READ,
    &SECURITY_READ,
    &SECRET_NAMES_READ,
    &SETTINGS_READ,
    &AUTH_LOGIN,
    &AUTH_LOGOUT,
    &RUN_CREATE,
    &STEP_RERUN,
    &STEP_RETRY,
    &SNAPSHOTS_PIN,
    &GATE_RELEASE,
    &STEP_RESULTS,
    &ENV_LEGACY_PUT,
    &ENV_LEGACY_DELETE,
    &CONNECTION_RESYNC,
    &CONNECTION_WEBHOOK,
    &SECRET_CELL_SILENCE,
    &SECRET_CELL_UNSILENCE,
    &DISPATCH,
    &WEBHOOK_GITHUB,
    &WEBHOOK_FORGEJO,
    &TOKEN_REVOKE,
    &TOKEN_REVOKE_OWN,
    &RUN_CANCEL,
    &GATE_REJECT,
    &PRIVILEGE_GRANT_DELETE,
    &PLUGIN_UNINSTALL,
    &PLUGIN_KILL,
    &PLUGIN_CONNECTION_DELETE,
    &PLUGIN_STORAGE_DELETE,
    &IDENTITY_LINK,
    &IDENTITY_UNLINK,
    &BINDING_PUT,
    &BINDING_DELETE,
    &BINDINGS_IMPORT,
    &SECRET_PUT,
    &SECRET_DELETE,
    &SECRET_MATCH,
    &LEAK_CHECK_LIMITS_PUT,
    &FORK_RUN_APPROVAL_PUT,
    &ENVIRONMENT_DELETE,
    &ENVIRONMENT_DUPLICATE,
    &OVERLAY_DELETE,
    &PLUGIN_ENABLE,
    &CONNECTION_CREATE,
    &CONNECTION_DELETE,
    &CONNECTION_ASSIGN_ORG,
    &CONNECTION_BIND_REPO,
    &CONNECTION_UNBIND_REPO,
    &STEP_ATTACH,
    &STEP_DEBUG_POD,
    &SNAPSHOTS_UNPIN,
    &TOKEN_MINT,
    &TOKEN_MINT_OWN,
    &PLUGIN_ENDPOINT,
    &OAUTH_AUTHORIZATION_REQUEST,
    &OAUTH_CONSENT,
    &OAUTH_TOKEN,
    &OAUTH_GRANT_REVOKE_OWN,
    &OAUTH_CLIENT_METADATA_HOST_ADD,
    &OAUTH_CLIENT_METADATA_HOST_REMOVE,
    &PLUGIN_FETCH,
    &PLUGIN_UPGRADE_FETCH,
    &PLUGIN_INSTALL,
    &PLUGIN_CONNECTION_PUT,
    &IDENTITY_MERGE_CONFIRM,
    &PASSKEY_REMOVE,
    &PASSKEY_RESET,
    &GATE_APPROVE,
    &ENVIRONMENT_PUT,
    &ELIGIBILITY_PUT,
    &PROTECTION_PUT,
    &OVERLAY_PUT,
    &PRIVILEGE_GRANT_PUT,
    &PLUGIN_UPGRADE,
    &PLUGIN_STORAGE_PUT,
    &PASSKEY_ADD,
    &PASSKEY_REGISTRATION,
    &STEP_UP_OPTIONS,
    &STEP_UP_CONFIRM,
    &STEP_UP_REQUEST_OPTIONS,
    &STEP_UP_REQUEST_CONFIRM,
    &POLICY_CREATE,
    &POLICY_UPDATE,
    &POLICY_DELETE,
    &PROJECT_POLICY_CREATE,
    &PROJECT_POLICY_UPDATE,
    &PROJECT_POLICY_DELETE,
    &POLICY_TEST,
    &POLICY_CHECK,
    &POLICY_REPLAY,
    &LIBRARY_FETCH,
    &LIBRARY_INSTALL,
    &LIBRARY_REMOVE,
    &LIBRARY_YANK,
    &LIBRARY_UNYANK,
    &LIBRARY_TRUST,
    &LIBRARY_UNTRUST,
];

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn input(body: Value) -> OpInput {
        OpInput {
            method: "POST".into(),
            path: "/v1/secrets".into(),
            params: vec![],
            query: vec![],
            body,
        }
    }

    /// The operations a machine caller may never raise a request for: the
    /// browser-only flows (the leak check and its limits among them), token
    /// minting for a token (git-bug ff7a014), the
    /// personal token revoke (its handler refuses a token), and assigning a
    /// connection's org, which only a global admin may do and a token never
    /// is (git-bug 19b0a45).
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
                "secret.match",
                "secret.match_limits",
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
                "connection.assign_org",
                "oauth.grant.revoke_own",
                "token.mint",
                "token.mint_own",
                "token.revoke_own"
            ]
        );
    }

    #[test]
    fn a_redacted_field_never_reaches_the_summary() {
        let body = json!({"org": "acme", "repo": "web", "name": "DB_PASSWORD", "value": "hunter2"});
        let s = SECRET_PUT.summary(&input(redact(&body, SECRET_PUT.redact)));
        assert_eq!(s.operation, "Write a secret");
        assert_eq!(s.target, "acme/web/DB_PASSWORD");
        let all = format!("{s:?}");
        assert!(!all.contains("hunter2"), "{all}");
        assert!(s.changes.contains(&"value = (hidden)".to_string()));
    }

    #[test]
    fn a_match_check_summary_names_the_org_and_nothing_of_the_text() {
        let i = OpInput {
            method: "POST".into(),
            path: "/v1/orgs/acme/secrets/match".into(),
            params: vec![("org".into(), "acme".into())],
            query: vec![],
            body: redact(
                &json!({"text": "PASTE-CANARY-1", "extra": "PASTE-CANARY-2"}),
                SECRET_MATCH.redact,
            ),
        };
        let s = SECRET_MATCH.summary(&i);
        assert_eq!(s.operation, "Check a value against secrets");
        assert_eq!(s.target, "acme");
        assert!(s.changes.is_empty());
        assert!(!format!("{s:?}").contains("PASTE-CANARY"));
    }

    #[test]
    fn a_library_upgrade_names_the_library_and_the_version_change() {
        let (old, new) = (
            "5d1e0c7a9b3f".repeat(5) + "abcd",
            "0c4e7b2a91f5".repeat(5) + "abcd",
        );
        let name = "acme::scarab-libs::deploy-helm";
        let mut i = input(json!({ "name": name, "content_hash": new, "replaces": old }));
        i.params = vec![("org".into(), "acme".into())];
        let s = LIBRARY_INSTALL.summary(&i);
        assert_eq!(s.operation, "Install or upgrade a library");
        assert_eq!(s.target, "lib:acme::scarab-libs::deploy-helm in acme");
        assert_eq!(s.changes[0], "version = 5d1e0c7a9b3f → 0c4e7b2a91f5");
        assert!(
            s.changes.contains(&format!("content_hash = {new}")),
            "{:?}",
            s.changes
        );

        assert!(
            !s.changes.iter().any(|c| c.starts_with("grants carried")),
            "{:?}",
            s.changes
        );

        // An upgrade that carries a grant to the new version
        // says so right after the version change.
        i.body = json!({
            "name": name,
            "content_hash": new,
            "replaces": old,
            "carry_grants": ["build_sandbox", "forge_credentials", "registry_credential"]
        });
        let s = LIBRARY_INSTALL.summary(&i);
        assert_eq!(
            s.changes[1],
            "grants carried to this version = build_sandbox, forge_credentials, registry_credential"
        );

        i.body = json!({ "name": name, "content_hash": new });
        let s = LIBRARY_INSTALL.summary(&i);
        assert_eq!(
            s.changes[0],
            "version = 0c4e7b2a91f5 (nothing installed before)"
        );

        let mut u = input(Value::Null);
        u.params = vec![("org".into(), "acme".into()), ("hash".into(), old.clone())];
        let s = LIBRARY_UNYANK.summary(&u);
        assert_eq!(s.target, "version 5d1e0c7a9b3f in acme");
        assert_eq!(s.changes, vec![format!("content_hash = {old}")]);
    }

    #[test]
    fn long_values_are_cut_on_a_char_boundary() {
        let body = json!({"x": "é".repeat(300)});
        let s = describe_generic(&RUN_READ, &input(body));
        assert!(s.changes[0].contains('…'), "{:?}", s.changes);
        assert!(s.changes[0].ends_with("(600 bytes)"), "{:?}", s.changes);
    }

    fn changes(body: Value) -> Vec<String> {
        describe_generic(&RUN_READ, &input(body)).changes
    }

    #[test]
    fn a_long_url_is_shown_in_full_with_its_host() {
        let url = format!("https://{}attacker.net/", "a".repeat(300));
        let c = changes(json!({ "base_url": url }));
        assert!(c[0].contains("attacker.net"), "{c:?}");
        assert!(c
            .iter()
            .any(|l| l == &format!("base_url host = {}attacker.net", "a".repeat(300))));
    }

    #[test]
    fn a_long_plain_value_keeps_its_end_visible() {
        let v = format!("{}TAIL", "x".repeat(300));
        let c = changes(json!({ "name": v }));
        assert!(c[0].contains("TAIL"), "{c:?}");
    }

    #[test]
    fn a_bidi_override_is_escaped() {
        let c = changes(json!({ "name": "evil\u{202E}txt.exe" }));
        assert!(c[0].contains("\\u{202E}"), "{c:?}");
        assert!(!c[0].contains('\u{202E}'), "{c:?}");
        let mut op_input = input(Value::Null);
        op_input.params = vec![("org".into(), "a\u{1b}[31mb".into())];
        let s = describe_generic(&BINDING_PUT, &op_input);
        assert!(!s.target.contains('\u{1b}'), "{}", s.target);
        assert!(s.target.contains("\\u{001B}"), "{}", s.target);
    }

    #[test]
    fn userinfo_cannot_disguise_a_url_s_host() {
        let url = format!(
            "https://hooks.acme.example{}@evil.example/x",
            "z".repeat(190)
        );
        let c = changes(json!({ "base_url": url }));
        assert!(
            c.iter()
                .any(|l| l == "base_url host = evil.example (URL carries userinfo)"),
            "{c:?}"
        );
    }

    #[test]
    fn a_nested_body_is_flattened_to_its_leaves() {
        assert_eq!(changes(json!({"a": {"b": "c"}})), vec!["a.b = c"]);
    }

    #[test]
    fn query_parameters_are_shown_unless_the_target_names_them() {
        let mut i = input(Value::Null);
        i.query = vec![
            ("org".into(), "acme".into()),
            ("unbind_repos".into(), "true".into()),
        ];
        let c = describe_generic(&CONNECTION_DELETE, &i).changes;
        assert_eq!(c, vec!["?org = acme", "?unbind_repos = true"]);
        let c = describe_generic(&SECRET_DELETE, &i).changes;
        assert_eq!(c, vec!["?unbind_repos = true"], "org is a target source");
    }
}
