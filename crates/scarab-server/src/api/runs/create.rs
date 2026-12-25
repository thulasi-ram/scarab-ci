//! Creating a Run: `POST /v1/runs` with an inline pipeline, and a dispatch
//! of a pipeline in a repo.
//!
//! The request types are the IR subset (ADR-0009). They carry the OpenAPI
//! schema; the pure `scarab-pipeline` IR types cannot derive `ToSchema` (that
//! would pull infra into a pure crate), so the server mirrors the subset and
//! converts.

use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::Json;
use scarab_engine::{DbError, EventKind, EventPayload, RunStatus, StepId, StepSpec, EVENT_VERSION};
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::api::runs::results::refuse_nul_reason;
use crate::auth::authorize_scoped_caller;
use crate::base::error::{ApiError, StrictJson};
use crate::base::forge::logged_words;
use crate::base::run_facts::run_status_name;
use crate::launch::dispatch::dispatch_run_via;
use crate::launch::file_inputs::Claimant;
use crate::launch::governance::{admit_k8s_overlay, admit_step_grants, placement_profile_refusals};
use crate::launch::origin::new_run_id;
use crate::launch::persist::{end_run_creation, DispatchKind};
use crate::state::AppState;

/// `POST /v1/runs` body: an inline pipeline to run immediately, plus any launch
/// parameters declared by the pipeline's `interface`. A key this body, its
/// pipeline or a step does not name is 400, naming it (flow audit B9).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateRunRequest {
    pub pipeline: PipelineDto,
    /// Supplied launch parameters, `name → value`. Resolved against
    /// `pipeline.interface.inputs` at creation: coerced to the declared types,
    /// defaults applied, validated fail-closed. Absent = none supplied.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
    /// Optional caller-supplied **reason** for this inline run,
    /// stamped as the run **Headline** (`trigger_title`) for this `api`-style
    /// dispatch. Accepted and stamped verbatim, no requiredness check. Absent =
    /// no headline.
    #[serde(default)]
    pub reason: Option<String>,
}

/// The inline pipeline (IR subset).
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PipelineDto {
    /// IR schema version.
    pub ir_version: u32,
    /// The pipeline's launch/reuse interface — its declared
    /// typed parameters (`inputs`) and exposed outputs. Carried as the pure
    /// `scarab_pipeline::Interface` (opaque object in the schema; the pure crate
    /// cannot derive `ToSchema`). Absent = no parameters.
    #[serde(default, skip_serializing_if = "scarab_pipeline::Interface::is_empty")]
    #[schema(value_type = Object)]
    pub interface: scarab_pipeline::Interface,
    /// Opt-in run budget in seconds: the run fails once its
    /// **active** time (gate-suspended time excluded) exceeds this. No default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget: Option<u32>,
    pub steps: Vec<StepDto>,
}

/// One step (IR subset): the step contract is an OCI `image` + `command`.
#[derive(Debug, Serialize, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct StepDto {
    pub id: String,
    pub image: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: std::collections::BTreeMap<String, String>,
    /// Secret keys. An inline run names no Environment, and only a Run an
    /// Environment governs is given secrets, so a step that lists any is
    /// refused (400).
    #[serde(default)]
    pub secrets: Vec<String>,
    /// Cloud identity names. An inline run is started from no Pipeline file
    /// and records no trigger that says whose code it builds, so a step
    /// that lists any is refused (400).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub identities: Vec<String>,
    #[serde(default)]
    pub needs: Vec<String>,
    /// Explicit input workspaces: the subset of `needs` whose output
    /// workspace this step consumes. Absent = implicit-by-default (inherit every
    /// need's workspace). Naming a subset both restricts what flows in and
    /// sharpens restart invalidation — the skip-if-unchanged signature is then
    /// computed over exactly these inputs (mirrors `scarab_pipeline::StepSpec`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inputs: Option<Vec<String>>,
    /// Explicit output workspace paths: the workspace-relative paths
    /// this step publishes downstream. Absent = the whole workspace. A declared
    /// path the step did not produce fails the step (fail-closed), so this is a
    /// contract, not a filter (mirrors `scarab_pipeline::StepSpec`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outputs: Option<Vec<String>>,
    /// Privilege escalation requested above the hardened baseline.
    /// On an inline API run only the self-service `run_as_root` grant is admitted
    /// (it stays inside the sandbox); governed grants (add-capabilities /
    /// privileged) require a target Environment and are rejected fail-closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub security: Option<scarab_pipeline::StepSecurity>,
    /// Opt-in retry policy `{on, max}`. ⚠ At-least-once: retry
    /// re-runs the whole step at-least-once; enable only if the step is
    /// idempotent or fenced against a cooperating sink. Never-started infra
    /// failures auto-retry regardless.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub retry: Option<scarab_pipeline::Retry>,
    /// Per-step execution deadline in seconds. Absent = the global
    /// default (1h). Exceeding it is a `Timeout` failure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<u32>,
    /// PlacementProfile names this step runs on; their admin-defined
    /// k8s overlays merge onto the Pod in listed order. Empty = the default profile.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub placement_profiles: Vec<String>,
    /// Compute resources: the requests `cpu_millis`/`memory_mib` and the
    /// optional limits `cpu_limit_millis`/`memory_limit_mib`. An unset limit
    /// is the request; a limit needs its request and may not be below it.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub resources: scarab_pipeline::Resources,
    /// Governed raw pod-spec overlay. Carries no authority; an inline
    /// API run targets no Environment, so any overlay is rejected fail-closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schema(value_type = Object)]
    pub k8s_overlay: Option<serde_json::Value>,
    /// Sidecar services: throwaway backing containers co-located in
    /// this step's Pod, reachable at `localhost:<port>`, with an optional
    /// readiness probe gating the step's main container start.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[schema(value_type = Object)]
    pub services: Vec<scarab_pipeline::ServiceSpec>,
    /// Shared-service opt-in: names of pipeline-level shared services
    /// this step reaches over the network (DNS `<name>:<port>` + readiness gate).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub uses: Vec<String>,
    /// NOT part of the inline IR subset: read only so [`create_run`] can
    /// refuse the field ADR-0074 removed with the Deployment record, naming
    /// its replacement, instead of silently dropping it. Never serialized
    /// into the stored IR; not in the schema.
    #[serde(default, skip_serializing)]
    #[schema(ignore)]
    pub deployment_requests: Option<serde_json::Value>,
    /// NOT part of the inline IR subset: read only so [`create_run`] can
    /// refuse a step that names a gate, `gate: deployment` (removed by
    /// ADR-0074) with its replacement. Never serialized; not in the schema.
    #[serde(default, skip_serializing)]
    #[schema(ignore)]
    pub gate: Option<serde_json::Value>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct CreateRunResponse {
    pub id: String,
    pub status: String,
}

/// `POST /v1/repos/{org}/{repo}/dispatch` body: dispatch a **named** pipeline at
/// a `ref`, supplying its declared launch parameters. Unlike
/// the inline `POST /v1/runs` escape hatch, this rides the read-at-ref → compile
/// → admission machinery — a dispatched deploy hits Environment governance. A
/// key this body does not name is 400, naming it (flow audit B9).
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct DispatchRequest {
    /// The ref to dispatch at (branch/tag/sha). Resolved to a concrete commit;
    /// the run pins to that commit. A branch or tag is recorded as
    /// `refs/heads/<name>` or `refs/tags/<name>`, which Environment
    /// `allowed_refs` match; a commit SHA is recorded as itself and matches
    /// no branch or tag pattern.
    pub r#ref: String,
    /// The commit the caller read the pipeline's form at: 40 lowercase hex
    /// characters. When given and `ref` now resolves to another commit, the
    /// dispatch is refused with 409 and no run is created. Absent = no check.
    #[serde(default)]
    pub sha: Option<String>,
    /// The pipeline to run: a bare name (`deploy`, refused when both
    /// `deploy.yaml` and `deploy.yml` exist), a file name (`deploy.yml`) or
    /// a `.scarab/` path.
    pub pipeline: String,
    /// Supplied launch parameters, `name → value`. Resolved against
    /// the pipeline's `interface.inputs` at the resolved commit: coerced,
    /// defaulted, validated fail-closed. A `type: file` input takes exactly
    /// `{"upload": "<id>"}`, an Upload of the caller's from
    /// `POST /v1/repos/{org}/{repo}/uploads` in this Project, or
    /// `{"from_run": "<run id>", "param": "<input>"}`, the file input
    /// `param` of an earlier Run of this Project, whose file the Run stores
    /// again. An app (an OAuth token or a Plugin) may only reuse, and only
    /// from a Run of the same Pipeline file for the same input. The Run
    /// stores the file before it starts. Absent = none supplied.
    #[serde(default)]
    #[schema(value_type = Object)]
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
    /// Which trigger to dispatch: `manual` (default) or `api`. The pipeline must
    /// declare the matching `on:`.
    #[serde(default)]
    pub kind: DispatchKind,
    /// Optional operator-supplied **reason** for this dispatch,
    /// stamped as the run **Headline** (`trigger_title`). The endpoint accepts and
    /// stamps it verbatim — it performs **no** requiredness check; requiredness is
    /// an Environment `ProtectionRule` enforced at admission (thread D). Absent =
    /// no headline.
    #[serde(default)]
    pub reason: Option<String>,
}

/// Create and durably persist a new run from an inline pipeline.
#[utoipa::path(
    post,
    path = "/v1/runs",
    request_body = CreateRunRequest,
    responses((status = 201, description = "Run created", body = CreateRunResponse))
)]
pub(crate) async fn create_run(
    State(st): State<AppState>,
    headers: HeaderMap,
    StrictJson(req): StrictJson<CreateRunRequest>,
) -> Result<(StatusCode, Json<CreateRunResponse>), ApiError> {
    // The caller, for the DelegationTrail its Run's start records (ADR-0086
    // §6). Global roles only: an inline Run names no org or Project.
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, None).await?;
    // No `run.create` Policy is consulted (ADR-0075): an inline Run names no org or Project.
    refuse_nul_reason(req.reason.as_deref())?;

    // An inline pipeline skips the compile checks, so nothing has checked a
    // file input's `path:` or its triggers: refuse it outright, whatever
    // `ir_version` the caller wrote.
    if let Some(p) = req
        .pipeline
        .interface
        .inputs
        .iter()
        .find(|p| p.r#type == scarab_pipeline::ParamType::File)
    {
        return Err(ApiError::BadRequest(format!(
            "invalid launch parameters: `{}`: an inline run cannot declare a `type: file` \
             input; a file input needs a pipeline file",
            p.name
        )));
    }

    // Resolve launch parameters against the declared interface BEFORE creating
    // the run (ADR-0043): coerce to declared types, apply defaults, validate
    // fail-closed, reject unknown/missing. A bad supply is a 400 with a
    // per-parameter message and creates **no** run.
    let resolved = scarab_pipeline::params::resolve_params(&req.pipeline.interface, &req.params)
        .map_err(|e| ApiError::BadRequest(format!("invalid launch parameters: {e}")))?;

    // ADR-0074 removed DeploymentRequests and DeploymentGates with the
    // Deployment record: refuse them with the replacement, before any run
    // exists, rather than drop them silently.
    for step in &req.pipeline.steps {
        let requests = step
            .deployment_requests
            .as_ref()
            .is_some_and(|v| !(v.is_null() || v.as_array().is_some_and(Vec::is_empty)));
        let deployment_gate = step.gate.as_ref().and_then(|g| g.as_str()) == Some("deployment");
        if requests || deployment_gate {
            return Err(ApiError::BadRequest(format!(
                "step `{}`: {}",
                step.id,
                scarab_pipeline::RETIRED_DEPLOYMENTS
            )));
        }
        // Any other gate: an inline step is an image step and has none, so
        // `gate: manual` would run as one (flow audit 0.14.0 L5).
        if step.gate.as_ref().is_some_and(|g| !g.is_null()) {
            return Err(ApiError::BadRequest(format!(
                "step `{}`: `gate` is not part of an inline run's step; an inline step runs \
                 its `image`, and gates need a pipeline file",
                step.id
            )));
        }
    }

    // Same retry bound the YAML compiler enforces (ADR-0047): a liveness bound,
    // rejected before any run exists.
    for step in &req.pipeline.steps {
        if let Some(retry) = &step.retry {
            if !(1..=10).contains(&retry.max) {
                return Err(ApiError::BadRequest(format!(
                    "step `{}`: `retry.max` must be between 1 and 10 (got {}) — retry re-runs \
                     the whole step at-least-once; enable only if the step is idempotent or \
                     fenced against a cooperating sink",
                    step.id, retry.max
                )));
            }
        }
        // The resource limits the YAML compiler checks (GH 286).
        if let Some(problem) = step.resources.problems().into_iter().next() {
            return Err(ApiError::BadRequest(format!(
                "step `{}`: {problem}",
                step.id
            )));
        }
    }

    // Flow audit S2: an inline run names no Environment, so no secret would
    // resolve for it; a step that declares one is refused rather than run
    // without it, as the YAML compiler refuses it.
    if let Some(step) = req.pipeline.steps.iter().find(|s| !s.secrets.is_empty()) {
        return Err(ApiError::BadRequest(format!(
            "step `{}`: declares `secrets:`, and an inline run names no Environment; only a Run \
             an Environment governs is given secrets, so start it from a Pipeline file that \
             names `environment:`",
            step.id
        )));
    }

    // ADR-0090: a cloud identity reaches a Step through an Environment's
    // rules or, with none, only in a Run of the repository's own code, which
    // an inline run cannot show it is.
    if let Some(step) = req.pipeline.steps.iter().find(|s| !s.identities.is_empty()) {
        return Err(ApiError::BadRequest(format!(
            "step `{}`: asks for cloud identities, and an inline run is given none; start it \
             from a Pipeline file",
            step.id
        )));
    }

    // Admit + translate EVERY step before persisting anything: a request the
    // API rejects (4xx) must create **no** run. Admitting inside the persist
    // loop used to leave a rejected multi-step request half-created — its
    // already-persisted steps schedulable despite the caller's 400.
    let mut admitted_steps: Vec<(StepId, StepSpec, Vec<StepId>)> = Vec::new();
    for step in &req.pipeline.steps {
        // Admit the step's privilege request (ADR-0039), same as the trigger path.
        // An inline API run carries no Environment, so governed grants
        // (add-capabilities/privileged) are rejected fail-closed — but the
        // self-service `run_as_root` grant is honored (it stays inside the
        // caps-dropped, unprivileged sandbox). The hardened floor always applies.
        // The sandbox is admitted from an installed library the org trusts
        // (ADR-0018, amendment of 2026-11-12); an inline run has neither.
        if step.security.as_ref().is_some_and(|s| s.sandbox.is_some()) {
            return Err(ApiError::BadRequest(format!(
                "step `{}`: `security.sandbox` is only for a Step from an installed library \
                 the org trusts for it, and an inline run has none",
                step.id
            )));
        }
        let admitted = admit_step_grants(None, step.security.as_ref(), &step.image, false)
            .map_err(|v| {
                ApiError::BadRequest(format!(
                    "step `{}`: privilege request rejected: {}",
                    step.id,
                    v.join("; ")
                ))
            })?;
        // ADR-0055: a raw k8s_overlay carries no authority. An inline API run
        // targets no Environment, so any overlay is rejected fail-closed.
        let k8s_overlay =
            admit_k8s_overlay(None, step.k8s_overlay.as_ref(), false, &st.author_overlay).map_err(
                |v| ApiError::BadRequest(format!("step `{}`: {}", step.id, v.join("; "))),
            )?;
        // An inline step has no `registry_auth`, no `identities` and no
        // privileged grant (refused above), and its Run is of no Project, so
        // it may name no profile that has `only_for`.
        let refused = placement_profile_refusals(
            st.placement.as_deref(),
            &step.id,
            &step.placement_profiles,
            Default::default(),
        );
        if !refused.is_empty() {
            return Err(ApiError::BadRequest(refused.join("; ")));
        }
        let spec = StepSpec {
            image: step.image.clone(),
            command: step.command.clone(),
            env: step
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            // Refused above: an inline run declares none.
            secrets: Vec::new(),
            run_as_root: admitted.run_as_root,
            run_as_user: step.security.as_ref().and_then(|s| s.non_root_uid()),
            add_capabilities: admitted.add_capabilities,
            privileged: admitted.privileged,
            timeout_seconds: step.timeout,
            workspace_inputs: vec![],
            workspace_outputs: step.outputs.clone().unwrap_or_default(),
            // No cache on the inline `POST /v1/runs` escape hatch: such runs
            // are untenanted (no `runs.project`), and the cache mapping is
            // project-namespaced — the scheduler would disable it anyway.
            cache: None,
            forge_token: None,
            sandbox: None,
            registry_auth: None,
            build: None,
            artifacts: vec![],
            placement_profiles: step.placement_profiles.clone(),
            resources: step.resources.clone(),
            k8s_overlay,
            service_take: None,
            registry_auth_decided_off: false,
            identities: Vec::new(),
            admitted_identities: Vec::new(),
            library: Default::default(),
            credential_server_token: None,
            resolved_secrets: Default::default(),
            services: step.services.clone(),
            uses: step.uses.clone(),
            // The inline `POST /v1/runs` escape hatch takes steps directly (no
            // matrix expansion), so there is never a coordinate here.
            matrix_values: Default::default(),
            scope: None,
            check_lane: None,
            allow_failure: None,
            // An inline run declares no file input (refused above).
            run_file_roots: Vec::new(),
            org: None,
            project: None,
        };
        let needs: Vec<StepId> = step.needs.iter().map(|n| StepId(n.clone())).collect();
        admitted_steps.push((StepId(step.id.clone()), spec, needs));
    }

    let now = st.clock.now().await;
    let run = new_run_id();

    // Out of the scheduler's work list until its steps and their `inputs:`
    // are all written (`end_run_creation` below), as in `persist_run_from_ir`.
    st.db
        .begin_run_creation(&run, req.pipeline.ir_version, EVENT_VERSION, now)
        .await?;
    let written: Result<(), DbError> = async {
        // Store the compiled IR on the run — self-describing (ADR-0022).
        let ir = serde_json::to_value(&req.pipeline).map_err(|e| DbError::Other(e.to_string()))?;
        st.db.store_run_ir(&run, &ir).await?;
        // Freeze the resolved params on the run so every step's interpolation
        // (`${{ inputs.… }}`) and `SCARAB_PARAM_*` env re-derive deterministically.
        st.db.set_run_params(&run, &resolved).await?;
        // The Headline (ADR-0057 §3): an optional dispatch reason for this inline
        // `api`-style run. This path builds no forge `Event`, so the reason is capped
        // + stamped directly (the same cap `Event::trigger_title` applies). Stamped
        // only when supplied; no requiredness check here (thread D). Display/audit
        // only — never in the CEL/interpolation context.
        if let Some(title) = req
            .reason
            .as_deref()
            .and_then(scarab_forge::cap_trigger_title)
        {
            st.db.set_run_trigger_title(&run, &title).await?;
        }
        // How the start arrived when a token made it (ADR-0086 §6).
        if let Some(via) = caller.delegation_trail() {
            st.db.set_run_origin_via(&run, &via).await?;
        }
        st.db
            .append_event(&EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::RunCreated,
                at: now,
            })
            .await?;

        for (id, spec, needs) in &admitted_steps {
            st.db
                .create_step_run(&run, id, Some(spec), needs, now)
                .await?;
        }
        // Explicit input workspaces (ADR-0007): thread the authored `inputs:` subset
        // so the scheduler honors it at launch (workspace materialization) and in the
        // skip-if-unchanged signature — the same threading the trigger path does in
        // `persist_run_from_ir`. Absent = implicit-by-default (all needs). Without
        // this the inline `POST /v1/runs` path silently dropped the selection.
        for step in &req.pipeline.steps {
            if let Some(inputs) = &step.inputs {
                let inputs: Vec<StepId> = inputs.iter().map(|i| StepId(i.clone())).collect();
                st.db
                    .set_step_inputs(&run, &StepId(step.id.clone()), &inputs)
                    .await?;
            }
        }
        Ok(())
    }
    .await;
    if !end_run_creation(st.db.as_ref(), &run, now, written).await? {
        // The creation sweep ended it while it was being written.
        return Err(ApiError::Db(DbError::Conflict));
    }

    Ok((
        StatusCode::CREATED,
        Json(CreateRunResponse {
            id: run.0,
            status: run_status_name(RunStatus::Pending).to_string(),
        }),
    ))
}

/// `409` when `owner/name` is bound but its connection no longer reaches it
/// (the GitHub App's installation stopped covering it): a Run of it could
/// not read its Pipeline, clone or post a status, so none is started.
pub(crate) async fn refuse_unreachable_repo(
    st: &AppState,
    owner: &str,
    name: &str,
) -> Result<(), ApiError> {
    let Some(connections) = st.connections.as_ref() else {
        return Ok(());
    };
    let repo = scarab_forge::RepoRef {
        owner: owner.to_string(),
        name: name.to_string(),
    };
    let resolved = connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    if let Some(since) = resolved.and_then(|r| r.unreachable_since) {
        return Err(ApiError::Conflict(format!(
            "{owner}/{name} is unreachable since {since} (unix ms): its forge connection no \
             longer covers it, so no run can start. Add it back to the GitHub App's \
             installation, or disable it to remove it from Scarab."
        )));
    }
    Ok(())
}

/// `409` when `owner/name` was deleted and created again on the forge: the
/// forge answers another id for it than the one recorded when it was
/// enabled (flow audit B11), or no repository at all. A dispatch reads the
/// Pipeline from the repository holding the name now, and the dispatcher's
/// role is on the Project, not on that repository, so none is started; the
/// answer names the Diagnosis whose Repair makes the new repository the
/// Project (git-bug 38f1443). A forge that cannot be read answers 400, as
/// any other forge error of a dispatch: an unverified repository starts
/// nothing. A binding with no id recorded, or an adapter that cannot read
/// ids, dispatches as before.
async fn refuse_recreated_repo(
    st: &AppState,
    forge: &dyn scarab_forge::ForgePort,
    owner: &str,
    name: &str,
) -> Result<(), ApiError> {
    use crate::api::forge::repo_identity::identity_ports;
    use crate::launch::repo_identity::{compare_repo_identity, recreated_refusal, RepoIdentity};
    let Some(connections) = st.connections.as_ref() else {
        return Ok(());
    };
    let repo = scarab_forge::RepoRef {
        owner: owner.to_string(),
        name: name.to_string(),
    };
    let Some(bound) = connections
        .resolve(&repo)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?
    else {
        return Ok(());
    };
    let ports = identity_ports(st, connections.as_ref());
    match compare_repo_identity(ports, forge, &bound, &repo).await {
        RepoIdentity::Same | RepoIdentity::NotCompared => Ok(()),
        RepoIdentity::Recreated {
            recorded,
            now,
            diagnosis,
        } => Err(ApiError::Conflict(recreated_refusal(
            &repo,
            recorded,
            now,
            diagnosis.as_deref(),
            "no run of it starts",
        ))),
        RepoIdentity::Gone => Err(ApiError::Conflict(format!(
            "the forge has no repository {owner}/{name} for its connection any more (deleted, \
             or no longer shared with the connection's account), so no run of it starts"
        ))),
        RepoIdentity::Unread(e) => Err(ApiError::BadRequest(format!(
            "the forge could not say which repository {owner}/{name} is: {}",
            logged_words(&e)
        ))),
    }
}

/// Dispatch a named repo pipeline at a ref. Authorized as a
/// write (like [`create_run`]); a dispatch is a *trigger*, so a deploy pipeline
/// still hits its Environment's protection rules at admission. Returns the new
/// run id (mirrors [`CreateRunResponse`]); creates **no** run on any error.
#[utoipa::path(
    post,
    path = "/v1/repos/{org}/{repo}/dispatch",
    params(
        ("org" = String, Path, description = "repo owner"),
        ("repo" = String, Path, description = "repo name")
    ),
    request_body = DispatchRequest,
    responses(
        (status = 201, description = "Run created", body = CreateRunResponse),
        (status = 400, description = "the request is malformed (a `sha` that is not 40 lowercase hex characters, a `ref` that is a different commit than `sha`, a `pipeline` that is not a name, a file name or a path of a file directly under `.scarab/`), the pipeline is not dispatchable, an input fails, or the ref may not deploy to the pipeline's Environment; or a file input's Upload is not one of the caller's unexpired Uploads in this Project, is larger than the input takes, or no longer matches its record; or a reused file is not a stored file of a Run of this Project, has expired, is larger than the input takes, or no longer matches the Run's record. The body says why. No run is created"),
        (status = 409, description = "the repository is unreachable (its forge connection no longer covers it) or was deleted and created again on the forge, or `ref` no longer points at `sha`, the commit the form was read at: then the body is JSON `{code: \"dispatch_ref_moved\", message}`; or a file input's Upload is already used by another Run, and no run is created. JSON `{code: \"upload_not_claimed\", message}` when the Run, once created, could not claim the Upload (another Run took it, it expired, or the Run's creation ended): the Run is Failed and the message names it"),
        (status = 403, description = "the caller may not dispatch, an app (an OAuth token or a Plugin) named an Upload or reused a file of another Pipeline file or another input, a token or a Plugin call that may not read Runs (`run.read`) reused a Run's file, the pipeline's Environment does not exist in the org or does not admit this project, a run.create Policy denied the Run, or the Environment's approval-gate rule refused it (no `manual` gate in front of a Step that uses its authority, or one with `gate.approve_when`), or a Step asks for a privilege, a `k8s_overlay` or a placement profile it may not have; the body says why. No run is created"),
        (status = 429, description = "the caller has as many uploads or file dispatches in progress on this server as allowed, with `Retry-After`. No run is created"),
        (status = 503, description = "a file input names a file and this server has no object storage or no Data Depot, could not read a reused file now, or is handling as many files as it allows (with `Retry-After`): no run is created. JSON `{code: \"file_not_stored\", message}` when the Data Depot did not store the file: the Run is Failed and the message names it")
    )
)]
pub(crate) async fn dispatch(
    State(st): State<AppState>,
    Path((org, repo)): Path<(String, String)>,
    headers: HeaderMap,
    StrictJson(req): StrictJson<DispatchRequest>,
) -> Result<(StatusCode, Json<CreateRunResponse>), ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    let caller = authorize_scoped_caller(&st, &headers, Action::Write, Some(&scope)).await?;
    let principal = caller.principal.clone();
    refuse_nul_reason(req.reason.as_deref())?;
    refuse_malformed_sha(req.sha.as_deref())?;
    refuse_unreachable_repo(&st, &org, &repo).await?;

    // Dispatch rides the read-at-ref machinery, so a forge must be wired.
    let forge = st
        .forge
        .as_ref()
        .ok_or_else(|| ApiError::BadRequest("no forge configured".into()))?;
    refuse_recreated_repo(&st, forge.as_ref(), &org, &repo).await?;

    // A file input's Upload or reused Run file (ADR 0096 §3, §7): only a
    // person puts an Upload into a Run. A file's bytes stay in memory while
    // the Run is created, so the dispatch holds an upload slot until it
    // answers.
    let names_upload = req.params.values().any(|v| v.get("upload").is_some());
    if names_upload && caller.is_app() {
        return Err(ApiError::Denied(
            "an app cannot put an Upload into a Run; an agent can only reuse a Run's file".into(),
        ));
    }
    let names_file = names_upload || req.params.values().any(|v| v.get("from_run").is_some());
    let _slot = if names_file {
        Some(st.take_upload_slot(&principal.subject)?)
    } else {
        None
    };
    let claimant = Claimant {
        subject: principal.subject.clone(),
        may_claim: !caller.is_app(),
        // Reusing a Run's file reads that Run: the token, and a Plugin
        // call's handle, must name `run.read`.
        may_read_runs: caller.admits_operation("run.read"),
    };

    let run = dispatch_run_via(
        forge.as_ref(),
        st.db.as_ref(),
        st.clock.as_ref(),
        st.admission_ports(),
        // The Actor of a dispatch is the Principal's handle (ADR-0080 §4):
        // what `when: event.actor == …` compares and the Runs list shows.
        principal.handle().to_string(),
        scarab_forge::RepoRef {
            owner: org,
            name: repo,
        },
        req.r#ref,
        req.pipeline,
        req.params,
        req.kind,
        req.reason,
        // How the dispatch arrived (ADR-0086 §6): the token, when one made it.
        caller.delegation_trail(),
        req.sha.as_deref(),
        Some(&claimant),
    )
    .await
    .map_err(ApiError::from)?;

    Ok((
        StatusCode::CREATED,
        Json(CreateRunResponse {
            id: run.0,
            status: run_status_name(RunStatus::Pending).to_string(),
        }),
    ))
}

/// Refuse a dispatch `sha` that is not a full commit SHA: 40 lowercase hex
/// characters. A commit `ref` other than `sha` is refused once the ref is
/// resolved ([`DispatchError::ShaMismatch`](crate::DispatchError)).
fn refuse_malformed_sha(sha: Option<&str>) -> Result<(), ApiError> {
    let full_sha =
        |s: &str| s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    match sha {
        Some(sha) if !full_sha(sha) => Err(ApiError::BadRequest(
            "`sha` must be a full commit SHA: 40 lowercase hex characters".into(),
        )),
        _ => Ok(()),
    }
}
