//! Checks of single step blocks: cache, secrets, results and the reads of
//! other steps' outputs.

use crate::cel;
use crate::ir::{scarab_sets_env, PipelineIr, RETIRED_DEPLOYMENTS};
use crate::scope::{BoundValue, OutputSource, Scope, ScopeInputs};
use crate::step::{
    is_cloud_identity_name, is_env_var_name, is_secret_file_name, CacheSpec, ExitCodes, StepSpec,
    MAX_ALLOWED_EXIT_CODE, MAX_ANY_EXIT_CODE, MAX_CLOUD_IDENTITY_NAME_CHARS, MAX_STEP_IDENTITIES,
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
/// `*` (outputs may be globs) conservatively matches anything.
fn paths_overlap(a: &str, b: &str) -> bool {
    let ac: Vec<&str> = a.trim_end_matches('/').split('/').collect();
    let bc: Vec<&str> = b.trim_end_matches('/').split('/').collect();
    ac.iter()
        .zip(bc.iter())
        .all(|(x, y)| x == y || x.contains('*') || y.contains('*'))
}

/// A Step's `secrets:` (ADR-0014): each name is a file in [`SECRETS_DIR`],
/// so it must be a valid file name and Secret key, must not be one Scarab
/// writes there itself, and is listed once. An `env: true` entry must also
/// be an environment variable name that neither Scarab nor the Step's own
/// `env:` sets.
pub(crate) fn validate_secrets(step: &StepSpec, diagnostics: &mut Vec<String>) {
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for secret in &step.secrets {
        let name = secret.name.as_str();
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
        if !secret.env {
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

/// A Step's `identities:` (ADR-0090): only on a Step that runs an image,
/// only on a Step written in the Pipeline file (a library Step never names
/// one), at most [`MAX_STEP_IDENTITIES`], each a cloud identity name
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
        diagnostics.push(format!(
            "step `{}`: `identities` is written in library `{}`; a library Step never names a \
             cloud identity, only a Step in the Pipeline file does",
            step.id, link.name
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
    let mut seen: BTreeSet<&str> = BTreeSet::new();
    for name in &step.identities {
        if !is_cloud_identity_name(name) {
            diagnostics.push(format!(
                "step `{}`: cloud identity name `{}` must be 1-{MAX_CLOUD_IDENTITY_NAME_CHARS} \
                 characters of `a-z`, `0-9` and `-`, starting with a letter or digit",
                step.id,
                name.escape_debug()
            ));
        } else if !seen.insert(name.as_str()) {
            diagnostics.push(format!(
                "step `{}`: cloud identity `{name}` is listed more than once",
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
        for secret in step.secrets.iter().filter(|s| !s.env) {
            let name = secret.name.as_str();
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
            out.push(format!(
                "step `{}`: `command[{at}]` reads `${name}`, but secret `{name}` is a file, not \
                 an environment variable; read {SECRETS_DIR}/{name}, or list the secret as \
                 `{{ name: {name}, env: true }}`",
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
    // A `skip_when` reads its own scope when the compiler wrote one, and a
    // plugin gate's was written on its invoke Step, and reads that Step's.
    if let Some(expr) = &t.skip_when {
        out.push(Template {
            bare: true,
            scope: crate::skip_when_scope(
                t.skip_scope.as_ref(),
                t.scope.as_ref(),
                t.plugin_gate.is_some(),
            ),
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
fn declared_results(ir: &PipelineIr) -> BTreeMap<&str, Vec<String>> {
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
    // A `with:` template already checked, by the invoke Step that wrote it:
    // every Step a library inlines carries its invocation's bindings.
    let mut seen: BTreeSet<(&str, String, &str)> = BTreeSet::new();
    for t in &ir.steps {
        let written = templates_of(t)
            .into_iter()
            .filter(|w| seen.insert((w.by, w.field.clone(), w.text)))
            .map(|w| (w.exprs(), w.scope.map(|s| &s.outputs), w.by));
        for (exprs, view, reader) in written {
            for expr in exprs {
                let Ok(reads) = cel::reads(expr) else {
                    continue;
                };
                if let Some(view) = view {
                    loop_read_problems(expr, view, &declared, reader, diagnostics);
                }
                for r in reads.into_iter().filter(|r| r.var == "outputs") {
                    let (Some(name), Some(field)) = (r.first, r.second) else {
                        continue;
                    };
                    let step = match view {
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
                                    "step `{reader}`: reads `outputs.{name}.{field}`, which is \
                                     not a Step of this Pipeline"
                                ));
                                continue;
                            }
                            if !t.needs.0.iter().any(|n| is(n)) {
                                diagnostics.push(format!(
                                    "step `{reader}`: reads `outputs.{name}.{field}` but does \
                                     not `needs: [{name}]`"
                                ));
                                continue;
                            }
                            name.clone()
                        }
                        Some(outputs) => match outputs.get(&name) {
                            Some(OutputSource::Step(id)) => id.clone(),
                            Some(OutputSource::Invoke(exposed)) => match exposed.get(&field) {
                                Some(id) => id.clone(),
                                None => continue,
                            },
                            // A list has no fields: each entry's results
                            // are under `results`.
                            Some(OutputSource::Instances(_)) => {
                                diagnostics.push(format!(
                                    "step `{reader}`: reads `outputs.{name}.{field}`, but \
                                     `{name}` is a matrix Step, so `outputs.{name}` is a list \
                                     of its instances, each `{{matrix, results, status}}`; read \
                                     `outputs.{name}.map(i, i.results.{field})`"
                                ));
                                continue;
                            }
                            None => continue,
                        },
                    };
                    if let Some(results) = declared.get(step.as_str()) {
                        if !results.contains(&field) {
                            diagnostics.push(format!(
                                "step `{reader}`: reads `outputs.{name}.{field}`, which step \
                                 `{step}` does not declare (it declares results: [{}])",
                                results.join(", ")
                            ));
                        }
                    }
                }
            }
        }
    }
}

/// Each `i.results.<name>` of `expr` (ADR-0095 §4), where a macro binds `i`
/// to the instances of a matrix Step in `view`, names a Result that Step
/// declares, as `outputs.<id>.<name>` of a plain need must. A Step that
/// declares nothing keeps the open map.
fn loop_read_problems(
    expr: &str,
    view: &BTreeMap<String, OutputSource>,
    declared: &BTreeMap<&str, Vec<String>>,
    reader: &str,
    diagnostics: &mut Vec<String>,
) {
    for r in cel::loop_reads(expr).unwrap_or_default() {
        let Some(OutputSource::Instances(list)) = view.get(&r.list) else {
            continue;
        };
        // Every instance declares the Results its matrix Step does.
        let Some(results) = list.first().and_then(|i| declared.get(i.step.as_str())) else {
            continue;
        };
        if results.contains(&r.result) {
            continue;
        }
        // `has(i.results.x) && i.results.x == 0` reads it twice.
        let d = format!(
            "step `{reader}`: reads `{}.results.{}` of `outputs.{}`, which step `{}` does \
                 not declare (it declares results: [{}])",
            r.var,
            r.result,
            r.list,
            r.list,
            results.join(", ")
        );
        if !diagnostics.contains(&d) {
            diagnostics.push(d);
        }
    }
}

/// Each Step whose `outputs` a `gate.approve_when` reads declares
/// `results:` (ADR-0095 §3). A declared Result must arrive, so a Step that
/// succeeded has every Result the condition can read, and `{}` there means
/// only an allowed failure, which does not approve. A Step that declares
/// none could succeed and publish nothing, and `!has(outputs.scan.vulns)`
/// would approve: on a server with results egress off, on every Run. An
/// invoke's exposed output `<out>` is the Result `<out>` of one of its
/// library's Steps, which must declare it. A plugin gate's declared
/// outputs count: a plugin's release must return every one, and nothing
/// else passes a plugin gate. `skip_when`
/// and the other templates keep the open map. The name of a Result a Step
/// does declare is checked with every template ([`validate_output_reads`]).
pub(crate) fn validate_declared_reads(ir: &PipelineIr, diagnostics: &mut Vec<String>) {
    let declared = declared_results(ir);
    let mut seen: BTreeSet<String> = BTreeSet::new();
    for gate in &ir.steps {
        let Some(expr) = crate::validate::approve_when::condition_of(gate) else {
            continue;
        };
        let Ok(reads) = cel::reads(expr) else {
            continue;
        };
        // A matrix gate's copies are reported once, by the id written.
        let by = match (gate.matrix_values.is_empty(), gate.id.ends_with(']')) {
            (false, true) => gate
                .id
                .rfind('[')
                .map_or(gate.id.as_str(), |i| &gate.id[..i]),
            _ => gate.id.as_str(),
        };
        let view = gate.scope.as_ref().map(|s| &s.outputs);
        // A scope whose `inputs` are the Run's reads a name it has no view
        // of as a compiled id; a library scope reads only its view.
        let by_id = gate
            .scope
            .as_ref()
            .is_none_or(|s| s.inputs == ScopeInputs::Run);
        for r in reads.iter().filter(|r| r.var == "outputs") {
            let read = [r.first.as_deref(), r.second.as_deref()]
                .into_iter()
                .map_while(|k| k)
                .fold("outputs".to_string(), |at, k| format!("{at}.{k}"));
            // Each Step the read reaches.
            let reached: Vec<Reached> = match (&r.first, view) {
                (Some(name), Some(view)) => match view.get(name) {
                    Some(source) => reached_through(name, source, r.second.as_deref()),
                    None if by_id => steps_named(ir, name),
                    None => vec![],
                },
                (Some(name), None) => steps_named(ir, name),
                (None, Some(view)) => view
                    .iter()
                    .flat_map(|(name, source)| reached_through(name, source, None))
                    .collect(),
                (None, None) => gate
                    .needs
                    .0
                    .iter()
                    .map(|n| Reached::Step { name: n, id: n })
                    .collect(),
            };
            let d = reached.into_iter().find_map(|reached| match reached {
                Reached::Step { name, id } if !declared.contains_key(id) => {
                    let result = r.second.as_deref().unwrap_or("<name>");
                    Some(format!(
                        "step `{by}`: `gate.approve_when` reads `{read}`, but step `{name}` \
                         declares no `results:`; add `results: [{result}]` to `{name}` (a \
                         declared Result must arrive, so a Step that succeeds always has it), or \
                         read only its status with `run.steps`"
                    ))
                }
                Reached::Exposed { invoke, out, id }
                    if !declared.get(id).is_some_and(|r| r.iter().any(|n| n == out)) =>
                {
                    Some(format!(
                        "step `{by}`: `gate.approve_when` reads `{read}`, and invoke `{invoke}` \
                         exposes `{out}` from its step `{id}`, which does not declare `{out}`; \
                         the library must list it in that step's `results:` (a declared Result \
                         must arrive, so a Step that succeeds always has it)"
                    ))
                }
                _ => None,
            });
            if let Some(d) = d.filter(|d| seen.insert(d.clone())) {
                diagnostics.push(d);
            }
        }
    }
}

/// A Step an `approve_when` read reaches, for [`validate_declared_reads`].
enum Reached<'a> {
    /// The Results of Step `id`, which the condition names `name`.
    Step { name: &'a str, id: &'a str },
    /// Output `out` that invoke `invoke` exposes: the Result `out` of its
    /// Step `id`.
    Exposed {
        invoke: &'a str,
        out: &'a str,
        id: &'a str,
    },
}

/// The Steps a read of `outputs.<name>.<field>` reaches through `source`;
/// `field` is `None` when it is not a constant.
fn reached_through<'a>(
    name: &'a str,
    source: &'a OutputSource,
    field: Option<&str>,
) -> Vec<Reached<'a>> {
    match source {
        OutputSource::Step(id) => vec![Reached::Step { name, id }],
        OutputSource::Instances(list) => list
            .iter()
            .map(|i| Reached::Step { name, id: &i.step })
            .collect(),
        // An output it does not expose is reported by the interface check.
        OutputSource::Invoke(exposed) => exposed
            .iter()
            .filter(|(out, _)| field.is_none_or(|f| f == out.as_str()))
            .map(|(out, id)| Reached::Exposed {
                invoke: name,
                out,
                id,
            })
            .collect(),
    }
}

/// The compiled Steps `name` names in a Pipeline-file condition, each with
/// `name`: the Step of that id, or each instance of the matrix Step of that
/// id.
fn steps_named<'a>(ir: &'a PipelineIr, name: &'a str) -> Vec<Reached<'a>> {
    ir.steps
        .iter()
        .filter(|s| {
            s.id == name
                || s.id
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with('['))
        })
        .map(|s| Reached::Step { name, id: &s.id })
        .collect()
}
