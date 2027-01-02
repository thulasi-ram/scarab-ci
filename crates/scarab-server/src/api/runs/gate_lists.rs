//! The gate lists of a person's dashboard (git-bug ffedf7e): the gates
//! waiting for a decision, and the gates rejected or expired recently,
//! across every org the caller may read.
//!
//! - `GET /v1/gates/waiting`: the open waits of `manual` gates
//!   (Environment and Fork Run approval gates among them) that wait on the
//!   caller's approval: the caller may approve the
//!   wait, by the rules the approve route applies
//!   ([`ApprovalRule::waiting_on`]). A gate the caller may only reject, and a
//!   timer, external or plugin gate (which waits on a clock, an outside
//!   system or a plugin), stays on its Run's page.
//! - `GET /v1/gates/failed?since=`: the gate waits that failed in a window
//!   of at most 30 days and are listed ([`listed_failure`]): the ones a
//!   person rejected, from a session or through a token or plugin
//!   installation acting for them (the DelegationTrail), and the ones that
//!   expired. A plugin answering its own gate with a fail and an external
//!   gate's token releasing it with `passed: false` are left out, as are
//!   the gates the scheduler failed for another reason.
//!
//! Both are cross-org, like `GET /v1/runs`, because the dashboard that shows
//! them lists Runs of every org; `org` narrows one to one org. A row is
//! listed only when the caller may read its Run's repository (the role of a
//! repository binding counts, and a token's scope narrows it), so a
//! repository the caller cannot read never shows, and an org the caller
//! cannot read is an empty list. Untenanted Runs are in neither list.
//!
//! Both ask the store only for the rows of the repositories the caller may
//! read (the waiting list: in which their person may also approve, and of
//! `manual` gates only), so another org's gates, or a timer's, never take
//! the place of the caller's. Each reads the whole of what it lists, at
//! most [`SCAN_MAX`] rows (`truncated` when there were more), filters it,
//! and pages it by a cursor: the totals are for the whole list, and a page
//! is never short because rows the caller may not read were skipped.
//! The operation is `run.read`, so an API token and a plugin acting for its
//! caller (PluginApi) may read them. A token's waiting list is its person's,
//! narrowed by the token's scope: it lists what waits on the person, who
//! approves in a browser or confirms the token's request, whatever the
//! token itself may do.

use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::Json;
use base64::Engine;
use serde::{Deserialize, Serialize};
use utoipa::{IntoParams, ToSchema};

use scarab_engine::{GateFailure, GateRunLabel, GateWait, RunId, StepId, TenantScope, Timestamp};
use scarab_identity::{Action, Scope};
use scarab_pipeline::{PipelineIr, StepSpec};
use scarab_project::ApproverRules;

use crate::api::runs::gates::is_environment_approval_gate;
use crate::api::runs::read::gate_view::{
    DelegationTrailDto, GateFailureOutcome, GateNoteDto, TrailNames,
};
use crate::auth::authenticate;
use crate::auth::caller::Caller;
use crate::base::error::ApiError;
use crate::base::people;
use crate::govern::gate_release::{ApprovalRule, Awaits, GateReleaseChecks};
use crate::state::AppState;

/// The page size when none is asked for, and the most a page holds.
pub const GATE_LIST_DEFAULT_LIMIT: u32 = 50;
pub const GATE_LIST_MAX_LIMIT: u32 = 200;

/// The most open waits, or failed verdicts, one request reads from the
/// store, of the repositories the caller may read. A list longer than this
/// is cut at it (`truncated`).
const SCAN_MAX: u32 = 1000;

/// How many open waits one store read returns while the waiting list
/// reads up to [`SCAN_MAX`].
const SCAN_BATCH: u32 = 250;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;
/// The failed list's window when `since` is not given: 7 days.
pub const FAILED_DEFAULT_WINDOW_MS: i64 = 7 * DAY_MS;
/// The widest window `since` may ask for: 30 days. Each request reads the
/// whole window for its totals, and the dashboard polls it; older failed
/// gates stay on each Run's page.
pub const FAILED_MAX_WINDOW_MS: i64 = 30 * DAY_MS;

/// Whether the failed list holds `f`, and as what: an expiry, or a
/// rejection a person made (directly or through a token or plugin acting
/// for them). A plugin's fail of its own gate and an external gate's token
/// are not a person's; to list them too, drop the `rejected_by_a_person`
/// check, which lists every verdict with a `by`.
fn listed_failure(f: &GateFailure) -> Option<GateFailureOutcome> {
    if f.expired {
        Some(GateFailureOutcome::Expired)
    } else if f
        .by
        .as_deref()
        .is_some_and(scarab_engine::rejected_by_a_person)
    {
        Some(GateFailureOutcome::Rejected)
    } else {
        None
    }
}

/// `GET /v1/gates/waiting` query.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct WaitingGatesQuery {
    /// Only this org's gates. Must not be empty.
    pub org: Option<String>,
    /// The `next` cursor of the previous page.
    pub after: Option<String>,
    /// At most this many gates (default 50, at most 200).
    pub limit: Option<u32>,
}

/// `GET /v1/gates/failed` query.
#[derive(Debug, Deserialize, IntoParams)]
#[into_params(parameter_in = Query)]
#[serde(deny_unknown_fields)]
pub struct FailedGatesQuery {
    /// Only this org's gates. Must not be empty.
    pub org: Option<String>,
    /// The window's start (Unix ms): gates that failed at or after it.
    /// Default 7 days ago; at most 30 days ago.
    pub since: Option<i64>,
    /// The `next` cursor of the previous page.
    pub after: Option<String>,
    /// At most this many gates (default 50, at most 200).
    pub limit: Option<u32>,
}

/// The Run a listed gate belongs to.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GateRunDto {
    pub run_id: String,
    /// The Run's number in its repository.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_number: Option<i64>,
    pub org: String,
    /// The repository (Project).
    pub project: String,
    /// The pipeline the Run executed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pipeline: Option<String>,
    /// The Run's Headline: a commit subject, a pull request title, a
    /// dispatch reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub run_title: Option<String>,
    /// The Environment a deploy Run deploys into.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
}

impl GateRunDto {
    fn new(run: &RunId, label: &GateRunLabel) -> Self {
        Self {
            run_id: run.0.clone(),
            run_number: label.run_number,
            org: label.org.clone(),
            project: label.project.clone(),
            pipeline: label.pipeline.clone(),
            run_title: label.title.clone(),
            environment: label.environment.clone(),
        }
    }
}

/// The approvals of a waiting gate's current wait.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateApprovalsDto {
    /// How many approvals count so far: on an Environment approval gate,
    /// its approvers' only.
    pub given: u32,
    /// How many must: 1 for a plain or Fork Run approval gate, the
    /// Environment's rules for an Environment approval gate.
    pub needed: u32,
}

/// The plugin a plugin gate waits on.
#[derive(Debug, Serialize, ToSchema)]
pub struct GatePluginDto {
    /// The plugin installation's name.
    pub name: String,
}

/// One gate waiting on the caller's approval.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateWaitDto {
    #[serde(flatten)]
    pub run: GateRunDto,
    /// The gate's step id.
    pub step: String,
    /// The gate's step key: the `{step}` of the approve and reject routes.
    pub key: String,
    /// `manual`, `environment_approval` (a `manual` gate the Environment's
    /// approvers release) or `fork_approval` (the gate a Run of fork code
    /// waits at); `timer`, `external` or `plugin` if the list holds them.
    pub kind: String,
    /// The wait's Attempt.
    pub attempt: String,
    /// When the gate was reached and its wait opened (Unix ms).
    pub reached_at: i64,
    /// When the wait expires and fails the gate (Unix ms), if it does.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// The approvals so far, and how many release the gate.
    pub approvals: GateApprovalsDto,
    /// Who started a Fork Run approval gate's Run (its trigger's actor): the
    /// person whose push or pull request triggered it, or who dispatched it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fork_author: Option<String>,
    /// The plugin a `plugin` gate waits on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin: Option<GatePluginDto>,
    /// A `plugin` gate's latest note: why its plugin has not answered.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gate_note: Option<GateNoteDto>,
}

/// A page of the gates waiting on the caller's approval, newest wait
/// first.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateWaitsPage {
    pub gates: Vec<GateWaitDto>,
    /// How many gates the whole list holds, every page together.
    pub total: u32,
    /// More gates wait than one request reads (1000 open waits): the list
    /// and its total cover the newest of them only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Pass as `after` for the next page; absent on the last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// One gate a person rejected, or that expired.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct GateFailureDto {
    #[serde(flatten)]
    pub run: GateRunDto,
    /// The gate's step id.
    pub step: String,
    /// The gate's step key, while the step is on record.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// As on a waiting gate: `manual`, `environment_approval`,
    /// `fork_approval`, `timer`, `external` or `plugin`.
    pub kind: String,
    /// The wait's Attempt the rejection or expiry closed.
    pub attempt: String,
    /// `rejected` (a person rejected it) or `expired` (nobody released it
    /// within its `gate.expires_after`).
    pub outcome: GateFailureOutcome,
    /// When it failed (Unix ms).
    pub failed_at: i64,
    /// The reason given, or for an expiry the reason it records.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Who rejected it: the person's handle. Absent for an expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// When a token or a plugin installation rejected it for `by`, which.
    /// Absent for a rejection from the person's own session and for an
    /// expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<DelegationTrailDto>,
}

/// A page of rejected and expired gates, newest first, and the window's
/// totals.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateFailuresPage {
    pub gates: Vec<GateFailureDto>,
    /// The window's start (Unix ms).
    pub since: i64,
    /// How many gates were rejected or expired in the window, every page
    /// together.
    pub total: u32,
    /// How many of those expired.
    pub expired_total: u32,
    /// How many of those a token or a plugin installation rejected for a
    /// person.
    pub agent_total: u32,
    /// The newest of those, or null.
    pub latest_agent: Option<GateFailureDto>,
    /// The window held more failed gates than one request reads (1000): the
    /// list and its totals cover the newest of them only.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub truncated: bool,
    /// Pass as `after` for the next page; absent on the last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// The order of both lists, and their cursor: newest first, then by run,
/// step and attempt id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ListKey {
    at: i64,
    run: String,
    step: String,
    attempt: String,
}

impl ListKey {
    fn order(&self) -> (Reverse<i64>, &str, &str, &str) {
        (Reverse(self.at), &self.run, &self.step, &self.attempt)
    }

    fn encode(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(json)
    }

    fn decode(raw: &str) -> Result<Self, ApiError> {
        let bad = || ApiError::BadRequest("`after` is not a cursor this list returned".into());
        let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(raw)
            .map_err(|_| bad())?;
        serde_json::from_slice(&bytes).map_err(|_| bad())
    }
}

impl Ord for ListKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.order().cmp(&other.order())
    }
}

impl PartialOrd for ListKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// `rows` (in [`ListKey`] order) after `after`, at most `limit`, and the
/// cursor of the next page when more remain.
fn page<T>(
    rows: Vec<T>,
    key: impl Fn(&T) -> ListKey,
    after: Option<&ListKey>,
    limit: u32,
) -> (Vec<T>, Option<String>) {
    let mut rest: Vec<T> = rows
        .into_iter()
        .filter(|r| after.is_none_or(|a| &key(r) > a))
        .take(limit as usize + 1)
        .collect();
    let more = rest.len() > limit as usize;
    rest.truncate(limit as usize);
    let next = more.then(|| rest.last().map(|r| key(r).encode())).flatten();
    (rest, next)
}

/// The query's page size and org.
fn limit_of(limit: Option<u32>) -> u32 {
    limit
        .unwrap_or(GATE_LIST_DEFAULT_LIMIT)
        .clamp(1, GATE_LIST_MAX_LIMIT)
}

/// `tenants`, narrowed to `org` when the query names one.
fn org_scope(tenants: TenantScope, org: Option<&str>) -> TenantScope {
    match org {
        Some(org) => tenants.intersect(&TenantScope::org(org)),
        None => tenants,
    }
}

fn org_of(org: Option<&str>) -> Result<Option<&str>, ApiError> {
    match org {
        Some("") => Err(ApiError::BadRequest(
            "`org` must name an org; omit it to list every org's gates".into(),
        )),
        org => Ok(org),
    }
}

/// What the caller may do in each repository, each asked once.
struct Access<'a> {
    st: &'a AppState,
    caller: &'a Caller,
    read: HashMap<(String, String), bool>,
    act: HashMap<(String, String), bool>,
}

impl<'a> Access<'a> {
    fn new(st: &'a AppState, caller: &'a Caller) -> Self {
        Self {
            st,
            caller,
            read: HashMap::new(),
            act: HashMap::new(),
        }
    }

    fn scope(label: &GateRunLabel) -> Scope {
        Scope::Project {
            org: label.org.clone(),
            name: label.project.clone(),
        }
    }

    /// May the caller read the Runs of `label`'s repository (its token's
    /// scope and role cap applied)?
    async fn reads(&mut self, label: &GateRunLabel) -> Result<bool, ApiError> {
        let k = (label.org.clone(), label.project.clone());
        if let Some(ok) = self.read.get(&k) {
            return Ok(*ok);
        }
        let ok = self
            .caller
            .may(self.st, Action::Read, &Self::scope(label))
            .await?;
        self.read.insert(k, ok);
        Ok(ok)
    }

    /// Does the person behind the caller have write in `label`'s
    /// repository, by their own role (a token's cap aside)? The role the
    /// approve route asks for.
    async fn writes(&mut self, label: &GateRunLabel) -> Result<bool, ApiError> {
        let k = (label.org.clone(), label.project.clone());
        if let Some(ok) = self.act.get(&k) {
            return Ok(*ok);
        }
        let ok = self
            .caller
            .person_may(self.st, Action::Write, &Self::scope(label))
            .await?;
        self.act.insert(k, ok);
        Ok(ok)
    }
}

/// The compiled steps of each Run, read once.
#[derive(Default)]
struct RunSteps(HashMap<String, Option<PipelineIr>>);

impl RunSteps {
    async fn spec<'s>(
        &'s mut self,
        st: &AppState,
        run: &RunId,
        step: &StepId,
    ) -> Result<Option<&'s StepSpec>, ApiError> {
        if !self.0.contains_key(&run.0) {
            let ir = st
                .db
                .run_ir(run)
                .await?
                .and_then(|ir| serde_json::from_value::<PipelineIr>(ir).ok());
            self.0.insert(run.0.clone(), ir);
        }
        Ok(self
            .0
            .get(&run.0)
            .and_then(Option::as_ref)
            .and_then(|ir| ir.steps.iter().find(|s| s.id == step.0)))
    }
}

/// The kind a list shows for a gate stored as `stored`: a `manual` gate is
/// a Fork Run approval gate, an Environment approval gate (in a deploy Run,
/// and fail-closed when its step cannot be read, as an approval treats it),
/// or a plain one.
fn shown_kind(stored: &str, spec: Option<&StepSpec>, deploy_run: bool) -> String {
    if stored != "manual" {
        return stored.to_string();
    }
    if spec.is_some_and(StepSpec::is_fork_run_approval_gate) {
        "fork_approval".into()
    } else if is_environment_approval_gate(deploy_run, spec) {
        "environment_approval".into()
    } else {
        "manual".into()
    }
}

/// The open waits of `manual` gates in `tenants`, newest first, at most
/// [`SCAN_MAX`] of them, read from the store in batches; and whether there
/// were more (the list was cut).
async fn scan_open_waits(
    st: &AppState,
    tenants: &TenantScope,
) -> Result<(Vec<GateWait>, bool), ApiError> {
    let mut waits: Vec<GateWait> = Vec::new();
    if tenants.is_empty() {
        return Ok((waits, false));
    }
    loop {
        // One more than the cap, to learn whether the cap cut the list.
        let want = (SCAN_MAX as usize + 1 - waits.len()).min(SCAN_BATCH as usize);
        let after = waits.last().map(GateWait::cursor);
        let batch = st
            .db
            .open_gate_waits(tenants, after.as_ref(), want as u32)
            .await?;
        let exhausted = batch.len() < want;
        waits.extend(batch);
        if waits.len() > SCAN_MAX as usize {
            waits.truncate(SCAN_MAX as usize);
            return Ok((waits, true));
        }
        if exhausted {
            return Ok((waits, false));
        }
    }
}

/// The waits of `waits` the caller may read whose gate is reached (every
/// need succeeded): the engine's waiting gates.
async fn readable_reached(
    st: &AppState,
    access: &mut Access<'_>,
    waits: Vec<GateWait>,
) -> Result<Vec<GateWait>, ApiError> {
    let mut readable = Vec::with_capacity(waits.len());
    for w in waits {
        if access.reads(&w.label).await? {
            readable.push(w);
        }
    }
    let runs: Vec<RunId> = readable
        .iter()
        .map(|w| w.run.clone())
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    if runs.is_empty() {
        return Ok(readable);
    }
    let steps = st.db.steps_of_runs(&runs).await?;
    let waiting: HashSet<(String, String)> = steps
        .values()
        .flat_map(|steps| scarab_engine::waiting_gates(steps))
        .map(|s| (s.run.0.clone(), s.step.0.clone()))
        .collect();
    readable.retain(|w| waiting.contains(&(w.run.0.clone(), w.step.0.clone())));
    Ok(readable)
}

fn wait_key(w: &GateWait) -> ListKey {
    ListKey {
        at: w.started_at.0,
        run: w.run.0.clone(),
        step: w.step.0.clone(),
        attempt: w.attempt.0.clone(),
    }
}

fn failure_key(f: &GateFailure) -> ListKey {
    ListKey {
        at: f.at.0,
        run: f.run.0.clone(),
        step: f.step.0.clone(),
        attempt: f.attempt.0.clone(),
    }
}

/// List the gates waiting on your approval
///
/// The gates waiting on the caller's approval in the Runs the caller may
/// read, newest wait first: `manual` gates, Environment approval gates and
/// Fork Run approval gates whose current wait the caller may approve, each
/// with the approvals so far. That takes write in the repository; an
/// Environment approval gate of an Environment with approvers also takes
/// being an approver whose approval it still needs. A gate the caller
/// already approved, or may only reject, is not listed, with one exception:
/// a gate that has its approvals and was not released, because a forge team
/// could not be read when they were given, is listed for each of its
/// approvers until one approves again. Paged by a cursor; `total` counts the
/// whole list.
#[utoipa::path(
    get,
    path = "/v1/gates/waiting",
    params(WaitingGatesQuery),
    responses(
        (status = 200, description = "a page of the gates waiting on the caller's approval", body = GateWaitsPage),
        (status = 400, description = "`org` present but empty, or a bad cursor"),
        (status = 401, description = "not signed in")
    )
)]
pub(crate) async fn list_waiting_gates(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<WaitingGatesQuery>,
) -> Result<Json<GateWaitsPage>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let org = org_of(q.org.as_deref())?;
    let limit = limit_of(q.limit);
    let after = q.after.as_deref().map(ListKey::decode).transpose()?;
    // The repositories the caller may read in which their person may
    // approve: the store reads no other tenant's waits.
    let tenants = org_scope(caller.readable_person_writable_tenants(&st).await?, org);
    let (waits, truncated) = scan_open_waits(&st, &tenants).await?;
    let mut access = Access::new(&st, &caller);
    let waits = readable_reached(&st, &mut access, waits).await?;

    // Cheapest first: the person's role in the repository (asked once per
    // repository), then a deploy Run's stored Steps (read once per Run),
    // then the wait's approvals and the Environment's rules (read once per
    // Environment).
    let mut specs = RunSteps::default();
    let mut releases = GateReleaseChecks::new(
        st.db.as_ref(),
        st.environment_governance.as_deref(),
        st.libraries.as_deref(),
        st.approvers(),
    );
    let mut candidates = Vec::new();
    for w in waits {
        if !access.writes(&w.label).await? {
            continue;
        }
        // Only a deploy Run's gate can be an Environment approval gate,
        // which its stored Step tells; the rest are read for the page only.
        let deploy_run = w.label.environment.is_some();
        let approval_gate = deploy_run
            && is_environment_approval_gate(true, specs.spec(&st, &w.run, &w.step).await?);
        candidates.extend(Candidate::of(&st, &mut releases, &caller, w, approval_gate).await?);
    }
    let person = &caller.principal.subject;
    let mut listed = Vec::new();
    for c in Candidate::told_who_asked(&st, candidates).await? {
        if let Some(approvals) = c.awaited(&st, person).await? {
            listed.push((c.wait, approvals));
        }
    }
    let key = |(w, _): &(GateWait, GateApprovalsDto)| wait_key(w);
    listed.sort_by_key(key);
    let total = u32::try_from(listed.len()).unwrap_or(u32::MAX);
    let (rows, next) = page(listed, key, after.as_ref(), limit);

    let mut gates = Vec::with_capacity(rows.len());
    for (w, approvals) in rows {
        let spec = specs.spec(&st, &w.run, &w.step).await?;
        let kind = shown_kind(&w.gate_kind, spec, w.label.environment.is_some());
        let expires_at = spec
            .and_then(|s| s.gate_expires_after())
            .map(|secs| w.started_at.0.saturating_add(i64::from(secs) * 1000));
        let plugin = (w.gate_kind == "plugin")
            .then_some(w.releaser.as_deref())
            .flatten()
            .and_then(|r| r.strip_prefix(scarab_plugin::PLUGIN_PRINCIPAL_PREFIX))
            .map(|name| GatePluginDto {
                name: name.to_string(),
            });
        let gate_note = if w.gate_kind == "plugin" {
            st.db
                .gate_wait_note(&w.run, &w.step, &w.attempt)
                .await?
                .map(|(note, at)| GateNoteDto { note, at: at.0 })
        } else {
            None
        };
        let fork_author = (kind == "fork_approval")
            .then(|| w.label.actor.clone())
            .flatten();
        gates.push(GateWaitDto {
            run: GateRunDto::new(&w.run, &w.label),
            step: w.step.0.clone(),
            key: w.key.clone(),
            kind,
            attempt: w.attempt.0.clone(),
            reached_at: w.started_at.0,
            expires_at,
            approvals,
            fork_author,
            plugin,
            gate_note,
        });
    }
    Ok(Json(GateWaitsPage {
        gates,
        total,
        truncated,
        next,
    }))
}

/// An open wait that may wait on the caller's approval, with what decides it.
struct Candidate {
    wait: GateWait,
    /// Who approved it so far, as ids.
    given: Vec<String>,
    approval_gate: bool,
    /// The Environment's rules, resolved now.
    rules: Option<Arc<ApproverRules>>,
}

impl Candidate {
    /// `w`, or `None` when nobody's approval releases it, or not the caller's
    /// whoever asked for the Run. The caller's person has write in the
    /// repository (checked before); what is left is the approve route's: a
    /// Step inlined from a yanked library version takes no approval, and no
    /// gate of a Run whose Environment cannot be resolved releases (the gate is
    /// held: a reject on its Run's page is the way out).
    async fn of(
        st: &AppState,
        releases: &mut GateReleaseChecks<'_>,
        caller: &Caller,
        w: GateWait,
        approval_gate: bool,
    ) -> Result<Option<Self>, ApiError> {
        let ctx = match w.label.environment {
            Some(_) => st.db.run_deploy_context(&w.run).await?,
            None => None,
        };
        let Some(rules) = releases
            .releasable(&w.label.org, ctx.as_ref(), &w.run, &w.step)
            .await
        else {
            return Ok(None);
        };
        let given = st.db.gate_wait_approvers(&w.run, &w.step).await?;
        let c = Self {
            given: people::canonical_ids(st.identities.as_deref(), &given).await,
            wait: w,
            approval_gate,
            rules,
        };
        // Who asked is read only for a person whose approval would count.
        if let Some(rules) = c.leaves_out_who_asked() {
            let anyone = rules.whoever_asked();
            if anyone.has_approvers() && !anyone.counts_approval_of(&caller.principal.subject) {
                return Ok(None);
            }
        }
        Ok(Some(c))
    }

    /// The rules, where they do not count whoever asked for the Run.
    fn leaves_out_who_asked(&self) -> Option<&ApproverRules> {
        self.rules
            .as_deref()
            .filter(|p| self.approval_gate && p.refuses_self_approval())
    }

    /// `candidates`, those whose Environment leaves out whoever asked for the Run
    /// with who that is, all read together.
    async fn told_who_asked(
        st: &AppState,
        mut candidates: Vec<Self>,
    ) -> Result<Vec<Self>, ApiError> {
        let untold: Vec<&mut Self> = candidates
            .iter_mut()
            .filter(|c| c.leaves_out_who_asked().is_some())
            .collect();
        let gates: Vec<(RunId, StepId)> = untold
            .iter()
            .map(|c| (c.wait.run.clone(), c.wait.step.clone()))
            .collect();
        for (c, asked) in untold.into_iter().zip(st.who_asked(&gates).await?) {
            let rules = c.rules.take();
            c.rules = rules.map(|r| Arc::new(ApproverRules::clone(&r).asked_by(asked)));
        }
        Ok(candidates)
    }

    /// The approvals of the wait and how many release it, when it waits on
    /// `person`'s approval by the gate's [`ApprovalRule`]
    /// ([`ApprovalRule::waiting_on`]); `None` when it does not. One whose
    /// approvals are enough and that nothing releases waits on every approver
    /// ([`Awaits::Again`]), or it would be on nobody's list.
    async fn awaited(
        &self,
        st: &AppState,
        person: &str,
    ) -> Result<Option<GateApprovalsDto>, ApiError> {
        let rule = ApprovalRule::of(self.approval_gate, Some(self.rules.as_deref()));
        let progress = match rule.waiting_on(&self.given, person) {
            None => return Ok(None),
            // The scheduler releases it when the timer runs out.
            Some(Awaits::Again(_)) if wait_timer_runs(st, &self.wait).await? => return Ok(None),
            Some(Awaits::Approval(progress) | Awaits::Again(progress)) => progress,
        };
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Ok(Some(GateApprovalsDto {
            given: count(progress.counted),
            needed: count(progress.needed),
        }))
    }
}

/// Whether `w`'s approvals met the Environment's rules when one was given, so
/// that its wait timer releases it.
async fn wait_timer_runs(st: &AppState, w: &GateWait) -> Result<bool, ApiError> {
    let events = st.db.events(&w.run).await?;
    Ok(scarab_engine::environment_approval_met(&events, &w.step).is_some())
}

/// List the gates that were rejected or expired
///
/// The gates a person rejected and the gates that expired in the Runs the
/// caller may read, since `since` (default 7 days ago, at most 30), newest
/// first: each one's `outcome`, who rejected it, and, when a token or a
/// plugin installation acted for that person, which (`via`). `total`,
/// `expired_total`, `agent_total` and `latest_agent` cover the whole
/// window. Paged by a cursor.
#[utoipa::path(
    get,
    path = "/v1/gates/failed",
    params(FailedGatesQuery),
    responses(
        (status = 200, description = "a page of rejected and expired gates and the window's totals", body = GateFailuresPage),
        (status = 400, description = "`org` present but empty, `since` more than 30 days ago, or a bad cursor"),
        (status = 401, description = "not signed in")
    )
)]
pub(crate) async fn list_failed_gates(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<FailedGatesQuery>,
) -> Result<Json<GateFailuresPage>, ApiError> {
    let caller = authenticate(&st, &headers, Action::Read).await?;
    let org = org_of(q.org.as_deref())?;
    let limit = limit_of(q.limit);
    let after = q.after.as_deref().map(ListKey::decode).transpose()?;
    let now = st.clock.now().await.0;
    let earliest = now - FAILED_MAX_WINDOW_MS;
    let since = q.since.unwrap_or(now - FAILED_DEFAULT_WINDOW_MS);
    if since < earliest {
        return Err(ApiError::BadRequest(format!(
            "`since` may be at most 30 days ago (no earlier than {earliest})"
        )));
    }
    // The store reads only the repositories the caller may read, so a
    // window cut at the cap is cut by gates the caller may see.
    let tenants = org_scope(caller.tenants_where(&st, Action::Read).await?, org);
    let failures = if tenants.is_empty() {
        Vec::new()
    } else {
        st.db
            .gate_failures_since(&tenants, Timestamp(since), SCAN_MAX + 1)
            .await?
    };
    let truncated = failures.len() > SCAN_MAX as usize;
    let mut access = Access::new(&st, &caller);
    let mut listed = Vec::new();
    for f in failures.into_iter().take(SCAN_MAX as usize) {
        if let Some(outcome) = listed_failure(&f) {
            if access.reads(&f.label).await? {
                listed.push((f, outcome));
            }
        }
    }
    let key = |(f, _): &(GateFailure, GateFailureOutcome)| failure_key(f);
    listed.sort_by_key(key);
    let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
    let total = count(listed.len());
    let expired_total = count(
        listed
            .iter()
            .filter(|(_, o)| *o == GateFailureOutcome::Expired)
            .count(),
    );
    let agent_total = count(listed.iter().filter(|(f, _)| f.via.is_some()).count());
    let latest_agent = listed.iter().find(|(f, _)| f.via.is_some()).cloned();
    let (rows, next) = page(listed, key, after.as_ref(), limit);

    let people = st
        .people(
            rows.iter()
                .chain(latest_agent.iter())
                .filter_map(|(f, _)| f.by.as_deref()),
        )
        .await;
    let mut specs = RunSteps::default();
    let mut trails = TrailNames::default();
    let mut gates = Vec::with_capacity(rows.len());
    for (f, outcome) in rows {
        let by = people.handle_opt(f.by.as_deref());
        gates.push(failure_dto(&st, &mut specs, &mut trails, f, outcome, by).await?);
    }
    let latest_agent = match latest_agent {
        Some((f, outcome)) => {
            let by = people.handle_opt(f.by.as_deref());
            Some(failure_dto(&st, &mut specs, &mut trails, f, outcome, by).await?)
        }
        None => None,
    };
    Ok(Json(GateFailuresPage {
        gates,
        since,
        total,
        expired_total,
        agent_total,
        latest_agent,
        truncated,
        next,
    }))
}

async fn failure_dto(
    st: &AppState,
    specs: &mut RunSteps,
    trails: &mut TrailNames,
    f: GateFailure,
    outcome: GateFailureOutcome,
    by: Option<String>,
) -> Result<GateFailureDto, ApiError> {
    let spec = specs.spec(st, &f.run, &f.step).await?;
    let kind = shown_kind(
        f.gate_kind.as_deref().unwrap_or("manual"),
        spec,
        f.label.environment.is_some(),
    );
    let via = match &f.via {
        Some(trail) => Some(trails.dto(st, trail).await),
        None => None,
    };
    Ok(GateFailureDto {
        run: GateRunDto::new(&f.run, &f.label),
        step: f.step.0,
        key: f.key,
        kind,
        attempt: f.attempt.0,
        outcome,
        failed_at: f.at.0,
        reason: f.reason,
        by,
        via,
    })
}
