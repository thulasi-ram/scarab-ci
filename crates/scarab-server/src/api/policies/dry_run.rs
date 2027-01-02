//! The policy test: a draft policy judged against a sample event or a
//! pipeline, with nothing stored. Builds the checkpoint's input from what the
//! request names and reports what each rule read.

use std::collections::BTreeMap;

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_engine::DbError;
use scarab_identity::Action;
use scarab_policy::decision::PolicyDecision;
use scarab_policy::evaluate::{evaluate_stored, MatchContext};
use scarab_policy::ir::Level;
use scarab_policy::policy::{Checkpoint, Policy};
use scarab_policy::run_create::{self, TriggerKind};
use scarab_policy::store::StoredPolicy;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::state::AppState;

use crate::api::policies::check::{rule_reads, RuleReadsDto};
use crate::api::policies::{blocking, compiled_body, org_scope, store, store_api_error};

/// `POST /v1/orgs/{org}/policy-test`. Name at most one of `policy` and
/// `policy_id` (neither: the Project's effective Policies), and exactly one
/// of `input`, `decision_id` and `pipeline`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyTestRequest {
    /// A draft Policy, compiled at the org level. Needs Administer on the
    /// org; stored Policies need Read on the input's Project (an org Policy
    /// by id, Read on the org).
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// A stored Policy of this org (either level).
    #[serde(default)]
    pub policy_id: Option<String>,
    /// A checkpoint input, as a PolicyDecision records it.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub input: Option<Value>,
    /// The checkpoint of `input`: `run.create`, `step.admit` or
    /// `gate.resolve`. Default: the checkpoint of `policy` or `policy_id`,
    /// else `run.create`. A recorded decision is at its own checkpoint, and
    /// a `pipeline` builds a `run.create` input.
    #[serde(default)]
    pub checkpoint: Option<String>,
    /// A recorded decision of this org, whose input is evaluated again.
    #[serde(default)]
    pub decision_id: Option<String>,
    /// A Pipeline to compile here and build the input from.
    #[serde(default)]
    pub pipeline: Option<PolicyTestPipeline>,
}

/// The Pipeline form of the policy test: what `scarab validate --server`
/// sends.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyTestPipeline {
    /// The Pipeline file's YAML.
    pub yaml: String,
    /// The Pipeline file's repository path; the Pipeline's name when it
    /// declares none. Default `.scarab/ci.yaml`.
    #[serde(default)]
    pub path: Option<String>,
    /// Every `file:` library the Pipeline invokes, transitively: repository
    /// path (`.scarab/lib/deploy.yaml`) to source.
    #[serde(default)]
    pub libs: BTreeMap<String, String>,
    /// The Project the Run would be created in.
    pub project: String,
    pub trigger: PolicyTestTrigger,
}

#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyTestTrigger {
    /// `push`, `pull_request`, `tag`, `release`, `comment`, `cron`,
    /// `manual`, `api` or `upstream`.
    pub kind: String,
    /// The symbolic ref, as admission sees it: `refs/heads/main` for a push,
    /// a dispatch or a cron fire (the default branch), `refs/pull/<n>/head`
    /// for a pull request, `refs/tags/<tag>` for a tag or release. Required
    /// for those kinds; `comment` has none, and for `upstream` it is the
    /// upstream Run's ref, if any.
    #[serde(default, rename = "ref")]
    pub r#ref: Option<String>,
    #[serde(default)]
    pub sha: Option<String>,
    /// The forge account that caused the event. Default: the caller for
    /// `manual` and `api` (as a dispatch is), none otherwise.
    #[serde(default)]
    pub actor: Option<String>,
    /// The forge's immutable id of that account (a webhook's `sender.id`),
    /// which admission resolves to the linked Principal; webhook
    /// kinds only. Default none: the Run has no `principal`.
    #[serde(default)]
    pub actor_id: Option<String>,
    /// A pull request from a fork; `pull_request` only. Default false.
    #[serde(default)]
    pub fork: bool,
    /// The dispatch reason; `manual` and `api` only. Default none.
    #[serde(default)]
    pub reason: Option<String>,
}

/// What `policy-test` answers. Nothing is recorded.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyTestResponse {
    /// The PolicyDecision, as admission would record it (see
    /// [`PolicyDecisionRecordDto::decision`]). A draft Policy has
    /// `policy_id` "" and `version` 0.
    #[schema(value_type = Object)]
    pub decision: PolicyDecision,
    /// Per evaluated Policy, what each rule reads.
    pub policies: Vec<PolicyReadsDto>,
    /// For a `pipeline`: what the server compiled. Absent for the other
    /// input forms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<PolicyTestCompiledDto>,
    /// For a `pipeline`: why Run creation would refuse the Run before it
    /// consults Policies (a yanked library version, a forge credential, the
    /// build sandbox). The decision is then a deny whose first message is
    /// this; its results are still each Policy's. Absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

/// The Pipeline the policy test compiled, as the Run would store it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyTestCompiledDto {
    /// The Run's Steps: every `file:` and `lib:` library inlined, and the
    /// gate the Environment would add.
    pub steps: usize,
    pub ir_version: u32,
    /// Each installed library the Run's Steps come from, by the name `lib:`
    /// invokes it by, transitively.
    pub libraries: Vec<String>,
}

#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyReadsDto {
    pub policy_id: String,
    pub version: u64,
    pub name: String,
    /// Empty when the stored Policy no longer compiles.
    pub rules: Vec<RuleReadsDto>,
}

/// What an input's `match` is evaluated against, read from the input
/// itself, so a supplied or recorded input is matched as the checkpoint
/// matched it: the Project, the Environment (`pipeline.environment` at
/// `run.create`, `run.environment` at the other two), and at `run.create`
/// the trigger kind. `match.trigger_kinds` is refused outside `run.create`,
/// so the kind given there is never read, as at the checkpoints themselves.
pub(super) fn match_context(checkpoint: Checkpoint, input: &Value) -> Result<MatchContext, String> {
    let bad = |what: &str| format!("the input has no {what}");
    let project = input
        .pointer("/project/name")
        .and_then(Value::as_str)
        .ok_or_else(|| bad("`project.name`"))?
        .to_string();
    let (env_at, env_name) = match checkpoint {
        Checkpoint::RunCreate => ("/pipeline/environment", "string `pipeline.environment`"),
        Checkpoint::StepAdmit | Checkpoint::GateResolve => {
            ("/run/environment", "string `run.environment`")
        }
    };
    let environment = match input.pointer(env_at) {
        None | Some(Value::Null) => None,
        Some(Value::String(e)) => Some(e.clone()),
        Some(_) => return Err(bad(env_name)),
    };
    let trigger_kind: TriggerKind = match checkpoint {
        Checkpoint::RunCreate => input
            .pointer("/trigger/kind")
            .cloned()
            .and_then(|k| serde_json::from_value(k).ok())
            .ok_or_else(|| bad("valid `trigger.kind`"))?,
        Checkpoint::StepAdmit | Checkpoint::GateResolve => TriggerKind::Manual,
    };
    Ok(MatchContext {
        project,
        environment,
        trigger_kind,
    })
}

fn match_context_of(checkpoint: Checkpoint, input: &Value) -> Result<MatchContext, ApiError> {
    match_context(checkpoint, input).map_err(ApiError::BadRequest)
}

/// A checkpoint named in a request.
pub(super) fn checkpoint_named(name: &str) -> Result<Checkpoint, ApiError> {
    Checkpoint::parse(name).ok_or_else(|| {
        ApiError::BadRequest(format!(
            "`{name}` is not a checkpoint: name `run.create`, `step.admit` or `gate.resolve`"
        ))
    })
}

/// The forge event admission would see for the Pipeline form's trigger.
fn test_event(
    t: PolicyTestTrigger,
    repo: scarab_forge::RepoRef,
    caller: &str,
) -> Result<scarab_forge::Event, ApiError> {
    use scarab_forge::Event;
    let kind: TriggerKind = serde_json::from_value(Value::String(t.kind.clone()))
        .map_err(|_| ApiError::BadRequest(format!("`{}` is not a trigger kind", t.kind)))?;
    let bad = |m: String| ApiError::BadRequest(m);
    let dispatched = matches!(kind, TriggerKind::Manual | TriggerKind::Api);
    if t.fork && kind != TriggerKind::PullRequest {
        return Err(bad(
            "only a pull_request trigger can come from a fork".into()
        ));
    }
    if t.reason.is_some() && !dispatched {
        return Err(bad("only a manual or api trigger carries a reason".into()));
    }
    if t.actor_id.is_some() && dispatched {
        return Err(bad(
            "a manual or api trigger's actor is a Principal; `actor_id` is for webhook kinds"
                .into(),
        ));
    }
    let actor_id = t.actor_id.clone().unwrap_or_default();
    let needs_ref = || {
        t.r#ref
            .clone()
            .ok_or_else(|| bad(format!("a {} trigger needs `ref`", t.kind)))
    };
    let tag_of = || {
        let r = needs_ref()?;
        r.strip_prefix("refs/tags/")
            .filter(|tag| !tag.is_empty())
            .map(str::to_string)
            .ok_or_else(|| {
                bad(format!(
                    "a {} trigger's ref is refs/tags/<tag>, not {r}",
                    t.kind
                ))
            })
    };
    let sha = t.sha.clone().unwrap_or_default();
    let actor = match (&t.actor, dispatched) {
        (Some(a), _) => a.clone(),
        (None, true) => caller.to_string(),
        (None, false) => String::new(),
    };
    Ok(match kind {
        TriggerKind::Push => Event::Push {
            actor,
            actor_id: actor_id.clone(),
            repo,
            r#ref: needs_ref()?,
            after: sha,
            message: String::new(),
            before: String::new(),
            changed_paths: Default::default(),
        },
        TriggerKind::PullRequest => {
            let r = needs_ref()?;
            let number = r
                .strip_prefix("refs/pull/")
                .and_then(|rest| rest.strip_suffix("/head"))
                .and_then(|n| n.parse::<u64>().ok())
                .ok_or_else(|| {
                    bad(format!(
                        "a pull_request trigger's ref is refs/pull/<n>/head, as admission sees \
                         it, not {r}"
                    ))
                })?;
            Event::PullRequest {
                actor,
                actor_id: actor_id.clone(),
                repo,
                number,
                head: sha,
                title: String::new(),
                base: String::new(),
                head_branch: String::new(),
                fork: t.fork,
            }
        }
        TriggerKind::Tag => Event::Tag {
            actor,
            actor_id: actor_id.clone(),
            repo,
            tag: tag_of()?,
            sha,
        },
        TriggerKind::Release => Event::Release {
            actor,
            actor_id: actor_id.clone(),
            repo,
            tag: tag_of()?,
            sha,
        },
        TriggerKind::Manual => Event::Manual {
            actor,
            repo,
            r#ref: needs_ref()?,
            sha,
            fork: false,
            reason: t.reason,
            via: None,
        },
        TriggerKind::Api => Event::Api {
            actor,
            repo,
            r#ref: needs_ref()?,
            sha,
            fork: false,
            reason: t.reason,
            via: None,
        },
        TriggerKind::Cron => Event::Cron {
            repo,
            r#ref: needs_ref()?,
            sha,
            schedule: String::new(),
        },
        TriggerKind::Comment if t.r#ref.is_some() => {
            return Err(bad(format!("a {} trigger has no ref", t.kind)))
        }
        TriggerKind::Comment => Event::Comment {
            actor,
            actor_id: actor_id.clone(),
            repo,
            issue: 0,
            body: String::new(),
            pull_request: false,
        },
        TriggerKind::Upstream => Event::Upstream {
            repo,
            run: String::new(),
            generation: 0,
            pipeline: String::new(),
            status: "succeeded".into(),
            r#ref: t.r#ref.clone().unwrap_or_default(),
            sha,
            actor,
            chain: Vec::new(),
            allowed_failures: Vec::new(),
            skipped_by_condition: Vec::new(),
            skipped_by_condition_truncated: false,
            check_lanes: Default::default(),
            rerun_by: Vec::new(),
        },
    })
}

/// The `when:` context of the test Event `event`, holding only what the
/// caller gave: a field the test Event fills with a placeholder (an empty
/// `sha` when none was given, the caller as a dispatch's `actor`, a
/// dispatch's `fork`, a cron fire's empty `schedule`) is left out. A `when:`
/// that reads one cannot be decided, and its Step counts as running
/// ([`GuardedOff::by_when_or_running`]), where the placeholder could have
/// guarded off a Step the real Event runs.
///
/// [`GuardedOff::by_when_or_running`]: scarab_pipeline::GuardedOff::by_when_or_running
fn test_when_context(event: &scarab_forge::Event, sha_given: bool, actor_given: bool) -> Value {
    let dispatched = matches!(
        event.trigger_kind(),
        scarab_forge::TriggerKind::Manual | scarab_forge::TriggerKind::Api
    );
    let mut ctx = event.when_context();
    if let Some(fields) = ctx.get_mut("event").and_then(Value::as_object_mut) {
        if !sha_given {
            fields.remove("sha");
        }
        if !actor_given {
            fields.remove("actor");
        }
        if dispatched {
            fields.remove("fork");
        }
        fields.remove("schedule");
    }
    ctx
}

/// The Pipeline form's input (an `Err` when it could not be built), what
/// `match` sees, the Pipeline's plugin gates, what was compiled, and the
/// refusal Run creation makes before it consults Policies, if any.
struct PipelineInput {
    input: Result<Value, String>,
    ctx: MatchContext,
    plugin_gates: Vec<run_create::PluginGate>,
    compiled: PolicyTestCompiledDto,
    refusal: Option<String>,
}

/// The input of the Pipeline form: compiled here from the sent sources,
/// then built through the code admission runs (`admission_before_policies`,
/// `run_create_facts`, `run_create_input`), so the input evaluated is the
/// one admission would record for the same event. An Environment refusal
/// admission makes before consulting Policies is a 400. A library or
/// credential refusal (a yanked version, a forge credential, the build
/// sandbox) comes from the same check Run creation runs
/// (`library_admission`), and so does a Step's privilege request or
/// `k8s_overlay` refusal (`admit_steps`); each is returned to be
/// answered as a deny. An input
/// that cannot be built (a Run over a list or string cap) is an `Err`
/// evaluated as admission evaluates it, with the Pipeline's plugin gates.
async fn pipeline_input(
    st: &AppState,
    org: &str,
    caller: &str,
    p: PolicyTestPipeline,
) -> Result<PipelineInput, ApiError> {
    let repo = scarab_forge::RepoRef {
        owner: org.to_string(),
        name: p.project.clone(),
    };
    let (sha_given, actor_given) = (p.trigger.sha.is_some(), p.trigger.actor.is_some());
    let event = test_event(p.trigger, repo.clone(), caller)?;
    // `lib:` resolves against the org's installations, as at admission.
    let installed = crate::launch::admission::installed_libraries(
        st.libraries.as_deref(),
        st.plugins.as_deref(),
        org,
    )
    .await
    .map_err(ApiError::Db)?;
    let libraries = scarab_pipeline::Libraries {
        files: p.libs,
        ..installed
    };
    let (ir, _) = crate::launch::admission::compile_bounded(p.yaml, libraries)
        .await
        .map_err(|e| ApiError::BadRequest(format!("the Pipeline does not compile: {e}")))?;
    // As Run creation does first: a library Step's `registry_auth` taken
    // from an input, decided with the launch parameters Run creation would
    // have: the inputs' defaults, for every trigger (flow audit 0.14.0 M4),
    // the policy test supplying no values of its own. So is each plugin
    // gate connection taken from an input (ADR 0097 §9).
    let params = scarab_pipeline::params::default_params(&ir.interface);
    // And whether a library Step asks for a cloud identity (ADR 0099 §1).
    let ir = crate::launch::connections::connections_ir(
        crate::launch::admission::registry_auth_ir(&ir, Some(&params), st.placement.as_deref()).0,
        Some(&params),
    );
    let ir = crate::launch::library_permissions::identity_if_ir(ir, Some(&params)).into_owned();

    let refused = |why: String| {
        ApiError::BadRequest(format!(
            "admission refuses this Run before its Policies are consulted: {why}"
        ))
    };
    let gov = match crate::launch::admission::admission_before_policies(
        st.environment_governance.as_deref(),
        &event,
        &ir,
        &repo,
    )
    .await
    {
        Ok(Ok(gov)) => gov,
        Ok(Err(refusal)) => {
            return Err(refused(
                crate::launch::governance::admission_refusal_message(&refusal, org, &repo.name),
            ))
        }
        Err(crate::launch::origin::TriggerError::ReasonRequired(m)) => return Err(refused(m)),
        Err(crate::launch::origin::TriggerError::Db(e)) => return Err(ApiError::Db(e)),
        Err(e) => return Err(ApiError::Db(DbError::Other(e.to_string()))),
    };
    // The guarded-off Steps (ADR 0093), decided once from the test Event as
    // Run creation decides them from the real one, and passed to every
    // check below. The test may refuse where a real Event would not, never
    // the other way round: a `when:` sees only the fields the caller gave
    // ([`test_when_context`]), and one that reads another cannot be decided,
    // so its Step counts as running. A comment or follow-up test Event is
    // made of placeholder values, so for those every Step counts as running.
    let guarded_off = match event.trigger_kind() {
        scarab_forge::TriggerKind::Push
        | scarab_forge::TriggerKind::PullRequest
        | scarab_forge::TriggerKind::Tag
        | scarab_forge::TriggerKind::Release
        | scarab_forge::TriggerKind::Manual
        | scarab_forge::TriggerKind::Api
        | scarab_forge::TriggerKind::Cron => scarab_pipeline::GuardedOff::by_when_or_running(
            &ir,
            &test_when_context(&event, sha_given, actor_given),
            &params,
        ),
        scarab_forge::TriggerKind::Comment | scarab_forge::TriggerKind::Upstream => {
            scarab_pipeline::GuardedOff::none()
        }
    };
    // What each library Step gets of its library's permissions, as Run
    // creation decides it. Its refusal is answered as a deny, like the
    // library and credential refusals below, for the Run as it was asked for.
    // The secrets are not looked up: this needs only Read on the Project, and
    // the answer would say which names are set in an Environment.
    let ports = crate::launch::governance::AdmissionPorts {
        secrets: None,
        ..st.admission_ports()
    };
    let mut run_ports = ports.for_run(&repo, &gov);
    let decided = match crate::launch::library_permissions::decide(
        st.forge.as_deref(),
        &mut run_ports,
        &event,
        &repo,
        std::borrow::Cow::Borrowed(&ir),
        &gov,
        &guarded_off,
    )
    .await
    {
        Ok(decided) => decided.map(|d| d.ir.into_owned()),
        Err(crate::launch::origin::TriggerError::Db(e)) => return Err(ApiError::Db(e)),
        Err(e) => return Err(ApiError::Db(DbError::Other(e.to_string()))),
    };
    let (ir, library_refusal) = match decided {
        Ok(ir) => (ir, None),
        Err(refusal) => (ir, Some(refusal)),
    };
    // As Run creation does: which cloud identities need no approval, then the
    // gate for the Steps that need one.
    let ir = crate::launch::admission::before_approval_ir(
        st.db.as_ref(),
        &event,
        &ir,
        &gov,
        &mut run_ports.identities,
    )
    .await
    .map_err(|e| match e {
        crate::launch::origin::TriggerError::Db(e) => ApiError::Db(e),
        e => ApiError::Db(DbError::Other(e.to_string())),
    })?;
    // As admission does: the gate the Environment adds is part of the Run
    // its Policies see (ADR-0078 §2), and missing-gate mode `refuse` refuses.
    let (ir, _) = crate::launch::admission::environment_approval_ir(&ir, &gov, &guarded_off)
        .map_err(|(refusal, _)| {
            refused(crate::launch::governance::admission_refusal_message(
                &refusal, org, &repo.name,
            ))
        })?;
    // The library and credential refusals, as Run creation decides them,
    // and each plugin gate's chosen connections, which the input lists (no
    // `connections` on any gate after a refusal: the answer carries the
    // refusal).
    let mut connections = crate::launch::connections::GateConnections::new();
    let admitted = match crate::launch::admission::library_admission(
        st.forge.as_deref(),
        &mut run_ports,
        &event,
        &repo,
        &ir,
        &gov,
        &guarded_off,
    )
    .await
    {
        Ok(Ok(admitted)) => {
            connections = admitted.connections().clone();
            Ok(admitted.clone_url().map(str::to_string))
        }
        // With no forge port this server cannot ask whether the forge mints
        // tokens, and Run creation always has one: a forge credential is not
        // checked here rather than refused for a reason Run creation would
        // not give (AUD-11).
        Ok(Err(crate::launch::governance::AdmissionRefusal::ForgeToken { messages }))
            if st.forge.is_none() =>
        {
            tracing::info!(
                org,
                project = %repo.name,
                ?messages,
                "policy test: forge credentials not checked, this server has no forge"
            );
            // The connections were checked before the forge credentials.
            // Read again, they can be refused now (a binding removed in
            // between): that is the refusal Run creation gives.
            match crate::launch::connections::gate_connections(
                st.admission_ports().plugins,
                org,
                &ir,
                &guarded_off,
            )
            .await
            .map_err(|e| ApiError::Db(DbError::Other(e)))?
            {
                Ok(chosen) => {
                    connections = chosen;
                    crate::exec::forge_token::repo_clone_url(
                        &event,
                        st.admission_ports().connections,
                    )
                    .await
                    .map(Ok)
                    .map_err(|e| ApiError::Db(DbError::Other(e)))?
                }
                Err(messages) => {
                    Err(crate::launch::governance::AdmissionRefusal::PluginConnection { messages })
                }
            }
        }
        Ok(Err(refusal)) => Err(refusal),
        Err(crate::launch::origin::TriggerError::Db(e)) => return Err(ApiError::Db(e)),
        Err(e) => return Err(ApiError::Db(DbError::Other(e.to_string()))),
    };
    // Then the event fields the Run reads, and each Step's privilege
    // request, `k8s_overlay` and placement profiles, through the functions
    // Run creation admits them with: a Run it would refuse for any of them is
    // a deny here too. The clone URL is the repository's, as Run creation
    // sets it. Images render against the event values and the launch
    // parameters as Run creation renders them: every Run has its inputs'
    // defaults, the policy test supplying no values of its own (RT-R2-5).
    let refusal = library_refusal
        .map_or(admitted, Err)
        .and_then(|clone_url| {
            let facts = crate::exec::forge_token::event_facts(
                &event,
                clone_url.as_deref(),
                &ir,
                &guarded_off,
            )
            .map_err(|messages| {
                crate::launch::governance::AdmissionRefusal::EventField { messages }
            })?;
            crate::launch::governance::admit_steps(
                &ir,
                &guarded_off,
                &gov,
                &params,
                &facts,
                crate::launch::governance::PlacementAdmission {
                    author_overlay: &st.author_overlay,
                    config: st.placement.as_deref(),
                    fork_code: event.is_fork_code(),
                    repo: Some(&repo),
                },
            )
        })
        .err()
        .map(|refusal| {
            crate::launch::governance::admission_refusal_message(&refusal, org, &repo.name)
        });
    let compiled = PolicyTestCompiledDto {
        steps: ir.steps.len(),
        ir_version: ir.ir_version,
        libraries: ir
            .steps
            .iter()
            .flat_map(|s| &s.origin)
            .filter(|o| o.kind == scarab_pipeline::OriginKind::Library)
            .map(|o| o.name.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect(),
    };

    let path = p.path.unwrap_or_else(|| ".scarab/ci.yaml".to_string());
    let now = st.clock.now().await.0;
    // The actor's linked Principal, as admission resolves it.
    let linked = st
        .actor_links()
        .principal_of(&event, &repo)
        .await
        .map_err(|e| ApiError::Db(DbError::Other(e.to_string())))?;
    let (facts, ctx) = crate::launch::admission::run_create_facts(
        &event,
        linked,
        &path,
        &repo,
        &gov,
        now,
        None,
        // The policy test takes no Upload: `file_inputs` is an empty list.
        Vec::new(),
        guarded_off,
    );
    let plugin_gates = run_create::plugin_gates(&ir);
    let input = match facts {
        Ok(mut facts) => {
            facts.gate_connections = connections;
            blocking(move || crate::launch::admission::run_create_input(&ir, facts)).await?
        }
        Err(e) => Err(e),
    };
    Ok(PipelineInput {
        input,
        ctx,
        plugin_gates,
        compiled,
        refusal,
    })
}

/// A supplied or recorded input with a string or a list over its cap is a
/// 400: the evaluator would refuse to bind it, no checkpoint records one,
/// and the plugin default, which reads the gates without binding them, would
/// walk an uncapped list whole.
fn check_input_caps(
    checkpoint: Checkpoint,
    input: &Value,
    schema_version: u32,
) -> Result<(), ApiError> {
    input_over_cap(checkpoint, input, schema_version).map_err(ApiError::BadRequest)
}

pub(super) fn input_over_cap(
    checkpoint: Checkpoint,
    input: &Value,
    schema_version: u32,
) -> Result<(), String> {
    use scarab_policy::schema::OverCap;
    let Some(schema) = scarab_policy::ir::schema_for(checkpoint, schema_version) else {
        return Ok(());
    };
    scarab_policy::schema::check_caps(&schema, input).map_err(|e| match e {
        OverCap::String(e) => format!(
            "the input's `{}` is {} bytes; a {checkpoint} input string is at most {} bytes",
            e.path, e.len, e.max
        ),
        OverCap::List(e) => format!(
            "the input's `{}` has {} items; a {checkpoint} input holds at most {} there",
            e.path, e.len, e.cap
        ),
    })
}

/// A draft Policy as a stored row, so the evaluator that takes stored
/// Policies takes it too: id `id` ("" for a plain draft), version 0.
pub(super) fn draft_row(org: &str, id: String, policy: Policy) -> StoredPolicy {
    StoredPolicy {
        id,
        scope: org_scope(org),
        name: policy.name.clone(),
        version: 0,
        content_hash: policy.content_hash(),
        body: policy,
        source: None,
        created_at: 0,
        updated_at: 0,
        deleted: false,
    }
}

/// What each rule of `policies` reads.
fn reads_of(policies: &[StoredPolicy]) -> Vec<PolicyReadsDto> {
    policies
        .iter()
        .map(|p| PolicyReadsDto {
            policy_id: p.id.clone(),
            version: p.version,
            name: p.name.clone(),
            rules: p
                .compile()
                .map(|ir| {
                    ir.rules
                        .iter()
                        .enumerate()
                        .map(|(index, r)| rule_reads(index, r))
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

/// Evaluate Policies without enforcing and without recording (ADR-0075 §9),
/// at any checkpoint. Read on the org evaluates stored Policies: the answer
/// names org Policies and can replay any recorded decision of the org, both
/// of which org Read already shows. Read on a Project evaluates that
/// Project's effective Policies and replays its decisions, which is what a
/// refused Run of the Project shows. A draft `policy` needs Administer on the
/// org, as saving it would: it runs rules the caller wrote, and only an org
/// admin's rules run at admission.
///
/// Policies: `policy` (a draft, compiled at the org level; a 400 when it
/// does not compile), `policy_id` (a stored Policy of this org), or neither
/// (the org's and the input's Project's effective Policies, as the
/// checkpoint consults them). Input: `input` (at `checkpoint`, by default
/// the Policy's, else `run.create`), `decision_id` (its recorded input,
/// checkpoint and schema version), or `pipeline` (a `run.create` input,
/// compiled here with `libs`; no forge read). A Policy at another checkpoint
/// than the input is a 400. A supplied or recorded input with a string or a
/// list over its cap is a 400. The built-in Environment rules a recorded
/// `step.admit` or `gate.resolve` decision holds are not evaluated again.
/// A Pipeline whose Run is over an input cap is answered as admission
/// decides it: each matched Policy is an error, which denies when the Policy
/// is enforced. A Pipeline that Run creation would refuse for a library or
/// credential reason (a yanked version, a forge credential, the build
/// sandbox) is a deny with that reason, from the check Run creation runs;
/// the answer names the reason in `refusal`, and `pipeline` says what was
/// compiled.
///
/// Permissions: Read on the input's Project for its effective Policies
/// (neither `policy` nor `policy_id`, which is what `scarab validate
/// --server` sends) or its own typed setting by id; Read on the org for an
/// org Policy by id; Administer on the org for a draft `policy`, as saving it
/// would need. Org Read covers every Project.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policy-test",
    params(("org" = String, Path, description = "org")),
    request_body = PolicyTestRequest,
    summary = "Evaluate Policies without enforcing or recording",
    responses(
        (status = 200, body = PolicyTestResponse),
        (status = 400, description = "not one input form, a draft that does not compile, a Pipeline that does not compile, a Run admission refuses before its Policies, a Policy at another checkpoint than the input, an input that cannot be matched, or a supplied input with a string or a list over its cap"),
        (status = 403, description = "no Read on the input's Project or the org, an org Policy by id without Read on the org, or a draft `policy` without Administer on the org"),
        (status = 404, description = "no such Policy or decision in this org, or policies not configured")
    )
)]
pub(crate) async fn policy_test(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<PolicyTestRequest>,
) -> Result<Json<PolicyTestResponse>, ApiError> {
    // A draft runs rules the caller wrote: org Administer, as saving one.
    let action = if body.policy.is_some() {
        Action::Administer
    } else {
        Action::Read
    };
    let caller = crate::auth::authenticate(&st, &headers, action).await?;
    let org_allowed =
        caller.may_globally(action) || caller.may(&st, action, &rbac_scope(&org, None)).await?;
    if body.policy.is_some() && !org_allowed {
        return Err(ApiError::Forbidden);
    }
    // Without org Read, Read on the input's Project evaluates that
    // Project's Policies: the decision a refused Run of the Project shows.
    // Checked before the input is compiled or evaluated. The Project is the
    // one the registry has under that name ignoring case, whose Policies
    // the evaluation reads (flow audit B16): a role on `payments` does not
    // read those of `Payments`.
    let project_allowed = |project: String| {
        let (st, caller, org) = (&st, &caller, &org);
        async move {
            let project = super::project_named(st, org, &project)
                .await?
                .flatten()
                .unwrap_or(project);
            let scope = rbac_scope(org, Some(&project));
            if org_allowed || caller.may(st, Action::Read, &scope).await? {
                Ok(())
            } else {
                Err(ApiError::Forbidden)
            }
        }
    };
    let store = store(&st)?;
    if body.policy.is_some() && body.policy_id.is_some() {
        return Err(ApiError::BadRequest(
            "name `policy` or `policy_id`, not both".into(),
        ));
    }
    let forms = [
        body.input.is_some(),
        body.decision_id.is_some(),
        body.pipeline.is_some(),
    ];
    if forms.iter().filter(|f| **f).count() != 1 {
        return Err(ApiError::BadRequest(
            "name exactly one of `input`, `decision_id` and `pipeline`".into(),
        ));
    }

    // A draft is compiled first: its checkpoint is the input's default.
    let draft = match body.policy {
        Some(raw) => Some(compiled_body(raw, Level::Org).await?),
        None => None,
    };
    // A stored Policy by id: read now for its checkpoint, but a missing one
    // is answered only after the input's permissions are, as before.
    let stored: Option<Option<StoredPolicy>> = match &body.policy_id {
        Some(id) => Some(
            store
                .get(id)
                .await
                .map_err(store_api_error)?
                .filter(|p| p.scope.org() == org && !p.deleted),
        ),
        None => None,
    };
    let policy_checkpoint = draft.as_ref().map(|p| p.checkpoint).or(stored
        .as_ref()
        .and_then(Option::as_ref)
        .map(|p| p.body.checkpoint));

    // For a Pipeline: what was compiled, and the refusal Run creation would
    // make before its Policies.
    let mut compiled = None;
    // The input (an `Err` when a Pipeline's could not be built), its
    // checkpoint and schema version, what `match` sees, and the Pipeline's
    // plugin gates.
    let (input, checkpoint, schema_version, ctx, plugin_gates) = if let Some(input) = body.input {
        let checkpoint = match body.checkpoint.as_deref() {
            Some(name) => checkpoint_named(name)?,
            None => policy_checkpoint.unwrap_or(Checkpoint::RunCreate),
        };
        let version =
            scarab_policy::ir::schema_version(checkpoint).expect("every checkpoint has a schema");
        let ctx = match_context_of(checkpoint, &input)?;
        project_allowed(ctx.project.clone()).await?;
        check_input_caps(checkpoint, &input, version)?;
        (Ok(input), checkpoint, version, ctx, None)
    } else if let Some(id) = body.decision_id {
        let record = store
            .decision(&id)
            .await
            .map_err(store_api_error)?
            .filter(|d| d.org == org)
            .ok_or(ApiError::NotFound)?;
        match record.project.clone() {
            Some(project) => project_allowed(project).await?,
            None if org_allowed => {}
            None => return Err(ApiError::Forbidden),
        }
        let checkpoint = record.decision.checkpoint;
        if body
            .checkpoint
            .as_deref()
            .is_some_and(|c| Checkpoint::parse(c) != Some(checkpoint))
        {
            return Err(ApiError::BadRequest(format!(
                "decision `{id}` is at `{checkpoint}`; leave out `checkpoint` or name that one"
            )));
        }
        if record.decision.input.is_null() {
            return Err(ApiError::BadRequest(format!(
                "decision `{id}` recorded no input (its Run did not fit an input list cap)"
            )));
        }
        check_input_caps(
            checkpoint,
            &record.decision.input,
            record.decision.schema_version,
        )?;
        let ctx = match_context_of(checkpoint, &record.decision.input)?;
        let version = record.decision.schema_version;
        (Ok(record.decision.input), checkpoint, version, ctx, None)
    } else {
        let pipeline = body.pipeline.expect("one form is present");
        if body
            .checkpoint
            .as_deref()
            .is_some_and(|c| c != Checkpoint::RunCreate.as_str())
        {
            return Err(ApiError::BadRequest(
                "a `pipeline` builds a run.create input; leave out `checkpoint`".into(),
            ));
        }
        project_allowed(pipeline.project.clone()).await?;
        let p = pipeline_input(&st, &org, caller.principal.handle(), pipeline).await?;
        compiled = Some((p.compiled, p.refusal));
        (
            p.input,
            Checkpoint::RunCreate,
            run_create::SCHEMA_VERSION,
            p.ctx,
            Some(p.plugin_gates),
        )
    };
    if let Some(at) = policy_checkpoint.filter(|c| *c != checkpoint) {
        return Err(ApiError::BadRequest(format!(
            "the policy is at `{at}` and the input at `{checkpoint}`; a Policy is evaluated at \
             its own checkpoint only"
        )));
    }

    // The Policies, as stored rows, so one evaluator serves all three.
    let policies: Vec<StoredPolicy> = if let Some(policy) = draft {
        vec![draft_row(&org, String::new(), policy)]
    } else if let Some(p) = stored {
        let p = p.ok_or(ApiError::NotFound)?;
        let id = p.id.clone();
        // An org Policy is read with org Read, as listing it is.
        if p.scope.project().is_none() && !org_allowed {
            return Err(ApiError::Forbidden);
        }
        // A Project typed setting applies to its own Project's Runs only.
        if let Some(project) = p.scope.project().filter(|p| {
            scarab_forge::project_name_key(p) != scarab_forge::project_name_key(&ctx.project)
        }) {
            return Err(ApiError::BadRequest(format!(
                "policy `{id}` is a typed setting of project `{project}`; the input is for \
                 project `{}`",
                ctx.project
            )));
        }
        vec![p]
    } else {
        store
            .effective(&org, Some(&ctx.project), checkpoint)
            .await
            .map_err(store_api_error)?
    };

    let reads_input = policies.clone();
    let decision = blocking(move || {
        evaluate_stored(
            checkpoint,
            schema_version,
            input.as_ref().map_err(String::as_str),
            plugin_gates.as_deref(),
            &ctx,
            &policies,
        )
    })
    .await?;
    let mut decision = decision;
    let reads = blocking(move || reads_of(&reads_input)).await?;
    let (pipeline, refusal) = match compiled {
        Some((compiled, refusal)) => (Some(compiled), refusal),
        None => (None, None),
    };
    // Run creation refuses before it consults Policies: a deny, whatever
    // the Policies answer.
    if let Some(why) = &refusal {
        let mut messages = vec![why.clone()];
        messages.extend(decision.messages().iter().cloned());
        decision.outcome = scarab_policy::decision::DecisionOutcome::Deny { messages };
    }
    Ok(Json(PolicyTestResponse {
        decision,
        policies: reads,
        pipeline,
        refusal,
    }))
}
