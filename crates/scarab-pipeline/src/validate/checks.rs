//! Checks of single step blocks: cache, secrets, results and the reads of
//! other steps' outputs.

use crate::cel;
use crate::cel::list_forms::{self, Compared, Coordinate, MAX_FILTER_LEG_CHECKS};
use crate::ir::{scarab_sets_env, PipelineIr, RETIRED_DEPLOYMENTS};
use crate::scope::{reads_run_inputs, BoundValue, OutputSource, Scope, ScopeInputs};
use crate::step::{
    is_check_lane_name, is_cloud_identity_name, is_env_var_name, is_secret_file_name, CacheSpec,
    ExitCodes, IdentityRef, StepSpec, CHECK_LANE_NAME_MAX, MAX_ALLOWED_EXIT_CODE,
    MAX_ANY_EXIT_CODE, MAX_CHECK_LANES, MAX_CLOUD_IDENTITY_NAME_CHARS, MAX_STEP_IDENTITIES,
    RESERVED_SECRET_FILES, SECRETS_DIR,
};
use std::collections::{BTreeMap, BTreeSet};

/// `id` split at its last `/` outside a matrix leg's `[…]`: an inlined
/// Step's invoke prefix and its own id (`app/build[arch=linux/amd64]` is
/// `app` and `build[arch=linux/amd64]`). `None` when there is no such `/`.
pub(crate) fn split_invoke_prefix(id: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    let mut at = None;
    for (i, c) in id.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            '/' if depth == 0 => at = Some(i),
            _ => {}
        }
    }
    at.map(|i| (&id[..i], &id[i + 1..]))
}

/// Check a Step's `allow_failure`: at least one exit code, each
/// from 1 to [`MAX_ALLOWED_EXIT_CODE`]; not on a gate, which has no exit
/// code, nor on a `deploy: true` Step, whose failure must not post green;
/// and `when` only on a matrix Step. Run before the matrix expands (an
/// instance keeps no `when`, and may keep no `allow_failure` at all) and
/// again on the compiled Step.
pub(crate) fn validate_allow_failure(step: &StepSpec, diagnostics: &mut Vec<String>) {
    let Some(allow) = &step.allow_failure else {
        return;
    };
    let at = format!("step `{}`: `allow_failure`", step.id);
    if let ExitCodes::Codes(codes) = &allow.exit_codes {
        if codes.is_empty() {
            diagnostics.push(format!(
                "{at}: `exit_codes` lists no code; list the codes to allow, or write `any` for \
                 1 to {MAX_ANY_EXIT_CODE}"
            ));
        }
        for &code in codes {
            if code == 0 {
                diagnostics.push(format!(
                    "{at}: exit code 0 cannot be listed; a Step that exits 0 succeeded"
                ));
            } else if code < 0 {
                diagnostics.push(format!(
                    "{at}: exit code {code} cannot be listed; an exit code is 1 to 255"
                ));
            } else if code > MAX_ALLOWED_EXIT_CODE {
                diagnostics.push(format!(
                    "{at}: exit code {code} cannot be listed; a code of 128 or more means a \
                     signal killed the process (137 is a SIGKILL, 139 a segfault), which is a \
                     crash, not the Step's verdict"
                ));
            }
        }
    }
    if step.is_gate() {
        diagnostics.push(format!(
            "{at}: a gate cannot allow its failure; it has no exit code, and a failed gate \
             fails the Run"
        ));
    }
    if step.deploy {
        diagnostics.push(format!(
            "{at}: a `deploy: true` Step cannot allow its failure; a failed deploy must not \
             leave the Run green"
        ));
    }
    if allow.when.is_some() && step.matrix.is_none() {
        diagnostics.push(format!(
            "{at}: `when` chooses which instances of a matrix Step allow their failure, and \
             this Step has no `matrix`"
        ));
    }
}

/// Check a Step's `check_lane`: a name [`is_check_lane_name`] takes, not the
/// reserved word `default`; and not on a gate or a `deploy: true` Step,
/// whose failure always fails the Run. Run before the matrix expands and
/// again on the compiled Step.
pub(crate) fn validate_check_lane(step: &StepSpec, diagnostics: &mut Vec<String>) {
    let Some(lane) = &step.check_lane else {
        return;
    };
    let at = format!("step `{}`: `check_lane`", step.id);
    if lane == "default" {
        diagnostics.push(format!(
            "{at}: `default` is not a name to write; a Step without `check_lane` counts toward \
             the default lane, the Run's own status"
        ));
    } else if !is_check_lane_name(lane) {
        diagnostics.push(format!(
            "{at}: `{}` is not a lane name; write 1 to {CHECK_LANE_NAME_MAX} lowercase letters, \
             digits, `-` or `_`, starting with a letter or a digit",
            crate::cel::shown(lane)
        ));
    }
    if step.is_gate() {
        diagnostics.push(format!(
            "{at}: a gate cannot count toward another lane; a failed gate fails the Run"
        ));
    }
    if step.deploy {
        diagnostics.push(format!(
            "{at}: a `deploy: true` Step cannot count toward another lane; a failed deploy must \
             not leave the Run green"
        ));
    }
}

/// Check that no `deploy: true` Step needs a Step of a Check lane directly:
/// a failure in a lane meets the need, so the deploy would run after it. A
/// need on an `invoke:` is one on the library's Steps by now. A matrix's
/// instances get one answer, under the id written.
pub(crate) fn validate_deploy_needs_no_lane(steps: &[StepSpec], diagnostics: &mut Vec<String>) {
    let written = |id: &str| id.split('[').next().unwrap_or(id).to_string();
    let lanes: BTreeMap<&str, &str> = steps
        .iter()
        .filter_map(|s| Some((s.id.as_str(), s.check_lane.as_deref()?)))
        .collect();
    let mut told = BTreeSet::new();
    for step in steps.iter().filter(|s| s.deploy) {
        for need in &step.needs.0 {
            let Some(lane) = lanes.get(need.as_str()) else {
                continue;
            };
            let (step, need) = (written(&step.id), written(need));
            if told.insert((step.clone(), need.clone())) {
                diagnostics.push(format!(
                    "step `{step}`: a `deploy: true` Step cannot need `{need}`, which counts \
                     toward the check lane `{lane}`: the deploy would run after `{need}` failed. \
                     Take `check_lane` off `{need}`, or `{need}` out of the deploy's `needs`"
                ));
            }
        }
    }
}

/// Check that a Pipeline's Steps, its libraries' included, name at most
/// [`MAX_CHECK_LANES`] Check lanes.
pub(crate) fn validate_check_lane_count(steps: &[StepSpec], diagnostics: &mut Vec<String>) {
    let lanes: BTreeSet<&str> = steps
        .iter()
        .filter_map(|s| s.check_lane.as_deref())
        .collect();
    if lanes.len() > MAX_CHECK_LANES {
        diagnostics.push(format!(
            "the pipeline's Steps, its libraries' included, name {} check lanes; the limit is \
             {MAX_CHECK_LANES}, because each is its own commit status",
            lanes.len()
        ));
    }
}

/// Validate one step's [`CacheSpec`] (ADR-0065 s1). All diagnostics are
/// author-fixable submit-time errors; nothing here is enforced at runtime
/// except the fetcher's source-wins backstop (which this validation exists to
/// make unreachable).
pub(crate) fn validate_cache(
    step_id: &str,
    cache: &CacheSpec,
    outputs: Option<&[String]>,
    diagnostics: &mut Vec<String>,
) {
    if cache.dirs.is_empty() {
        diagnostics.push(format!(
            "step `{step_id}`: `cache.dirs` must list at least one directory"
        ));
    }
    if cache.key.is_empty() {
        diagnostics.push(format!(
            "step `{step_id}`: `cache.key` must list at least one key file \
             (typically a lockfile) — a keyless cache would never invalidate"
        ));
    }
    for dir in &cache.dirs {
        let d = dir.trim_end_matches('/');
        // `=` and `,` are the separators of the `SCARAB_CACHE_ROOTS`
        // `dir=root,dir=root` env the fetcher parses; a dir name carrying
        // either would be unparseable on the other side.
        if d.contains('=') || d.contains(',') {
            diagnostics.push(format!(
                "step `{step_id}`: cache dir `{dir}` must not contain `=` or `,`"
            ));
            continue;
        }
        if d.is_empty() || dir.starts_with('/') {
            diagnostics.push(format!(
                "step `{step_id}`: cache dir `{dir}` must be workspace-relative \
                 (no leading `/`, non-empty)"
            ));
            continue;
        }
        // `.` would make the whole workspace a cache dir (clobbering the
        // clone, which lands at the workspace root); `..` escapes it; `.git*`
        // components would clobber source control state on restore.
        if d.split('/')
            .any(|c| c.is_empty() || c == "." || c == ".." || c.starts_with(".git"))
        {
            diagnostics.push(format!(
                "step `{step_id}`: cache dir `{dir}` must not contain empty, \
                 `.`, `..`, or `.git*` path components"
            ));
        }
    }
    // Mutual prefix-overlap among cache dirs: restoring `a` and `a/b`
    // double-writes the same tree region in an order nothing defines.
    for (i, a) in cache.dirs.iter().enumerate() {
        for b in cache.dirs.iter().skip(i + 1) {
            if paths_overlap(a, b) {
                diagnostics.push(format!(
                    "step `{step_id}`: cache dirs `{a}` and `{b}` overlap — \
                     one contains the other"
                ));
            }
        }
    }
    // outputs ∩ cache.dirs (binding amendment #4): a path that is both
    // published downstream and cache-labelled scratch is a self-contradictory
    // label plan; refuse it at submit rather than resolving it silently.
    if let Some(outputs) = outputs {
        for out in outputs {
            for dir in &cache.dirs {
                if paths_overlap(out, dir) {
                    diagnostics.push(format!(
                        "step `{step_id}`: output `{out}` overlaps cache dir \
                         `{dir}` — a cached directory is scratch and cannot \
                         also be published (drop it from `outputs:` or from \
                         `cache.dirs`)"
                    ));
                }
            }
        }
    }
    for path in &cache.key {
        if path.is_empty() || path.starts_with('/') || path.split('/').any(|c| c == "..") {
            diagnostics.push(format!(
                "step `{step_id}`: cache key file `{path}` must be \
                 workspace-relative (no leading `/`, no `..`)"
            ));
        }
    }
}

/// Do two workspace-relative paths name overlapping tree regions? True when
/// one's components are a prefix of the other's, where a component containing
/// `*` (outputs may be globs) conservatively matches anything. Empty and `.`
/// components are dropped first, as the drain's prune drops them, so
/// `./notes` and `notes//` are the same region as `notes`.
pub(crate) fn paths_overlap(a: &str, b: &str) -> bool {
    let components = |p: &'_ str| -> Vec<String> {
        p.split('/')
            .filter(|c| !c.is_empty() && *c != ".")
            .map(str::to_string)
            .collect()
    };
    let (ac, bc) = (components(a), components(b));
    ac.iter()
        .zip(bc.iter())
        .all(|(x, y)| x == y || x.contains('*') || y.contains('*'))
}

/// A Step's `secrets:` (ADR-0014): each name is a file in [`SECRETS_DIR`],
/// so it must be a valid file name and Secret key, must not be one Scarab
/// writes there itself, and is listed once. An `env: true` entry must also
/// be an environment variable name that neither Scarab nor the Step's own
/// `env:` sets. Stored secrets and secret inputs (ADR 0108) share the
/// directory, so they share the names.
pub(crate) fn validate_secrets(step: &StepSpec, diagnostics: &mut Vec<String>) {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let stored = step.secrets.iter().map(|s| (s.name.as_str(), s.env));
    let typed = step.secret_inputs.iter().map(|s| (s.name.as_str(), s.env));
    for (name, env) in stored.chain(typed) {
        if !seen.insert(name) {
            diagnostics.push(format!(
                "step `{}`: secret `{name}` is listed more than once",
                step.id
            ));
            continue;
        }
        if !is_secret_file_name(name) {
            diagnostics.push(format!(
                "step `{}`: secret `{name}` cannot be a file name: a secret is mounted as \
                 {SECRETS_DIR}/<name>, so its name uses letters, digits, `-`, `_` and `.`, \
                 does not start with `.`, and is at most 253 characters",
                step.id
            ));
            continue;
        }
        if RESERVED_SECRET_FILES.contains(&name) {
            diagnostics.push(format!(
                "step `{}`: secret `{name}` would replace {SECRETS_DIR}/{name}, which Scarab \
                 writes for the step's forge credential; rename the secret",
                step.id
            ));
            continue;
        }
        if !env {
            continue;
        }
        if !is_env_var_name(name) {
            diagnostics.push(format!(
                "step `{}`: secret `{name}` has `env: true`, but `{name}` is not an \
                 environment variable name (letters, digits and `_`, not starting with a \
                 digit); read it from {SECRETS_DIR}/{name} instead",
                step.id
            ));
        } else if scarab_sets_env(name) {
            diagnostics.push(format!(
                "step `{}`: secret `{name}` has `env: true`, but Scarab sets `{name}` itself",
                step.id
            ));
        } else if step.env.iter().any(|(k, _)| k == name) {
            diagnostics.push(format!(
                "step `{}`: secret `{name}` has `env: true`, and `env:` also sets `{name}`; \
                 keep one",
                step.id
            ));
        }
    }
}

/// A Step's `identities:` (ADR-0090): only on a Step that runs an image; on
/// a library Step only the ones the org chose for the entries of its
/// library's list (ADR 0099 §5), which the compiler wrote; at most [`MAX_STEP_IDENTITIES`], each a cloud identity name
/// ([`is_cloud_identity_name`]) listed once. A Run with no Environment may
/// ask for identities, so `environment:` is not required.
pub(crate) fn validate_identities(step: &StepSpec, diagnostics: &mut Vec<String>) {
    if step.identities.is_empty() {
        return;
    }
    if step.is_gate() {
        diagnostics.push(format!(
            "step `{}`: `identities` is only valid on a step that runs an image (not a gate)",
            step.id
        ));
    }
    if let Some(link) = step.origin.last() {
        let chosen = |i: &IdentityRef| {
            step.library_requests
                .iter()
                .any(|r| r.given && r.identity.as_ref() == Some(&i.name))
        };
        if !step.identities.iter().all(chosen) {
            diagnostics.push(format!(
                "step `{}`: library `{}` names a cloud identity the org did not choose for it",
                step.id, link.name
            ));
        }
    }
    if let Some(i) = step.identities.iter().find(|i| i.only_if.is_some()) {
        diagnostics.push(format!(
            "step `{}`: cloud identity `{}` has an `if`, which only a library's step may have; \
             use `when:` on the step",
            step.id,
            i.name.escape_debug()
        ));
    }
    if step.identities.len() > MAX_STEP_IDENTITIES {
        diagnostics.push(format!(
            "step `{}`: `identities` lists {} names; a step may ask for at most \
             {MAX_STEP_IDENTITIES}",
            step.id,
            step.identities.len()
        ));
    }
    // A library's two entries can stand for one identity with two targets: Run
    // creation refuses that once each entry's `if` is decided, naming both.
    let from_library = !step.origin.is_empty();
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for name in step.identities.iter().map(|i| &i.name) {
        if !is_cloud_identity_name(name) {
            diagnostics.push(format!(
                "step `{}`: cloud identity name `{}` must be 1-{MAX_CLOUD_IDENTITY_NAME_CHARS} \
                 characters of `a-z`, `0-9` and `-`, starting with a letter or digit",
                step.id,
                name.escape_debug()
            ));
        } else if !seen.insert(name.as_str()) && !from_library {
            diagnostics.push(format!(
                "step `{}`: cloud identity `{name}` is listed more than once; a step gets it \
                 once, for one target",
                step.id
            ));
        }
    }
}

/// Whether `text` reads the shell variable `name` as `$name` or `${name…`.
pub(crate) fn mentions_shell_var(text: &str, name: &str) -> bool {
    let is_ident = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let bytes = text.as_bytes();
    let mut from = 0;
    while let Some(at) = text[from..].find('$') {
        let mut i = from + at + 1;
        if bytes.get(i) == Some(&b'{') {
            i += 1;
        }
        let end = i + name.len();
        if text.get(i..end) == Some(name) && !bytes.get(end).copied().is_some_and(is_ident) {
            return true;
        }
        from = from + at + 1;
    }
    false
}

/// Each Step whose `command` reads `$NAME` or `${NAME}` for a secret it
/// lists without `env: true` (ADR-0014): that secret is a file only, so the
/// variable is empty when the Step runs. A warning, not an error: the text
/// may be a different variable of the same name that the Step sets itself.
pub fn secret_env_warnings(ir: &PipelineIr) -> Vec<String> {
    let mut out = Vec::new();
    for step in &ir.steps {
        let stored = step.secrets.iter().map(|s| (s.name.as_str(), s.env, None));
        let typed = step
            .secret_inputs
            .iter()
            .map(|s| (s.name.as_str(), s.env, Some(s.input.as_str())));
        for (name, _, input) in stored.chain(typed).filter(|(_, env, _)| !env) {
            if !is_env_var_name(name) {
                continue;
            }
            let Some(at) = step
                .command
                .iter()
                .position(|c| mentions_shell_var(c, name))
            else {
                continue;
            };
            let entry = match input {
                None => format!("name: {name}"),
                Some(input) if input == name => format!("input: {input}"),
                Some(input) => format!("input: {input}, name: {name}"),
            };
            // A library's Step names its library's input, not the Run's.
            let fix = if input.is_some() && !reads_run_inputs(step.scope.as_ref()) {
                "add `env: true` to its entry in the library".to_string()
            } else {
                format!("list the secret as `{{ {entry}, env: true }}`")
            };
            out.push(format!(
                "step `{}`: `command[{at}]` reads `${name}`, but secret `{name}` is a file, not \
                 an environment variable; read {SECRETS_DIR}/{name}, or {fix}",
                step.id
            ));
        }
    }
    out
}

/// A Step's declared `results:` (ADR-0070 §7, kept by ADR-0074 §3), checked
/// at pipeline check:
///
/// - result names are non-empty, unique, and a plain file stem (no `/`, no
///   whitespace): each is `/scarab/results/<name>.json`;
/// - a gate writes no results;
/// - the fields ADR-0074 removed (`deployment_requests`, a gate's
///   `deployment:` reference) are refused with [`RETIRED_DEPLOYMENTS`].
pub(crate) fn validate_results(step: &StepSpec, diagnostics: &mut Vec<String>) {
    let mut declared = BTreeSet::new();
    for name in &step.results {
        if name.trim().is_empty() || name.contains('/') || name.chars().any(char::is_whitespace) {
            diagnostics.push(format!(
                "step `{}`: result name `{name}` must be a non-empty file stem (no `/`, no \
                 whitespace) — it is `/scarab/results/<name>.json`",
                step.id
            ));
        }
        if !declared.insert(name.as_str()) {
            diagnostics.push(format!(
                "step `{}`: result `{name}` is declared twice",
                step.id
            ));
        }
    }
    if step.is_gate() && !step.results.is_empty() {
        diagnostics.push(format!(
            "step `{}`: a gate step launches nothing — it must not declare `results`",
            step.id
        ));
    }
    if step.deployment_requests.is_some() {
        diagnostics.push(format!(
            "step `{}`: `deployment_requests`: {RETIRED_DEPLOYMENTS}",
            step.id
        ));
    }
    // `gate: deployment` reports once, from the gate-kind check; a stray
    // `deployment:` on any other step reports here.
    if step.deployment.is_some() && step.gate_kind() != Some("deployment") {
        diagnostics.push(format!(
            "step `{}`: `deployment`: {RETIRED_DEPLOYMENTS}",
            step.id
        ));
    }
}

/// One template a compiled Step renders when it launches, or one condition
/// it decides when it is reached (a gate's `approve_when`, ADR-0091 §2; a
/// `skip_when`, ADR-0094): the same names, read the same way.
pub(crate) struct Template<'a> {
    /// The Step a message names: the Step itself, or for a caller's `with:`
    /// template the invoke Step that wrote it.
    pub(crate) by: &'a str,
    /// Where it was written: `image`, `command[0]`, `env[0][1]`, `with.<name>`,
    /// `gate.approve_when`, `skip_when`.
    pub(crate) field: String,
    pub(crate) text: &'a str,
    /// The scope its names resolve in; `None` for a Step written in the
    /// Pipeline file with no scope.
    pub(crate) scope: Option<&'a Scope>,
    /// `text` is one CEL expression, not text with `${{ … }}` in it.
    pub(crate) bare: bool,
}

impl<'a> Template<'a> {
    /// The CEL expressions it evaluates: each `${{ … }}` of a template, or
    /// the whole of a condition.
    pub(crate) fn exprs(&self) -> Vec<&'a str> {
        if self.bare {
            return vec![self.text.trim()];
        }
        let text = self.text;
        cel::scan_interpolations(text)
            .0
            .into_iter()
            .map(|i| text[i.inner].trim())
            .collect()
    }
}

/// The templates written on `t` itself: its image, command, env and
/// `with:` values, a `manual` gate's `approve_when` and its `skip_when`, in
/// its own scope.
pub(crate) fn own_templates(t: &StepSpec) -> Vec<Template<'_>> {
    let own = |field: String, text| Template {
        by: t.id.as_str(),
        field,
        text,
        scope: t.scope.as_ref(),
        bare: false,
    };
    let mut out = vec![own("image".to_string(), t.image.as_str())];
    out.extend(
        t.command
            .iter()
            .enumerate()
            .map(|(i, c)| own(format!("command[{i}]"), c.as_str())),
    );
    out.extend(
        t.env
            .iter()
            .enumerate()
            .map(|(i, (_, v))| own(format!("env[{i}][1]"), v.as_str())),
    );
    out.extend(
        t.with
            .iter()
            .map(|(k, v)| own(format!("with.{k}"), v.as_str())),
    );
    // On any other kind it is refused (`validate_approve_when`), not read.
    if let Some(expr) = crate::validate::approve_when::condition_of(t) {
        out.push(Template {
            bare: true,
            ..own("gate.approve_when".to_string(), expr)
        });
    }
    // A plugin gate's `skip_when` was written on its invoke Step, and reads
    // that Step's scope. A compiled Pipeline holds no `skip_scope`.
    if let Some(expr) = &t.skip_when {
        out.push(Template {
            bare: true,
            scope: crate::skip_when_scope(None, t.scope.as_ref(), t.plugin_gate.is_some()),
            ..own("skip_when".to_string(), expr)
        });
    }
    out
}

/// The templates `t` renders when it launches: its own ([`own_templates`]),
/// and each caller's `with:` template bound in its scope chain, in the
/// caller's scope, named by the invoke Step that wrote it.
pub(crate) fn templates_of(t: &StepSpec) -> Vec<Template<'_>> {
    let mut out = own_templates(t);
    // Scope `hop` is that of the Steps the invoke `hop` levels out inlines;
    // its bindings were written on that invoke Step, in scope `hop + 1`. A
    // plugin gate is its own invoke Step.
    let mut invoke = match &t.plugin_gate {
        Some(_) => Some(t.id.as_str()),
        None => split_invoke_prefix(&t.id).map(|(p, _)| p),
    };
    for s in t.scope.iter().flat_map(Scope::chain) {
        let (ScopeInputs::Bound(bindings), Some(caller)) = (&s.inputs, s.caller.as_deref()) else {
            continue;
        };
        let by = invoke.unwrap_or(t.id.as_str());
        for (name, b) in bindings {
            if let BoundValue::Template(text) = &b.value {
                out.push(Template {
                    by,
                    field: format!("with.{name}"),
                    text,
                    scope: Some(caller),
                    bare: false,
                });
            }
        }
        invoke = invoke.and_then(|i| split_invoke_prefix(i).map(|(p, _)| p));
    }
    out
}

/// The Results each compiled Step declares, by id: its `results:`, or a
/// plugin gate's declared outputs (ADR-0076 §7), even when it declares
/// none. A Step that declares nothing is absent: it keeps the open ADR-0041
/// map, any name it publishes.
pub(crate) fn declared_results(ir: &PipelineIr) -> BTreeMap<&str, Vec<String>> {
    ir.steps
        .iter()
        .filter_map(|s| match &s.plugin_gate {
            Some(g) => Some((
                s.id.as_str(),
                g.outputs.iter().map(|o| o.name.clone()).collect(),
            )),
            None => (!s.results.is_empty()).then(|| (s.id.as_str(), s.results.clone())),
        })
        .collect()
}

/// Every `${{ outputs.<step>.<name> }}` read names a Step among the
/// reader's own `needs` (the only results a Step reads at launch, git-bug
/// 4c2d1f6), and a read of a Step that declares `results:` must name a
/// declared result (ADR-0070 §7, kept by ADR-0074 §3), so a typo fails the
/// Pipeline check instead of the reading Step at launch. A Step that
/// declares nothing keeps the open ADR-0041 map: any name it publishes. A read names a Step through the reader's scope (ADR-0076): a
/// library Step's `outputs.b` is its own library's `b`, never a Step of the
/// same name elsewhere.
pub(crate) fn validate_output_reads(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let declared = declared_results(ir);
    // The leg evaluations the filters of this Pipeline may make.
    let mut filter_budget = MAX_FILTER_LEG_CHECKS;
    // A `with:` template already checked, by the invoke Step that wrote it:
    // every Step a library inlines carries its invocation's bindings.
    let mut seen: BTreeSet<(&str, String, &str)> = BTreeSet::new();
    for t in &ir.steps {
        let written = templates_of(t)
            .into_iter()
            .filter(|w| seen.insert((w.by, w.field.clone(), w.text)))
            .map(|w| (w.exprs(), w.scope, w.by));
        for (exprs, scope, reader) in written {
            let view = scope.map(|s| &s.outputs);
            // A Step's own scope whose `inputs` are the Run's (a Step of the
            // Pipeline file) reads a name it has no view of as a Step id, as
            // a Step with no scope does. A caller's view names every Step
            // its `with:` reads, and a name it left out was reported then.
            let by_id = scope.is_none_or(|s| {
                s.inputs == ScopeInputs::Run && t.scope.as_ref().is_some_and(|o| std::ptr::eq(o, s))
            });
            for expr in exprs {
                let Ok(reads) = cel::reads(expr) else {
                    continue;
                };
                if let Some(scope) = scope {
                    loop_read_problems(expr, scope, &declared, reader, diagnostics);
                    outside_comparison_problems(expr, scope, reader, diagnostics);
                    // A library's legs depend on its caller's `with:`: only
                    // the Pipeline file's are known for every Run.
                    if scope.inputs == ScopeInputs::Run {
                        coordinate_problems(expr, scope, reader, &mut filter_budget, diagnostics);
                    }
                }
                for r in reads.into_iter().filter(|r| r.var == "outputs") {
                    // A read with a computed name is checked where it is
                    // decided (`validate_declared_reads`).
                    let Some(name) = r.first else {
                        continue;
                    };
                    let field = r.second;
                    let read = match &field {
                        Some(f) => format!("outputs.{name}.{f}"),
                        None => format!("outputs.{name}"),
                    };
                    let source = view.and_then(|v| v.get(&name));
                    let step = match source {
                        None if !by_id => continue,
                        None => {
                            // Ids as written: the read must name a Step of
                            // this Pipeline among the reader's own `needs`,
                            // the only results a Step can read at launch
                            // (git-bug 4c2d1f6). A matrixed Step is named by
                            // its authored id; its instances are `id[…]`.
                            let is = |id: &str| {
                                id == name
                                    || id
                                        .strip_prefix(name.as_str())
                                        .is_some_and(|r| r.starts_with('['))
                            };
                            if !ir.steps.iter().any(|s| is(&s.id)) {
                                diagnostics.push(format!(
                                    "step `{reader}`: reads `{read}`, which is not a Step of \
                                     this Pipeline"
                                ));
                                continue;
                            }
                            if !t.needs.0.iter().any(|n| is(n)) {
                                diagnostics.push(format!(
                                    "step `{reader}`: reads `{read}` but does not `needs: \
                                     [{name}]`"
                                ));
                                continue;
                            }
                            // A matrix Step's own id names no compiled Step:
                            // it is the list of its legs only when the Step
                            // needs it whole (ADR-0095 §1), and then the
                            // scope holds the list.
                            if !ir.steps.iter().any(|s| s.id == name) {
                                diagnostics.push(format!(
                                    "step `{reader}`: reads `{read}`, but `{name}` is a matrix \
                                     Step this step does not need whole; `needs: [{name}]` \
                                     reads the list of its legs, or read one leg by its id, \
                                     `outputs[\"{name}[<dimension>=<value>]\"]`"
                                ));
                                continue;
                            }
                            name.clone()
                        }
                        Some(OutputSource::Step(id)) => id.clone(),
                        Some(OutputSource::Invoke(exposed)) => {
                            match field.as_ref().and_then(|f| exposed.get(f)) {
                                Some(id) => id.clone(),
                                None => continue,
                            }
                        }
                        // The list read whole is what it is for.
                        Some(OutputSource::Instances(_)) if field.is_none() => continue,
                        // A list has no fields: each entry's results are
                        // under `results`.
                        Some(OutputSource::Instances(_)) => {
                            let field = field.as_deref().unwrap_or_default();
                            diagnostics.push(format!(
                                "step `{reader}`: reads `{read}`, but `{name}` is a matrix \
                                 Step, so `outputs.{name}` is a list of its legs, each \
                                 `{{matrix, results, status}}`; read \
                                 `outputs.{name}.map(i, i.results.{field})`, or one leg by its \
                                 id, `outputs[\"{name}[<dimension>=<value>]\"].{field}`"
                            ));
                            continue;
                        }
                    };
                    let Some(field) = field else {
                        continue;
                    };
                    if let Some(results) = declared.get(step.as_str()) {
                        if !results.contains(&field) {
                            diagnostics.push(format!(
                                "step `{reader}`: reads `{read}`, which step `{step}` does not \
                                 declare (it declares results: [{}])",
                                results.join(", ")
                            ));
                        }
                    }
                }
            }
        }
    }
}

/// What `expr` decides from the coordinates of a matrix Step's legs in
/// `scope` alone, that the legs make empty or false: a `filter` that keeps
/// none of them ([`list_forms::empty_filters`]), and a test that is false
/// for every leg ([`list_forms::false_coordinate_tests`]). `all` over no
/// leg is true, so a mistyped value (`i.matrix.phase == 'hed'`, a
/// combination `exclude` removed, `startsWith('hed')`) would approve or
/// skip with nothing read. Both spend `budget`, the compile's leg
/// evaluations.
fn coordinate_problems(
    expr: &str,
    scope: &Scope,
    reader: &str,
    budget: &mut usize,
    diagnostics: &mut Vec<String>,
) {
    fn coordinates(list: &[crate::scope::InstanceSource]) -> Vec<Coordinate> {
        list.iter().map(|i| i.matrix.clone()).collect()
    }
    /// The legs of a list, as a message lists them: at most `SHOWN`.
    fn shown(all: &[Coordinate]) -> String {
        const SHOWN: usize = 8;
        let mut out: Vec<String> = all
            .iter()
            .take(SHOWN)
            .map(|c| {
                c.iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .collect();
        if all.len() > SHOWN {
            out.push(format!("and {} more", all.len() - SHOWN));
        }
        out.join(", ")
    }
    let mut legs: BTreeMap<String, Vec<Coordinate>> = BTreeMap::new();
    for (name, source) in &scope.outputs {
        if let OutputSource::Instances(list) = source {
            legs.insert(format!("outputs.{name}"), coordinates(list));
        }
    }
    for (name, list) in &scope.run_lists {
        legs.insert(format!("run.steps.{name}"), coordinates(list));
    }
    let of = |list: &list_forms::ListName| {
        legs.get(&list.path())
            .map(Vec::as_slice)
            .unwrap_or_default()
    };
    let mut found = Vec::new();
    for list in list_forms::empty_filters(expr, &legs, budget).unwrap_or_default() {
        found.push(format!(
            "step `{reader}`: a `filter` over `{}` keeps no leg of `{}` (legs: {}); `all` over \
             no leg is true and `exists` false, whatever the legs did",
            list.path(),
            list.name,
            shown(of(&list))
        ));
    }
    for list in list_forms::false_coordinate_tests(expr, &legs, budget).unwrap_or_default() {
        found.push(format!(
            "step `{reader}`: a test on the coordinates of `{}` is false for every leg (legs: \
             {}); check the value it compares with",
            list.name,
            shown(of(&list))
        ));
    }
    for d in found {
        if !diagnostics.contains(&d) {
            diagnostics.push(d);
        }
    }
}

/// Each comparison of `expr` of a leg's coordinate with a value that is not
/// a literal (`inputs.env`, another Step's Result), in `all`, `exists`,
/// `exists_one` or `map` over the legs of a matrix Step in `scope`
/// ([`list_forms::outside_comparisons`]). When the value matches no leg,
/// `all(i, i.matrix.env != inputs.env || ...)` holds whatever the legs
/// did. Inside `filter(...)` the Run sees the filter keep no leg, and the
/// condition is not met. Refused in the Pipeline file and in a library
/// alike: neither knows the value.
fn outside_comparison_problems(
    expr: &str,
    scope: &Scope,
    reader: &str,
    diagnostics: &mut Vec<String>,
) {
    for r in list_forms::outside_comparisons(expr).unwrap_or_default() {
        let is_list = match r.list.run {
            true => scope.run_lists.contains_key(&r.list.name),
            false => matches!(
                scope.outputs.get(&r.list.name),
                Some(OutputSource::Instances(_))
            ),
        };
        if !is_list {
            continue;
        }
        let d = format!(
            "step `{reader}`: compares `{}.matrix.{}` of `{}` with a value that is not a \
             literal, outside a `filter`; compare a matrix coordinate with a non-literal value \
             inside `filter(...)`; a leg it drops is then not counted",
            r.var,
            r.name,
            r.list.path()
        );
        if !diagnostics.contains(&d) {
            diagnostics.push(d);
        }
    }
}

/// Each `i.results.<name>` of `expr` (ADR-0095 §4), where a macro binds `i`
/// to the legs of a matrix Step in `scope` (`outputs.<id>`), names a
/// Result that Step declares, as `outputs.<id>.<name>` of a plain need
/// must; a Step that declares nothing keeps the open map. Each
/// `i.matrix.<name>` names one of its dimensions, through `outputs` or
/// `run.steps` (ADR-0095 §1), and is compared only with text; in the
/// Pipeline file, only with a value some leg has. An entry of
/// `run.steps.<id>` has no `results`.
fn loop_read_problems(
    expr: &str,
    scope: &Scope,
    declared: &BTreeMap<&str, Vec<String>>,
    reader: &str,
    diagnostics: &mut Vec<String>,
) {
    for r in list_forms::loop_reads(expr).unwrap_or_default() {
        let list_name = &r.list.name;
        let legs = match r.list.run {
            true => scope.run_lists.get(list_name),
            false => match scope.outputs.get(list_name) {
                Some(OutputSource::Instances(list)) => Some(list),
                _ => None,
            },
        };
        let Some(first) = legs.and_then(|l| l.first()) else {
            continue;
        };
        let (var, part, name, path) = (&r.var, r.part, &r.name, r.list.path());
        let d = match (part, &r.compared) {
            // Every leg has the matrix Step's dimensions: reported once, by
            // the read, not again by each comparison.
            ("matrix", None) if !first.matrix.contains_key(name) => format!(
                "step `{reader}`: reads `{var}.matrix.{name}` of `{path}`, but step \
                 `{list_name}` has no matrix dimension `{name}` (its dimensions: [{}])",
                first.matrix.keys().cloned().collect::<Vec<_>>().join(", ")
            ),
            ("matrix", Some(_)) if !first.matrix.contains_key(name) => continue,
            // A coordinate is text: compared with a number or a bool it is
            // never equal.
            ("matrix", Some(Compared::NotText(kind))) => {
                let hint = match *kind {
                    "a list" | "a map" => "to test several values, write `in [...]`",
                    _ => "quote the value, such as `'18'`",
                };
                format!(
                    "step `{reader}`: compares `{var}.matrix.{name}` of `{path}` with {kind}; \
                     matrix coordinates are text, so they are never equal: {hint}"
                )
            }
            ("matrix", Some(Compared::Container)) => format!(
                "step `{reader}`: tests membership in `{var}.matrix.{name}` of `{path}`, which \
                 is text, not a list; write `{var}.matrix.{name}.contains(...)` or `== ...`"
            ),
            // A value no leg has, compared anywhere in the expression: a
            // `filter` on it keeps nothing, `all` over nothing is true. Only
            // the Pipeline file's legs are known for every Run; a library's
            // depend on its caller's `with:`.
            ("matrix", Some(Compared::Text(values))) if scope.inputs == ScopeInputs::Run => {
                let legs = legs.map(Vec::as_slice).unwrap_or_default();
                let has = |v: &String| legs.iter().any(|leg| leg.matrix.get(name) == Some(v));
                let Some(value) = values.iter().find(|&v| !has(v)) else {
                    continue;
                };
                let mut known: Vec<&str> = Vec::new();
                for v in legs.iter().filter_map(|leg| leg.matrix.get(name)) {
                    if !known.contains(&v.as_str()) {
                        known.push(v);
                    }
                }
                format!(
                    "step `{reader}`: compares `{var}.matrix.{name}` of `{path}` with \
                     `{value}`, which no leg of step `{list_name}` has (its values of \
                     `{name}`: [{}])",
                    known.join(", ")
                )
            }
            // An entry of `run.steps` holds a leg's coordinate and status.
            ("results", _) if r.list.run => format!(
                "step `{reader}`: reads `{var}.results.{name}` of `{path}`, whose entries hold \
                 each leg's `matrix` and `status` only; read its Results through \
                 `outputs.{list_name}`"
            ),
            // Every leg declares the Results its matrix Step does.
            ("results", _) => match declared.get(first.step.as_str()) {
                Some(results) if !results.contains(name) => format!(
                    "step `{reader}`: reads `{var}.results.{name}` of `{path}`, which step \
                     `{list_name}` does not declare (it declares results: [{}])",
                    results.join(", ")
                ),
                _ => continue,
            },
            _ => continue,
        };
        // `has(i.results.x) && i.results.x == 0` reads it twice.
        if !diagnostics.contains(&d) {
            diagnostics.push(d);
        }
    }
}
