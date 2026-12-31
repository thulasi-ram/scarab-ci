//! Admission: compiling the pipeline with its installed libraries, deciding
//! whether the Run may start (Environment rules, libraries, forge tokens,
//! policies, Fork Run approval), and recording a refusal or a compile
//! failure as a refused Run.

use scarab_engine::{Clock, Db, DbError, EventKind, EventPayload, RunId, Timestamp, EVENT_VERSION};
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;
use uuid::Uuid;

use crate::base::error::{ApiError, JsonBody};
use crate::base::run_facts::{may_skip_approval, trigger_is_fork_code};
use crate::exec::cloud_identity::IdentityLookup;
use crate::exec::forge_token;
use crate::govern::libraries;
use crate::govern::policy_checkpoints;
use crate::launch::connections::GateConnections;
use crate::launch::file_inputs::CheckedFiles;
use crate::launch::given_inputs::GivenInputs;
use crate::launch::governance::{
    admission_refusal_message, admit_steps, resolve_governance, run_cache_scope, Admission,
    AdmissionPorts, AdmissionRefusal, AdmittedFacts, PlacementAdmission, RunGovernance, RunPorts,
};
use crate::launch::library_permissions;
use crate::launch::origin::{
    forge_read_retried, origin_sha, repo_page_path, run_id_for, TriggerError,
};
use crate::launch::persist::{
    concurrency_group_key, end_unanswered_start, persist_run_from_ir, Persisted, PipelineRead,
    RunClaim, RunRow,
};
use crate::plugin;

/// Record on `run` that a `when:` needed `event.changed_paths` while they
/// were unknown, and so counted as true (git-bug 418f55e): one line in the
/// Run's event log naming the reason and where, so a path filter that was
/// not applied is never silent. Nothing is recorded when the paths are known
/// or no `when:` needed them. `params` are the Run's launch parameters, which
/// a library's `when:` may read through its inputs. Best effort, like the
/// follow-up record.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn record_path_filter_note(
    db: &dyn Db,
    clock: &dyn Clock,
    run: &RunId,
    ir: &scarab_pipeline::PipelineIr,
    kind: &str,
    ctx: &serde_json::Value,
    params: &std::collections::BTreeMap<String, serde_json::Value>,
    paths: &scarab_forge::ChangedPaths,
) {
    let scarab_forge::ChangedPaths::Unknown(why) = paths else {
        return;
    };
    let places = match scarab_pipeline::changed_paths_unapplied_with_params(ir, kind, ctx, params) {
        Ok(p) if !p.is_empty() => p,
        _ => return,
    };
    let note = format!(
        "changed paths unknown: {}; the path filter in `when:` was not applied ({})",
        why.reason(),
        places.join(", ")
    );
    let recorded = db
        .append_event(&EventKind {
            version: EVENT_VERSION,
            run: run.clone(),
            kind: EventPayload::Raw(serde_json::json!({ "note": note })),
            at: clock.now().await,
        })
        .await;
    if let Err(e) = recorded {
        tracing::warn!(run = %run.0, error = %e, "recording a Run's path filter note failed");
    }
}

/// One compile error with the fields a reader acts on: the Step,
/// the command index and the template it reads, and for a library Step the
/// library and the caller's binding. `message` is the compiler's text.
#[derive(Debug, Clone, Serialize, Deserialize, ToSchema)]
pub struct CompileErrorDto {
    /// `command_value` (a `command` argument reads free text from outside
    /// the Pipeline), `script_template` (a `${{ … }}` in a script) or
    /// `other`.
    pub kind: String,
    /// The Step in the Pipeline file; for a library Step, the invoke Step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub step: Option<String>,
    /// For a library Step: the library (its installed name or a path).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library: Option<String>,
    /// For a library Step: its id inside the library.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub library_step: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command_index: Option<u32>,
    /// The `${{ … }}` the argument reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<String>,
    /// For a library Step: the library input the caller binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<String>,
    /// For a library Step: the caller's `with:` value for `input`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bound: Option<String>,
    pub message: String,
}

impl From<scarab_pipeline::diagnostic::Diagnostic> for CompileErrorDto {
    fn from(d: scarab_pipeline::diagnostic::Diagnostic) -> Self {
        use scarab_pipeline::diagnostic::DiagnosticKind;
        CompileErrorDto {
            kind: match d.kind {
                DiagnosticKind::CommandValue => "command_value",
                DiagnosticKind::ScriptTemplate => "script_template",
                DiagnosticKind::Other => "other",
            }
            .to_string(),
            step: d.step,
            library: d.library,
            library_step: d.library_step,
            command_index: d.command_index.and_then(|i| u32::try_from(i).ok()),
            read: d.read,
            input: d.input,
            bound: d.bound,
            message: d.message,
        }
    }
}

/// `400` body for a Pipeline that does not compile: the whole text, as a
/// plain-text 400 carried it before, and each error with its fields.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct CompileErrorResponse {
    /// Always `compile_failed`.
    pub code: String,
    pub message: String,
    /// The commit the Pipeline was read at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    pub errors: Vec<CompileErrorDto>,
}

impl CompileErrorDto {
    /// A refusal that is not a compile error: its message only.
    pub fn other(message: String) -> Self {
        CompileErrorDto {
            kind: "other".into(),
            step: None,
            library: None,
            library_step: None,
            command_index: None,
            read: None,
            input: None,
            bound: None,
            message,
        }
    }
}

impl CompileErrorResponse {
    /// The response for a compile failure's text.
    pub fn from_text(message: String, sha: Option<String>) -> Self {
        CompileErrorResponse {
            code: "compile_failed".into(),
            errors: compile_errors(&message),
            message,
            sha,
        }
    }

    /// This response as the `400` it is answered with.
    pub(crate) fn into_api_error(self) -> ApiError {
        match JsonBody::of(&self) {
            Ok(body) => ApiError::Compile(body),
            Err(e) => e,
        }
    }
}

/// Each compile error in a compile failure's text, with its fields.
pub fn compile_errors(text: &str) -> Vec<CompileErrorDto> {
    let text = text.strip_prefix("pipeline: ").unwrap_or(text);
    scarab_pipeline::diagnostic::diagnostics(text)
        .into_iter()
        .map(Into::into)
        .collect()
}

/// Pre-fetch a pipeline's transitive `invoke:` library sources at `read_ref`
/// (ADR-0038) and compile the authored `yaml` against them. Compilation is pure;
/// the I/O — fetching the referenced `.scarab/**` sources at the ref — happens
/// here. `invoke_refs` returns only path-safe keys; the fetch is **transitive**
/// (a library referenced by a library is fetched too) via a `seen`-guarded
/// worklist so an invoke cycle terminates (the cycle itself is reported by
/// compile). A library that vanished between list and read surfaces as a compile
/// diagnostic ("no library found at …"), not a fetch error.
///
/// `lib:` targets resolve against `installed`, the org's installed libraries
/// ([`installed_libraries`]); nothing is fetched for them (ADR-0076 §1).
///
/// Shared by [`trigger_run_from_event`] (looping over discovered pipelines) and
/// [`dispatch_run`] (one named pipeline) so both produce byte-identical IR.
pub(crate) async fn prefetch_libs_and_compile(
    forge: &dyn scarab_forge::ForgePort,
    repo: &scarab_forge::RepoRef,
    read_ref: &str,
    yaml: &str,
    installed: &scarab_pipeline::Libraries,
) -> Result<scarab_pipeline::PipelineIr, TriggerError> {
    let mut libs = std::collections::BTreeMap::new();
    let mut seen = std::collections::BTreeSet::new();
    let mut worklist: Vec<String> = scarab_pipeline::invoke_refs(yaml);
    while let Some(lib_path) = worklist.pop() {
        if !seen.insert(lib_path.clone()) {
            continue;
        }
        let file = lib_path.as_str();
        match forge_read_retried(|| forge.read_file_at_ref(repo, read_ref, file)).await {
            Ok(bytes) => {
                let src = String::from_utf8(bytes).map_err(|_| TriggerError::NotUtf8)?;
                worklist.extend(scarab_pipeline::invoke_refs(&src));
                libs.insert(lib_path, src);
            }
            // Not there: compile reports "no library found at ...".
            Err(scarab_forge::ForgeError::NotFound(_)) => continue,
            // A forge that failed three times says nothing about the file:
            // compiling without it would refuse the Pipeline for an outage.
            Err(e) => return Err(TriggerError::Forge(e)),
        }
    }
    let libraries = scarab_pipeline::Libraries {
        files: libs,
        ..installed.clone()
    };
    let (ir, warnings) = compile_bounded(yaml.to_string(), libraries)
        .await
        .map_err(TriggerError::Pipeline)?;
    // Non-fatal lint diagnostics (ADR-0045), surfaced on the compile path —
    // warnings only, never failures.
    for warning in warnings {
        tracing::warn!(lint = %warning, "pipeline lint");
    }
    Ok(ir)
}

/// What `lib:` and `plugin:` resolve to in `org` (ADR-0076 §4, §7): its
/// installed libraries, and the gates of its plugin installations that may
/// resolve gates. `files` is left empty for the caller. A store failure is an
/// error, so a Pipeline is never compiled as if something were not
/// installed.
pub(crate) async fn installed_libraries(
    libraries: Option<&dyn scarab_policy::library::LibraryStore>,
    plugins: Option<&dyn scarab_plugin::PluginStore>,
    org: &str,
) -> Result<scarab_pipeline::Libraries, DbError> {
    let installed = match libraries {
        Some(l) => l
            .installed_for_compile(org)
            .await
            .map_err(|e| DbError::Other(format!("library store: {e}")))?,
        None => Default::default(),
    };
    let plugins = match plugins {
        Some(p) => plugin::admin::gates_for_compile(p, org).await?,
        None => Default::default(),
    };
    Ok(scarab_pipeline::Libraries {
        files: Default::default(),
        installed,
        plugin_gates: plugins.gates,
        unusable_plugins: plugins.unusable,
    })
}

/// The longest the server waits for one Pipeline compile.
pub(crate) const COMPILE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Compile `yaml` against `libraries` (the `file:` sources read at the
/// caller's ref and the org's installed libraries) and lint it, on a
/// blocking thread so a compile never holds an async worker, waiting at
/// most [`COMPILE_TIMEOUT`]. Every compile the server runs goes through
/// here. The compiler bounds its own work (source and IR size, matrix and
/// invoke limits), so a compile that times out still ends; its thread is
/// left to finish and its result dropped. A compile error, a timeout and a
/// panic in the compiler are each an `Err` with the reason.
pub(crate) async fn compile_bounded(
    yaml: String,
    libraries: scarab_pipeline::Libraries,
) -> Result<(scarab_pipeline::PipelineIr, Vec<String>), String> {
    let compiled = off_runtime(COMPILE_TIMEOUT, move || {
        scarab_pipeline::compile_with_libraries(&yaml, &libraries).map(|ir| {
            let warnings = scarab_pipeline::lint(&ir);
            (ir, warnings)
        })
    })
    .await
    .map_err(|why| format!("the pipeline compiler {why}"))?;
    compiled.map_err(|e| e.to_string())
}

/// Run `f` on a blocking thread, waiting at most `timeout`. `Err` says why
/// there is no result: `f` panicked, or did not finish in time (its thread
/// is left to finish).
async fn off_runtime<T: Send + 'static>(
    timeout: std::time::Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, String> {
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(f)).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(format!("stopped: {e}")),
        Err(_) => Err(format!(
            "did not finish within {} seconds",
            timeout.as_secs_f64()
        )),
    }
}

/// [`admit_unrecorded`], recording a refusal (other than a ref an
/// Environment does not allow, which is the rule working) so the Runs list
/// can show it (ADR-0076).
#[allow(clippy::too_many_arguments)]
pub(crate) async fn admit_and_create_run(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    read: PipelineRead<'_>,
    guarded_off: &scarab_pipeline::GuardedOff,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    claim: RunClaim<'_>,
    given: GivenInputs<'_>,
) -> Result<Admission, TriggerError> {
    let admission = admit_unrecorded(
        forge,
        db,
        clock,
        ports,
        event,
        ir,
        path,
        read,
        guarded_off,
        params,
        claim,
        given,
    )
    .await?;
    // On the webhook path the caller records the refusal with its delivery
    // outcome, in one transaction (ADR-0083 §2).
    if let RunClaim::Delivery(_) = claim {
        return Ok(admission);
    }
    if let (Admission::Refused(refusal), Some(repo)) = (&admission, event.repo()) {
        if let Some((kind, message, errors)) =
            admission_refusal_record(refusal, &repo.owner, &repo.name)
        {
            record_refusal(db, clock, event, path, kind, message, &errors).await;
        }
    }
    Ok(admission)
}

/// The refused-Run row of an admission refusal: its reason kind, message
/// and errors. `None` for a ref an Environment does not allow, which is the
/// rule working and is not recorded.
pub(crate) fn admission_refusal_record(
    refusal: &AdmissionRefusal,
    org: &str,
    project: &str,
) -> Option<(&'static str, String, Vec<CompileErrorDto>)> {
    let (kind, messages): (&str, &[String]) = match refusal {
        AdmissionRefusal::RefNotAllowed => return None,
        AdmissionRefusal::UnknownEnvironment { .. } | AdmissionRefusal::NotEligible { .. } => {
            ("environment", &[])
        }
        AdmissionRefusal::PolicyDenied { messages, .. } => ("policy", messages),
        AdmissionRefusal::LibraryYanked { messages } => ("yanked", messages),
        AdmissionRefusal::EventField { messages } => ("event_field", messages),
        AdmissionRefusal::ForgeToken { messages } => ("forge_token", messages),
        AdmissionRefusal::Sandbox { messages } => ("sandbox", messages),
        AdmissionRefusal::RegistryCredential { messages } => ("registry_credential", messages),
        AdmissionRefusal::CloudIdentity { messages } => ("cloud_identity", messages),
        AdmissionRefusal::LibraryPermission { messages } => ("library_permission", messages),
        AdmissionRefusal::ApprovalGate { messages } => ("approval_gate", messages),
        AdmissionRefusal::FileInput { messages } => ("file_input", messages),
        AdmissionRefusal::SecretInput { messages } => ("secret_input", messages),
        AdmissionRefusal::PluginConnection { messages } => ("plugin_connection", messages),
        AdmissionRefusal::StepPrivileges { messages } => ("step_privileges", messages),
    };
    let message = admission_refusal_message(refusal, org, project);
    let errors: Vec<CompileErrorDto> = if messages.is_empty() {
        vec![CompileErrorDto::other(message.clone())]
    } else {
        messages
            .iter()
            .cloned()
            .map(CompileErrorDto::other)
            .collect()
    };
    Some((kind, message, errors))
}

/// Record that `event` did not become a Run of `pipeline` (ADR-0076). Best
/// effort: a failed write is logged and changes nothing about the refusal.
pub(crate) async fn record_refusal(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    pipeline: &str,
    reason_kind: &str,
    message: String,
    errors: &[CompileErrorDto],
) {
    let now = clock.now().await;
    let Some(refused) = refused_run_row(event, pipeline, reason_kind, message, errors, now) else {
        return;
    };
    if let Err(e) = db.record_refused_run(&refused).await {
        tracing::warn!(
            org = %refused.org,
            project = %refused.project,
            pipeline = %refused.pipeline,
            error = %e,
            "recording a refused Run failed"
        );
    }
}

/// The refused-Run row recording that `event` did not become a Run of
/// `pipeline` (ADR-0076), or `None` for an event with no repository.
pub(crate) fn refused_run_row(
    event: &scarab_forge::Event,
    pipeline: &str,
    reason_kind: &str,
    message: String,
    errors: &[CompileErrorDto],
    now: Timestamp,
) -> Option<scarab_engine::RefusedRun> {
    let repo = event.repo()?;
    Some(scarab_engine::RefusedRun {
        id: 0,
        org: repo.owner.clone(),
        project: repo.name.clone(),
        pipeline: pipeline.to_string(),
        trigger_kind: event.trigger_kind().as_str().to_string(),
        actor: event.actor().map(str::to_string),
        git_ref: event.protection_ref(),
        sha: origin_sha(event),
        title: event.trigger_title(),
        reason_kind: reason_kind.to_string(),
        message,
        errors: serde_json::to_value(errors).unwrap_or(serde_json::Value::Array(Vec::new())),
        created_at: now,
    })
}

/// Record a Pipeline that did not compile for `event`, and pass the error on.
pub(crate) async fn record_compile_failure<T>(
    db: &dyn Db,
    clock: &dyn Clock,
    event: &scarab_forge::Event,
    pipeline: &str,
    compiled: Result<T, TriggerError>,
) -> Result<T, TriggerError> {
    if let Err(TriggerError::Pipeline(text)) = &compiled {
        let message = format!("pipeline: {text}");
        let errors = compile_errors(&message);
        record_refusal(db, clock, event, pipeline, "compile", message, &errors).await;
    }
    compiled
}

/// The `failure` status text and link for an admission refusal: what an
/// org admin must do and the org's Environment settings for an Environment
/// refusal, the refusal's message and the repository page (where the
/// refused Run is listed) for every other one.
///
/// `RefNotAllowed` posts nothing: it is a branch-scoped Environment
/// ignoring other branches, and a red status on every feature branch push
/// would say nothing new.
pub(crate) fn admission_refusal_status(
    refusal: &AdmissionRefusal,
    org: &str,
    project: &str,
) -> Option<(String, String)> {
    match refusal {
        AdmissionRefusal::RefNotAllowed => None,
        AdmissionRefusal::UnknownEnvironment { environment } => Some((
            format!(
                "environment `{environment}` does not exist in org `{org}`: an org admin must \
                 create it and make `{project}` eligible"
            ),
            format!("/orgs/{org}/settings/environments"),
        )),
        AdmissionRefusal::NotEligible { environment } => Some((
            format!(
                "`{project}` may not deploy to environment `{environment}`: an org admin must \
                 make `{project}` eligible"
            ),
            format!("/orgs/{org}/settings/environments/{environment}"),
        )),
        AdmissionRefusal::PolicyDenied { .. }
        | AdmissionRefusal::LibraryYanked { .. }
        | AdmissionRefusal::EventField { .. }
        | AdmissionRefusal::ForgeToken { .. }
        | AdmissionRefusal::Sandbox { .. }
        | AdmissionRefusal::RegistryCredential { .. }
        | AdmissionRefusal::CloudIdentity { .. }
        | AdmissionRefusal::LibraryPermission { .. }
        | AdmissionRefusal::ApprovalGate { .. }
        | AdmissionRefusal::FileInput { .. }
        | AdmissionRefusal::SecretInput { .. }
        | AdmissionRefusal::PluginConnection { .. }
        | AdmissionRefusal::StepPrivileges { .. } => Some((
            admission_refusal_message(refusal, org, project),
            repo_page_path(org, project),
        )),
    }
}

/// Resolve the target Environment's governance, refuse an unknown
/// Environment, an ineligible Project or a disallowed ref, enforce
/// `require_reason`, admit per-step privilege grants, and durably create the
/// run for a single compiled pipeline — the admission primitive shared by the
/// webhook trigger path and [`dispatch_run`]. A refusal is
/// [`Admission::Refused`] (the caller decides whether it is a warned skip or
/// a hard error); nothing is persisted for it.
///
/// A dispatch is a *trigger, never authority* (ADR-0043 §6): it rides the exact
/// same Environment protection (approvers, wait timer, allowed-refs, concurrency)
/// as a webhook deploy — there is no gate-bypass here. `params`, when supplied,
/// are the already-resolved launch parameters frozen onto the run (ADR-0043 §5).
#[allow(clippy::too_many_arguments)] // a cohesive admission routine; splitting hides the flow
async fn admit_unrecorded(
    forge: &dyn scarab_forge::ForgePort,
    db: &dyn Db,
    clock: &dyn Clock,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    read: PipelineRead<'_>,
    guarded_off: &scarab_pipeline::GuardedOff,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    claim: RunClaim<'_>,
    given: GivenInputs<'_>,
) -> Result<Admission, TriggerError> {
    // `given` (ADR 0096 §3, 0108): a dispatch's file and secret inputs,
    // checked before this is called; the Policies read them, and persisting
    // claims and stores them once the Run's first row exists. A Pipeline with
    // one started without it is refused first.
    if let Some(refusal) = given.refusal(ir, event.is_fork_code()) {
        return Ok(Admission::Refused(refusal));
    }
    //
    // `guarded_off` (ADR 0093): the Steps the Run leaves out by their
    // `when:`, decided once by the caller and passed to every check below.
    // A check about running a Step leaves them out; a check about the file
    // (a yanked library, the `run.create` Policies) sees every Step.
    //
    // Both callers pass a repo-aware event (webhook events carry a repo; dispatch
    // builds a repo+ref Manual/Api event, ADR-0043).
    let repo = event
        .repo()
        .ok_or_else(|| TriggerError::Pipeline("event carries no repository".into()))?;
    // A library Step's `registry_auth` taken from an input is decided first,
    // so every check below and the stored Run read the decided value.
    // So is each plugin gate connection taken from an input (ADR 0097 §9),
    // and whether a library Step asks for a cloud identity (ADR 0099 §1).
    let (decided, registry_auth_off) = registry_auth_ir(ir, params, ports.placement);
    let decided = crate::launch::connections::connections_ir(decided, params);
    let decided = library_permissions::identity_if_ir(decided, params);
    let ir: &scarab_pipeline::PipelineIr = &decided;

    let gov = match admission_before_policies(ports.governance, event, ir, repo).await? {
        Ok(gov) => gov,
        Err(refusal) => return Ok(Admission::Refused(refusal)),
    };
    // Every check of the Run's cloud identities below reads one lookup, so
    // they agree on what a name means.
    let mut run_ports = ports.for_run(repo, &gov);
    // What each library Step gets of the permissions its library lists (ADR
    // 0099 §6), before the approval gate below: a Step left without an
    // optional identity does not ask for one.
    let library = match library_permissions::decide(
        Some(forge),
        &mut run_ports,
        event,
        repo,
        std::borrow::Cow::Borrowed(ir),
        &gov,
        guarded_off,
    )
    .await?
    {
        Ok(decided) => decided,
        Err(refusal) => return Ok(Admission::Refused(refusal)),
    };
    // Which of them need no approval, before the gate is added in front of
    // the Steps that need one.
    let ir = before_approval_ir(db, event, &library.ir, &gov, &mut run_ports.identities).await?;
    let ir: &scarab_pipeline::PipelineIr = &ir;
    // Who starts the Run, as a Principal: the `run.create` Policies read it,
    // and the Run keeps it for the `gate.resolve` Policies. A follow-up
    // names no one of its own to `run.create`, and keeps the starter of the
    // Run that finished, so a chain is started by whoever started its first
    // Run. A store failure is an error, so no Policy is evaluated as if the
    // Run had no starter.
    let linked = ports.links.principal_of(event, repo).await?;
    let started_by = match event {
        scarab_forge::Event::Upstream { run, .. } => {
            policy_checkpoints::run_started_by(db, &RunId(run.clone())).await?
        }
        _ => linked.clone(),
    };
    // ADR-0078 §1-3: the Environment adds its approval gate (or refuses the
    // Run), and every `manual` gate is marked an Environment approval gate
    // or not — before anything below reads the Run's Steps, so the Policies
    // and the stored Run see the gate.
    let (ir, gate_requirement) = match environment_approval_ir(ir, &gov, guarded_off) {
        Ok(decided) => decided,
        Err((refusal, result)) => {
            // The engine's decision records the refusal in the org's decision
            // log; the Run is refused as the rule says (missing-gate mode
            // `refuse`, or a condition on an approval gate), whatever else the
            // decision holds.
            if let Some(policies) = ports.policies {
                let run = run_id_for(event, path);
                let now = clock.now().await;
                // Denied by the rule's own result: the refusal stays
                // `ApprovalGate`, not a Policy refusal.
                let _denied = consult_run_create(
                    policies,
                    linked.clone(),
                    event,
                    ir,
                    path,
                    repo,
                    &gov,
                    &run,
                    None,
                    now,
                    params,
                    given,
                    &serde_json::Map::new(),
                    // Not checked yet: the refused Run's input names no
                    // chosen connection.
                    &GateConnections::new(),
                    guarded_off,
                    vec![result],
                )
                .await?;
            }
            return Ok(Admission::Refused(refusal));
        }
    };
    // ADR-0086 §9: then the Fork Run approval gate, in front of every root
    // Step, so it is in front of a gate the Environment added as a root too.
    // The Policies and the stored Run see it.
    let ir = fork_run_approval_ir(db, ports.fork_run_approval, event, &repo.owner, ir).await?;
    let ir = &ir;

    // The library and credential PolicyInvariants, before any Policy is
    // consulted; the policy test runs the same ones.
    let LibraryAdmission {
        clone_url,
        tokens,
        sandbox,
        registry,
        connections,
    } = match library_admission(
        Some(forge),
        &mut run_ports,
        event,
        repo,
        ir,
        &gov,
        guarded_off,
    )
    .await?
    {
        Ok(admitted) => admitted,
        Err(refusal) => return Ok(Admission::Refused(refusal)),
    };
    // ADR-0076 §9: the `event` values the Pipeline's templates read, checked
    // and fixed now, before any Policy is consulted. A guarded-off Step's
    // templates never render, so what they read is not refused (ADR 0093).
    let facts = match forge_token::event_facts(event, clone_url.as_deref(), ir, guarded_off) {
        Ok(facts) => facts,
        Err(messages) => {
            return Ok(Admission::Refused(AdmissionRefusal::EventField {
                messages,
            }))
        }
    };
    let shipped_overlay_keys = scarab_executor_k8s::AuthorOverlayConfig::default();
    let author_overlay = ports.author_overlay.unwrap_or(&shipped_overlay_keys);
    // Before the Policies: an allow decision may write the Run's first row,
    // and a Step refused after that leaves a Failed Run, which a webhook
    // delivery reports as an error its forge sends again.
    if let Err(refusal) = admit_steps(
        ir,
        guarded_off,
        &gov,
        params.unwrap_or(&Default::default()),
        &facts,
        PlacementAdmission {
            author_overlay,
            config: ports.placement,
            fork_code: event.is_fork_code(),
            repo: Some(repo),
        },
    ) {
        return Ok(Admission::Refused(refusal));
    }

    let now = clock.now().await;
    let run = run_id_for(event, path);
    let admitted = AdmittedFacts {
        event: &facts,
        trusted_only: &tokens.trusted_only,
        sandbox: &sandbox.trusted,
        registry: &registry,
        library: &library.steps,
        cache_scope: run_cache_scope(forge, event, ir, &gov).await,
        author_overlay,
        placement: ports.placement,
        registry_auth_off: &registry_auth_off,
        started_by: started_by.as_ref(),
        connections: &connections,
    };
    // Rendered before the Policies are consulted: a key that cannot be
    // rendered refuses the Run before an allow decision naming it is
    // recorded (git-bug bbc433e).
    let concurrency_group = concurrency_group_key(ir, event, params, &admitted)?;
    // ADR-0075: the `run.create` Policies, after the Environment's ref and
    // reason checks and before anything is persisted (`persist_run_from_ir`
    // is not atomic, so a deny after it would leave a partial Run). The run
    // id is minted first so an allow decision names the Run it admitted.
    // An allow decision and the Run's first row are written in one
    // transaction where the store holds both (git-bug bbc433e), so neither
    // exists without the other; a write failure after that row ends the Run
    // Failed, and the decision still names a real Run.
    let mut run_row_written = false;
    if let Some(policies) = ports.policies {
        let consulted = match consult_run_create(
            policies,
            linked.clone(),
            event,
            ir,
            path,
            repo,
            &gov,
            &run,
            Some(claim),
            now,
            params,
            given,
            &facts,
            &connections,
            guarded_off,
            gate_requirement.into_iter().collect(),
        )
        .await
        {
            Ok(consulted) => consulted,
            Err(e) => {
                if let RunClaim::StartKey(_) = claim {
                    end_unanswered_start(db, &run, e.to_string(), now).await;
                }
                return Err(e);
            }
        };
        match consulted {
            Ok(RunRow::Written) => run_row_written = true,
            Ok(RunRow::NotWritten) => {}
            Ok(RunRow::Claimed) => return Ok(Admission::Claimed),
            Err(refusal) => return Ok(Admission::Refused(refusal)),
        }
    }
    let persisted = persist_run_from_ir(
        db,
        &run,
        run_row_written,
        claim,
        ir,
        event,
        path,
        read,
        &gov,
        guarded_off,
        params,
        given,
        &admitted,
        concurrency_group.as_deref(),
        now,
    )
    .await?;
    Ok(match persisted {
        Persisted::Created => Admission::Created(run),
        Persisted::Claimed => Admission::Claimed,
        Persisted::Ended => Admission::Ended(run),
    })
}

/// `ir` with each library Step's `registry_auth: ${{ inputs.<name> }}`
/// decided from the Run's launch parameters `params`
/// ([`scarab_pipeline::decide_registry_auth`]), and the ids of the Steps
/// decided `false`; `ir` itself when no Step takes it from an input. A Step
/// decided `false` asks for no registry credential and gets no notice that
/// it got none. A placement profile it names that carries a registry
/// credential is left out: here, from the stored list, when the server holds
/// the placement config, so `placement_profiles: { push: [ecr-push] }` beside
/// `push: false` does not refuse the Run; and by the executor at launch
/// otherwise (`StepSpec::registry_auth_decided_off`). Run creation and the
/// policy test both call it.
pub(crate) fn registry_auth_ir<'a>(
    ir: &'a scarab_pipeline::PipelineIr,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    placement: Option<&scarab_executor_k8s::PlacementConfig>,
) -> (
    std::borrow::Cow<'a, scarab_pipeline::PipelineIr>,
    Vec<String>,
) {
    use std::borrow::Cow;
    if !ir
        .steps
        .iter()
        .any(|s| matches!(s.registry_auth, scarab_pipeline::RegistryAuth::Input(_)))
    {
        return (Cow::Borrowed(ir), Vec::new());
    }
    let mut ir = ir.clone();
    let off = scarab_pipeline::decide_registry_auth(&mut ir, params.unwrap_or(&Default::default()));
    if let Some(placement) = placement {
        for step in ir.steps.iter_mut().filter(|s| off.contains(&s.id)) {
            if let scarab_pipeline::PlacementProfiles::List(names) = &mut step.placement_profiles {
                names.retain(|name| !placement.carries_registry_credential(name));
            }
        }
    }
    (Cow::Owned(ir), off)
}

/// What the library and credential PolicyInvariants decided for a Run
/// ([`library_admission`]).
pub(crate) struct LibraryAdmission {
    /// The repository's clone URL ([`forge_token::repo_clone_url`]).
    clone_url: Option<String>,
    tokens: forge_token::ForgeTokenAdmission,
    sandbox: forge_token::SandboxAdmission,
    registry: forge_token::RegistryAdmission,
    /// Each plugin gate's chosen connections (ADR 0097 §3).
    connections: GateConnections,
}

impl LibraryAdmission {
    /// The repository's clone URL, which the Run's `event.repo.clone_url`
    /// holds.
    pub(crate) fn clone_url(&self) -> Option<&str> {
        self.clone_url.as_deref()
    }

    /// Each plugin gate's chosen connections, which the `run.create`
    /// input lists.
    pub(crate) fn connections(&self) -> &GateConnections {
        &self.connections
    }
}

/// The fixed checks Run creation makes on a Run's Steps before any Policy
/// is consulted, in this order: a yanked library version (ADR-0076 §6),
/// each plugin gate's chosen connections (ADR 0097 §3, §5, §9,
/// [`gate_connections`](crate::launch::connections::gate_connections)),
/// which Steps may receive a forge credential (ADR-0076 §9), which may run
/// in the sandbox, which may receive a registry credential (ADR-0018,
/// amendment of 2026-11-12), and whether each cloud identity a Step asks
/// for can be given, beside its others (ADR-0090). The yank check is about the file and sees
/// every Step; the others are about running a Step and leave out each Step
/// in `guarded_off` (ADR 0093), which never runs in the Run. Run creation
/// and the policy test (`scarab validate --server`) both call it, so the
/// test refuses what Run creation refuses. `forge` `None` is a forge that
/// cannot say whether it mints tokens, which only refuses more. A store
/// failure is an `Err`.
pub(crate) async fn library_admission(
    forge: Option<&dyn scarab_forge::ForgePort>,
    run: &mut RunPorts<'_>,
    event: &scarab_forge::Event,
    repo: &scarab_forge::RepoRef,
    ir: &scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
    guarded_off: &scarab_pipeline::GuardedOff,
) -> Result<Result<LibraryAdmission, AdmissionRefusal>, TriggerError> {
    let RunPorts { ports, identities } = run;
    let store = |e: String| TriggerError::Db(DbError::Other(e));
    if let Some(libraries) = ports.libraries {
        let items: Vec<(String, &[scarab_pipeline::OriginEntry])> = ir
            .steps
            .iter()
            .map(|s| (format!("`{}`", s.id), s.origin.as_slice()))
            .collect();
        let messages = libraries::yank_refusals_for(libraries, &repo.owner, &items)
            .await
            .map_err(|e| store(format!("library store: {e}")))?;
        if !messages.is_empty() {
            return Ok(Err(AdmissionRefusal::LibraryYanked { messages }));
        }
    }
    let connections = match crate::launch::connections::gate_connections(
        ports.plugins,
        &repo.owner,
        ir,
        guarded_off,
    )
    .await
    .map_err(store)?
    {
        Ok(connections) => connections,
        Err(messages) => return Ok(Err(AdmissionRefusal::PluginConnection { messages })),
    };
    let clone_url = forge_token::repo_clone_url(event, ports.connections)
        .await
        .map_err(store)?;
    let write = match gov.protection() {
        Some(p) => forge_token::WriteGovernance {
            restricts_refs: !p.unrestricted_refs(),
        },
        None => forge_token::WriteGovernance::default(),
    };
    let fork = event.is_fork_code() || gov.locked_out();
    let tokens = forge_token::forge_token_refusals(
        forge,
        ports.libraries,
        &repo.owner,
        repo,
        clone_url.as_deref(),
        ir,
        guarded_off,
        fork,
        write,
    )
    .await
    .map_err(store)?;
    if !tokens.refusals.is_empty() {
        return Ok(Err(AdmissionRefusal::ForgeToken {
            messages: tokens.refusals,
        }));
    }
    let sandbox = forge_token::sandbox_refusals(ports.libraries, &repo.owner, ir, guarded_off)
        .await
        .map_err(store)?;
    if !sandbox.refusals.is_empty() {
        return Ok(Err(AdmissionRefusal::Sandbox {
            messages: sandbox.refusals,
        }));
    }
    let registry = forge_token::registry_libraries(ports.libraries, &repo.owner, ir, guarded_off)
        .await
        .map_err(store)?;
    if !registry.refusals.is_empty() {
        return Ok(Err(AdmissionRefusal::RegistryCredential {
            messages: registry.refusals,
        }));
    }
    let identities =
        crate::exec::cloud_identity::cloud_identity_refusals(identities, ir, guarded_off, fork)
            .await
            .map_err(|e| store(format!("cloud identity store: {e}")))?;
    if !identities.is_empty() {
        return Ok(Err(AdmissionRefusal::CloudIdentity {
            messages: identities,
        }));
    }
    Ok(Ok(LibraryAdmission {
        clone_url,
        tokens,
        sandbox,
        registry,
        connections,
    }))
}

/// `ir` with each Step's
/// [`identities_before_approval`](scarab_pipeline::StepSpec::identities_before_approval)
/// (ADR 0107): the cloud identities it asks for that an org admin marked usable
/// before approval, as `identities` finds them. None in a Run no Environment
/// governs, in one of fork code, and in one that may not skip approval
/// ([`may_skip_approval`]). A Step its `when:` leaves out of the Run has its
/// list too: a gate in front of it is an Environment approval gate or not
/// whatever `when:` says ([`environment_approval_gates`]), so without the list
/// it would count as one that needs the approval. It replaces what `ir` came
/// with, on every Step: only this may say that a Step needs no approval. Run
/// creation and the policy test both call it.
///
/// [`environment_approval_gates`]: scarab_policy::approval_gate::environment_approval_gates
pub(crate) async fn before_approval_ir<'a>(
    db: &dyn Db,
    event: &scarab_forge::Event,
    ir: &'a scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
    identities: &mut IdentityLookup<'_>,
) -> Result<std::borrow::Cow<'a, scarab_pipeline::PipelineIr>, TriggerError> {
    use std::borrow::Cow;
    let store = |e: String| TriggerError::Db(DbError::Other(e));
    let mut lists: Vec<Vec<String>> = vec![Vec::new(); ir.steps.len()];
    if gov.environment().is_some() && !gov.locked_out() && !event.is_fork_code() {
        for (step, list) in ir.steps.iter().zip(&mut lists) {
            for asked in &step.identities {
                let marked = identities.usable_before_approval(&asked.name).await;
                if marked.map_err(|e| store(format!("cloud identity store: {e}")))? {
                    list.push(asked.name.clone());
                }
            }
        }
        // Asked only for a Run that has a use for the answer.
        let any = lists.iter().any(|l| !l.is_empty());
        if any
            && !may_skip_approval(db, Some(&event.context()["event"]))
                .await
                .map_err(store)?
        {
            lists.iter_mut().for_each(Vec::clear);
        }
    }
    // A server that does not know the field refuses the Run's Steps, whoever
    // wrote the lists.
    let ir_version = if lists.iter().any(|l| !l.is_empty()) {
        ir.ir_version
            .max(scarab_pipeline::IR_VERSION_BEFORE_APPROVAL)
    } else {
        ir.ir_version
    };
    let mut steps = ir.steps.iter().zip(&lists);
    if ir_version == ir.ir_version
        && steps.all(|(step, list)| step.identities_before_approval == *list)
    {
        return Ok(Cow::Borrowed(ir));
    }
    let mut ir = ir.clone();
    ir.ir_version = ir_version;
    for (step, list) in ir.steps.iter_mut().zip(lists) {
        step.identities_before_approval = list;
    }
    Ok(Cow::Owned(ir))
}

/// `ir` as an Environment-governed Run stores it (ADR-0078 §1-3), decided by
/// the engine's built-in gate requirement
/// ([`gate_requirement`](scarab_policy::environment_rules::gate_requirement)).
/// Where the Environment has approvers and a Step uses its authority with no
/// `manual` gate upstream, the Environment adds one gate in front of the
/// earliest such Steps — or, in missing-gate mode `refuse`, the Run is
/// refused with the YAML to add. Then every `manual` gate is marked with
/// whether it is an Environment approval gate, and a Run whose Environment
/// approval gate has a `gate.approve_when` is refused, naming the gate
/// (ADR-0091 §2). An ungoverned Run is returned as it is.
///
/// The rule's result, when it applies, goes into the Run's `run.create`
/// decision; a refusal carries it, so the refused Run's decision records it.
#[allow(clippy::result_large_err)]
pub(crate) fn environment_approval_ir(
    ir: &scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
    guarded_off: &scarab_pipeline::GuardedOff,
) -> Result<
    (
        scarab_pipeline::PipelineIr,
        Option<scarab_policy::decision::PolicyResult>,
    ),
    (AdmissionRefusal, scarab_policy::decision::PolicyResult),
> {
    let RunGovernance::Governed { environment, .. } = gov else {
        return Ok((ir.clone(), None));
    };
    let decided = scarab_policy::environment_rules::gate_requirement(
        ir,
        environment,
        gov.protection(),
        guarded_off,
    );
    match (decided.refusal, decided.result) {
        (Some(message), Some(result)) => Err((
            AdmissionRefusal::ApprovalGate {
                messages: vec![message],
            },
            result,
        )),
        (_, result) => {
            if let Some(scarab_policy::decision::PolicyOutcome::GateAdded { gate, fronts }) =
                result.as_ref().map(|r| &r.outcome)
            {
                tracing::info!(
                    environment = %environment,
                    gate = %gate,
                    fronts = ?fronts,
                    "the Environment added its approval gate to the Run"
                );
            }
            Ok((decided.ir, result))
        }
    }
}

/// Was the Run `trail` describes started by an app acting for someone, such
/// as an agent (ADR-0086 §9, Fork Run approval's `agent_started`)? `trail`
/// is the DelegationTrail Run creation records as the Run's origin
/// (`runs.origin_via`); `None` when no PrincipalToken started the Run (a
/// session, a forge event).
///
/// A Run an agent starts through a Plugin's delegated call (a
/// DelegatedCallerHandle, PluginApi) counts too: its trail names the Plugin
/// installation (`plugin_installation`), whatever the token's kind.
///
/// Fails closed: an `oauth` token counts, and so does a token kind this
/// binary does not know. Only an `issued` token that names no Plugin
/// installation does not.
fn started_by_an_agent(trail: Option<&scarab_forge::DelegationTrail>) -> bool {
    trail.is_some_and(|t| {
        scarab_identity::PrincipalTokenKind::parse(&t.token_kind)
            != Some(scarab_identity::PrincipalTokenKind::Issued)
            || t.plugin_installation.is_some()
    })
}

/// `ir` with the Fork Run approval gate (ADR-0086 §9) when `event` builds
/// fork code ([`trigger_is_fork_code`] on the trigger the Run records, the
/// check follow-ups and launches use) and `org`'s setting gates it: `all`
/// gates every Run of fork code, `agent_started` (the default, for an org
/// with no stored setting) one an app started ([`started_by_an_agent`]),
/// and `off` none. The gate is one `manual` gate in front of
/// every root Step, so nothing in the Run starts, its shared services
/// included, until someone with write on the repository releases it
/// ([`add_fork_run_approval_gate`](scarab_policy::fork_run_approval_gate::add_fork_run_approval_gate)).
/// It is a setting, not a Policy: no Policy adds a gate (ADR-0075). The gate
/// unlocks nothing: a released Run is still fork code, so Environment
/// secrets, registry credentials and cloud identities stay locked out. A
/// store that cannot answer refuses the Run: the gate is never skipped by
/// default. `store` `None` (a hand-built state): the default applies.
async fn fork_run_approval_ir(
    db: &dyn Db,
    store: Option<&dyn scarab_identity::ForkRunApprovalStore>,
    event: &scarab_forge::Event,
    org: &str,
    mut ir: scarab_pipeline::PipelineIr,
) -> Result<scarab_pipeline::PipelineIr, TriggerError> {
    if !trigger_is_fork_code(db, &event.context()["event"]).await? {
        return Ok(ir);
    }
    let setting = match store {
        Some(store) => store
            .fork_run_approval(org)
            .await
            .map_err(|e| {
                TriggerError::Db(DbError::Other(format!(
                    "fork run approval store: {e}; the Run was not created because the org's \
                     Fork Run approval setting could not be read"
                )))
            })?
            .unwrap_or_default(),
        None => scarab_identity::ForkRunApproval::default(),
    };
    if setting.gates(started_by_an_agent(event.delegation_trail())) {
        let gate = scarab_policy::fork_run_approval_gate::add_fork_run_approval_gate(
            &mut ir,
            scarab_identity::FORK_RUN_APPROVAL_SETTING_NAME,
        );
        tracing::info!(
            org,
            gate = %gate,
            setting = setting.as_str(),
            "Fork Run approval added its gate to a Run of fork code"
        );
    }
    Ok(ir)
}

/// The admission checks a Run passes before its `run.create` Policies are
/// consulted: resolve the target Environment's governance (refusing an
/// unknown Environment or an ineligible Project), then the Environment's
/// allowed refs and `require_reason`. Shared by [`admit_and_create_run`] and
/// the policy test API, so both answer for the same Run the same way.
pub(crate) async fn admission_before_policies(
    governance: Option<&dyn scarab_project::EnvironmentGovernanceStore>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    repo: &scarab_forge::RepoRef,
) -> Result<Result<RunGovernance, AdmissionRefusal>, TriggerError> {
    // ADR-0037/0039, ADR-0071: resolve the run's governance once (a deploy
    // pipeline targets an Environment; an ordinary CI run does not) — refusing
    // an unknown Environment or an ineligible Project outright. Then reject a
    // disallowed ref at creation (enforced even without an approver gate) and
    // admit per-step privilege grants against the Project's grant.
    let gov = match resolve_governance(governance, event, ir, repo).await? {
        Ok(gov) => gov,
        Err(refusal) => return Ok(Err(refusal)),
    };
    if let Some(p) = gov.protection() {
        // ADR-0037: match allowed_refs against the *symbolic* branch/tag ref
        // (`refs/heads/main`, `refs/tags/*`, …), NOT the immutable commit the
        // config is read at (`git_ref` above is a SHA for push/dispatch). An event
        // with no symbolic ref (cron/comment/upstream) is admitted only where no
        // layer restricts refs — fail-closed.
        //
        // ADR-0057 §3: a `require_reason` environment blocks a reasonless human
        // dispatch (manual/api) at the admission gate — a third guardrail beside
        // allowed_refs/approvers. `trigger_title()` is `None` exactly when a
        // manual/api dispatch carried no non-blank reason (slice C's canonical
        // empty-reason signal); push/PR/tag/release/cron/upstream are exempt via
        // `is_human_dispatch == false`. Unlike a disallowed ref (a refusal the
        // webhook path skips), a missing reason is an answerable request —
        // surface it fail-closed with a clear diagnostic (like a missing approval).
        let is_human_dispatch = matches!(
            event.trigger_kind(),
            scarab_forge::TriggerKind::Manual | scarab_forge::TriggerKind::Api
        );
        match p.admit_run(
            event.protection_ref().as_deref(),
            is_human_dispatch,
            event.trigger_title().is_some(),
        ) {
            Ok(()) => {}
            Err(scarab_project::RunRefusal::RefNotAllowed) => {
                return Ok(Err(AdmissionRefusal::RefNotAllowed))
            }
            Err(scarab_project::RunRefusal::ReasonRequired(violations)) => {
                return Err(TriggerError::ReasonRequired(violations.join("; ")))
            }
        }
    }
    Ok(Ok(gov))
}

/// A PolicyStore failure: refuse the Run (fail closed) rather than admit it
/// unchecked. A 500 on the webhook and dispatch paths, like a governance
/// store failure.
fn policy_store_err(e: scarab_policy::store::PolicyStoreError) -> TriggerError {
    TriggerError::Db(DbError::Other(format!(
        "policy store: {e}; the Run was not created because its Policies could not be checked"
    )))
}

/// The `run.create` trigger of `event` (ADR-0075 §2). For a manual or API
/// dispatch the actor is the authenticated Principal's handle (the dispatch
/// handler passes `principal.handle()`, ADR-0080 §4), so it is both
/// `trigger.principal` and the input's `principal`, with the id beside each. A webhook actor is a forge login: its `principal`
/// is `linked`, the Principal its immutable account id is pinned to through
/// identity links (ADR-0069, [`ActorLinks::principal_of`](crate::launch::governance::ActorLinks::principal_of)), or none.
fn run_create_trigger(
    event: &scarab_forge::Event,
    linked: Option<policy_checkpoints::Named>,
) -> (
    scarab_policy::run_create::Trigger,
    Option<policy_checkpoints::Named>,
) {
    use scarab_forge::{Event, TriggerKind as F};
    use scarab_policy::run_create::TriggerKind as P;
    let kind = match event.trigger_kind() {
        F::Push => P::Push,
        F::PullRequest => P::PullRequest,
        F::Tag => P::Tag,
        F::Release => P::Release,
        F::Comment => P::Comment,
        F::Cron => P::Cron,
        F::Manual => P::Manual,
        F::Api => P::Api,
        F::Upstream => P::Upstream,
    };
    // The Run's origin commit: one list of the events that carry one, so a
    // cron, tag or release Run's input has its commit too.
    let sha = origin_sha(event);
    let (principal, reason) = match event {
        Event::Manual { reason, .. } | Event::Api { reason, .. } => (
            linked,
            reason
                .clone()
                .filter(|r| !r.trim().is_empty())
                .map(scarab_policy::schema::FreeText),
        ),
        _ => (linked, None),
    };
    let trigger = scarab_policy::run_create::Trigger {
        kind,
        r#ref: event.protection_ref(),
        sha,
        fork: event.is_fork_code(),
        actor: event.actor().map(str::to_string),
        principal: principal.as_ref().map(|p| p.handle.clone()),
        principal_id: principal.as_ref().map(|p| p.id.clone()),
        reason,
    };
    (trigger, principal)
}

/// What a `run.create` consultation of `event` knows besides the Pipeline,
/// and what the Policies' `match` is evaluated against (ADR-0075 §2). The
/// facts are an `Err` when `now_ms` is out of range. `guarded_off` are the
/// Steps the Run leaves out by their `when:`, which the input marks.
/// `files` are its file inputs (none for the policy test, which takes no
/// Upload). Shared by admission and the policy test API; admission sets the
/// checked `event` values and each plugin gate's chosen connections on the
/// facts.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_create_facts(
    event: &scarab_forge::Event,
    linked: Option<policy_checkpoints::Named>,
    path: &str,
    repo: &scarab_forge::RepoRef,
    gov: &RunGovernance,
    now_ms: i64,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    files: Vec<scarab_policy::run_create::FileInput>,
    guarded_off: scarab_pipeline::GuardedOff,
) -> (
    Result<scarab_policy::run_create::RunCreateFacts, String>,
    scarab_policy::evaluate::MatchContext,
) {
    let environment = match gov {
        RunGovernance::Governed { environment, .. } => Some(environment.clone()),
        RunGovernance::Ungoverned => None,
    };
    let (trigger, principal) = run_create_trigger(event, linked);
    let ctx = scarab_policy::evaluate::MatchContext {
        project: repo.name.clone(),
        environment: environment.clone(),
        trigger_kind: trigger.kind,
    };
    let facts = scarab_policy::schema::Timestamp::from_unix_millis(now_ms)
        .ok_or_else(|| format!("the time {now_ms} is out of range"))
        .map(|time| scarab_policy::run_create::RunCreateFacts {
            org: repo.owner.clone(),
            project: repo.name.clone(),
            trigger,
            pipeline_path: path.to_string(),
            environment,
            principal: principal.as_ref().map(|p| p.handle.clone()),
            principal_id: principal.map(|p| p.id),
            time,
            params: params.cloned().unwrap_or_default(),
            event: serde_json::Map::new(),
            guarded_off,
            files,
            secrets: Vec::new(),
            gate_connections: Default::default(),
        });
    (facts, ctx)
}

/// The `run.create` input of `ir`, as a PolicyDecision records it; an `Err`
/// names the list or string cap the Run does not fit. CPU work: call it off
/// the async workers.
pub(crate) fn run_create_input(
    ir: &scarab_pipeline::PipelineIr,
    facts: scarab_policy::run_create::RunCreateFacts,
) -> Result<serde_json::Value, String> {
    scarab_policy::run_create::input_value(ir, facts).map_err(|e| e.to_string())
}

/// Consults the `run.create` Policies of `repo`'s org and Project for a
/// compiled Pipeline about to become Run `run` (ADR-0075 §2, §7, §9).
///
/// - No Policy at `run.create` and no plugin gate: nothing is evaluated or
///   recorded. A plugin gate is denied by the closed plugin default
///   ([`plugins_closed_default`](scarab_policy::evaluate::plugins_closed_default))
///   unless an org-level, enforced `plugins_allowed` setting lists it.
/// - Otherwise the decision is recorded: an allow with `run`, a deny with no
///   Run (the org's decision log). With `creates_run`, an allow is recorded
///   with the Run's first row where the store can (git-bug bbc433e); the
///   result says whether that row was written. A deny is an
///   [`AdmissionRefusal::PolicyDenied`] whose messages name their Policy.
/// - A stored Policy that no longer compiles denies when enforced and
///   matched ([`evaluate_stored`](scarab_policy::evaluate::evaluate_stored)).
/// - A Run over an input list or string cap cannot be checked: it is
///   refused, naming the cap, when an enforced Policy matches it, and
///   admitted otherwise. The plugin default reads the gates from `ir`, so it
///   denies an unlisted plugin gate either way.
/// - A store failure (loading or recording) is an error: no Run.
/// - `builtins` are the results of the engine's built-in Environment rules
///   for this Run ([`environment_approval_ir`]). When there is one, the
///   decision is made and recorded even with no Policy stored.
#[allow(clippy::too_many_arguments)]
async fn consult_run_create(
    policies: &dyn scarab_policy::store::PolicyStore,
    linked: Option<policy_checkpoints::Named>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    path: &str,
    repo: &scarab_forge::RepoRef,
    gov: &RunGovernance,
    run: &RunId,
    creates_run: Option<RunClaim<'_>>,
    now: scarab_engine::Timestamp,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    given: GivenInputs<'_>,
    event_facts: &serde_json::Map<String, serde_json::Value>,
    connections: &GateConnections,
    guarded_off: &scarab_pipeline::GuardedOff,
    builtins: Vec<scarab_policy::decision::PolicyResult>,
) -> Result<Result<RunRow, AdmissionRefusal>, TriggerError> {
    use scarab_policy::evaluate::evaluate_with_builtins;
    use scarab_policy::policy::Checkpoint;
    use scarab_policy::run_create;
    use scarab_policy::store::{PolicyStoreError, RunCreationClaim};

    let stored = policies
        .effective(&repo.owner, Some(&repo.name), Checkpoint::RunCreate)
        .await
        .map_err(policy_store_err)?;
    // A plugin gate is consulted with no Policy stored: the closed plugin
    // default denies it until an org lists the plugin (ADR-0075 §7). So is
    // a Run a built-in Environment rule applies to (ADR-0078 §6).
    if stored.is_empty() && !run_create::has_plugin_gate(ir) && builtins.is_empty() {
        return Ok(Ok(RunRow::NotWritten));
    }

    let (facts, ctx) = run_create_facts(
        event,
        linked,
        path,
        repo,
        gov,
        now.0,
        params,
        given
            .files
            .map(CheckedFiles::policy_facts)
            .unwrap_or_default(),
        guarded_off.clone(),
    );
    let facts = facts.map(|mut f| {
        f.event = event_facts.clone();
        f.gate_connections = connections.clone();
        f.secrets = given.secrets.map(|s| s.policy_facts()).unwrap_or_default();
        f
    });
    // Building the input and evaluating it are CPU work; both run off the
    // async workers. The Run-level caps are checked here first, so a Run
    // that cannot be checked is not copied to get there.
    let job = facts.and_then(|facts| {
        run_create::check_run_caps(ir)
            .map(|()| (ir.clone(), facts))
            .map_err(|e| e.to_string())
    });
    let plugin_gates = run_create::plugin_gates(ir);
    let decision = tokio::task::spawn_blocking(move || {
        let input = job.and_then(|(ir, facts)| run_create_input(&ir, facts));
        evaluate_with_builtins(
            Checkpoint::RunCreate,
            run_create::SCHEMA_VERSION,
            input.as_ref().map_err(String::as_str),
            Some(&plugin_gates),
            &ctx,
            &stored,
            builtins,
        )
    })
    .await
    .map_err(|e| policy_store_err(PolicyStoreError::Store(e.to_string())))?;

    let denied = decision.is_denied();
    // Each message with the Policy it came from, for the refusal.
    let messages = decision.attributed_messages();
    let record = scarab_policy::store::DecisionRecord {
        id: Uuid::now_v7().to_string(),
        org: repo.owner.clone(),
        project: Some(repo.name.clone()),
        run_id: (!denied).then(|| run.0.clone()),
        step_id: None,
        attempt: None,
        decision,
        at: now.0,
    };
    if let (false, Some(claim)) = (denied, creates_run) {
        let row = scarab_policy::store::RunCreationRow {
            run_id: run.0.clone(),
            ir_version: ir.ir_version,
            event_schema_version: EVENT_VERSION,
            created_at: now.0,
            claim: match claim {
                RunClaim::Nothing => RunCreationClaim::Nothing,
                RunClaim::Delivery(c) => {
                    RunCreationClaim::Delivery(scarab_policy::store::RunCreationDelivery {
                        connection_id: c.key.connection_id.clone(),
                        delivery_id: c.key.delivery_id.clone(),
                        pipeline: c.key.pipeline.clone(),
                        forge: c.key.forge.clone(),
                        replaces: c.replaces.as_ref().map(|r| r.0.clone()),
                    })
                }
                RunClaim::StartKey(k) => RunCreationClaim::StartKey {
                    key: k.key.clone(),
                    request: k.request.clone(),
                },
            },
        };
        return match policies.record_run_create_decision(&record, &row).await {
            Ok((_, true)) => Ok(Ok(RunRow::Written)),
            Ok((_, false)) => Ok(Ok(RunRow::NotWritten)),
            Err(PolicyStoreError::DeliveryClaimed | PolicyStoreError::StartKeyHeld) => {
                Ok(Ok(RunRow::Claimed))
            }
            // Refused as the Run store refuses it: 503, and nothing started.
            Err(PolicyStoreError::StartKeysUnenforced) => {
                Err(TriggerError::Db(DbError::StartKeysUnenforced))
            }
            Err(e) => Err(policy_store_err(e)),
        };
    }
    let decision_id = policies
        .record_decision(&record)
        .await
        .map_err(policy_store_err)?;
    if denied {
        return Ok(Err(AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        }));
    }
    Ok(Ok(RunRow::NotWritten))
}

/// The refusal of a Run of `ir` started without its files (`has_files`
/// false) when `ir` declares a file input (ADR 0096 §3): one message per
/// input. A cron tick, a webhook or an upstream Run has no file to give;
/// the compiler keeps such triggers off a Pipeline with a file input, and
/// this holds whatever stored or future path reaches admission.
pub(crate) fn file_input_refusal(
    ir: &scarab_pipeline::PipelineIr,
    has_files: bool,
) -> Option<AdmissionRefusal> {
    if has_files {
        return None;
    }
    let messages: Vec<String> = ir
        .interface
        .inputs
        .iter()
        .filter(|p| p.r#type == scarab_pipeline::ParamType::File)
        .map(|p| {
            format!(
                "`{}` is a file input: a Run of this Pipeline takes its file only from a \
                 dispatch that names an Upload",
                p.name
            )
        })
        .collect();
    (!messages.is_empty()).then_some(AdmissionRefusal::FileInput { messages })
}

#[cfg(test)]
mod file_input_tests {
    use super::{file_input_refusal, AdmissionRefusal};

    /// Kills: a Run of a Pipeline with a file input admitted with no file
    /// (a cron or webhook path), and a refusal of a Pipeline with none.
    #[test]
    fn a_file_input_without_its_file_is_refused() {
        let with = scarab_pipeline::compile_yaml(
            "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md }\nsteps: [{ id: a, image: busybox }]\n",
        )
        .unwrap();
        let Some(AdmissionRefusal::FileInput { messages }) = file_input_refusal(&with, false)
        else {
            panic!("a Pipeline with a file input and no file must be refused");
        };
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].starts_with("`notes` is a file input"),
            "{messages:?}"
        );
        assert!(file_input_refusal(&with, true).is_none());

        let without = scarab_pipeline::compile_yaml("steps: [{ id: a, image: busybox }]").unwrap();
        assert!(file_input_refusal(&without, false).is_none());
    }
}

#[cfg(test)]
mod before_approval_tests {
    use super::{before_approval_ir, AdmissionPorts, RunGovernance};

    /// Kills: a Pipeline that arrives with the list written in it keeping it,
    /// so that whoever wrote the Pipeline says which Steps need no approval.
    #[tokio::test]
    async fn the_list_a_pipeline_arrives_with_is_replaced_on_every_step() {
        let mut ir = scarab_pipeline::compile_yaml(
            "steps: [{ id: a, image: busybox, identities: [aws-plan] }, { id: b, image: busybox }]",
        )
        .unwrap();
        for step in &mut ir.steps {
            step.identities_before_approval = vec!["aws-plan".into()];
        }
        let event = scarab_forge::Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: scarab_forge::RepoRef {
                owner: "acme".into(),
                name: "web".into(),
            },
            r#ref: "refs/heads/main".into(),
            after: "1".repeat(40),
            message: String::new(),
            before: String::new(),
            changed_paths: Default::default(),
        };
        let gov = RunGovernance::Ungoverned;
        let mut run = AdmissionPorts::default().for_run(event.repo().unwrap(), &gov);
        let ir = before_approval_ir(
            &scarab_testkit::InMemoryDb::new(),
            &event,
            &ir,
            &gov,
            &mut run.identities,
        )
        .await
        .expect("no store is read");
        for step in &ir.steps {
            assert!(step.identities_before_approval.is_empty(), "{}", step.id);
        }
    }
}

#[cfg(test)]
mod compile_tests {
    use super::{compile_bounded, off_runtime};
    use std::time::Duration;

    /// A compile runs off the async workers: one that takes too long, or
    /// panics, is an error with the reason, and the server keeps running.
    #[tokio::test]
    async fn work_off_the_runtime_is_bounded_in_time_and_contains_a_panic() {
        let slow = off_runtime(Duration::from_millis(10), || {
            std::thread::sleep(Duration::from_millis(100))
        })
        .await
        .unwrap_err();
        assert_eq!(slow, "did not finish within 0.01 seconds");
        let panicked = off_runtime(Duration::from_secs(5), || -> u8 { panic!("boom") })
            .await
            .unwrap_err();
        assert!(panicked.starts_with("stopped:"), "{panicked}");
        assert_eq!(off_runtime(Duration::from_secs(5), || 7).await, Ok(7));

        let (ir, _) = compile_bounded(
            "steps: [{ id: a, image: busybox }]".into(),
            Default::default(),
        )
        .await
        .unwrap();
        assert_eq!(ir.steps.len(), 1);
        let e = compile_bounded("steps: [{ id: a }]".into(), Default::default())
            .await
            .unwrap_err();
        assert!(e.contains("step `a`"), "{e}");
    }
}
