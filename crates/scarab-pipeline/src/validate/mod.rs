//! Validating a compiled IR: the checks a Pipeline must pass before it is
//! stored ([`validate`], [`validate_with`]).

pub(crate) mod approve_when;
pub(crate) mod checks;
mod condition_reads;
mod file_inputs;
pub(crate) mod interface;
pub(crate) mod lint;
pub(crate) mod secret_inputs;
pub(crate) mod skip_when;
pub(crate) mod status_reads;

use crate::ir::{
    retired_build, scarab_sets_env, templated_env_name_ok, upstream_follows, PipelineIr,
    RetiredBuild, BUILDKIT_PROCESS_SANDBOX_ENV, CONCURRENCY_POLICIES, FORK_PR_ENV, GATE_KINDS,
    IR_VERSION_MAX, RETIRED_CLONE, RETIRED_DEPLOYMENTS, SIDECAR_LOG_SEPARATOR, UPSTREAM_STATUSES,
};
use crate::step::{
    validate_service_uid, PlacementProfiles, StepSpec, When, MAX_PLUGIN_GATE_EXPIRES_AFTER_SECS,
    MAX_STEP_TIMEOUT_SECS,
};
use crate::validate::checks::{
    validate_allow_failure, validate_cache, validate_check_lane, validate_check_lane_count,
    validate_deploy_needs_no_lane, validate_identities, validate_output_reads, validate_results,
    validate_secrets,
};
use crate::validate::interface::{is_dns_label, validate_ready_probe};
use crate::validate::lint::{command_values, script_templates, Severity};
use crate::validate::status_reads::{refuse_status_in_guards, validate_status_reads};
use crate::{cel, cron, event_reads, params};
use std::collections::{BTreeMap, BTreeSet};

pub fn validate(ir: &PipelineIr) -> Result<(), Vec<String>> {
    validate_with(ir, &BTreeMap::new())
}

/// One diagnostic for each compiled step id that contains
/// [`SIDECAR_LOG_SEPARATOR`]: naming the matrix value that put it there
/// (once, however many copies of the step carry it), else the id as
/// written.
fn sidecar_separator_errors(ir: &PipelineIr) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for step in ir
        .steps
        .iter()
        .filter(|s| s.id.contains(SIDECAR_LOG_SEPARATOR))
    {
        let from_matrix = step
            .matrix_values
            .iter()
            .find(|(k, v)| k.contains(SIDECAR_LOG_SEPARATOR) || v.contains(SIDECAR_LOG_SEPARATOR));
        let message = match from_matrix {
            Some((key, value)) => format!(
                "step `{}`: matrix value `{key}: {value}` contains `{SIDECAR_LOG_SEPARATOR}`, \
                 which Scarab uses to name a step's sidecar logs; a step id may not contain it",
                step.id.split('[').next().unwrap_or(&step.id)
            ),
            None => format!(
                "step `{}`: a step id may not contain `{SIDECAR_LOG_SEPARATOR}`, which Scarab \
                 uses to name a step's sidecar logs",
                step.id
            ),
        };
        if !out.contains(&message) {
            out.push(message);
        }
    }
    out
}

/// One diagnostic for each Step that declares `secrets:` in a Pipeline that
/// names no `environment:` (flow audit S2): only a Run an Environment
/// governs is given secrets, so the Step would run without them. A
/// matrix's copies of one Step, and a library's Step, are named as the
/// compiled Pipeline names them, once. A secret its library lists as optional
/// is not one: Run creation takes it off the Step.
fn secrets_without_environment(ir: &PipelineIr) -> Vec<String> {
    if ir.environment.is_some() {
        return Vec::new();
    }
    let mut out: Vec<String> = Vec::new();
    let needs_one = |s: &&StepSpec| s.secrets.iter().any(|x| !s.secret_is_optional(&x.name));
    for step in ir.steps.iter().filter(needs_one) {
        let id = if step.matrix_values.is_empty() {
            step.id.as_str()
        } else {
            step.id.split('[').next().unwrap_or(&step.id)
        };
        let message = format!(
            "step `{id}`: declares `secrets:`, and the Pipeline names no `environment:`; only a \
             Run an Environment governs is given secrets, so add `environment: <name>` to the \
             Pipeline, naming the Environment whose secrets the step reads"
        );
        if !out.contains(&message) {
            out.push(message);
        }
    }
    out
}

/// [`validate`], given the `needs` each `build:` Step was written with
/// (by id), for the replacement its diagnostic suggests; a Step not listed
/// uses its compiled `needs`.
pub(crate) fn validate_with(
    ir: &PipelineIr,
    written_build_needs: &BTreeMap<String, Vec<String>>,
) -> Result<(), Vec<String>> {
    let mut diagnostics = Vec::new();

    if ir.ir_version > IR_VERSION_MAX {
        diagnostics.push(format!(
            "`ir_version` {} is newer than this server understands ({IR_VERSION_MAX})",
            ir.ir_version
        ));
    }

    // Run budget (ADR-0047): opt-in, active-time-only; zero is nonsense.
    if ir.budget == Some(0) {
        diagnostics.push("`budget` must be greater than zero seconds".to_string());
    }

    // Retention (ADR-0065 s2): a profile is named, never defined, and an
    // empty name would silently resolve as "no profile" downstream.
    if ir
        .retention_profile
        .as_deref()
        .is_some_and(|p| p.trim().is_empty())
    {
        diagnostics
            .push("`retention_profile` must be a non-empty operator profile name".to_string());
    }

    // `${{ event.* }}` reads only the fields Scarab can check (ADR-0076 §9).
    event_reads::check(ir, &mut diagnostics);

    // Unique ids.
    let mut seen = BTreeSet::new();
    let mut ids = BTreeSet::new();
    for step in &ir.steps {
        if !seen.insert(step.id.as_str()) {
            diagnostics.push(format!("duplicate step id `{}`", step.id));
        }
        ids.insert(step.id.as_str());
    }
    diagnostics.extend(sidecar_separator_errors(ir));
    diagnostics.extend(secrets_without_environment(ir));
    validate_check_lane_count(&ir.steps, &mut diagnostics);
    validate_deploy_needs_no_lane(&ir.steps, &mut diagnostics);

    let mut retired_builds = BTreeSet::new();
    for step in &ir.steps {
        // Compile invariants: matrices and invokes are resolved away by now.
        if step.matrix.is_some() {
            diagnostics.push(format!("step `{}`: matrix was not expanded", step.id));
        }
        if step.invoke.is_some() {
            diagnostics.push(format!("step `{}`: invoke was not inlined", step.id));
        }
        // The `clone` kind is gone (ADR-0076 §9): say what replaces it.
        if step.clone.is_some() {
            diagnostics.push(format!("step `{}`: {RETIRED_CLONE}", step.id));
        }
        // So is the `build` kind (ADR-0018, amendment of 2026-11-12). Its
        // answer is the replacement, and nothing else: the checks below
        // would only report what a build Step never had (an image, say). A
        // matrix's copies of one Step get one answer, under the id written.
        if step.build.is_some() {
            let id = if step.matrix_values.is_empty() {
                step.id.as_str()
            } else {
                step.id.split('[').next().unwrap_or(&step.id)
            };
            if retired_builds.insert(id) {
                diagnostics.push(retired_build(&RetiredBuild {
                    id,
                    build: step.build.as_ref(),
                    needs: written_build_needs
                        .get(id)
                        .map(Vec::as_slice)
                        .unwrap_or(&step.needs.0),
                    when: step.when.as_ref().map(|w| w.0.as_str()),
                    timeout: step.timeout,
                    resources: Some(&step.resources),
                    placement_profiles: step.placement_profiles.as_list(),
                }));
            }
            continue;
        }
        // Whether the Run is a fork pull request is Scarab's to say: a Step
        // that set it could turn a fork's build into one that pushes.
        if step.env.iter().any(|(name, _)| name == FORK_PR_ENV) {
            diagnostics.push(format!(
                "step `{}`: env `{FORK_PR_ENV}` is set by Scarab when a sandboxed or \
                 `registry_auth` step launches; a Pipeline or library may not set it",
                step.id
            ));
        }
        // So is whether a sandboxed Step's Pod lets BuildKit use its process
        // sandbox (git-bug dfa1b5f): the executor says so from the Pod it
        // built, and a Step's own value would claim it for a Pod it did not.
        if step
            .env
            .iter()
            .any(|(name, _)| name == BUILDKIT_PROCESS_SANDBOX_ENV)
        {
            diagnostics.push(format!(
                "step `{}`: env `{BUILDKIT_PROCESS_SANDBOX_ENV}` is set by Scarab when a \
                 sandboxed step launches; a Pipeline or library may not set it",
                step.id
            ));
        }
        // A forge credential is for a Step that runs a Pod with an image the
        // Pipeline names: a gate runs nothing (ADR-0076 §9).
        if step.forge_token.is_some() && step.is_gate() {
            diagnostics.push(format!(
                "step `{}`: `forge_token` is only valid on a step that runs an image (not a \
                 gate)",
                step.id
            ));
        }
        // `run_as_user: 0` is the `run_as_root` request: `run_as_root: true`
        // beside `run_as_user: 0` agree; beside another uid they contradict.
        if let Some(sec) = &step.security {
            if sec.run_as_root && sec.run_as_user.is_some_and(|uid| uid != 0) {
                diagnostics.push(format!(
                    "step `{}`: a non-zero `security.run_as_user` contradicts \
                     `security.run_as_root: true` (`run_as_user: 0` is the same request \
                     as `run_as_root: true`)",
                    step.id
                ));
            }
        }
        // The sandbox and the registry credential (ADR-0018, amendment of
        // 2026-11-12) are for a Step that runs an image: a gate runs
        // nothing.
        if let Some(sandbox) = step.sandbox() {
            if step.is_gate() {
                diagnostics.push(format!(
                    "step `{}`: `security.sandbox` is only valid on a step that runs an image \
                     (not a gate)",
                    step.id
                ));
            }
            // The sandbox is a fixed Pod shape; an ADR-0039 grant would change
            // it.
            if let Some(sec) = &step.security {
                if !sec.is_baseline() || sec.run_as_user.is_some() {
                    diagnostics.push(format!(
                        "step `{}`: `security.sandbox: {}` cannot be combined with \
                         `run_as_root`, `run_as_user`, `add_capabilities` or `privileged`",
                        step.id,
                        sandbox.as_str()
                    ));
                }
            }
            // Which Steps may run in the sandbox is decided by where they are
            // written: a Step in the Pipeline file, or in a `file:` library,
            // is the repository's own code and would choose the command that
            // runs with seccomp off. Run creation then checks that the org
            // trusts the installed library's source for the sandbox.
            if !step.is_from_installed_library() {
                diagnostics.push(format!(
                    "step `{}`: `security.sandbox` is only for a Step from an installed library \
                     (`invoke: lib:<name>`); a Step written in the Pipeline file or \
                     reached through `invoke: file:` never runs in the sandbox",
                    step.id
                ));
            }
            // The sandboxed container runs with seccomp off. A secret there
            // is a file the library's command hands to a build; it is never
            // an environment variable, which every process the command
            // starts would inherit, and never beside the registry
            // credential. The executor launches such a Step only in a Pod
            // made for BuildKit's process sandbox.
            let stored = step.secrets.iter().map(|s| (&s.name, s.env));
            let typed = step.secret_inputs.iter().map(|s| (&s.name, s.env));
            for (name, _) in stored.chain(typed).filter(|(_, env)| *env) {
                diagnostics.push(format!(
                    "step `{}`: secret `{name}` has `env: true`; a step with `security.sandbox` \
                     reads its secrets only as files",
                    step.id
                ));
            }
            let secrets = !step.secrets.is_empty() || !step.secret_inputs.is_empty();
            if secrets && step.registry_auth.asks() {
                diagnostics.push(format!(
                    "step `{}`: a step with `security.sandbox` must not set both `secrets:` and \
                     `registry_auth`",
                    step.id
                ));
            }
            if step.asks_library_identity() && step.registry_auth.asks() {
                diagnostics.push(format!(
                    "step `{}`: a step with `security.sandbox` must not set both `identities:` \
                     and `registry_auth`",
                    step.id
                ));
            }
        }
        // `registry_auth` from an input: exactly one input read, and only in
        // a library, whose Step Run creation decides in the library's scope
        // (the input's type is checked where the library is inlined).
        if let crate::step::RegistryAuth::Input(text) = &step.registry_auth {
            match step.registry_auth.input_name() {
                None => diagnostics.push(format!(
                    "step `{}`: `registry_auth` is `{}`; it is `true`, `false`, or, in a \
                     library, exactly `${{{{ inputs.<name> }}}}` for one of its `boolean` inputs",
                    step.id,
                    cel::shown(text)
                )),
                Some(name) if step.origin.is_empty() => diagnostics.push(format!(
                    "step `{}`: `registry_auth` reads `inputs.{name}`; only a Step from a \
                     library may take `registry_auth` from an input, and a Step written in the \
                     Pipeline file never receives the registry credential",
                    step.id
                )),
                Some(_) => {}
            }
        }
        if step.registry_auth.asks() && step.is_gate() {
            diagnostics.push(format!(
                "step `{}`: `registry_auth` is only valid on a step that runs an image (not a \
                 gate)",
                step.id
            ));
        }
        // A sidecar service (`service-N`) runs in the Step's Pod, under the
        // ServiceAccount a `registry_auth_only` placement profile gives that
        // Pod: it would get the cloud role unless the profile's IRSA skip
        // list named it.
        if step.registry_auth.asks() && !step.services.is_empty() {
            diagnostics.push(format!(
                "step `{}`: a step with `registry_auth` must not set `services:`",
                step.id
            ));
        }
        // Nor may a library Step that may hold a cloud identity (ADR 0099
        // §8), whether or not the org gave it one: a sidecar runs an image
        // of its own in the same Pod.
        if step.asks_library_identity() && !step.services.is_empty() {
            diagnostics.push(format!(
                "step `{}`: a library step with `identities` must not set `services:`",
                step.id
            ));
        }
        // The image and command of a Step that holds a forge or registry
        // credential, or runs in the sandbox, are written where the Step is
        // written (ADR-0076 §2): a `${{ … }}` in either would let a value
        // from outside (a caller's input, a Step's result, the trigger)
        // choose what runs beside the credential or with seccomp off.
        // Outside values reach it only through `env:`.
        let holder = if step.forge_token.is_some() {
            Some(("`forge_token`", "a forge credential is mounted beside them"))
        } else if step.asks_library_identity() {
            Some((
                "`identities`",
                "a cloud identity's credential is mounted beside them",
            ))
        } else if step.sandbox().is_some() {
            Some((
                "`security.sandbox`",
                "the Step runs with seccomp and AppArmor off",
            ))
        } else if step.registry_auth.asks() {
            Some((
                "`registry_auth`",
                "a registry credential is mounted beside them",
            ))
        } else {
            None
        };
        if let Some((holder, beside)) = holder {
            let mut templated: Vec<String> = Vec::new();
            if step.image.contains("${{") {
                templated.push("`image`".to_string());
            }
            for (i, c) in step.command.iter().enumerate() {
                if c.contains("${{") {
                    templated.push(format!("`command[{i}]`"));
                }
            }
            for field in templated {
                diagnostics.push(format!(
                    "step `{}`: {field} holds `${{{{ … }}}}`, and the step has {holder}; \
                     its image and command must be written out in full, and a value from an \
                     input, a result or the trigger may reach it only through `env:`",
                    step.id
                ));
            }
            // An env value is data only under a name no program treats as
            // code: git runs `GIT_SSH_COMMAND`, the loader reads
            // `LD_PRELOAD`, a shell sources `BASH_ENV`. A value from outside
            // may therefore reach only a `SCARAB_*` name the Step's own
            // program reads, and not one Scarab sets itself.
            for (name, value) in &step.env {
                if !value.contains("${{") {
                    continue;
                }
                if !templated_env_name_ok(name) {
                    diagnostics.push(format!(
                        "step `{}`: env `{name}` holds `${{{{ … }}}}`, and the step has \
                         {holder}; a value from an input, a result or the trigger may \
                         reach only an env name of the form `SCARAB_<NAME>` (upper-case \
                         letters, digits and `_`), because other names (`PATH`, \
                         `LD_PRELOAD`, `GIT_SSH_COMMAND`, …) can make the value run as code",
                        step.id
                    ));
                } else if scarab_sets_env(name) {
                    diagnostics.push(format!(
                        "step `{}`: env `{name}` holds `${{{{ … }}}}`, and the step has \
                         {holder}; Scarab sets `{name}` itself, so pick another \
                         `SCARAB_<NAME>`",
                        step.id
                    ));
                }
            }
            // A Cache restores files an earlier Run's Steps saved under the
            // same key, and those may be the repository's own Steps.
            if step.cache.is_some() {
                diagnostics.push(format!(
                    "step `{}`: `cache` is not allowed on a step with {holder}: a cache \
                     restores files other Steps saved, and {beside}",
                    step.id
                ));
            }
        }
        validate_secrets(step, &mut diagnostics);
        validate_identities(step, &mut diagnostics);
        // Placement (ADR-0055): profile names must be non-empty, and a raw
        // `k8s_overlay`, if present, must be a JSON object (a pod-spec fragment) —
        // never a scalar/array — so it can strategic-merge onto the Pod.
        if step.placement_profiles.names().any(|p| p.trim().is_empty()) {
            diagnostics.push(format!(
                "step `{}`: `placement_profiles` contains an empty profile name",
                step.id
            ));
        }
        // Inlining resolves an invoke step's map, so a map left here was
        // written on a Step that invokes nothing.
        if matches!(step.placement_profiles, PlacementProfiles::PerStep(_)) {
            diagnostics.push(format!(
                "step `{}`: `placement_profiles` may be a map from step id only on an invoke \
                 step; write a list of profile names",
                step.id
            ));
        }
        if let Some(overlay) = &step.k8s_overlay {
            if !overlay.is_object() {
                diagnostics.push(format!(
                    "step `{}`: `k8s_overlay` must be a mapping (a pod-spec fragment)",
                    step.id
                ));
            }
        }
        // Sidecar services (ADR-0058): a service co-locates in the *executed*
        // Step's Pod, so it is only meaningful on an ordinary step — never on a
        // gate (no Pod).
        if !step.services.is_empty() && step.is_gate() {
            diagnostics.push(format!(
                "step `{}`: `services` is only valid on an ordinary executed step \
                 (not a gate)",
                step.id
            ));
        }
        for svc in &step.services {
            if svc.image.trim().is_empty() {
                diagnostics.push(format!(
                    "step `{}`: a `services` entry must name an `image`",
                    step.id
                ));
            }
            // A sidecar's `ready:` probe is validated by the shared helper (the
            // same rules a shared service's probe obeys).
            validate_ready_probe(&svc.ready, &format!("step `{}`", step.id), &mut diagnostics);
            validate_service_uid(svc, &format!("step `{}`", step.id), &mut diagnostics);
            // No probe + no port = nothing to gate on; still valid (the main
            // container simply starts immediately alongside the sidecar).
        }
        // Shared-service opt-in (ADR-0058): every `uses:` name must resolve to a
        // pipeline-level service. A gate launches no Pod, so it can reach nothing.
        if !step.uses.is_empty() && step.is_gate() {
            diagnostics.push(format!(
                "step `{}`: `uses` is only valid on a step that runs a Pod (not a gate)",
                step.id
            ));
        }
        for name in &step.uses {
            if !ir.services.iter().any(|s| &s.name == name) {
                diagnostics.push(format!(
                    "step `{}`: `uses` names unknown shared service `{name}` \
                     (declare it under pipeline-level `services:`)",
                    step.id
                ));
            }
        }
        // Step kind: a gate launches nothing (image-less); every other step must
        // name an image. A gate with an image/command is a contradiction.
        match &step.gate {
            Some(gate) => {
                match gate.kind() {
                    None => diagnostics.push(format!(
                        "step `{}`: `gate:` must name its `kind` (one of {})",
                        step.id,
                        GATE_KINDS.join(", ")
                    )),
                    Some("deployment") => diagnostics.push(format!(
                        "step `{}`: `gate: deployment`: {RETIRED_DEPLOYMENTS}",
                        step.id
                    )),
                    Some(kind) if !GATE_KINDS.contains(&kind) => diagnostics.push(format!(
                        "step `{}`: unknown gate kind `{kind}` (expected one of {})",
                        step.id,
                        GATE_KINDS.join(", ")
                    )),
                    Some(_) => {}
                }
                let kind = gate.kind().unwrap_or_default();
                // A plugin gate names its releaser, which only the compiler
                // writes (ADR-0076 §7), and must end: nothing else answers
                // for a plugin that does not.
                match (kind, &step.plugin_gate) {
                    ("plugin", None) => diagnostics.push(format!(
                        "step `{}`: a plugin gate comes only from `invoke: \
                         plugin:<installation>/<gate>`",
                        step.id
                    )),
                    ("plugin", Some(_)) if gate.expires_after.is_none() => {
                        diagnostics.push(format!(
                            "step `{}`: a plugin gate must set `gate.expires_after` (seconds)",
                            step.id
                        ))
                    }
                    ("plugin", Some(_))
                        if gate
                            .expires_after
                            .is_some_and(|s| s > MAX_PLUGIN_GATE_EXPIRES_AFTER_SECS) =>
                    {
                        diagnostics.push(format!(
                            "step `{}`: a plugin gate's `gate.expires_after` is at most \
                             {MAX_PLUGIN_GATE_EXPIRES_AFTER_SECS} seconds (30 days)",
                            step.id
                        ))
                    }
                    (other, Some(_)) if other != "plugin" => diagnostics.push(format!(
                        "step `{}`: `plugin_gate` belongs to a `gate: plugin` node only",
                        step.id
                    )),
                    _ => {}
                }
                if !step.image.is_empty() || !step.command.is_empty() {
                    diagnostics.push(format!(
                        "step `{}`: a gate step launches nothing — it must not set an image or command",
                        step.id
                    ));
                }
                // A gate launches no Pod, so a privilege request is meaningless.
                if step
                    .security
                    .as_ref()
                    .is_some_and(|s| !s.is_baseline() || s.run_as_user.is_some())
                {
                    diagnostics.push(format!(
                        "step `{}`: a gate step launches nothing — it must not set `security`",
                        step.id
                    ));
                }
                // A gate deploys nothing; the mark belongs on the Step that
                // makes the change (ADR-0074 §2).
                if step.deploy {
                    diagnostics.push(format!(
                        "step `{}`: a gate step launches nothing — it must not set `deploy` \
                         (mark the step that deploys)",
                        step.id
                    ));
                }
                // A gate executes nothing, so there is nothing to re-run.
                if step.retry.is_some() {
                    diagnostics.push(format!(
                        "step `{}`: a gate step launches nothing — it must not set `retry`",
                        step.id
                    ));
                }
                // A gate has no execution to deadline (`gate.after` covers
                // timer gates; gate *expiry* is `gate.expires_after`).
                if step.timeout.is_some() {
                    diagnostics.push(format!(
                        "step `{}`: a gate step launches nothing — it must not set `timeout`",
                        step.id
                    ));
                }
                // Gate expiry (ADR-0047): opt-in, positive.
                if gate.expires_after == Some(0) {
                    diagnostics.push(format!(
                        "step `{}`: `gate.expires_after` must be greater than zero seconds",
                        step.id
                    ));
                }
                // A `timer` gate needs a positive wait; other kinds must not set one.
                match (kind, gate.after) {
                    ("timer", None) => diagnostics.push(format!(
                        "step `{}`: a timer gate must set `gate.after` (seconds)",
                        step.id
                    )),
                    ("timer", Some(0)) => diagnostics.push(format!(
                        "step `{}`: `gate.after` must be greater than zero",
                        step.id
                    )),
                    (other, Some(_)) if other != "timer" => diagnostics.push(format!(
                        "step `{}`: `gate.after` is only valid on a timer gate",
                        step.id
                    )),
                    _ => {}
                }
            }
            None => {
                if step.plugin_gate.is_some() {
                    diagnostics.push(format!(
                        "step `{}`: `plugin_gate` belongs to a `gate: plugin` node only",
                        step.id
                    ));
                }
                if step.image.is_empty() && step.clone.is_none() && step.build.is_none() {
                    diagnostics.push(format!("step `{}`: missing image", step.id));
                }
                // Capability names must be non-empty (ADR-0039). They are compared
                // verbatim against the Environment whitelist at admission.
                if let Some(sec) = &step.security {
                    for cap in &sec.add_capabilities {
                        if cap.trim().is_empty() {
                            diagnostics.push(format!(
                                "step `{}`: `add_capabilities` entries must be non-empty capability names",
                                step.id
                            ));
                        }
                    }
                }
                // A limit without its request, below it, or zero (GH 286).
                for problem in step.resources.problems() {
                    diagnostics.push(format!("step `{}`: {problem}", step.id));
                }
                // A zero deadline would kill every step instantly (ADR-0047).
                if step.timeout == Some(0) {
                    diagnostics.push(format!(
                        "step `{}`: `timeout` must be greater than zero seconds",
                        step.id
                    ));
                }
                // And a deadline past [`MAX_STEP_TIMEOUT_SECS`] would outlive
                // the step's own drain credential (ticket 16a7768 item 3) —
                // refused at authoring time, not discovered 24h into the run.
                if step.timeout.is_some_and(|t| t > MAX_STEP_TIMEOUT_SECS) {
                    diagnostics.push(format!(
                        "step `{}`: `timeout` must be at most {MAX_STEP_TIMEOUT_SECS} seconds \
                         (23 hours) — the workspace token the step's drain authenticates \
                         with is capped at 24 hours, and a longer step would expire its own \
                         credential before its workspace could publish",
                        step.id
                    ));
                }
                // Retry budget bounds (ADR-0047): a liveness bound. Zero re-runs
                // is "no retry" (omit the field); an unbounded budget hides
                // flakiness and burns minutes on doomed code.
                if let Some(retry) = &step.retry {
                    if !(1..=10).contains(&retry.max) {
                        diagnostics.push(format!(
                            "step `{}`: `retry.max` must be between 1 and 10 (got {}) — retry re-runs \
                             the whole step at-least-once; enable only if the step is idempotent or \
                             fenced against a cooperating sink",
                            step.id, retry.max
                        ));
                    }
                }
            }
        }
        // Declared results (ADR-0070 §7) and the fields ADR-0074 removed.
        validate_results(step, &mut diagnostics);
        validate_allow_failure(step, &mut diagnostics);
        validate_check_lane(step, &mut diagnostics);
        // Dangling needs.
        for need in &step.needs.0 {
            if !ids.contains(need.as_str()) {
                diagnostics.push(format!("step `{}`: needs unknown step `{need}`", step.id));
            }
        }
        // Explicit inputs must be a subset of needs — a step can only consume the
        // workspace of a step it depends on (ADR-0007).
        if let Some(inputs) = &step.inputs {
            for input in inputs {
                if !step.needs.0.contains(input) {
                    diagnostics.push(format!(
                        "step `{}`: input `{input}` is not among its needs",
                        step.id
                    ));
                }
            }
        }
        // Explicit outputs must be workspace-relative, non-empty paths (ADR-0007):
        // no empty entry, no absolute path, no `..` traversal out of the workspace.
        if let Some(outputs) = &step.outputs {
            if outputs.is_empty() {
                diagnostics.push(format!(
                    "step `{}`: `outputs` must list at least one path (omit it for the whole workspace)",
                    step.id
                ));
            }
            for path in outputs {
                if path.is_empty() || path.starts_with('/') || path.split('/').any(|c| c == "..") {
                    diagnostics.push(format!(
                        "step `{}`: output path `{path}` must be workspace-relative (no leading `/`, no `..`)",
                        step.id
                    ));
                }
            }
        }
        // Keyed directory Cache (ADR-0065 s1): dirs and key files must be
        // workspace-relative and well-formed, dirs must not clobber each
        // other (mutual prefix-overlap) or the source (`.git*`, `.`), must
        // not carry `=`/`,` (they ride a `dir=root,…` env var), and must not
        // overlap the step's `outputs:` (a cached dir is scratch by
        // definition — also publishing it is a self-contradictory label plan).
        if let Some(cache) = &step.cache {
            validate_cache(&step.id, cache, step.outputs.as_deref(), &mut diagnostics);
        }
        // Submit-time CEL: `when:` guards and every `${{ … }}` interpolation
        // must parse now, not fail mid-run (ADR-0009).
        if let Some(When(expr)) = &step.when {
            if let Err(e) = cel::check_condition(expr) {
                diagnostics.push(format!("step `{}`: when {e}", step.id));
            }
        }
        // An invoke Step's `when`, carried onto what it inlines (its own
        // `when` was checked where it is the Step's own).
        for g in step.guards.iter().filter(|g| g.caller_hops > 0) {
            if let Err(e) = cel::check_condition(&g.when) {
                diagnostics.push(format!("step `{}`: when {e}", step.id));
            }
        }
        let mut templates = vec![&step.image];
        templates.extend(&step.command);
        templates.extend(step.env.iter().map(|(_, v)| v));
        for t in templates {
            if let Err(e) = cel::check_interpolation(t) {
                diagnostics.push(format!("step `{}`: {e}", step.id));
            }
        }
    }

    // Submit-time CEL: each trigger's `when:` predicate must parse now.
    for (kind, filter) in &ir.triggers.0 {
        if let Some(expr) = &filter.when {
            if let Err(e) = cel::check_condition(expr) {
                diagnostics.push(format!("trigger `{kind}`: when {e}"));
            }
        }
        // A schedule belongs to `cron`, and `cron` needs one (git-bug 5d5fc8a).
        if kind == "cron" {
            if filter.schedule.is_empty() {
                diagnostics.push(
                    "trigger `cron`: needs a `schedule`, such as `schedule: \"0 2 * * *\"` \
                     (minute hour day-of-month month day-of-week, UTC)"
                        .to_string(),
                );
            }
            let mut seen = BTreeSet::new();
            for expr in &filter.schedule {
                if let Err(e) = cron::Schedule::parse(expr) {
                    diagnostics.push(format!("trigger `cron`: schedule {e}"));
                } else if !seen.insert(expr.trim()) {
                    diagnostics.push(format!("trigger `cron`: schedule `{expr}` is listed twice"));
                }
            }
        } else if !filter.schedule.is_empty() {
            diagnostics.push(format!(
                "trigger `{kind}`: `schedule` belongs to `on: cron:`, not `{kind}`"
            ));
        }
        // `pipeline` and `status` belong to `upstream`, and `upstream` needs
        // a `pipeline` (git-bug 149b4db).
        if kind == "upstream" {
            if upstream_follows(filter).is_none() {
                diagnostics.push(
                    "trigger `upstream`: needs a `pipeline`, the name of the pipeline in this \
                     repository whose Runs start this one, such as `pipeline: ci`"
                        .to_string(),
                );
            }
            for status in &filter.status {
                if !UPSTREAM_STATUSES.contains(&status.trim()) {
                    diagnostics.push(format!(
                        "trigger `upstream`: status `{status}` is not one of {}",
                        UPSTREAM_STATUSES.join(", ")
                    ));
                }
            }
        } else {
            if filter.pipeline.is_some() {
                diagnostics.push(format!(
                    "trigger `{kind}`: `pipeline` belongs to `on: upstream:`, not `{kind}`"
                ));
            }
            if !filter.status.is_empty() {
                diagnostics.push(format!(
                    "trigger `{kind}`: `status` belongs to `on: upstream:`, not `{kind}`"
                ));
            }
        }
    }

    // Concurrency: a non-empty group, a known policy, and a group whose `${{ … }}`
    // interpolation parses now (it is resolved per-run at admission, ADR-0032).
    if let Some(c) = &ir.concurrency {
        if c.group.is_empty() {
            diagnostics.push("concurrency: group must not be empty".to_string());
        } else if let Err(e) = cel::check_interpolation(&c.group) {
            diagnostics.push(format!("concurrency: group {e}"));
        } else {
            // The group is fixed when the Run is created, from its launch
            // inputs and its `event` values: no Step has run, so there are
            // no `outputs`, and nothing else is there to read.
            let mut seen = BTreeSet::new();
            for i in cel::scan_interpolations(&c.group).0 {
                let Ok(reads) = cel::reads(c.group[i.inner].trim()) else {
                    continue;
                };
                for r in reads {
                    if matches!(r.var.as_str(), "inputs" | "event") || !seen.insert(r.var.clone()) {
                        continue;
                    }
                    diagnostics.push(if r.var == "outputs" {
                        "concurrency: group reads `outputs`; the group is fixed when the Run \
                         is created, before any Step has run"
                            .to_string()
                    } else {
                        format!(
                            "concurrency: group reads `{}`; a group reads only `inputs` and \
                             `event`",
                            r.var
                        )
                    });
                }
            }
        }
        if !CONCURRENCY_POLICIES.contains(&c.policy.as_str()) {
            diagnostics.push(format!(
                "concurrency: unknown policy `{}` (expected one of {})",
                c.policy,
                CONCURRENCY_POLICIES.join(", ")
            ));
        }
    }

    // A declared environment target must name a non-empty environment.
    if let Some(env) = &ir.environment {
        if env.is_empty() {
            diagnostics.push("environment: target must not be empty".to_string());
        }
    }

    // Pipeline-level shared services (ADR-0058): each needs a unique,
    // DNS-label-safe name (the hostname a consuming Step resolves through its
    // Pod's hosts file), an image, and a well-formed `ready:` probe (the same
    // rules a sidecar's probe obeys).
    let mut service_names = BTreeSet::new();
    for svc in &ir.services {
        if svc.name.trim().is_empty() {
            diagnostics.push("a pipeline-level `services` entry must set a `name`".to_string());
        } else {
            if !is_dns_label(&svc.name) {
                diagnostics.push(format!(
                    "service `{}`: name must be a DNS label (lowercase letters, digits, `-`; \
                     it is the hostname a Step that `uses:` it resolves through its Pod's \
                     hosts file)",
                    svc.name
                ));
            }
            if !service_names.insert(svc.name.as_str()) {
                diagnostics.push(format!("duplicate shared service name `{}`", svc.name));
            }
        }
        if svc.spec.image.trim().is_empty() {
            diagnostics.push(format!(
                "service `{}`: a shared service must name an `image`",
                svc.name
            ));
        }
        validate_service_uid(
            &svc.spec,
            &format!("service `{}`", svc.name),
            &mut diagnostics,
        );
        validate_ready_probe(
            &svc.spec.ready,
            &format!("service `{}`", svc.name),
            &mut diagnostics,
        );
    }

    // Launch-parameter interface (ADR-0043): each declared param spec must be
    // well-formed — env-safe unique names, coherent required/default, a
    // non-empty `options` for a choice, a default within those options, and a
    // parsable `validate:` predicate.
    params::validate_param_specs(&ir.interface.inputs, "interface", &mut diagnostics);
    // A `type: file` input: its path, the triggers that may start the
    // Pipeline, and the Steps whose Cache or `outputs:` would hold the file.
    file_inputs::validate_file_inputs(ir, &mut diagnostics);
    secret_inputs::validate_secret_inputs(ir, &mut diagnostics);

    // `${{ outputs.<step>.<name> }}` reads against declared `results:`.
    validate_output_reads(ir, &mut diagnostics);
    // `${{ run.steps.<id>.status }}` reads an upstream Step, and no `when:`
    // reads `run`.
    validate_status_reads(ir, &mut diagnostics);
    approve_when::validate_approve_when(ir, &mut diagnostics);
    condition_reads::validate_declared_reads(ir, &mut diagnostics);
    skip_when::validate_skip_when(ir, &mut diagnostics);
    refuse_status_in_guards(ir, &mut diagnostics);

    // A `${{ … }}` in a shell script whose value the check refuses there.
    diagnostics.extend(
        script_templates(ir)
            .into_iter()
            .filter(|(severity, _)| *severity == Severity::Error)
            .map(|(_, finding)| finding),
    );
    // Free text from outside in a `command` (ADR-0076, 2026-10-30).
    diagnostics.extend(command_values(ir));

    // Cycle detection over needs edges (Kahn's algorithm). Only run when the
    // graph is well-formed enough to be meaningful (no dangling edges).
    if diagnostics.is_empty() {
        if let Some(cycle) = find_cycle(&ir.steps) {
            diagnostics.push(format!(
                "dependency cycle among steps: {}",
                cycle.join(" -> ")
            ));
        }
    }

    if diagnostics.is_empty() {
        Ok(())
    } else {
        Err(diagnostics)
    }
}

/// Return the members of a dependency cycle if one exists (edge: step -> each of
/// its `needs`). Uses Kahn's algorithm; the leftover nodes after repeatedly
/// removing zero-indegree nodes are exactly those on or feeding a cycle.
fn find_cycle(steps: &[StepSpec]) -> Option<Vec<String>> {
    let mut indegree: BTreeMap<&str, usize> = steps.iter().map(|s| (s.id.as_str(), 0)).collect();
    // dependents[x] = steps that need x (edges to relax when x is removed).
    let mut dependents: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for step in steps {
        for need in &step.needs.0 {
            *indegree.get_mut(step.id.as_str()).unwrap() += 1;
            dependents
                .entry(need.as_str())
                .or_default()
                .push(step.id.as_str());
        }
    }

    let mut queue: Vec<&str> = indegree
        .iter()
        .filter(|(_, &d)| d == 0)
        .map(|(&id, _)| id)
        .collect();
    let mut removed = 0usize;
    while let Some(node) = queue.pop() {
        removed += 1;
        for &dep in dependents.get(node).map(|v| v.as_slice()).unwrap_or(&[]) {
            let d = indegree.get_mut(dep).unwrap();
            *d -= 1;
            if *d == 0 {
                queue.push(dep);
            }
        }
    }

    if removed == steps.len() {
        return None;
    }
    // Remaining nodes (indegree > 0) are on or feed the cycle; report them sorted
    // for a deterministic diagnostic.
    let mut in_cycle: Vec<String> = indegree
        .iter()
        .filter(|(_, &d)| d > 0)
        .map(|(&id, _)| id.to_string())
        .collect();
    in_cycle.sort();
    Some(in_cycle)
}
