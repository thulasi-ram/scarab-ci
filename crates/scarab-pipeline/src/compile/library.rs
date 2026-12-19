//! Parsing what an `invoke:` calls (a repository file, an installed library or
//! a plugin gate) and the path a repository library resolves to.

use crate::ir::library_name_error;
use crate::step::StepSpec;

/// What an `invoke:` names (ADR-0076 §1), parsed from its prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InvokeTarget {
    /// `file:<path>`: a library file in the repository, by its normalized
    /// repo-relative path.
    File(String),
    /// `lib:<name>`: a library installed in the caller's org.
    Lib(String),
    /// `plugin:<installation>/<gate>`: a gate a plugin resolves. Parsed, and
    /// refused until plugin gates exist (ADR-0076 §7).
    Plugin(String),
}

impl InvokeTarget {
    /// The target as an author writes it, for diagnostics and cycle paths.
    pub(crate) fn written(&self) -> String {
        match self {
            InvokeTarget::File(p) => format!("file:{p}"),
            InvokeTarget::Lib(n) => format!("lib:{n}"),
            InvokeTarget::Plugin(n) => format!("plugin:{n}"),
        }
    }
}

/// Whether `raw` is an `invoke: plugin:…` target, which inlines one gate node
/// with the invoke step's own id.
pub(crate) fn is_plugin_invoke(raw: &str) -> bool {
    matches!(parse_invoke_target(raw), Ok(InvokeTarget::Plugin(_)))
}

/// Whether `step` is a node at its own level, read as a Step by its id: a
/// Step that invokes nothing, or a plugin gate. A library invoke is read
/// through the outputs it exposes instead.
pub(crate) fn is_own_node(step: &StepSpec) -> bool {
    step.invoke
        .as_ref()
        .is_none_or(|i| i.target().is_some_and(is_plugin_invoke))
}

/// Parse an `invoke:` value into its [`InvokeTarget`] (ADR-0076 §1). Every
/// target has a prefix: a bare path is an error that names `file:`, an
/// unknown prefix is an error, and `url:` is reserved and refused (remote
/// `invoke` stays refused, ADR-0038).
pub(crate) fn parse_invoke_target(raw: &str) -> Result<InvokeTarget, String> {
    let text = raw.trim();
    // A prefix is the word before the first `:`. Anything else (`./x.yaml`,
    // `.scarab/lib/x.yaml`) is a bare path.
    let prefixed = text
        .split_once(':')
        .filter(|(p, _)| !p.is_empty() && p.bytes().all(|b| b.is_ascii_alphabetic()));
    if let Some((prefix, rest)) = prefixed {
        // Prefixes are lowercase: `LIB:` and `File:` are unknown, not paths.
        if prefix.bytes().any(|b| b.is_ascii_uppercase()) {
            return Err(format!(
                "`invoke: {text}` has an unknown prefix `{prefix}:`; use `file:`, `lib:` or \
                 `plugin:` (prefixes are lowercase)"
            ));
        }
        // No space between the prefix and the target, for every prefix.
        if rest.starts_with(char::is_whitespace) {
            return Err(format!(
                "`invoke: {text}` has a space after `{prefix}:`; write the target right after \
                 the prefix"
            ));
        }
    }
    let Some((prefix, rest)) = prefixed else {
        return Err(if resolve_lib_path(text).is_ok() {
            format!("`invoke: {text}` needs a prefix: write `invoke: file:{text}`")
        } else {
            format!(
                "`invoke: {text}` needs a prefix: `file:<path>`, `lib:<name>` or \
                 `plugin:<installation>/<gate>`"
            )
        });
    };
    match prefix {
        "file" => resolve_lib_path(rest).map(InvokeTarget::File),
        "lib" => match library_name_error(rest) {
            None => Ok(InvokeTarget::Lib(rest.to_string())),
            Some(why) => Err(format!("`invoke: lib:{rest}` must be `lib:<name>`: {why}")),
        },
        "plugin" => {
            two_segment_name(rest, "plugin", "<installation>/<gate>").map(InvokeTarget::Plugin)
        }
        "url" => Err(format!(
            "`invoke: {text}`: `url:` is reserved and Scarab does not invoke from a URL \
             (ADR-0038); copy the file into the repository and use `file:`, or have an org \
             admin install it and use `lib:`"
        )),
        other => Err(format!(
            "`invoke: {text}` has an unknown prefix `{other}:`; use `file:`, `lib:` or `plugin:`"
        )),
    }
}

/// Check a `<a>/<b>` target name: one `/`, each segment non-empty, made of
/// `[A-Za-z0-9._-]`, and not starting with `.` or `-`.
fn two_segment_name(rest: &str, prefix: &str, shape: &str) -> Result<String, String> {
    let segment_ok = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['.', '-'])
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    };
    match rest.split_once('/') {
        Some((a, b)) if segment_ok(a) && segment_ok(b) => Ok(rest.to_string()),
        _ => Err(format!(
            "`invoke: {prefix}:{rest}` must be `{prefix}:{shape}`: two names made of letters, \
             digits, `.`, `_` and `-`, joined by one `/`, neither starting with `.` or `-`"
        )),
    }
}

/// Normalize and safety-check the repo-relative path of an `invoke: file:`
/// target (ADR-0038), returning the canonical key used to look its source up
/// in [`Libraries::files`].
///
/// The path must be repo-relative and resolve inside the repo tree. Absolute
/// paths, `..` traversal, and cross-repo / remote references are rejected —
/// a library from elsewhere is installed in the org and invoked as `lib:`. A single leading
/// `./` is accepted and stripped.
fn resolve_lib_path(raw: &str) -> Result<String, String> {
    let path = raw.trim();
    if path.is_empty() {
        return Err("`invoke` path must not be empty".to_string());
    }
    // Cross-repo / remote forms (`scheme://…`, `github.com/org/repo//lib@sha`).
    if path.contains("://") || path.contains('@') {
        return Err(format!(
            "invoke path `{raw}` looks like a cross-repo/remote reference — `invoke` is local-only; use `lib:<name>` for a library installed in your org"
        ));
    }
    if path.starts_with('/') {
        return Err(format!(
            "invoke path `{raw}` must be repo-relative (no leading `/`)"
        ));
    }
    if path.contains('\\') {
        return Err(format!("invoke path `{raw}` must use `/` path separators"));
    }
    let path = path.strip_prefix("./").unwrap_or(path);
    let mut components: Vec<&str> = Vec::new();
    for comp in path.split('/') {
        match comp {
            "" => return Err(format!("invoke path `{raw}` has an empty path segment")),
            "." => {
                return Err(format!(
                    "invoke path `{raw}` must be a plain repo-relative path (no `.` segments)"
                ))
            }
            ".." => {
                return Err(format!(
                    "invoke path `{raw}` must not escape the repo tree with `..`"
                ))
            }
            c => components.push(c),
        }
    }
    Ok(components.join("/"))
}
