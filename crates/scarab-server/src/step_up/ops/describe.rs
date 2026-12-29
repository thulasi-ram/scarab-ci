//! What the confirmation page shows of a change: an operation's summary,
//! its body flattened to leaves, long values cut, invisible characters
//! escaped and redacted fields hidden.

use serde_json::Value;

use crate::base::text::is_invisible;
use crate::step_up::ops::{Op, OpInput, OpSummary};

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
/// (`grants carried to this version = forge_credentials`), what the install
/// gives (`grants given = registry_credential`, `cloud identity for registry
/// = ecr-push`), then the full hashes and the entries it accepts. The handler puts a `fetched at = main → 1a2b3c4` line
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
    if let Some(Value::Array(grants)) = input.body.pointer("/allow") {
        if !grants.is_empty() {
            let names: Vec<&str> = grants.iter().filter_map(Value::as_str).collect();
            changes.push(escape_invisible(&format!(
                "grants given = {}",
                names.join(", ")
            )));
        }
    }
    if let Some(Value::Object(chosen)) = input.body.pointer("/cloud_identities") {
        changes.extend(chosen.iter().map(|(entry, identity)| {
            escape_invisible(&format!(
                "cloud identity for {entry} = {}",
                identity.as_str().unwrap_or("none")
            ))
        }));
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

/// `library.trust`: the operation names the grant the source is trusted
/// with (flow audit 0.14.0 L42), forge credentials when the body names
/// none, as the handler reads it.
pub fn describe_library_trust(op: &Op, input: &OpInput) -> OpSummary {
    let generic = describe_generic(op, input);
    let operation = match input.body.get("grant").and_then(Value::as_str) {
        None | Some("forge_credentials") => "Trust a library source with forge credentials",
        Some("build_sandbox") => "Trust a library source for the build sandbox",
        Some("registry_credential") => "Trust a library source with the registry credential",
        Some(_) => return generic,
    };
    OpSummary {
        operation: operation.to_string(),
        ..generic
    }
}

/// `cloud_identity.create` and `.update`: first, in words, that a request to
/// make one usable before approval does so ([`before_approval_line`]), then
/// whether the request limits the identity to a library's Steps. A request
/// without that field says nothing of it; the handler refuses one that would
/// drop a limit. An update does not say whether the identity is usable before
/// approval, so the guard adds that line to one from the stored identity.
pub fn describe_cloud_identity(op: &Op, input: &OpInput) -> OpSummary {
    let mut summary = describe_generic(op, input);
    let mut lines = Vec::new();
    // Anything but `false`: the handler refuses what is no boolean.
    let marked = input.body.pointer("/usable_before_approval");
    if marked.is_some_and(|marked| *marked != Value::Bool(false)) {
        let field = |pointer| input.body.pointer(pointer).and_then(Value::as_str);
        lines.push(before_approval_line(
            field("/project"),
            field("/environment").unwrap_or("?"),
            &input.body,
        ));
    }
    match input.body.pointer("/only_library") {
        None => {}
        Some(Value::Null) => lines.push("given to = any step that asks for it".to_string()),
        Some(limit) => lines.push(escape_invisible(&format!(
            "given to = only steps of the library {}",
            limit.get("source").and_then(Value::as_str).unwrap_or("?")
        ))),
    }
    summary.changes.splice(0..0, lines);
    summary
}

/// What it means that a cloud identity is usable before approval, for the
/// person who confirms it: which Runs get it, of `project` or of any
/// repository, and for which of the targets `body` names, since the Pipeline
/// picks one.
pub(crate) fn before_approval_line(
    project: Option<&str>,
    environment: &str,
    body: &Value,
) -> String {
    let runs = project.map_or("any repository".to_string(), str::to_string);
    let targets: Vec<&str> = body
        .pointer("/targets")
        .and_then(Value::as_object)
        .map(|targets| targets.keys().map(String::as_str).collect())
        .unwrap_or_default();
    let given = match targets.as_slice() {
        [] => "it".to_string(),
        targets => format!("it, for any of its targets ({}),", targets.join(", ")),
    };
    escape_invisible(&format!(
        "approval = NOT needed: every run of {runs} that Environment {environment} allows gets \
         {given} before anyone approves"
    ))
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

/// `diagnosis.moves.repair`: the two connections and how many Projects move
/// in the target (`acme: github-install-1 → github-install-2, 2 Projects`),
/// then what the new connection is, then one line for each Project, numbered,
/// with its repository id. A Project the body does not name in full is shown
/// as the body has it; its Repair is refused.
pub fn describe_moves_repair(op: &Op, input: &OpInput) -> OpSummary {
    let generic = describe_generic(op, input);
    let (Some(org), Some(from), Some(to), Some(Value::Array(projects))) = (
        input.param("org"),
        input.body_str("/from_connection_id"),
        input.body_str("/to_connection_id"),
        input.body.pointer("/projects"),
    ) else {
        return generic;
    };
    let count = match projects.len() {
        1 => "1 Project".to_string(),
        n => format!("{n} Projects"),
    };
    let mut changes = vec![
        format!("bound through now = {}", long_value(&from)),
        format!("moves to = {}", long_value(&to)),
    ];
    for (key, pointer) in [
        ("account id", "/account_id"),
        ("new connection's GitHub App", "/to_github_app_id"),
        ("new connection's installation", "/to_installation_id"),
    ] {
        if let Some(value) = input.body_str(pointer) {
            changes.push(format!("{key} = {}", long_value(&value)));
        }
    }
    for (i, project) in projects.iter().enumerate() {
        let field = |name: &str| project.get(name).and_then(Value::as_str);
        let id = project.get("forge_repo_id").and_then(Value::as_u64);
        let n = i + 1;
        changes.push(match (field("owner"), field("name"), id) {
            (Some(owner), Some(name), Some(id)) => format!(
                "{n}. {}, repository id {id}",
                long_value(&format!("{owner}/{name}"))
            ),
            _ => format!("{n}. {}", long_value(&project.to_string())),
        });
    }
    OpSummary {
        operation: generic.operation,
        target: escape_invisible(&format!("{org}: {from} → {to}, {count}")),
        changes,
    }
}

/// The summary lines of URL `url` under `key`, as a request body's URL
/// field gets them: the URL in full, never cut, escaped, then a line with
/// its host (noting userinfo or an internationalized host). For a handler
/// that names a URL it read from its state, such as the base URL a change
/// replaces.
pub fn url_lines(key: &str, url: &str) -> Vec<String> {
    let mut out = Vec::new();
    leaf_lines(key, url, &mut out);
    out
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::step_up::ops::catalog::{
        BINDING_PUT, CLOUD_IDENTITY_CREATE, CONNECTION_DELETE, DIAGNOSIS_MOVES_REPAIR,
        LIBRARY_INSTALL, LIBRARY_TRUST, LIBRARY_UNYANK, RUN_READ, SECRET_DELETE, SECRET_MATCH,
        SECRET_PUT,
    };
    use crate::step_up::ops::tests::input;
    use crate::step_up::ops::OpInput;
    use serde_json::json;
    use serde_json::Value;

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

    /// Flow audit 0.14.0 L42: the passkey prompt names the grant asked
    /// for, not forge credentials for every trust.
    #[test]
    fn a_library_trust_names_its_grant() {
        let trust = |body: Value| {
            LIBRARY_TRUST
                .summary(&OpInput {
                    method: "POST".into(),
                    path: "/v1/orgs/acme/library-trust".into(),
                    params: vec![("org".into(), "acme".into())],
                    query: vec![],
                    body,
                })
                .operation
        };
        let source = "github.com/acme/libs//build.yaml";
        assert_eq!(
            trust(json!({ "source": source })),
            "Trust a library source with forge credentials"
        );
        assert_eq!(
            trust(json!({ "source": source, "grant": "build_sandbox" })),
            "Trust a library source for the build sandbox"
        );
        assert_eq!(
            trust(json!({ "source": source, "grant": "registry_credential" })),
            "Trust a library source with the registry credential"
        );
    }

    /// ADR 0107. Kills: a passkey prompt that leaves out that nobody has to
    /// approve, above all when the body has no `only_library`; or for which
    /// repositories and targets that is.
    #[test]
    fn a_cloud_identity_usable_before_approval_says_so_first() {
        let first = |body: Value| {
            let summary = CLOUD_IDENTITY_CREATE.summary(&OpInput {
                method: "POST".into(),
                path: "/v1/orgs/acme/cloud-identities".into(),
                params: vec![("org".into(), "acme".into())],
                query: vec![],
                body,
            });
            summary.changes[0].clone()
        };
        let plan = json!({
            "name": "aws-plan", "form": "token", "environment": "production",
            "usable_before_approval": true
        });
        assert_eq!(
            first(plan.clone()),
            "approval = NOT needed: every run of any repository that Environment production \
             allows gets it before anyone approves"
        );
        let mut infra = plan.clone();
        infra["project"] = json!("infra");
        infra["targets"] = json!({ "data": { "audience": "d" }, "web": { "audience": "w" } });
        infra["only_library"] = Value::Null;
        assert_eq!(
            first(infra),
            "approval = NOT needed: every run of infra that Environment production allows gets \
             it, for any of its targets (data, web), before anyone approves"
        );
        let mut unmarked = plan;
        unmarked["usable_before_approval"] = json!(false);
        assert!(!first(unmarked).starts_with("approval"));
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

    /// Every Project a passkey moves is a line of the summary, however many
    /// there are: the generic summary would cut the list to its two ends.
    #[test]
    fn a_move_of_many_projects_names_each_one() {
        let projects: Vec<Value> = (1..=100)
            .map(|n| {
                json!({
                    "diagnosis_id": format!("dg_{n}"), "owner": "acme",
                    "name": format!("app-{n}"), "forge_repo_id": 1000 + n,
                })
            })
            .collect();
        let mut i = input(json!({
            "from_connection_id": "github-install-1",
            "to_connection_id": "github-install-2",
            "account_id": 7,
            "to_installation_id": 2,
            "to_github_app_id": 42,
            "projects": projects,
        }));
        i.params = vec![("org".into(), "acme".into())];
        let s = DIAGNOSIS_MOVES_REPAIR.summary(&i);
        assert_eq!(
            s.target,
            "acme: github-install-1 → github-install-2, 100 Projects"
        );
        assert_eq!(
            s.changes[..5],
            [
                "bound through now = github-install-1",
                "moves to = github-install-2",
                "account id = 7",
                "new connection's GitHub App = 42",
                "new connection's installation = 2",
            ]
        );
        assert_eq!(s.changes.len(), 105);
        assert_eq!(s.changes[5], "1. acme/app-1, repository id 1001");
        assert_eq!(s.changes[104], "100. acme/app-100, repository id 1100");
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
