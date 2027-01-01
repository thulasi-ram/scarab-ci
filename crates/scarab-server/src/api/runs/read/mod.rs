//! Reading Runs: the Run list, one Run's status with its Steps and
//! attempts, and its event log.

/// The verdicts of a Run's Check lanes.
pub(crate) mod check_lanes;
pub(crate) mod credentials;
/// The files a Run took for its file inputs.
pub(crate) mod file_params;
/// The Run page's gate resolution per step.
pub(crate) mod gate_view;
/// The secrets a Run was started with.
pub(crate) mod secret_params;
/// How each Step's `skip_when` decided its current reach.
pub(crate) mod skip_condition;
/// What each Step was given less of than its Pipeline declares.
pub(crate) mod withheld;
/// The part of that list the server's config or the Run's settings decide.
pub(crate) mod withheld_config;

use axum::extract::{Path, Query, State};
use axum::http::HeaderMap;
use axum::response::sse::{Event, Sse};
use axum::Json;
use futures::stream;
use futures::stream::Stream;
use scarab_engine::{
    EventKind, EventPayload, RunId, RunStatus, StepStatus, TenantScope, Timestamp,
};
use scarab_identity::Action;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use utoipa::ToSchema;

use crate::api::runs::run_origin;
use crate::auth::{authenticate, authorize_caller, authorize_scoped};
use crate::base::error::ApiError;
use crate::base::people;
use crate::base::run_facts::{run_scope, run_status_name, step_status_name};
use crate::state::AppState;
use gate_view::{GateNoteDto, GateResolutionDto, GateVerdictDto, RunFailedGateDto};

#[derive(Debug, Serialize, ToSchema)]
pub struct RunStatusResponse {
    pub id: String,
    pub status: String,
    /// The **run number** — the per-repo sequential `#N`,
    /// the human handle shown in the run-detail breadcrumb + gutter. Absent for
    /// untenanted inline runs and pre-allocation runs. Distinct from `id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_number: Option<i64>,
    /// The tag a Rerun, a Retry or ask anyway sends as `If-Match`, quotes
    /// included, to be accepted only while the Run is as it was read. It
    /// changes with every intervention on the Run (a Rerun, a Retry, a
    /// cancel, a Run the server ended with its steps) and not as its steps
    /// progress. Read together with `steps`.
    pub rerun_etag: String,
    pub steps: Vec<StepStatusDto>,
    /// The Run's Check lanes beside the default one, by name, each with its
    /// own verdict. `status` is the default lane's. Omitted when the Run
    /// has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub check_lanes: Vec<check_lanes::CheckLaneDto>,
    /// The run's frozen launch parameters, `name → typed value`.
    /// A run-level constant resolved once at creation; non-secret by contract,
    /// so safe to expose. Empty when the run took none. Lets the UI's
    /// re-run flow pre-fill the form from the prior run's params.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    #[schema(value_type = Object)]
    pub params: std::collections::BTreeMap<String, serde_json::Value>,
    /// The files the Run took for its `type: file` inputs, one per input,
    /// in declaration order. Omitted when it took none. A file expires
    /// with the Run's other fences: read `snapshot_retention`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_params: Vec<file_params::RunFileParamDto>,
    /// The secret inputs the Run was started with, by name, without
    /// their values. Omitted when it has none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub secret_params: Vec<secret_params::RunSecretParamDto>,
    /// The pipeline this run executed: its file's `name:`, else the file name
    /// without `.scarab/` and the extension. Not a selection a dispatch can
    /// find the file by when the file has a `name:`; the Run's manifest
    /// names the file. Absent for inline runs and runs created before
    /// pipeline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// The run **Headline** — the one human line saying what this run
    /// is about (a push's commit subject; later a PR title / dispatch reason),
    /// disambiguated by the trigger kind. Display/audit only; absent when the
    /// trigger carried no headline and on runs created before headline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_title: Option<String>,
    /// The PR **base** branch — the branch a `pull_request` run
    /// targets, rendered `base ← head` in the ref cluster. A discrete origin
    /// fact; absent for non-PR runs and runs created before base-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_base: Option<String>,
    /// The PR **head** branch — the branch a `pull_request` run comes from
    /// (`pull_request.head.ref`, without `refs/heads/`), as the forge sent
    /// it: a fork PR's is the fork's branch name. The run's `git_ref` is
    /// `refs/pull/<N>/head`, which does not name it. Absent for non-PR runs
    /// and runs created before head-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_head: Option<String>,
    /// This run's **Workspace Snapshot** retention promise — the
    /// cold tier's time bound, made explicit rather than left implicit in a
    /// sweeper's config, plus any manual pin over it.
    pub snapshot_retention: SnapshotRetentionDto,
    /// The library versions this Run uses that are yanked in its org now.
    /// A Rerun or Retry of a Step from one is refused at
    /// launch: it reuses the Steps the Run was compiled with. Empty when none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub yanked_libraries: Vec<run_origin::RunYankDto>,
    /// The Environment the Run names (its pipeline's `environment:`), with
    /// its display name. Absent for a Run that names none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<run_origin::RunEnvironmentDto>,
    /// The Plugin pages the Run page may show in a sandboxed frame: one per
    /// gate step an enabled installation releases (`step_panel`), and one
    /// per such installation below the step graph (`run_panel`), where its
    /// manifest has a page for that place. Empty when none, and on a server
    /// where no frame can be minted (no sign-in).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plugin_frames: Vec<crate::plugin::frame::PluginFrameDto>,
    /// The Run is treated as code from a fork (a fork's pull request, or a
    /// run started at a commit rather than a branch or tag), and at least one
    /// of its Steps declares `secrets:`: those Steps get none of the secrets
    /// they declare. Omitted when false. The same as a `withheld` entry of
    /// kind `secrets` and cause `fork_code`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secrets_withheld: bool,
    /// What the Run's Steps were given less of than its Pipeline declares,
    /// one entry per kind and cause, naming the Steps: the roll-up of each
    /// Step's `withheld`. Empty when nothing was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<withheld::RunWithheldDto>,
    /// For a `failed` Run whose every failed step is a gate someone rejected
    /// (a person, an agent acting for one, or an external gate's token):
    /// the rejection. The Run reads Rejected. Absent for any other Run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rejection: Option<GateVerdictDto>,
}

/// The cold-tier retention promise over one Run's **Workspace Snapshots**.
///
/// Workspace Snapshots have two tiers with two policies. The warm
/// workspace service is bounded by **space** (LRU) and promises nothing — a miss
/// there is slower, never wrong. Object storage is the cold tier, bounded by
/// **time**, and *that* is the guarantee a user is given. Everything in this DTO
/// describes the cold tier only; nothing here can or should say anything about
/// the warm tier.
#[derive(Debug, Serialize, ToSchema)]
pub struct SnapshotRetentionDto {
    /// The retention window in days — what the GC sweeper actually enforces.
    pub retention_days: u32,
    /// When this run's Workspace Snapshots stop being promised (epoch millis).
    /// `None` while the run is **non-terminal**: a run that has not settled —
    /// including one suspended on a gate for weeks — is never GC-eligible
    /// regardless of age, so no expiry applies yet. Also `None` while
    /// **pinned**, because a pin holds the window open indefinitely.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// The promise has **lapsed**: this run is terminal, unpinned, and past its
    /// window, so its snapshots may already have been swept. Not the same as
    /// "gone" — GC is periodic and content is shared, so data often outlives the
    /// promise. The honest word for it is *expired*, not *deleted*, and a rerun
    /// resolves the difference by checking the store.
    pub expired: bool,
    /// A human **pinned** this run's Workspace Snapshots — hold them past the
    /// window for an investigation.
    pub pinned: bool,
    /// Who pinned it (`None` when unpinned, or when auth is off).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_by: Option<String>,
    /// When it was pinned, epoch millis.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned_at: Option<i64>,
}

impl people::ShowsPeople for SnapshotRetentionDto {
    fn refs(&self) -> Vec<&str> {
        self.pinned_by.as_deref().into_iter().collect()
    }
    fn show(&mut self, people: &people::People) {
        if let Some(by) = &mut self.pinned_by {
            people.show_one(by);
        }
    }
}

/// Build the retention promise for a run from its durable facts plus the
/// deployment's window. Pure, so the UI copy and the sweeper's behaviour cannot
/// drift apart by arithmetic.
pub(crate) fn snapshot_retention_dto(
    r: &scarab_engine::SnapshotRetention,
    retention_days: u32,
    now: Timestamp,
) -> SnapshotRetentionDto {
    let pinned = r.pinned_at.is_some();
    let window_ms = (retention_days as i64) * 24 * 60 * 60 * 1000;
    // Only a settled, unpinned run is on the clock at all.
    let expires_at = (!pinned && r.terminal).then(|| r.settled_at.0 + window_ms);
    SnapshotRetentionDto {
        retention_days,
        expires_at,
        expired: expires_at.is_some_and(|e| now.0 >= e),
        pinned,
        pinned_by: r.pinned_by.clone(),
        pinned_at: r.pinned_at.map(|t| t.0),
    }
}

/// `GET /v1/runs` body: the most recent runs, newest first.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunListResponse {
    pub runs: Vec<RunSummaryDto>,
}

/// Where a Run of a `replace-waiting` concurrency group was stopped when a
/// newer Run of the group replaced it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, ToSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplacedWhileDto {
    /// It had not started.
    Queued,
    /// A `manual` gate of it was waiting for a person.
    AwaitingApproval,
    /// Steps before its commit point were running.
    BeforeCommitPoint,
}

impl From<scarab_engine::ReplacedWhile> for ReplacedWhileDto {
    fn from(w: scarab_engine::ReplacedWhile) -> Self {
        match w {
            scarab_engine::ReplacedWhile::Queued => Self::Queued,
            scarab_engine::ReplacedWhile::AwaitingApproval => Self::AwaitingApproval,
            scarab_engine::ReplacedWhile::BeforeCommitPoint => Self::BeforeCommitPoint,
        }
    }
}

/// One run in the list view: identity, status, creation time (epoch millis),
/// and — when the run was stamped at creation — its owning tenant.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunSummaryDto {
    pub id: String,
    pub status: String,
    pub created_at: i64,
    /// Run duration in millis: `updated_at - created_at`. For a terminal run
    /// this is its total wall time; for an in-flight run, elapsed-to-last-update.
    /// Drives the dashboard's per-run bar heights.
    pub duration_ms: i64,
    /// The owning org, if the run is tenanted (trigger-created).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    /// The owning project (repo name), if tenanted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    /// The **run number** — the per-repo sequential `#N`,
    /// the human handle shown in the run-list gutter. Absent for untenanted
    /// inline runs and runs created before run-number allocation. Distinct from
    /// the opaque, unguessable `id`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_number: Option<i64>,
    /// The run's **origin** — the trigger facts it was born from, each stamped at
    /// creation and independently nullable (sparse across trigger kinds; all
    /// absent on runs created before origin-stamping). The trigger kind
    /// (`push`/`pull_request`/`tag`/…).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_kind: Option<String>,
    /// The **Actor** login — who caused the trigger (UI labels it "author").
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// The symbolic branch/tag ref the run ran on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
    /// The resolved commit the run pinned to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sha: Option<String>,
    /// The pull-request number, for `pull_request` runs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pr_number: Option<i64>,
    /// The PR **base** branch — the branch a `pull_request` run
    /// targets, rendered `base ← head` in the ref cluster. A discrete origin
    /// fact; absent for non-PR runs and runs created before base-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_base: Option<String>,
    /// The PR **head** branch — the branch a `pull_request` run comes from
    /// (`pull_request.head.ref`, without `refs/heads/`), as the forge sent
    /// it: a fork PR's is the fork's branch name. The run's `git_ref` is
    /// `refs/pull/<N>/head`, which does not name it. Absent for non-PR runs
    /// and runs created before head-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin_pr_head: Option<String>,
    /// The pipeline this run executed: its file's `name:`, else the file name
    /// without `.scarab/` and the extension. Not a selection a dispatch can
    /// find the file by when the file has a `name:`; the Run's manifest
    /// names the file. Absent for inline runs and runs created before
    /// pipeline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// The run **Headline** — the one human line saying what this run
    /// is about (a push's commit subject; later a PR title / dispatch reason),
    /// disambiguated by the trigger kind. Display/audit only; absent when the
    /// trigger carried no headline and on runs created before headline-stamping.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_title: Option<String>,
    /// The Environment this run deploys into — present only for a
    /// deploy run, whose pipeline declared `environment:`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// Whether this is a **deploy Run**: its pipeline, or one of
    /// its Steps, is marked `deploy: true`. Independent of `environment`.
    pub deploy: bool,
    /// The run's **waiting gates** (git-bug `c489346`): gate steps that are
    /// `Pending`, reached (every need `Succeeded` or an allowed failure) and
    /// have an open Attempt —
    /// the engine's "waiting gate". Since a waiting gate holds only its
    /// dependents, a Run with one can still be `running` while
    /// independent steps run, so this — not `status == suspended` — is what
    /// says a Run waits on a gate. Omitted when empty (and always for a
    /// terminal or queued Run).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_gates: Vec<WaitingGateDto>,
    /// For a `cancelled` Run, the newer Run whose start cancelled it: a newer
    /// Run of the same pipeline on the same ref or pull request, or a newer
    /// Run in a `cancel-in-progress` or `replace-waiting` concurrency group.
    /// Absent for any other status, for a Run a person cancelled, and for
    /// Runs cancelled before this was recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    /// With `replaced_by` from a `replace-waiting` group, where the Run was
    /// stopped: `queued`, `awaiting_approval` or `before_commit_point`.
    /// Nothing had deployed in any of them. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replaced_while: Option<ReplacedWhileDto>,
    /// For a `failed` or `dead_lettered` Run, the id of the step that failed
    /// first. Absent for any other status, and for a dead-lettered Run that
    /// failed no step (the engine gave up on the Run, not on a step).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_step: Option<String>,
    /// For a `failed` or `dead_lettered` Run, how many of its steps failed,
    /// `failed_step` included. Absent when `failed_step` is.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_steps_count: Option<u32>,
    /// How many of the run's steps are allowed failures: failed with an
    /// exit code their `allow_failure` lists, or in a Check lane other than
    /// the default one, so the run does not fail. Omitted when none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub allowed_failures: u32,
    /// For a `suspended` Run, the gate it is held at: of its waiting gates,
    /// the one whose wait opened first. A Run is suspended only on gates, so
    /// this is absent only for a Run that is not suspended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waiting_for: Option<WaitingForDto>,
    /// For a `failed` Run that a gate's rejection or expiry failed, that
    /// verdict, and the first other step that failed. Absent for any other
    /// Run, and for a Run whose failed gates failed some other way (a
    /// plugin's own verdict).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_gate: Option<RunFailedGateDto>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// The gate a suspended Run is held at ([`RunSummaryDto::waiting_for`]).
#[derive(Debug, Serialize, ToSchema)]
pub struct WaitingForDto {
    /// The gate step's id.
    pub step: String,
    /// `manual` (an approval anyone with write access gives),
    /// `environment_approval` (a `manual` gate the Environment's approvers
    /// release), `timer`, `external` or `plugin`.
    pub kind: String,
}

/// One waiting gate of a run in the list view ([`RunSummaryDto::waiting_gates`]).
#[derive(Debug, Serialize, ToSchema)]
pub struct WaitingGateDto {
    /// The gate step's id.
    pub step: String,
    /// The gate step's key: how a step route's `{step}` names it.
    pub key: String,
    /// The gate kind: `manual` / `timer` / `external`.
    pub kind: String,
    /// When its wait opened (epoch millis): its open Attempt's start.
    pub since: i64,
}

/// The list view's runs, each with its waiting gates. Steps are read only for
/// a `Running` or `Suspended` run — the only ones that can have a waiting gate.
async fn run_summaries(
    st: &AppState,
    runs: Vec<scarab_engine::RunSummary>,
) -> Result<Vec<RunSummaryDto>, ApiError> {
    // Only an active run can wait on a gate. Their steps are read in ONE
    // batched query for the page (review fit-F8): the list endpoints are
    // polled, and one `steps_of_run` per active run grew with the page.
    let active: Vec<RunId> = runs
        .iter()
        .filter(|r| matches!(r.status, RunStatus::Running | RunStatus::Suspended))
        .map(|r| r.run.clone())
        .collect();
    let mut steps_by_run = if active.is_empty() {
        std::collections::HashMap::new()
    } else {
        st.db.steps_of_runs(&active).await?
    };
    // Who rejected each failed Run's gate, by handle: one lookup for the page.
    let people = st
        .people(
            runs.iter()
                .filter_map(|r| r.gate_stop.as_ref()?.verdict.by.as_deref()),
        )
        .await;
    let mut trails = gate_view::TrailNames::default();
    let mut out = Vec::with_capacity(runs.len());
    for mut r in runs {
        let gate_stop = r.gate_stop.take();
        let active = matches!(r.status, RunStatus::Running | RunStatus::Suspended);
        let suspended = r.status == RunStatus::Suspended;
        let run = r.run.clone();
        let approval_gates = r.environment_approval_gates.clone();
        let mut dto = RunSummaryDto::from(r);
        if let Some(stop) = &gate_stop {
            dto.failed_gate = Some(RunFailedGateDto {
                verdict: gate_view::gate_verdict_dto(st, &mut trails, &people, stop).await,
                other_failed_step: stop.other_failed_step.as_ref().map(|s| s.0.clone()),
            });
        }
        if active {
            let steps = steps_by_run.remove(&run).unwrap_or_default();
            dto.waiting_gates = scarab_engine::waiting_gates(&steps)
                .into_iter()
                .filter_map(|s| {
                    Some(WaitingGateDto {
                        step: s.step.0.clone(),
                        key: s.key.clone().unwrap_or_else(|| s.step.0.clone()),
                        kind: s.gate_kind.clone()?,
                        since: s.attempts.last()?.started_at.0,
                    })
                })
                .collect();
        }
        if suspended {
            dto.waiting_for = dto
                .waiting_gates
                .iter()
                .min_by(|a, b| a.since.cmp(&b.since).then_with(|| a.step.cmp(&b.step)))
                .map(|g| WaitingForDto {
                    step: g.step.clone(),
                    kind: if g.kind == "manual" && approval_gates.iter().any(|s| s.0 == g.step) {
                        "environment_approval".to_string()
                    } else {
                        g.kind.clone()
                    },
                });
        }
        out.push(dto);
    }
    Ok(out)
}

impl From<scarab_engine::RunSummary> for RunSummaryDto {
    fn from(s: scarab_engine::RunSummary) -> Self {
        RunSummaryDto {
            id: s.run.0,
            status: run_status_name(s.status).to_string(),
            created_at: s.created_at.0,
            // Total wall time for a terminal run; for an in-flight run this is
            // elapsed-to-last-transition (the UI shows a live ticking elapsed
            // for running runs instead of trusting this frozen value).
            duration_ms: (s.updated_at.0 - s.created_at.0).max(0),
            org: s.tenant.as_ref().map(|(o, _)| o.clone()),
            project: s.tenant.as_ref().map(|(_, p)| p.clone()),
            run_number: s.run_number,
            trigger_kind: s.trigger_kind,
            actor: s.actor,
            git_ref: s.git_ref,
            sha: s.sha,
            pr_number: s.pr_number,
            origin_pr_base: s.pr_base,
            origin_pr_head: s.pr_head,
            pipeline: s.pipeline,
            trigger_title: s.trigger_title,
            deploy: s.deploy,
            environment: s.environment,
            waiting_gates: Vec::new(),
            replaced_by: s.replaced_by.map(|r| r.0),
            replaced_while: s.replaced_while.map(Into::into),
            failed_steps_count: s.failed_step.as_ref().map(|_| s.failed_steps),
            failed_step: s.failed_step.map(|f| f.0),
            allowed_failures: s.allowed_failures,
            waiting_for: None,
            failed_gate: None,
        }
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct StepStatusDto {
    pub id: String,
    /// The step's key: 12 random characters of lowercase base32, unique
    /// within the run and fixed for its life. A step route's `{step}`
    /// (`/v1/runs/{id}/steps/{step}/…`) names the step by this key, which
    /// needs no percent-encoding, where an authored id such as `amd64/image`
    /// needs a `%2F` that a proxy may rewrite.
    pub key: String,
    pub status: String,
    /// A `skipped` step that is **guarded off**: its own `when:` (or, for a
    /// library Step, its guard) decided it does not run for this Run's
    /// Event. It stays skipped for the whole Run: a Rerun of it is refused,
    /// and no Rerun or Retry of an earlier step brings it back. Start a new
    /// Run to run it. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub guarded_off: bool,
    /// A `skipped` step behind a guarded-off step: the id of the
    /// guarded-off step it needs, directly or through other steps. It can
    /// never run in this Run, so a Rerun of it is refused. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guarded_off_need: Option<String>,
    /// A step behind a step that is **skipped by condition**: the id of
    /// that step, which it needs directly or through other steps. A Rerun
    /// or Retry of it is refused: it would be skipped again. Rerun the
    /// skipped step, or Ask anyway on a gate. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skipped_by_condition_need: Option<String>,
    /// A `failed` step whose failure does not fail the Run: its last
    /// attempt exited with a code its `allow_failure` lists, or the step
    /// counts toward another Check lane (`check_lane`), which it fails
    /// instead. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allowed_failure: bool,
    /// The Check lane the step counts toward (`check_lanes` has its
    /// verdict). Absent for a step of the default lane, whose verdict is
    /// the Run's status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_lane: Option<String>,
    pub attempts: usize,
    /// Per-attempt detail — the rerun/retry history in append order.
    /// `attempts` is the count; this is the list, so the UI can show retries (a
    /// failed attempt followed by a succeeding one — the durable-execution story)
    /// and fold a step's logs per attempt. Empty until the step first launches.
    #[serde(default)]
    pub attempt_list: Vec<AttemptDto>,
    /// Upstream step ids this step depends on — the DAG in-edges. The
    /// UI folds these into the run's graph view.
    #[serde(default)]
    pub needs: Vec<String>,
    /// `manual`/`timer`/`external` if this step is a gate, else
    /// absent. Gates launch no pod; a waiting
    /// gate holds only the steps that need it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate: Option<String>,
    /// How this gate's latest wait resolved — its latest `GateResolved` in
    /// the run's journal, never re-derived. Absent for a step that is not a
    /// gate or a gate that has never resolved. A gate re-armed since (a
    /// retry or rerun) keeps showing the old verdict here; `gate_state`
    /// says where its current wait stands.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_resolution: Option<GateResolutionDto>,
    /// For a gate step: where its current wait stands. The same value a
    /// Plugin's frame gets as `gate.state` in its context. Absent for a step
    /// that is not a gate.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_state: Option<gate_view::GateStateDto>,
    /// Co-located sidecar services this step declares — rendered as
    /// sidecar nodes attached to the step, each with its own log stream (fetched
    /// via `?sidecar=<index>` on the step-logs endpoint). Empty for a step with
    /// no `services:`.
    #[serde(default)]
    pub services: Vec<StepServiceDto>,
    /// Names of pipeline-level shared services this step opts into via `uses:`
    /// — the DAG's service edges. Empty for a step that uses none.
    #[serde(default)]
    pub uses: Vec<String>,
    /// This Step is marked `deploy: true` — the Step of a deploy
    /// Run that deploys. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deploy: bool,
    /// The invoke chain this Step was inlined through, outermost first:
    /// the `origin` the compiler recorded, each library version
    /// marked when it is yanked in the Run's org. Empty for a Step written in
    /// the Pipeline file itself.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub origin: Vec<run_origin::OriginLinkDto>,
    /// For a `gate: plugin` node: who releases it, its expiry,
    /// its rendered inputs and its typed outputs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_gate: Option<run_origin::PluginGateViewDto>,
    /// This `manual` gate is an **Environment approval gate**:
    /// a Step after it uses the Run's Environment's authority, so releasing
    /// it needs the Environment's approvers and a step-up. Decided at Run
    /// creation. A gate the Environment added has an `origin` link of kind
    /// `environment`. On a Run created before the mark was stored, every
    /// `manual` gate of a Run that names an Environment is one, as the
    /// approve handler judges it. Omitted when false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub environment_approval_gate: bool,
    /// A waiting Environment approval gate whose approvals are in: when the
    /// Environment's wait timer runs out and the gate releases (Unix ms).
    /// Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval_release_at: Option<i64>,
    /// A waiting Environment approval gate that waits on the Environment's
    /// approvers: the Environment has approvers, or its rules cannot be read
    /// now. Omitted when false; on a waiting Environment approval gate that
    /// means the Environment has no approvers, and the first approval of
    /// anyone with write on the repository releases it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub approvers_needed: bool,
    /// A waiting `gate: plugin` node: why its plugin has not answered yet,
    /// as the plugin last said. Absent when the gate is not waiting or the
    /// plugin posted no note.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_note: Option<GateNoteDto>,
    /// A `manual` gate's `gate.approve_when` as written. Absent for any
    /// other step.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approve_when: Option<String>,
    /// How that condition decided the gate's current reach: approved by
    /// condition, or waiting for a person and why, with the values it read.
    /// Absent before the gate is reached (again, after a retry or rerun).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_condition: Option<gate_view::GateConditionDto>,
    /// The step's `skip_when` as written: a condition decided once when the
    /// step is reached, which skips it when true. Absent for a step without
    /// one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_when: Option<String>,
    /// How that condition decided the step's current reach: skipped by
    /// condition with the values it read, not skipped and why, or asked for
    /// anyway. Absent before the step is reached (again, after a Rerun or
    /// Retry).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skip_condition: Option<skip_condition::SkipConditionDto>,
    /// This Step declares `secrets:` and gets none of them, because the Run
    /// is treated as code from a fork. Omitted when false. The same as a
    /// `withheld` entry of kind `secrets` and cause `fork_code`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub secrets_withheld: bool,
    /// What this Step was given less of than its Pipeline declares, and
    /// why: what the stored Run says, and what its latest Attempt's launch
    /// recorded. Empty when nothing was.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub withheld: Vec<withheld::WithheldDto>,
    /// The credentials this Step's latest Attempt was given, by name. Absent
    /// when it got none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<credentials::StepCredentialsDto>,
    /// The privileged-only placement profile a Step with a privileged grant
    /// gets, as the placement config says now: not a record of where an
    /// attempt ran. Absent for a Step that needs none, a gate or a skipped
    /// step, and when the config has no such profile to give it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privileged_placement: Option<withheld_config::PrivilegedPlacementDto>,
    /// This Step has a privileged grant and the placement config allows it on
    /// the nodes other Pods run on, as the config says now. Omitted when
    /// false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub privileged_on_shared_nodes: bool,
}

/// One of a step's co-located **sidecar services** — a throwaway
/// backing container in the step's own Pod, reachable at `localhost:<port>`.
/// Positional: identified by its `index` in the step's authored `services:`,
/// which is also its container ordinal (`service-{index}`) and the `?sidecar=`
/// selector for its logs. Not a `needs`-able DAG node.
#[derive(Debug, Serialize, ToSchema)]
pub struct StepServiceDto {
    /// Index in the step's `services:` list — the log selector and container ord.
    pub index: usize,
    /// The service OCI image (e.g. `postgres:16`).
    pub image: String,
    /// Container ports the service listens on (all reachable at `localhost:<p>`).
    #[serde(default)]
    pub ports: Vec<u16>,
}

/// One attempt at executing a step — the rerun unit. A step with more
/// than one attempt is one that failed-and-retried (or was restarted); the last
/// attempt carries the current outcome.
#[derive(Debug, Serialize, ToSchema)]
pub struct AttemptDto {
    pub id: String,
    /// When this attempt started (unix-ms).
    pub started_at: i64,
    /// When this attempt ended (unix-ms); `null` while it runs. Read from the
    /// run's event log: the attempt's `AttemptFinished` or `AttemptSuperseded`
    /// entry, or for a `cancelled` attempt the step's cancel (or skip) that
    /// closed it. Also `null` when the log holds no such entry.
    #[schema(required = true)]
    pub finished_at: Option<i64>,
    /// `true` if this attempt ended in a classified failure. A later attempt may
    /// still have succeeded — that divergence is exactly the retry story worth
    /// showing. Retained for back-compat; prefer `outcome` for the full picture
    /// (a `superseded`/`cancelled` attempt is `failed:false` but NOT green).
    pub failed: bool,
    /// Coarse failure kind when `failed`: `infra` | `step` | `timeout` | `lost`
    /// | `config` | `missing-inputs` (an input snapshot gone from every tier —
    /// Rerun/Retry regenerates it; ticket e140121) | `gate` (a gate's wait
    /// resolved failed — e.g. not released within `gate.expires_after`; the
    /// reason is in `failure_detail`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The executor's human-readable cause for a failed attempt (ticket
    /// 4cf03d7) — e.g. "cold tier refused: connection refused" — alongside the
    /// machine-consumed `failure` class. Absent = the class is the whole story
    /// (or a pre-0041 row). Stored since migration 0041.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure_detail: Option<String>,
    /// The attempt's recorded outcome: `running` |
    /// `succeeded` | `failed` | `superseded` | `cancelled`. Unlike `failed` this
    /// distinguishes a *superseded* attempt (a rerun/retry replaced its input
    /// while it was still running and its Pod was torn down) from a genuine
    /// success — so the UI never renders an abandoned attempt green.
    pub outcome: String,
    /// The exit code of a failed attempt, when the executor reported one.
    /// `null` for an attempt that did not fail, for a failure with no exit
    /// code (a timeout, a lost Pod), and on attempts recorded before it was
    /// stored. Omitted when null.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// What holds a `running` attempt back from starting now: a credential the
    /// cloud does not give, a secret that is not set, a Pod with no node, an
    /// image that cannot be pulled. Omitted when nothing does. Once the attempt
    /// failed, `failure_detail` has the reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_by: Option<HeldByDto>,
}

/// What holds an attempt back from starting.
#[derive(Debug, Serialize, ToSchema)]
pub struct HeldByDto {
    /// A stable token, such as `CloudIdentityNotGiven`, `SecretNotSet`,
    /// `Unschedulable` or `ImagePullBackOff`.
    pub reason: String,
    /// The same for a person, when there is more to say.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// Since when (unix-ms).
    pub since: i64,
}

/// When each attempt of one run ended, read from the run's event log. The
/// `attempts` table stores no end time; every close of an attempt journals an
/// event in the same transaction, and that event's `at` is the end.
#[derive(Default)]
struct AttemptEnds {
    /// `(step, attempt)` → the `at` of its first `AttemptFinished` or
    /// `AttemptSuperseded`.
    by_attempt: std::collections::HashMap<(String, String), i64>,
    /// step → the `at` of each move to `Cancelled` or `Skipped`, in log order.
    /// A cancelled attempt journals no attempt-keyed event: the step's cancel
    /// (or a gate's "no longer needed" skip) closes it.
    step_closes: std::collections::HashMap<String, Vec<i64>>,
}

impl AttemptEnds {
    fn from_events(events: &[EventKind]) -> Self {
        let mut ends = Self::default();
        for e in events {
            match &e.kind {
                EventPayload::AttemptFinished { step, attempt, .. }
                | EventPayload::AttemptSuperseded { step, attempt, .. } => {
                    ends.by_attempt
                        .entry((step.0.clone(), attempt.0.clone()))
                        .or_insert(e.at.0);
                }
                EventPayload::StepTransitioned {
                    step,
                    to: StepStatus::Cancelled | StepStatus::Skipped,
                    ..
                } => {
                    ends.step_closes
                        .entry(step.0.clone())
                        .or_default()
                        .push(e.at.0);
                }
                _ => {}
            }
        }
        ends
    }

    /// When attempt `a` of `step` ended; `None` while it runs.
    fn finished_at(&self, step: &str, a: &scarab_engine::Attempt) -> Option<i64> {
        use scarab_engine::AttemptOutcome;
        if a.outcome == AttemptOutcome::Running {
            return None;
        }
        let own = self
            .by_attempt
            .get(&(step.to_string(), a.id.0.clone()))
            .copied();
        if a.outcome != AttemptOutcome::Cancelled {
            return own;
        }
        // The cancel that closed it is the first step close at or after its
        // start. A Pod that reports in after the cancel may still journal an
        // `AttemptFinished`; the cancel is the earlier of the two.
        let cancel = self
            .step_closes
            .get(step)
            .and_then(|closes| closes.iter().copied().find(|&at| at >= a.started_at.0));
        match (cancel, own) {
            (Some(c), Some(o)) => Some(c.min(o)),
            (c, o) => c.or(o),
        }
    }
}

/// Project a durable [`scarab_engine::Attempt`] to its wire DTO.
/// `finished_at` comes from [`AttemptEnds::finished_at`], `held_by` from the
/// run's `events`.
fn attempt_dto(
    step: &scarab_engine::StepId,
    a: &scarab_engine::Attempt,
    finished_at: Option<i64>,
    events: &[EventKind],
) -> AttemptDto {
    let failure = a.failure.as_ref().map(|f| {
        match f {
            scarab_engine::FailureKind::Infra { .. } => "infra",
            scarab_engine::FailureKind::Step => "step",
            scarab_engine::FailureKind::Timeout => "timeout",
            scarab_engine::FailureKind::Lost => "lost",
            scarab_engine::FailureKind::Config => "config",
            scarab_engine::FailureKind::MissingInputs => "missing-inputs",
            scarab_engine::FailureKind::Gate => "gate",
        }
        .to_string()
    });
    AttemptDto {
        id: a.id.0.clone(),
        started_at: a.started_at.0,
        finished_at,
        failed: a.failure.is_some(),
        failure,
        failure_detail: a.failure_detail.clone(),
        // The durable read (storage boundary) already resolved back-compat, so
        // `a.outcome` is authoritative here.
        outcome: a.outcome.as_str().to_string(),
        exit_code: a.exit_code,
        held_by: (a.outcome == scarab_engine::AttemptOutcome::Running)
            .then(|| scarab_engine::open_infra_condition(events, step, &a.id))
            .flatten()
            .map(|(condition, since)| HeldByDto {
                reason: condition.reason,
                message: condition.message,
                since: since.0,
            }),
    }
}

/// A **shared service** instance of a run — the evidence a shared
/// service exists and its lifecycle state. A shared service is NOT a DAG node
/// (it has no `needs`, no rerun action), so it is surfaced in a Services panel
/// beside the DAG, never inside it. Keyed `{run, take, name}`; a Rerun's new
/// Take is a fresh instance.
#[derive(Debug, Serialize, ToSchema)]
pub struct ServiceStatusDto {
    /// The declared service name: the host a consuming Step reaches it at (`<name>:<port>`).
    pub name: String,
    /// Lifecycle: `starting` | `ready` | `running` | `torn-down` | `failed`.
    pub status: String,
    /// The Take generation this instance belongs to (a Rerun opens a new one).
    pub take: i64,
    /// When the instance was born (unix-ms).
    pub created_at: i64,
}

/// Project a durable [`scarab_engine::RunService`] to its wire DTO.
pub(crate) fn service_status_dto(s: &scarab_engine::RunService) -> ServiceStatusDto {
    ServiceStatusDto {
        name: s.name.clone(),
        status: s.status.as_str().to_string(),
        take: s.take,
        created_at: s.created_at.0,
    }
}

/// Query for [`list_runs`]: an optional page size and org.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRunsQuery {
    /// Max runs to return (default [`DEFAULT_RUNS_LIMIT`], capped at [`MAX_RUNS_LIMIT`]).
    pub limit: Option<u32>,
    /// Only the runs of this org, filtered before `limit`. Absent = every
    /// org; present but empty is a 400.
    pub org: Option<String>,
}

/// Query for [`list_repo_runs`]: a page size plus an optional Environment.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ListRepoRunsQuery {
    /// Max runs to return (default [`DEFAULT_RUNS_LIMIT`], capped at [`MAX_RUNS_LIMIT`]).
    pub limit: Option<u32>,
    /// Only the deploy runs into this Environment (ADR-0074 §2). Absent = every
    /// run; present but empty is a 400, never a silent "match nothing".
    pub environment: Option<String>,
    /// `true`: only deploy Runs; `false`: only the rest (ADR-0074 §2). Absent =
    /// every run.
    pub deploy: Option<bool>,
}

/// Default page size for `GET /v1/runs`.
const DEFAULT_RUNS_LIMIT: u32 = 50;

/// Upper bound so a client can't request an unbounded scan.
const MAX_RUNS_LIMIT: u32 = 200;

/// The most recent runs, newest first — the runs-list view.
#[utoipa::path(
    get,
    path = "/v1/runs",
    params(
        ("limit" = Option<u32>, Query, description = "max runs to return (default 50, max 200)"),
        ("org" = Option<String>, Query, description = "only this org's runs, applied before `limit`; must not be empty")
    ),
    responses(
        (status = 200, body = RunListResponse),
        (status = 400, description = "`org` present but empty")
    )
)]
pub(crate) async fn list_runs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<ListRunsQuery>,
) -> Result<Json<RunListResponse>, ApiError> {
    // Tenancy scoping (ADR-0049): global roles see everything; scoped callers
    // see the runs of orgs/projects their bindings grant Read on, and an
    // issued API token sees only those its own scope also covers. Untenanted
    // runs (inline dev submissions) are visible to global roles only. The
    // store reads only those tenants, so another org's newer Runs never take
    // a place on the caller's page.
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let limit = q.limit.unwrap_or(DEFAULT_RUNS_LIMIT).min(MAX_RUNS_LIMIT);
    let readable = caller.tenants_where(&st, Action::Read).await?;
    let tenants = match q.org.as_deref() {
        Some("") => {
            return Err(ApiError::BadRequest(
                "`org` must name an org; omit it to list every org's runs".into(),
            ))
        }
        Some(org) => readable.intersect(&TenantScope::org(org)),
        None => readable,
    };
    let mut runs = if tenants.is_empty() {
        Vec::new()
    } else {
        st.db.list_runs_in(&tenants, limit).await?
    };
    if !caller.may_globally(Action::Read) {
        // The store already scoped the page; this check is a second line.
        // Resolve each distinct tenant once, never per run.
        let mut allowed: std::collections::HashMap<(String, String), bool> =
            std::collections::HashMap::new();
        let mut visible = Vec::with_capacity(runs.len());
        for r in runs {
            let Some(tenant) = r.tenant.clone() else {
                continue;
            };
            let ok = match allowed.get(&tenant) {
                Some(ok) => *ok,
                None => {
                    let scope = scarab_identity::Scope::Project {
                        org: tenant.0.clone(),
                        name: tenant.1.clone(),
                    };
                    let ok = caller.may(&st, Action::Read, &scope).await?;
                    allowed.insert(tenant.clone(), ok);
                    ok
                }
            };
            if ok {
                visible.push(r);
            }
        }
        runs = visible;
    }
    Ok(Json(RunListResponse {
        runs: run_summaries(&st, runs).await?,
    }))
}

/// The `rerun_etag` of a Run with `rearm_seq` interventions on it.
pub(crate) fn rerun_etag(rearm_seq: u64) -> String {
    format!("\"{rearm_seq}\"")
}

/// Current status of a run and its steps.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, body = RunStatusResponse), (status = 404, description = "no such run"))
)]
pub(crate) async fn get_run(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<RunStatusResponse>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    let caller = authenticate(&st, &headers, Action::Read).await?;
    if let Some(scarab_identity::Scope::Project { org, .. }) = scope.as_ref() {
        st.note_org_visit(&caller, org).await;
    }
    authorize_caller(&st, &caller, Action::Read, scope.as_ref()).await?;
    // The tag comes with the steps in one read, and before the rest: a tag
    // newer than the steps shown would let a Rerun confirmed on them through.
    let (rearm_seq, steps) = st.db.steps_with_rearm_seq(&run).await?;
    let status = st.db.run_status(&run).await?.ok_or(ApiError::NotFound)?;
    let params = st.db.run_params(&run).await?;
    let pipeline = st.db.run_pipeline(&run).await?;
    let trigger_title = st.db.run_trigger_title(&run).await?;
    let origin_pr_base = st.db.run_pr_base(&run).await?;
    let origin_pr_head = st.db.run_pr_head(&run).await?;
    let run_number = st.db.run_number(&run).await?;
    // The cold tier's TIME bound, stated rather than implied (ADR-0061 s5). Cheap
    // by construction: one row read plus arithmetic, no object-store round-trip —
    // the *promise* is a function of the run's lifecycle, and whether the bytes
    // happen to still be there is a separate (and more expensive) question the
    // rerun plan answers.
    let retention = st
        .db
        .run_snapshot_retention(&run)
        .await?
        .ok_or(ApiError::NotFound)?;
    let snapshot_retention = people::shown(
        st.identities.as_deref(),
        snapshot_retention_dto(&retention, st.snapshot_retention_days, st.clock.now().await),
    )
    .await;
    let file_params = people::shown(
        st.identities.as_deref(),
        file_params::file_params_of(st.db.as_ref(), &run, &params).await?,
    )
    .await;
    let secrets = st.db.secret_inputs(&run).await?;
    let secret_params = secrets.into_iter().map(Into::into).collect();
    // Enrich each step with its sidecar services + shared-service opt-ins (ADR-
    // 0058) from the stored spec, so the FE can render sidecar nodes and `uses`
    // edges and address per-sidecar logs by index. A step with no stored spec
    // (e.g. a gate) carries empty vecs.
    // The run's journal, read once: the gate view and each attempt's end time
    // both come from it.
    let events = st.db.events(&run).await?;
    let mut gate_views = gate_view::step_gate_views(&st, &steps, &events).await;
    // A failed Run every failed step of which is a rejected gate reads
    // Rejected.
    let rejection = match status {
        scarab_engine::RunStatus::Failed => {
            match scarab_engine::gate_stop_of(&steps, &events).filter(|s| s.rejected_run()) {
                Some(stop) => {
                    let people = st.people(stop.verdict.by.as_deref()).await;
                    let mut trails = gate_view::TrailNames::default();
                    Some(gate_view::gate_verdict_dto(&st, &mut trails, &people, &stop).await)
                }
                None => None,
            }
        }
        _ => None,
    };
    // Only frames a viewer can mint: without login sessions (the
    // dev-insecure posture) or frame sessions, none would load.
    let plugin_frames = match (st.plugins.as_deref(), scope.as_ref()) {
        (Some(plugins), Some(scarab_identity::Scope::Project { org, .. }))
            if st.plugin_frames().mintable() =>
        {
            crate::plugin::frame::run_plugin_frames(plugins, st.db.as_ref(), &run, org, &steps)
                .await
                // A part of the page: the Run renders without its frames.
                .unwrap_or_else(|e| {
                    tracing::warn!(error = %e, run = %run.0, "listing a Run's plugin frames");
                    Vec::new()
                })
        }
        _ => Vec::new(),
    };
    let run_origin::StepViews {
        views: mut origin_views,
        yanked: yanked_libraries,
        environment,
    } = run_origin::step_views(&st, &run, &steps).await?;
    let deploy_steps = st.db.deploy_steps_of_run(&run).await?;
    let environment = run_origin::run_environment(&st, &run, environment).await?;
    let attempt_ends = AttemptEnds::from_events(&events);
    let guarded_off = scarab_engine::guarded_off_steps(&events);
    let guarded_off_needs: std::collections::HashMap<scarab_engine::StepId, String> = steps
        .iter()
        .filter(|s| s.status == StepStatus::Skipped)
        .filter_map(|s| {
            scarab_engine::guarded_off_need(&s.step, &steps, &guarded_off)
                .map(|need| (s.step.clone(), need.0))
        })
        .collect();
    // A Rerun or Retry behind a Step skipped by condition is refused, so the
    // Step says which one it is behind.
    let by_condition = scarab_engine::skipped_by_condition(&events, &steps);
    let skipped_by_condition_needs: std::collections::HashMap<scarab_engine::StepId, String> =
        steps
            .iter()
            .filter_map(|s| {
                scarab_engine::guarded_off_need(&s.step, &steps, &by_condition)
                    .map(|need| (s.step.clone(), need.0))
            })
            .collect();
    // A `manual` gate rejected earlier in the Run and re-armed since, not
    // reached yet: its next reach asks a person, so it shows `asked_again`
    // now rather than a condition still to be decided.
    let mut skip_reaches: std::collections::HashMap<String, scarab_engine::SkipWhenReach> = steps
        .iter()
        .filter_map(|s| {
            let reach = scarab_engine::skip_when_reach(&events, &s.step).or_else(|| {
                (s.status == scarab_engine::StepStatus::Pending
                    && s.gate_kind.as_deref() == Some("manual"))
                .then(|| scarab_engine::gate_rejection(&events, &s.step))
                .flatten()
                .map(|(rejected_by, _)| scarab_engine::SkipWhenReach::AskedAgain { rejected_by })
            });
            reach.map(|r| (s.step.0.clone(), r))
        })
        .collect();
    let skip_people = st
        .people(skip_reaches.values().filter_map(skip_condition::asked_by))
        .await;
    // What each Step was given less of than the Pipeline declares: derived
    // from the deploy context and the stored specs, and recorded at launch.
    let deploy_context = st.db.run_deploy_context(&run).await?;
    // Read once, for the first waiting Environment approval gate.
    let mut approvers_needed: Option<bool> = None;
    let withheld_log = scarab_engine::WithheldLog::from_events(&events);
    let credentials_log = scarab_engine::StepCredentialsLog::from_events(&events);
    // What this server's config withholds, and the stored Pipeline, read
    // only when a Step needs it.
    let server_facts = withheld_config::ServerFacts::of(&st);
    let mut stored_pipeline = withheld_config::StoredPipeline::default();
    // What `forge_token:` each Step asked for, read from the stored Pipeline
    // only when a Step's stored config is locked to `read`.
    let mut asked_forge_tokens = None;
    let check_lanes = check_lanes::check_lane_dtos(&steps, status);
    let mut step_dtos = Vec::with_capacity(steps.len());
    for s in steps {
        let view = gate_views.remove(&s.step.0).unwrap_or_default();
        let origin_view = origin_views.remove(&s.step.0).unwrap_or_default();
        let deploy = deploy_steps.contains(&s.step);
        let spec = st.db.step_spec(&run, &s.step).await?;
        let (services, uses) = match &spec {
            Some(spec) => (
                spec.services
                    .iter()
                    .enumerate()
                    .map(|(index, svc)| StepServiceDto {
                        index,
                        image: svc.image.clone(),
                        ports: svc.ports.clone(),
                    })
                    .collect(),
                spec.uses.clone(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        let asked = match spec.as_ref().and_then(|s| s.forge_token.as_ref()) {
            Some(f) if f.read_only => {
                if asked_forge_tokens.is_none() {
                    asked_forge_tokens = Some(stored_forge_token_asks(&st, &run).await?);
                }
                asked_forge_tokens
                    .as_ref()
                    .and_then(|m| m.get(&s.step.0).copied())
            }
            _ => None,
        };
        // A Skipped Step (its `when:` was false, or a Step it needs did not
        // succeed) never launched, so it was given nothing less.
        let skipped = s.status == scarab_engine::StepStatus::Skipped;
        let given = s
            .current_attempt()
            .and_then(|a| credentials_log.of_attempt(&s.step, &a.id));
        let mut withheld = Vec::new();
        let mut privileged_placement = None;
        let mut privileged_on_shared_nodes = false;
        if !skipped {
            privileged_placement = server_facts.privileged_placement(spec.as_ref());
            privileged_on_shared_nodes = server_facts.privileged_on_shared_nodes(spec.as_ref());
            // A `registry_auth` Step stored with no library: the stored
            // Pipeline says whether the repository wrote it.
            let unlibraried = spec
                .as_ref()
                .and_then(|s| s.registry_auth.as_ref())
                .is_some_and(|r| r.library.is_none() && !r.locked_out);
            let written_by_repository = unlibraried
                && stored_pipeline
                    .get(st.db.as_ref(), &run)
                    .await?
                    .and_then(|ir| ir.steps.iter().find(|p| p.id == s.step.0))
                    .is_some_and(crate::exec::withheld::written_by_repository);
            withheld = withheld::step_withheld(
                &s,
                spec.as_ref(),
                deploy_context.as_ref(),
                asked,
                written_by_repository,
                &withheld_log,
                given,
            );
            let declared_results: Vec<String> = if server_facts.needs_declared_results() {
                stored_pipeline
                    .get(st.db.as_ref(), &run)
                    .await?
                    .and_then(|ir| ir.steps.iter().find(|p| p.id == s.step.0))
                    .map(|p| p.results.clone())
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            for w in server_facts.step_withheld(spec.as_ref(), &declared_results) {
                if !withheld.contains(&w) {
                    withheld.push(w);
                }
            }
        }
        let secrets_withheld = withheld
            .iter()
            .any(|w| w.kind == "secrets" && w.cause == "fork_code");
        let attempt_list = s
            .attempts
            .iter()
            .map(|a| attempt_dto(&s.step, a, attempt_ends.finished_at(&s.step.0, a), &events))
            .collect();
        let allowed_failure = s.is_allowed_failure();
        let credentials = given.cloned().map(credentials::StepCredentialsDto::from);
        let waits_on_approvers = if origin_view.environment_approval_gate
            && s.status == StepStatus::Pending
            && s.attempts
                .last()
                .is_some_and(|a| a.outcome == scarab_engine::AttemptOutcome::Running)
        {
            match approvers_needed {
                Some(needed) => needed,
                None => {
                    let needed = crate::govern::gate_release::approval_waits_on_approvers(
                        st.environment_governance.as_deref(),
                        deploy_context.as_ref(),
                    )
                    .await;
                    approvers_needed = Some(needed);
                    needed
                }
            }
        } else {
            false
        };
        let step_guarded_off =
            s.status == scarab_engine::StepStatus::Skipped && guarded_off.contains(&s.step);
        let step_guarded_off_need = guarded_off_needs.get(&s.step).cloned();
        let skipped_by_condition_need = skipped_by_condition_needs.get(&s.step).cloned();
        let skip_condition = skip_reaches.remove(&s.step.0).map(|r| {
            skip_condition::skip_condition_dto(r, origin_view.skip_when.as_deref(), &skip_people)
        });
        step_dtos.push(StepStatusDto {
            key: s.key.unwrap_or_else(|| s.step.0.clone()),
            id: s.step.0,
            status: step_status_name(s.status).to_string(),
            guarded_off: step_guarded_off,
            guarded_off_need: step_guarded_off_need,
            skipped_by_condition_need,
            allowed_failure,
            check_lane: s.check_lane,
            attempts: s.attempts.len(),
            attempt_list,
            needs: s.needs.into_iter().map(|n| n.0).collect(),
            gate: s.gate_kind,
            gate_resolution: view.gate_resolution,
            gate_state: view.gate_state,
            services,
            uses,
            deploy,
            origin: origin_view.origin,
            plugin_gate: origin_view.plugin_gate,
            environment_approval_gate: origin_view.environment_approval_gate,
            approval_release_at: view.approval_release_at,
            approvers_needed: waits_on_approvers,
            gate_note: view.gate_note,
            approve_when: origin_view.approve_when,
            gate_condition: view.gate_condition,
            skip_when: origin_view.skip_when,
            skip_condition,
            secrets_withheld,
            withheld,
            credentials,
            privileged_placement,
            privileged_on_shared_nodes,
        });
    }
    let secrets_withheld = step_dtos.iter().any(|s| s.secrets_withheld);
    let mut withheld = withheld::roll_up(
        step_dtos
            .iter()
            .map(|s| (s.id.as_str(), s.withheld.as_slice())),
    );
    // A `cancel-in-progress` or `replace-waiting` the Run does not get: the
    // stored Pipeline is read only for a Run held as queue, the trigger only
    // then too, and the Environment only for a Run that holds replace-waiting.
    if let Some((_, policy)) = st.db.run_concurrency(&run).await? {
        withheld.extend(
            concurrency_withheld_of(
                &st,
                &run,
                deploy_context.as_ref(),
                &mut stored_pipeline,
                policy,
            )
            .await?,
        );
    }
    Ok(Json(RunStatusResponse {
        id: run.0,
        status: run_status_name(status).to_string(),
        run_number,
        rerun_etag: rerun_etag(rearm_seq),
        steps: step_dtos,
        check_lanes,
        params,
        file_params,
        secret_params,
        pipeline,
        trigger_title,
        origin_pr_base,
        origin_pr_head,
        snapshot_retention,
        yanked_libraries,
        environment,
        plugin_frames,
        secrets_withheld,
        withheld,
        rejection,
    }))
}

/// The `forge_token:` each Step of `run` asks for in its stored Pipeline. A
/// Run with none stored, or one that does not decode, asks for nothing here.
async fn stored_forge_token_asks(
    st: &AppState,
    run: &RunId,
) -> Result<std::collections::HashMap<String, scarab_pipeline::ForgeToken>, ApiError> {
    let ir = st
        .db
        .run_ir(run)
        .await?
        .and_then(|ir| serde_json::from_value::<scarab_pipeline::PipelineIr>(ir).ok());
    Ok(ir
        .map(|ir| {
            ir.steps
                .into_iter()
                .filter_map(|s| Some((s.id, s.forge_token?)))
                .collect()
        })
        .unwrap_or_default())
}

/// Server-Sent-Events tail of the run's append-only event log — the status
/// timeline: RunCreated, transitions, attempt start/finish.
#[utoipa::path(
    get,
    path = "/v1/runs/{id}/events",
    params(("id" = String, Path, description = "run id")),
    responses((status = 200, description = "SSE stream of the run's event log"))
)]
pub(crate) async fn get_events(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Sse<impl Stream<Item = Result<Event, Infallible>>>, ApiError> {
    let run = RunId(id);
    let scope = run_scope(st.db.as_ref(), &run).await;
    authorize_scoped(&st, &headers, Action::Read, scope.as_ref()).await?;
    if st.db.run_status(&run).await?.is_none() {
        return Err(ApiError::NotFound);
    }
    // Each person by handle, whichever form the event stored (ADR-0080 §3).
    // A group that was an approver shows by its name.
    let events = st.db.events(&run).await?;
    let org = scope.as_ref().map_or("", |s| s.org());
    let events = st.approvers().shown(org, events, false).await;
    let items: Vec<Result<Event, Infallible>> = events
        .into_iter()
        .map(|e| {
            Ok(Event::default()
                .json_data(&e)
                .unwrap_or_else(|_| Event::default().data("{}")))
        })
        .collect();
    Ok(Sse::new(stream::iter(items)))
}

/// A repo's most recent runs, newest first — the dashboard's per-repo
/// history and pass/fail chart source. Scoped to the repo's tenant.
#[utoipa::path(
    get,
    path = "/v1/repos/{org}/{repo}/runs",
    params(
        ("org" = String, Path, description = "org slug"),
        ("repo" = String, Path, description = "project (repo) name"),
        ("limit" = Option<u32>, Query, description = "max runs (default 50, capped 200)"),
        ("environment" = Option<String>, Query, description = "only runs governed by this Environment; applied before `limit`; must not be empty"),
        ("deploy" = Option<bool>, Query, description = "true: only deploy Runs (pipeline or a Step marked `deploy: true`); false: only the rest; applied before `limit`")
    ),
    responses(
        (status = 200, body = RunListResponse),
        (status = 400, description = "`environment` present but empty, or `deploy` not a boolean")
    )
)]
pub(crate) async fn list_repo_runs(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path((org, repo)): Path<(String, String)>,
    Query(q): Query<ListRepoRunsQuery>,
) -> Result<Json<RunListResponse>, ApiError> {
    let scope = scarab_identity::Scope::Project {
        org: org.clone(),
        name: repo.clone(),
    };
    let caller = authenticate(&st, &headers, Action::Read).await?;
    st.note_org_visit(&caller, &org).await;
    authorize_caller(&st, &caller, Action::Read, Some(&scope)).await?;
    if q.environment.as_deref() == Some("") {
        return Err(ApiError::BadRequest(
            "`environment` must name an Environment; omit it to list every run".into(),
        ));
    }
    let limit = q.limit.unwrap_or(DEFAULT_RUNS_LIMIT).min(MAX_RUNS_LIMIT);
    let filter = scarab_engine::RunListFilter {
        environment: q.environment,
        deploy: q.deploy,
    };
    let runs = st
        .db
        .list_runs_for_tenant(&org, &repo, &filter, limit)
        .await?;
    Ok(Json(RunListResponse {
        runs: run_summaries(&st, runs).await?,
    }))
}

/// The run-level entry for the `concurrency:` policy `run` declares and does
/// not get, when it holds `policy` ([`withheld_config::concurrency_withheld`]).
/// The stored Pipeline and the trigger are read only for a Run held as
/// queue; the Environment only for one that holds `replace-waiting`.
async fn concurrency_withheld_of(
    st: &AppState,
    run: &RunId,
    deploy: Option<&scarab_engine::DeployContext>,
    stored_pipeline: &mut withheld_config::StoredPipeline,
    policy: scarab_engine::ConcurrencyPolicy,
) -> Result<Option<withheld::RunWithheldDto>, ApiError> {
    use scarab_engine::ConcurrencyPolicy::{Queue, ReplaceWaiting};
    let db = st.db.as_ref();
    let declared = if policy == Queue {
        stored_pipeline
            .get(db, run)
            .await?
            .and_then(|ir| ir.concurrency.as_ref())
            .map(|c| scarab_engine::ConcurrencyPolicy::from_wire(&c.policy))
    } else {
        Some(policy)
    };
    let own_code = match (declared, policy) {
        (Some(d), Queue) if d != Queue => match crate::base::run_facts::run_trigger(db, run).await?
        {
            Some((trigger, _)) => {
                crate::base::run_facts::builds_repository_code(db, &trigger).await?
            }
            None => false,
        },
        _ => true,
    };
    let refused = match (policy, deploy, st.environment_governance.as_ref()) {
        (ReplaceWaiting, Some(d), Some(store)) => store
            .org_environment(&d.org, &d.environment)
            .await
            .ok()
            .flatten()
            .is_some_and(|e| {
                e.protection.approval_gate.replace_waiting_runs
                    == scarab_project::ReplaceWaitingRuns::Refuse
            }),
        _ => false,
    };
    Ok(withheld_config::concurrency_withheld(
        &withheld_config::ConcurrencyFacts {
            declared,
            stored: Some(policy),
            own_code,
            refused,
        },
    ))
}
