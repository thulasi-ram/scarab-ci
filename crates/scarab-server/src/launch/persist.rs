//! Writing an admitted Run: the Run row and its first events, its
//! concurrency group, how a dispatch is recorded, and the end of a Run's
//! creation.

use scarab_engine::{
    ConcurrencyPolicy, Db, DbError, DeliveryRunClaim, EventKind, EventPayload, KeyedRunWrite,
    OutcomeWrite, RunId, RunStartKey, StepId, StepSpec, StepStatus, Timestamp, EVENT_VERSION,
};
use serde::Deserialize;
use utoipa::ToSchema;

use crate::base::approvers::asked_by::RecordedAsk;
use crate::base::run_facts::ASKED_BY;
use crate::launch::given::GivenInputs;
use crate::launch::governance::{
    admit_step_privileges, cache_config, AdmittedFacts, PlacementAdmission, RunGovernance,
};
use crate::launch::origin::{
    config_ref, origin_pr_base, origin_pr_head, origin_pr_number, origin_sha, run_pipeline_name,
    supersede_key, TriggerError,
};

/// What a Run's first row claims as it is written: something at most one Run
/// may hold.
#[derive(Clone, Copy)]
pub(crate) enum RunClaim<'a> {
    Nothing,
    /// The webhook path: the delivery's outcome for the Pipeline (ADR-0083
    /// §2).
    Delivery(&'a DeliveryRunClaim),
    /// A request with an Idempotency key.
    StartKey(&'a RunStartKey),
}

impl<'a> RunClaim<'a> {
    pub(crate) fn start_key(key: Option<&'a RunStartKey>) -> Self {
        key.map_or(RunClaim::Nothing, RunClaim::StartKey)
    }
}

/// Write the first row of `run` with its `claim`. `false`: another Run holds
/// what it claims, and nothing was written.
pub(crate) async fn begin_run(
    db: &dyn Db,
    run: &RunId,
    ir_version: u32,
    claim: RunClaim<'_>,
    now: Timestamp,
) -> Result<bool, DbError> {
    match claim {
        RunClaim::Nothing => {
            db.begin_run_creation(run, ir_version, EVENT_VERSION, now)
                .await?;
            Ok(true)
        }
        RunClaim::Delivery(delivery) => {
            let written = db
                .begin_delivery_run_creation(run, ir_version, EVENT_VERSION, delivery)
                .await?;
            Ok(matches!(written, OutcomeWrite::Written))
        }
        RunClaim::StartKey(key) => {
            let written = db
                .begin_keyed_run_creation(run, ir_version, EVENT_VERSION, key, now)
                .await;
            match written {
                Ok(written) => Ok(matches!(written, KeyedRunWrite::Written)),
                Err(e) => {
                    end_unanswered_start(db, run, e.to_string(), now).await;
                    Err(e)
                }
            }
        }
    }
}

/// The write of the first row of `run`, which claims an Idempotency key, or
/// the read that asks whether it is there, answered `error`. The row may be
/// committed all the same, and would hold the key for a Run nobody creates:
/// end that Run, so the request sent again starts another at once. With no
/// row there is nothing to end.
pub(crate) async fn end_unanswered_start(db: &dyn Db, run: &RunId, error: String, now: Timestamp) {
    match scarab_engine::fail_run_creation(db, run, error, now).await {
        Ok(()) | Err(DbError::Conflict) => {}
        // The sweep ends it, if it is there.
        Err(e) => tracing::warn!(
            run = %run.0,
            error = %e,
            "a run whose first row was not confirmed could not be ended"
        ),
    }
}

/// What [`consult_run_create`] did with the Run's first row.
pub(crate) enum RunRow {
    /// Written with the allow decision.
    Written,
    /// Not written: the caller writes it.
    NotWritten,
    /// Another Run holds what this one claims ([`RunClaim`]), and nothing
    /// was written.
    Claimed,
}

/// Which trigger a dispatch opts into: a human [`Manual`](DispatchKind::Manual)
/// dispatch (the default) or its programmatic [`Api`](DispatchKind::Api) sibling.
/// The named pipeline must declare the matching `on:` trigger to
/// be dispatchable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum DispatchKind {
    #[default]
    Manual,
    Api,
}

impl DispatchKind {
    pub(crate) fn trigger_kind(self) -> scarab_forge::TriggerKind {
        match self {
            DispatchKind::Manual => scarab_forge::TriggerKind::Manual,
            DispatchKind::Api => scarab_forge::TriggerKind::Api,
        }
    }

    /// Build the repo+ref-aware dispatch event (ADR-0043). Mirrors a push: `r#ref`
    /// is the **symbolic** dispatch ref (canonicalized, used for `allowed_refs`
    /// matching, ADR-0037), `sha` the **resolved commit** the config is read at and
    /// the Run pins to.
    #[allow(clippy::too_many_arguments)] // the event's fields, one each
    pub(crate) fn into_event(
        self,
        actor: String,
        repo: scarab_forge::RepoRef,
        r#ref: String,
        sha: String,
        reason: Option<String>,
        fork: bool,
        via: Option<scarab_forge::DelegationTrail>,
    ) -> scarab_forge::Event {
        match self {
            DispatchKind::Manual => scarab_forge::Event::Manual {
                actor,
                repo,
                r#ref,
                sha,
                fork,
                reason,
                via,
            },
            DispatchKind::Api => scarab_forge::Event::Api {
                actor,
                repo,
                r#ref,
                sha,
                fork,
                reason,
                via,
            },
        }
    }
}

/// The engine's DelegationTrail as the forge event carries it (the two crates
/// each hold a copy; ADR-0086 §6).
pub(crate) fn forge_delegation_trail(
    via: &scarab_engine::DelegationTrail,
) -> scarab_forge::DelegationTrail {
    scarab_forge::DelegationTrail {
        token_id: via.token_id.clone(),
        token_name: via.token_name.clone(),
        token_kind: via.token_kind.clone(),
        oauth_client: via.oauth_client.clone(),
        plugin_installation: via.plugin_installation.clone(),
    }
}

/// The forge event's DelegationTrail as the engine records it.
fn engine_delegation_trail(via: &scarab_forge::DelegationTrail) -> scarab_engine::DelegationTrail {
    scarab_engine::DelegationTrail {
        token_id: via.token_id.clone(),
        token_name: via.token_name.clone(),
        token_kind: via.token_kind.clone(),
        oauth_client: via.oauth_client.clone(),
        plugin_installation: via.plugin_installation.clone(),
    }
}

/// Durably materialize a compiled pipeline IR into a Run: store the IR on the
/// run (self-describing, ADR-0022), record RunCreated + the normalized trigger
/// on the event log, and create each step with its `needs`.
///
/// `admitted` is what admission fixed besides governance (ADR-0076 §9).
///
/// The run stays out of the scheduler's work list until every write has
/// landed ([`end_run_creation`]): a tick between two of them would launch a
/// step without its params, launch a guarded-off step before it is
/// Skipped, or start the run before its concurrency group exists. A creation
/// that fails partway ends the run Failed, never schedulable.
///
/// `given` are a dispatch's checked file and secret inputs (ADR 0096 §3,
/// 0108): once the first row exists the secrets are sealed and stored, and the
/// files are claimed and stored, before anything else is written,
/// and the Run stores each as what the file is while `params` (each file
/// input its path) feed the previews. A Run whose creation does not finish
/// gives its claims back.
#[allow(clippy::too_many_arguments)] // a cohesive persist routine; splitting hides the flow
pub(crate) async fn persist_run_from_ir(
    db: &dyn Db,
    run: &RunId,
    run_row_written: bool,
    claim: RunClaim<'_>,
    ir: &scarab_pipeline::PipelineIr,
    event: &scarab_forge::Event,
    pipeline: &str,
    read: PipelineRead<'_>,
    gov: &RunGovernance,
    guarded_off: &scarab_pipeline::GuardedOff,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    given: GivenInputs<'_>,
    admitted: &AdmittedFacts<'_>,
    concurrency_group: Option<&str>,
    now: Timestamp,
) -> Result<Persisted, TriggerError> {
    // The Run's first row may already be written, in its `run.create`
    // decision's transaction (git-bug bbc433e). Written to a database this
    // `db` does not read (stores paired differently), it is written here.
    // Its claim is written with it; a claim another Run holds leaves nothing
    // of this Run.
    let mut row_is_here = false;
    if run_row_written {
        match db.run_status(run).await {
            Ok(status) => row_is_here = status.is_some(),
            Err(e) => {
                if let RunClaim::StartKey(_) = claim {
                    end_unanswered_start(db, run, e.to_string(), now).await;
                }
                return Err(e.into());
            }
        }
    }
    if !row_is_here && !begin_run(db, run, ir.ir_version, claim, now).await? {
        return Ok(Persisted::Claimed);
    }
    // When the trigger arrived: a delivery's row time; else the database's
    // now, written by the store, so every arrival is on one clock (ADR-0092).
    let arrived_at = match claim {
        RunClaim::Delivery(delivery) => Some(delivery.arrived_at),
        RunClaim::Nothing | RunClaim::StartKey(_) => None,
    };
    let files = given.files;
    let pinned = files.zip(params).map(|(f, p)| f.stored_params(p));
    let written: Result<(), TriggerError> = async {
        if let Some(secrets) = given.secrets {
            secrets.store(db, run, now).await?;
        }
        if let Some(files) = files {
            files.store(db, run, now).await?;
        }
        write_run_from_ir(
            db,
            run,
            arrived_at,
            ir,
            event,
            pipeline,
            read,
            gov,
            guarded_off,
            Params {
                text: params,
                stored: pinned.as_ref().or(params),
            },
            admitted,
            concurrency_group,
            now,
        )
        .await
    }
    .await;
    let ended = end_run_creation(db, run, now, written).await;
    if let Some(files) = files {
        files.settle(db, run, matches!(ended, Ok(true))).await;
    }
    Ok(if ended? {
        Persisted::Created
    } else {
        Persisted::Ended
    })
}

/// A Run's launch parameters, two ways: `text` as templates read them (a
/// file input's path), which the creation-time previews render with, and
/// `stored` as the Run keeps them (a file input pinned to what the file
/// is).
#[derive(Clone, Copy)]
struct Params<'a> {
    text: Option<&'a std::collections::BTreeMap<String, serde_json::Value>>,
    stored: Option<&'a std::collections::BTreeMap<String, serde_json::Value>>,
}

/// The Pipeline file a Run is created from, as read from the forge: its
/// text and the commit it was read at (`None` when read at a symbolic ref no
/// commit was resolved for). Its path travels beside it.
#[derive(Clone, Copy)]
pub(crate) struct PipelineRead<'a> {
    pub(crate) yaml: &'a str,
    pub(crate) sha: Option<&'a str>,
}

/// What [`persist_run_from_ir`] made of the Run.
pub(crate) enum Persisted {
    /// Every write landed and the Run is schedulable.
    Created,
    /// Another Run holds what this one claims ([`RunClaim`]), and nothing of
    /// this Run was written.
    Claimed,
    /// The Run's first row was written, and the Run was ended or replaced
    /// before its creation finished (ADR-0083 §4).
    Ended,
}

/// The concurrency group's key for a Run of `ir`, rendered before its
/// `run.create` Policies are consulted and before any row of the Run is
/// written ([`admit_unrecorded`]).
pub(crate) fn concurrency_group_key(
    ir: &scarab_pipeline::PipelineIr,
    event: &scarab_forge::Event,
    params: Option<&std::collections::BTreeMap<String, serde_json::Value>>,
    admitted: &AdmittedFacts<'_>,
) -> Result<Option<String>, TriggerError> {
    // The concurrency group's key, rendered before anything is written: the
    // group is interpolated against the run's launch inputs and its checked
    // `event` values (ADR-0076 §9: the fields a template may read, each
    // passing its check — never the raw trigger event, whose free text
    // anyone who can comment writes), so `deploy-${{ inputs.deploy_env }}`
    // resolves to a *distinct* key per environment (`deploy-staging` vs
    // `deploy-production`) rather than colliding on the literal template. A
    // `${{ … }}` that cannot be resolved fails closed — never store a literal
    // template as the slot key — and leaves no Run behind.
    Ok(match &ir.concurrency {
        Some(c) => {
            let inputs = params
                .map(|p| serde_json::Value::Object(p.clone().into_iter().collect()))
                .unwrap_or_else(|| serde_json::Value::Object(serde_json::Map::new()));
            let interp_ctx = serde_json::json!({ "inputs": inputs, "event": admitted.event });
            let group = scarab_pipeline::cel::interpolate(&c.group, &interp_ctx).map_err(|e| {
                TriggerError::Pipeline(format!("concurrency group `{}`: {e}", c.group))
            })?;
            // Tenancy scope (QA finding; git-bug 5120335): the author's group name is
            // an arbitrary string, so it is scoped to the owning repo here — at
            // construction, exactly like `supersede_key` below — as
            // `{owner}/{name}:{group}`. Without the prefix, two unrelated tenants
            // both naming their group `deploy` would share one global slot
            // (`concurrency_slots.group_key` is a global PRIMARY KEY), serializing
            // across the tenant boundary — and under `cancel-in-progress` one
            // tenant's run would cancel the other's. Untenanted runs (no repo —
            // inline dev submissions) take an `inline:` namespace instead; it can
            // never collide with a repo-scoped key because a repo prefix always
            // carries a `/` before its first `:`. A Run of fork code takes a
            // `fork:` namespace of the repo (ADR-0092 §1): an outsider's
            // Pipeline file names the group, so its Runs serialize among
            // themselves and never hold, or wait on, the repository's own slot.
            Some(match event.repo() {
                Some(repo) if event.is_fork_code() => {
                    format!("fork:{}/{}:{group}", repo.owner, repo.name)
                }
                Some(repo) => format!("{}/{}:{group}", repo.owner, repo.name),
                None => format!("inline:{group}"),
            })
        }
        None => None,
    })
}

/// End a run creation begun with [`RunCreationStore::begin_run_creation`]. When every write
/// landed (`written` is `Ok`), make the run schedulable. Otherwise — or when
/// that last write fails — end the run `Failed` with the error as its reason
/// ([`scarab_engine::fail_run_creation`]), so a half-written run is never
/// scheduled and never sits `Pending` for good. The creation error is
/// returned either way.
///
/// `Ok(false)`: the run was ended (the creation sweep) or replaced by a
/// redelivery while it was being written (ADR-0083 §4), so it is not
/// created and is left as it is.
///
/// [`RunCreationStore::begin_run_creation`]: scarab_engine::stores::RunCreationStore::begin_run_creation
pub(crate) async fn end_run_creation<E>(
    db: &dyn Db,
    run: &RunId,
    now: Timestamp,
    written: Result<(), E>,
) -> Result<bool, E>
where
    E: std::fmt::Display + From<DbError>,
{
    let ended = match written {
        Ok(()) => db.finish_run_creation(run).await.map_err(E::from),
        Err(e) => Err(e),
    };
    if let Err(e) = &ended {
        if let Err(failed) = scarab_engine::fail_run_creation(db, run, e.to_string(), now).await {
            // The run stays Pending and out of the work list: never scheduled,
            // but shown Pending until someone clears it.
            tracing::warn!(
                run = %run.0,
                creation_error = %e,
                error = %failed,
                "run creation failed and the run could not be marked Failed"
            );
        }
    }
    ended
}

/// The Run's trigger record: the trigger context, and beside it the actor
/// and the Principal who started the Run (`started_by`, its id and handle)
/// when there is one. Also who asked for it (`asked_by`), which a schedule's
/// Run says is nobody and one started by an unlinked account says is unknown.
fn trigger_record(
    event: &scarab_forge::Event,
    started_by: Option<&crate::govern::policy_checkpoints::Named>,
    asked_by: &RecordedAsk,
) -> serde_json::Value {
    let mut record = serde_json::json!({ "trigger": event.context(), ASKED_BY: asked_by });
    if let Some(actor) = event.actor() {
        record["actor"] = serde_json::json!(actor);
    }
    if let Some(p) = started_by {
        record["started_by"] = serde_json::json!({ "id": p.id, "handle": p.handle });
    }
    record
}

/// Every write of [`persist_run_from_ir`] after the run row exists.
#[allow(clippy::too_many_arguments)] // a cohesive persist routine; splitting hides the flow
async fn write_run_from_ir(
    db: &dyn Db,
    run: &RunId,
    arrived_at: Option<Timestamp>,
    ir: &scarab_pipeline::PipelineIr,
    event: &scarab_forge::Event,
    pipeline: &str,
    read: PipelineRead<'_>,
    gov: &RunGovernance,
    guarded_off: &scarab_pipeline::GuardedOff,
    params: Params<'_>,
    admitted: &AdmittedFacts<'_>,
    concurrency_group: Option<&str>,
    now: Timestamp,
) -> Result<(), TriggerError> {
    let locked_out = gov.locked_out();
    let no_params = std::collections::BTreeMap::new();
    let params_or_none = params.text.unwrap_or(&no_params);
    // Freeze the resolved launch parameters on the run so every step's
    // interpolation (`${{ inputs.… }}`) and `SCARAB_PARAM_*` env re-derive
    // deterministically (ADR-0043 §5). A file input is stored as what the
    // file is; render reads its path from the IR (ADR 0096 §1).
    if let Some(stored) = params.stored {
        db.set_run_params(run, stored).await?;
    }
    // Tenancy (ADR-0049): stamp the owning (org, project) from the trigger's
    // repo, so run reads/lists can be scoped by the caller's bindings.
    // Untenanted runs (no repo — inline dev submissions) stay global-only.
    if let Some(repo) = event.repo() {
        db.set_run_tenant(run, &repo.owner, &repo.name).await?;
        // The scheduler's project (`<org>/<repo>`): the Cache keys and saves
        // under it (ADR-0065), and the per-project in-flight cap counts by it
        // (ADR-0011). Nothing else writes it; without it a Run's Cache is off.
        db.set_run_scheduling(run, &format!("{}/{}", repo.owner, repo.name), 0)
            .await?;
        // Allocate the per-repo run number (ADR-0057 amendment) once the tenant
        // is known — the human `#N` handle. Untenanted inline runs skip this.
        db.allocate_run_number(run, &repo.owner, &repo.name).await?;
    }
    // Origin (the runs-list surface): stamp the trigger facts this run was born
    // from — trigger kind (always), Actor, symbolic ref, resolved commit, PR
    // number, and PR base and head branches — as discrete columns beside
    // tenancy. Sparse by nature (a cron run has no actor/ref/sha; only a PR has
    // a number, a base and a head);
    // carries no scheduling authority, purely for display/audit.
    db.set_run_origin(
        run,
        event.trigger_kind().as_str(),
        event.actor(),
        event.protection_ref().as_deref(),
        origin_sha(event).as_deref(),
        origin_pr_number(event),
        origin_pr_base(event).as_deref(),
        origin_pr_head(event).as_deref(),
    )
    .await?;
    // How the start arrived when a token made it (ADR-0086 §6): the
    // dispatch's DelegationTrail, beside the Actor.
    if let Some(via) = event.delegation_trail() {
        db.set_run_origin_via(run, &engine_delegation_trail(via))
            .await?;
    }
    // The pipeline name (the runs-list/detail "which pipeline is this") — the
    // explicit `name:` from the IR when set, else the bare `.scarab/<name>`
    // selection. Stamped beside origin.
    let pipeline_name = run_pipeline_name(ir, pipeline);
    db.set_run_pipeline(run, &pipeline_name).await?;
    // The Pipeline file as read, for the Run page's Manifest tab: the Run
    // shows the YAML it compiled even after the file changes or goes.
    db.set_run_pipeline_source(
        run,
        &scarab_engine::RunPipelineSource {
            path: pipeline.to_string(),
            source: read.yaml.to_string(),
            sha: read.sha.map(str::to_string),
        },
    )
    .await?;
    // The Headline (ADR-0057): the one human line saying what this run is about,
    // extracted from the trigger event (a push's commit subject; thread B/C fill
    // PR title / dispatch reason) — already subject-only + capped char-safe by
    // the extractor. Display/audit only, never in the CEL/interpolation context.
    // Only stamped when the trigger carried one (skipped otherwise, leaving NULL).
    if let Some(title) = event.trigger_title() {
        db.set_run_trigger_title(run, &title).await?;
    }
    db.store_run_ir(
        run,
        &serde_json::to_value(ir).unwrap_or(serde_json::Value::Null),
    )
    .await?;
    // The checked `event` values every launch renders (ADR-0076 §9), fixed
    // now so a rerun or retry renders the same ones.
    db.set_run_event_facts(run, admitted.event).await?;
    // The cache scope, fixed now for the same reason: a rerun reads and
    // writes the Cache its Run started with (git-bug efcec77).
    if let Some(scope) = &admitted.cache_scope {
        db.set_run_cache_scope(run, scope).await?;
    }
    // ADR-0037: record the deploy context (repo + environment + git ref) so
    // gate-approval-time admission can look up the environment's protection
    // rules directly, without parsing the stored IR blob. Deploy runs only.
    if let (RunGovernance::Governed { environment, .. }, Some(repo)) = (gov, event.repo()) {
        db.set_run_deploy_context(
            run,
            &scarab_engine::DeployContext {
                org: repo.owner.clone(),
                project: repo.name.clone(),
                environment: environment.clone(),
                // ADR-0037: persist the *symbolic* ref, because gate-approval-time
                // admission re-checks the Environment's allowed_refs and
                // approvers against this value and deployment history records it.
                // A SHA here would silently break the second allowed_refs check
                // (the gate would never release under a non-empty allowed_refs).
                // Refless deploy events fall back to the read ref.
                git_ref: event.protection_ref().unwrap_or_else(|| config_ref(event)),
                // A fork PR is locked out of this environment's secrets (ADR-0015)
                // and — by extension — its governed privilege grants (ADR-0039).
                locked_out,
                // The Environment's id now, so a launch can tell it from one
                // created later under the name (ADR-0090).
                environment_id: gov.environment_id().map(|id| id.as_str().to_string()),
            },
        )
        .await?;
    }
    // The deploy marker (ADR-0074 §2): a Run is a deploy Run when its pipeline
    // or any Step is marked `deploy: true` — read from the IR once, here. It
    // drives the Runs list filter and the Run page's deploy-Step mark, and
    // exempts the Run from newest-wins cancel (below).
    let is_deploy_run = ir.is_deploy();
    if is_deploy_run {
        let steps: Vec<StepId> = ir.deploy_steps().into_iter().map(StepId).collect();
        db.mark_deploy_run(run, &steps).await?;
    }
    // Newest-wins cancel applies only to a Run that is both ungoverned (no
    // Environment, ADR-0032) and not a deploy Run (ADR-0074 §2): neither an
    // in-flight Environment run nor an in-flight deploy is disposable.
    let cancellable = matches!(gov, RunGovernance::Ungoverned) && !is_deploy_run;
    // Concurrency group (ADR-0011, 0032): serialize this run against others in the
    // same group under its policy; the key was rendered before the Run was
    // created ([`concurrency_group_key`]).
    if let (Some(c), Some(group)) = (&ir.concurrency, concurrency_group) {
        let declared = ConcurrencyPolicy::from_wire(&c.policy);
        // Read only for a policy that can cancel another Run.
        let builds_own_code = declared == ConcurrencyPolicy::Queue
            || (!gov.locked_out()
                && crate::base::run_facts::builds_repository_code(db, &event.context()["event"])
                    .await?);
        // ADR-0032: a governed (environment-targeting) deploy still SERIALIZES
        // against its group, but must never silently cancel the current slot
        // holder — an in-flight production deploy is not disposable. So a governed
        // run takes the queue-and-wait policy in place of a declared
        // `cancel-in-progress`; only ungoverned CI runs keep it. A deploy Run
        // (ADR-0074 §2) queues the same way. (Mirrors the supersede opt-out
        // below.) `replace-waiting` is kept for every Run that builds the
        // repository's own code: it never cancels a Run past its commit point
        // (ADR-0092).
        let policy = match declared {
            ConcurrencyPolicy::CancelInProgress if !cancellable => {
                // Said on the Run page and here (git-bug 869e9e3, X1).
                tracing::warn!(
                    run = %run.0,
                    group = %group,
                    "the pipeline's `cancel-in-progress` does not apply: a run an Environment \
                     governs, or a deploy run, waits its turn and never cancels another \
                     (`replace-waiting` replaces only Runs that have not started deploying)"
                );
                ConcurrencyPolicy::Queue
            }
            // A Run that does not build the repository's own code (fork
            // code, a comment trigger) never cancels or replaces another Run,
            // and is never replaced (ADR-0092 §1): whoever wrote it, or asked
            // for it, did not have to be able to push.
            ConcurrencyPolicy::ReplaceWaiting | ConcurrencyPolicy::CancelInProgress
                if !builds_own_code =>
            {
                tracing::warn!(
                    run = %run.0,
                    group = %group,
                    policy = declared.as_str(),
                    "the pipeline's policy does not apply: a run of fork code, or one a comment \
                     started, waits its turn and never cancels another"
                );
                ConcurrencyPolicy::Queue
            }
            declared => declared,
        };
        // What a newer Run of the group may replace this one before
        // (ADR-0092 §2), decided once, here, from the IR as created, and
        // stored before the Run joins the group, so a Run of the group never
        // reads it in the group without it.
        if policy == ConcurrencyPolicy::ReplaceWaiting {
            let governed = matches!(gov, RunGovernance::Governed { .. });
            let points: Vec<StepId> = scarab_policy::commit_point::commit_points(ir, governed)
                .into_iter()
                .map(StepId)
                .collect();
            db.set_run_commit_points(run, &points, arrived_at).await?;
        }
        db.set_run_concurrency(run, group, policy).await?;
    }
    // Newest-wins auto-cancel (ADR-0032): key non-deploy runs by (repo, ref,
    // pipeline) so a newer run supersedes older in-flight ones. A pipeline that
    // targets an Environment, or a deploy Run (ADR-0074 §2), opts out — a
    // superseded deploy must not be silently cancelled; no key means
    // `superseded_by` never returns it.
    if cancellable {
        if let Some(key) = supersede_key(event, pipeline) {
            db.set_supersede_key(run, &key).await?;
        }
    }
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind: EventPayload::RunCreated,
        at: now,
    })
    .await?;
    db.append_event(&EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        // The actor rides beside the trigger context, never in it (a login
        // is not matching or template data); a follow-up reads it back to
        // keep who started the chain (git-bug 149b4db). So does the
        // Principal who started the Run, which the `gate.resolve` Policies
        // read.
        kind: EventPayload::Raw(trigger_record(
            event,
            admitted.started_by,
            admitted.asked_by,
        )),
        at: now,
    })
    .await?;
    for step in &ir.steps {
        let needs: Vec<StepId> = step.needs.0.iter().map(|n| StepId(n.clone())).collect();
        let step_id = StepId(step.id.clone());
        // A guarded-off Step never launches in this Run (ADR 0093), so
        // admission did not decide what running it needs: it is stored with
        // none of it (no grants, sandbox, forge token, registry credential or
        // cloud identity), so no launch could use what was never checked.
        let off = guarded_off.contains(&step.id);
        if let Some(kind) = step.gate_kind() {
            // A gate step launches no unit — create it spec-less, then mark it a
            // durable suspend point of this kind (ADR-0008; engine: set_step_gate).
            // A `timer` gate carries its wait so the scheduler can auto-release.
            db.create_step_run(run, &step_id, None, &needs, now).await?;
            let timer = step.gate.as_ref().and_then(|g| g.after).map(i64::from);
            db.set_step_gate(run, &step_id, kind, timer).await?;
            // A plugin gate names the installation that releases it
            // (ADR-0076 §7); nobody else can pass it. It keeps the
            // connection it chose in each slot (ADR 0097 §3).
            if let Some(g) = &step.plugin_gate {
                db.set_gate_releaser(
                    run,
                    &step_id,
                    &g.releaser(),
                    admitted.connections.get(&step.id),
                )
                .await?;
            }
        } else {
            // ADR-0039: admit the step's privilege request against the
            // Project's privilege grant in the target Environment (ADR-0071
            // §8), fail-closed. A rejected request aborts the
            // whole run creation with a diagnostic — never a silent downgrade.
            // Admitted against the image as Run creation knows it, rendered
            // by the launch's own renderer (ADR-0076): a stored template is
            // not an image, and a `${{` left in it pins no digest.
            let image = scarab_pipeline::preview_image(
                &step.image,
                step.scope.as_ref(),
                &step.matrix_values,
                params_or_none,
                admitted.event,
            );
            // A command the launch will refuse (a value from outside the
            // Pipeline that may not be in a command, ADR-0076) is reported
            // now, with the reason the Step will fail with. The Run is still
            // created: the refusal is the Step's, at launch, as for any value
            // that does not render. A guarded-off Step never launches.
            let rendered = (!off).then(|| {
                scarab_pipeline::render(
                    scarab_pipeline::Templates {
                        image: "",
                        command: &step.command,
                        env: &[],
                    },
                    step.scope.as_ref(),
                    &step.matrix_values,
                    scarab_pipeline::Facts::Preview {
                        params: params_or_none,
                        declared: &ir.interface.inputs,
                        event: admitted.event,
                    },
                )
            });
            if let Some(Err(reason)) = rendered {
                tracing::warn!(step = %step.id, %reason, "step will fail when it launches");
            }
            let trusted_library = admitted.trusted_only.get(&step.id).cloned();
            // The sandbox (ADR-0018, amendment of 2026-11-12), as admission
            // decided it, with the library whose trust each launch checks
            // again. Admission refused the Run if a sandboxed Step had none.
            let sandbox = match (step.sandbox(), admitted.sandbox.get(&step.id)) {
                (Some(sandbox), Some(library)) => Some(scarab_engine::SandboxConfig {
                    sandbox,
                    org: event.repo().map(|r| r.owner.clone()).unwrap_or_default(),
                    library: library.clone(),
                }),
                (Some(_), None) if off => None,
                (Some(_), None) => {
                    return Err(TriggerError::Pipeline(format!(
                        "step `{}`: its sandbox was not admitted",
                        step.id
                    )))
                }
                (None, _) => None,
            };
            // The registry credential: a fork pull request's Pipeline is read
            // at the PR head, so like a Run locked out of its Environment it
            // gets none at any launch.
            let registry_auth =
                (!off && step.registry_auth.asks()).then(|| scarab_engine::RegistryAuthConfig {
                    owner: event.repo().map(|r| r.owner.clone()).unwrap_or_default(),
                    name: event.repo().map(|r| r.name.clone()).unwrap_or_default(),
                    locked_out: locked_out || event.is_fork_code(),
                    library: admitted.registry.library.get(&step.id).cloned(),
                    forge_library: admitted.registry.forge.get(&step.id).cloned(),
                    registry_auth_json: None,
                    derived_auth: None,
                    // Decided at each launch, never at Run creation.
                    credential_eligible: false,
                    from_placement_profile: false,
                });
            // Admission refused the Run already if a Step may not have what
            // it asks for; what is left to refuse here would be a mistake in
            // admission, and must not run.
            let (granted, k8s_overlay) = if off {
                (scarab_project::AdmittedGrants::default(), None)
            } else {
                admit_step_privileges(
                    step,
                    gov,
                    &image,
                    PlacementAdmission {
                        author_overlay: admitted.author_overlay,
                        config: admitted.placement,
                        fork_code: event.is_fork_code(),
                        repo: event.repo(),
                    },
                )
                .map_err(TriggerError::Pipeline)?
            };
            let spec = StepSpec {
                image: step.image.clone(),
                command: step.command.clone(),
                env: step.env.clone(),
                secrets: step.secrets.clone(),
                secret_inputs: step.secret_inputs.clone(),
                run_as_root: granted.run_as_root,
                run_as_user: step.security.as_ref().and_then(|s| s.non_root_uid()),
                add_capabilities: granted.add_capabilities,
                privileged: granted.privileged,
                timeout_seconds: step.timeout,
                workspace_inputs: vec![],
                // Per-PATH output publishing (ADR-0007): the backend prunes the
                // post-step snapshot to exactly these workspace-relative paths.
                // Empty = publish the whole workspace (the implicit default).
                workspace_outputs: step.outputs.clone().unwrap_or_default(),
                // Keyed directory Cache (ADR-0065 s1): the authored dirs/key
                // files persist with the spec; the scheduler resolves the key
                // and restore hints at launch.
                cache: cache_config(step),
                // The forge credential (ADR-0076 §9), as admission decided
                // it: a fork pull request (or a Run locked out of its
                // Environment's secrets) gets `read` whatever it asked for.
                // What each launch checks again is stored with it: that
                // lock to `read`, and the library the org trusted when the
                // Step may hold a long-lived token.
                forge_token: step.forge_token.filter(|_| !off).and_then(|asked| {
                    let repo = event.repo()?;
                    let read_only = locked_out || event.is_fork_code();
                    Some(scarab_engine::ForgeTokenConfig {
                        access: if read_only {
                            scarab_pipeline::ForgeToken::Read
                        } else {
                            asked
                        },
                        owner: repo.owner.clone(),
                        name: repo.name.clone(),
                        read_only,
                        trusted_library: trusted_library.clone(),
                        credential: None,
                    })
                }),
                sandbox,
                registry_auth,
                build: None,
                artifacts: step.artifacts.clone(),
                // A compiled Step holds a list; a map left by a Step that
                // was not inlined refuses the Run, never runs it on no profile.
                placement_profiles: step
                    .placement_profiles
                    .compiled()
                    .map_err(|e| TriggerError::Pipeline(format!("step `{}`: {e}", step.id)))?
                    .to_vec(),
                resources: step.resources.clone(),
                k8s_overlay,
                service_take: None,
                registry_auth_decided_off: admitted.registry_auth_off.contains(&step.id),
                // Admission checked no cloud identity of a guarded-off Step.
                identities: if off {
                    Vec::new()
                } else {
                    step.identity_names()
                },
                identity_targets: if off {
                    Default::default()
                } else {
                    step.identity_targets()
                },
                admitted_identities: Vec::new(),
                // What the Step's library was given, which each launch checks
                // again (ADR 0099 §7).
                library: admitted.library.get(&step.id).cloned().unwrap_or_default(),
                credential_server_token: None,
                resolved_secrets: Default::default(),
                // Sidecar services (ADR-0058) co-locate in this executed step's Pod.
                services: step.services.clone(),
                // Shared-service opt-in (ADR-0058): the executor labels this Pod
                // so each named service's NetworkPolicy admits it.
                uses: step.uses.clone(),
                // Matrix coordinate (ADR-0023): carried through so launch-time
                // interpolation resolves this leg's `${{ matrix.<dim> }}`.
                matrix_values: step.matrix_values.clone(),
                scope: step.scope.clone(),
                // The scheduler decides after the retry budget is
                // spent whether the exit code is one the author allowed.
                allow_failure: step.allow_failure.clone(),
                check_lane: step.check_lane.clone(),
                // Filled at each launch from the Run's stored file roots.
                run_file_roots: Vec::new(),
                org: None,
                project: None,
            };
            db.create_step_run(run, &step_id, Some(&spec), &needs, now)
                .await?;
        }
        // A Step that holds a long-lived forge credential only because its
        // library is trusted consumes no workspace (ADR-0076 §9): no file
        // another Step wrote (a `.git/config`, a hook) is present while the
        // token is mounted.
        if admitted.trusted_only.contains_key(&step.id) {
            db.set_step_inputs(run, &step_id, &[]).await?;
        } else if let Some(inputs) = &step.inputs {
            // Explicit input workspaces (ADR-0007), when the step declares a
            // subset of its needs — sharpens restart skip-if-unchanged
            // (ADR-0027).
            let inputs: Vec<StepId> = inputs.iter().map(|i| StepId(i.clone())).collect();
            db.set_step_inputs(run, &step_id, &inputs).await?;
        }

        // A guarded-off step is kept in the DAG (edges intact) but starts
        // Skipped, so the scheduler transitively skips its descendants (ADR-0033).
        // The transition, its journal entry and the `StepGuardedOff` record are
        // one commit (git-bug 586187a), written before the Run's first
        // `RunTransitioned`: that is how a Rerun or Retry knows the Step is
        // guarded off (ADR 0093).
        if off {
            let transitioned = EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::StepTransitioned {
                    step: step_id.clone(),
                    from: StepStatus::Pending,
                    to: StepStatus::Skipped,
                },
                at: now,
            };
            // The decision itself, in the same commit, so a Rerun or Retry
            // reads it rather than the skip's place in the journal.
            let marker = EventKind {
                version: EVENT_VERSION,
                run: run.clone(),
                kind: scarab_engine::StepGuardedOff {
                    step: step_id.clone(),
                }
                .payload(),
                at: now,
            };
            db.commit_step_transition(
                run,
                &step_id,
                StepStatus::Pending,
                StepStatus::Skipped,
                scarab_engine::AttemptFrontier::Any,
                None,
                None,
                &[transitioned, marker],
                &[],
            )
            .await?;
        }
    }
    Ok(())
}
