//! The Run page's **gate view** (slice b, criterion 5): what
//! `GET /v1/runs/{id}` adds to each gate step so the UI can say why it is
//! where it is.
//!
//! - **`gate_resolution`** — how the gate's latest wait resolved, read from its
//!   latest `GateResolved` in the run's journal. Never re-folded: the verdict
//!   is the one the engine recorded.
//!
//! - **`gate_note`** — a waiting plugin gate's progress note: why its plugin
//!   has not answered yet, as the plugin last posted it on the open wait.
//!
//! - **`gate_state`** — where the gate's current wait stands
//!   ([`scarab_engine::current_gate_wait`]): the same answer a Plugin's
//!   frame gets in its context.
//!
//! - **`gate_condition`** — how a `manual` gate's `approve_when` decided
//!   its current reach ([`scarab_engine::gate_condition_decided`]): approved
//!   by condition, or not and why, with the values it read.
//!
//! A rejection a token or a plugin installation made for a person carries
//! its **DelegationTrail** ([`DelegationTrailDto`]), the same shape the gate
//! lists (`GET /v1/gates/failed`) use.
//!
//! Cheap by construction: the caller reads the run's journal once and hands it
//! in; the view walks it only when the run has a gate.

use serde::Serialize;
use std::collections::HashMap;
use utoipa::ToSchema;

use scarab_engine::{EventKind, EventPayload, GateWaitState, StepRun, StepStatus};

use crate::state::AppState;

/// Whose approval a waiting Environment approval gate does not count, because
/// the Environment's `self_approval` is `refuse`.
#[derive(Debug, Serialize, ToSchema)]
pub struct SelfApprovalDto {
    /// The handles of the people who started the Run or reran it up to this
    /// gate. Their approval does not count.
    pub asked_by: Vec<String>,
    /// Whoever reads this answer is one of them, by any account of theirs.
    pub you_asked: bool,
    /// Scarab does not know who started the Run, or a Run it follows. Whoever
    /// approves may be that person.
    pub starter_unknown: bool,
    /// Because of that, two different people must approve, also where one is
    /// enough otherwise. `false` where the Environment's `unknown_starter` is
    /// `usual_approvals`.
    pub two_people_needed: bool,
    /// Everyone else on the approver list together is not enough: the gate
    /// waits until an admin adds somebody, or it is rejected.
    pub nobody_left: bool,
}

/// [`SelfApprovalDto`] of gate `step` under `rules`, for `viewer` (an id);
/// `None` when who asked cannot be read now.
pub(crate) async fn self_approval(
    st: &AppState,
    rules: &scarab_project::ApproverRules,
    events: &[EventKind],
    step: &StepRun,
    viewer: &str,
) -> Option<SelfApprovalDto> {
    let rules = st
        .asked_in(rules.clone(), &step.run, events, &step.step)
        .await
        .inspect_err(|e| tracing::warn!(run = %step.run.0, error = %e, "a Run page does not say whose approval is left out"))
        .ok()?;
    let left_out = rules.left_out(viewer)?;
    Some(SelfApprovalDto {
        asked_by: left_out.people,
        you_asked: left_out.viewer,
        starter_unknown: left_out.starter_unknown,
        two_people_needed: left_out.two_people_needed,
        nobody_left: left_out.nobody_left,
    })
}

/// The gate facts of one step. Every field is `None` for a step with nothing
/// to say.
#[derive(Default)]
pub(crate) struct StepGateView {
    pub gate_resolution: Option<GateResolutionDto>,
    /// Where a gate's current wait stands.
    pub gate_state: Option<GateStateDto>,
    /// A waiting Environment approval gate whose approvals are in: when its
    /// wait timer runs out and the scheduler releases it (Unix ms).
    pub approval_release_at: Option<i64>,
    /// A waiting plugin gate's note on its open wait.
    pub gate_note: Option<crate::api::runs::read::gate_view::GateNoteDto>,
    /// How a `manual` gate's `approve_when` decided its current reach.
    pub gate_condition: Option<GateConditionDto>,
}

/// The gate view of every step that has one, by step id. `events` is the run's
/// journal, as the store returns it.
pub(crate) async fn step_gate_views(
    st: &AppState,
    steps: &[StepRun],
    events: &[EventKind],
) -> HashMap<String, StepGateView> {
    let mut views: HashMap<String, StepGateView> = HashMap::new();
    if !steps.iter().any(StepRun::is_gate) {
        return views;
    }
    for gate in steps.iter().filter(|s| s.is_gate()) {
        let wait = scarab_engine::current_gate_wait(gate, steps, events);
        let view = views.entry(gate.step.0.clone()).or_default();
        view.gate_state = Some(wait.state.into());
        view.gate_condition =
            scarab_engine::gate_condition_decided(events, &gate.step).map(|d| GateConditionDto {
                approved: d.approved,
                expression: d.condition.expression,
                values: d.condition.values,
                reason: d.reason,
            });
    }
    // Who resolved a gate shows by handle (ADR-0080 §3).
    let events = crate::base::people::shown(st.identities.as_deref(), events.to_vec()).await;
    for gate in steps
        .iter()
        .filter(|s| s.gate_kind.as_deref() == Some("manual") && s.status == StepStatus::Pending)
    {
        if let Some(met) = scarab_engine::environment_approval_met(&events, &gate.step) {
            views
                .entry(gate.step.0.clone())
                .or_default()
                .approval_release_at = Some(met.release_at);
        }
    }
    // One read per waiting plugin gate, of its open wait's note.
    for gate in scarab_engine::waiting_gates(steps)
        .into_iter()
        .filter(|s| s.gate_kind.as_deref() == Some("plugin"))
    {
        let Some(open) = gate.attempts.last() else {
            continue;
        };
        match st.db.gate_wait_note(&gate.run, &gate.step, &open.id).await {
            Ok(Some((note, at))) => {
                views.entry(gate.step.0.clone()).or_default().gate_note =
                    Some(crate::api::runs::read::gate_view::GateNoteDto { note, at: at.0 });
            }
            Ok(None) => {}
            // A status line: the page renders without it.
            Err(e) => tracing::warn!(error = %e, step = %gate.step.0, "reading a gate note"),
        }
    }
    let mut trails = TrailNames::default();
    for e in &events {
        // `deployment` (ADR-0070) is only ever set on events from before
        // ADR-0074; the view does not show it.
        if let EventPayload::GateResolved {
            step,
            attempt,
            passed,
            reason,
            by,
            via,
            ..
        } = &e.kind
        {
            let via = match via {
                Some(trail) => Some(trails.dto(st, trail).await),
                None => None,
            };
            // The journal is in append order: the last one is the latest.
            views.entry(step.0.clone()).or_default().gate_resolution = Some(GateResolutionDto {
                passed: *passed,
                reason: reason.clone(),
                at: e.at.0,
                attempt: attempt.0.clone(),
                by: by.clone(),
                via,
            });
        }
    }
    views
}

/// How a write arrived when a token made it for a person rather than the
/// person's own session (the DelegationTrail): an API token, an app's
/// `oauth` token, or a plugin installation acting with one.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct DelegationTrailDto {
    /// `issued` (an API token) or `oauth` (a token granted to an app).
    pub token_kind: String,
    /// The token's id. Never the secret.
    pub token_id: String,
    /// The token's name. A write made before 0.34 did not record it: there it is
    /// absent once the token is deleted, 30 days after it ended.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token_name: Option<String>,
    /// The app an `oauth` token was granted to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth_client: Option<String>,
    /// The id of the plugin installation the write came through, when a
    /// plugin made it for the person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plugin_installation: Option<String>,
    /// That installation's name: `null` once the plugin was removed, and
    /// when no plugin made the write.
    pub plugin_name: Option<String>,
}

/// The token and plugin installation names of DelegationTrails, each looked
/// up once.
#[derive(Default)]
pub(crate) struct TrailNames {
    tokens: HashMap<String, Option<String>>,
    plugins: HashMap<String, Option<String>>,
}

impl TrailNames {
    /// `trail` as the API shows it. The token's name comes from the trail, and is
    /// looked up for a trail from before 0.34. A name that cannot be read (no
    /// store wired, the row gone, a store error) is left out.
    pub(crate) async fn dto(
        &mut self,
        st: &AppState,
        trail: &scarab_engine::DelegationTrail,
    ) -> DelegationTrailDto {
        if trail.token_name.is_none() && !self.tokens.contains_key(&trail.token_id) {
            let name = match st.api_tokens.as_ref() {
                Some(store) => store
                    .by_id(&trail.token_id)
                    .await
                    .ok()
                    .flatten()
                    .map(|t| t.name),
                None => None,
            };
            self.tokens.insert(trail.token_id.clone(), name);
        }
        let plugin_name = match &trail.plugin_installation {
            Some(id) => {
                if !self.plugins.contains_key(id) {
                    let name = match st.plugins.as_ref() {
                        Some(store) => store
                            .stored_installation_by_id(id)
                            .await
                            .ok()
                            .flatten()
                            .map(|i| i.name().to_string()),
                        None => None,
                    };
                    self.plugins.insert(id.clone(), name);
                }
                self.plugins.get(id).cloned().flatten()
            }
            None => None,
        };
        DelegationTrailDto {
            token_kind: trail.token_kind.clone(),
            token_id: trail.token_id.clone(),
            token_name: trail
                .token_name
                .clone()
                .or_else(|| self.tokens.get(&trail.token_id).cloned().flatten()),
            oauth_client: trail.oauth_client.clone(),
            plugin_installation: trail.plugin_installation.clone(),
            plugin_name,
        }
    }
}

/// How a failed gate ended: `rejected` or `expired`.
///
/// In `GET /v1/gates/failed`, `rejected` is a person's rejection, directly or
/// through a token or a plugin acting for them. In a Run's `failed_gate` and
/// `rejection`, it is also an external gate's token saying no (`by`
/// `external:<step>`): the Run reads Rejected, while the failed list leaves
/// that gate out as no person's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateFailureOutcome {
    Rejected,
    Expired,
}

/// The gate verdict that stopped a failed Run: a rejection, or an expiry.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateVerdictDto {
    /// The gate step's id.
    pub step: String,
    /// `rejected`: a person, an agent acting for one (`via`), or an external
    /// gate's token (`by` `external:<step>`) said no. `expired`: nobody
    /// answered within the gate's `gate.expires_after`.
    pub outcome: GateFailureOutcome,
    /// Who rejected it, by handle; `external:<step>` for an external gate's
    /// token. Absent for an expiry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// When a token or a plugin installation rejected it for `by`, which.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<DelegationTrailDto>,
    /// The rejection's reason, or the expiry's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// A runs list row's gate stop: the verdict, and whether another step of the
/// Run failed too.
#[derive(Debug, Serialize, ToSchema)]
pub struct RunFailedGateDto {
    #[serde(flatten)]
    pub verdict: GateVerdictDto,
    /// The first other failed step, in the order the Run's steps failed,
    /// that is not a gate someone rejected. Absent when every failed step is
    /// a rejected gate: the Run reads Rejected.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub other_failed_step: Option<String>,
}

/// `stop`'s verdict as the API shows it: `by` by handle from `people`,
/// `via` with its names.
pub(crate) async fn gate_verdict_dto(
    st: &AppState,
    trails: &mut TrailNames,
    people: &crate::base::people::People,
    stop: &scarab_engine::GateStop,
) -> GateVerdictDto {
    let v = &stop.verdict;
    let via = match &v.via {
        Some(trail) => Some(trails.dto(st, trail).await),
        None => None,
    };
    GateVerdictDto {
        step: v.step.0.clone(),
        outcome: match stop.outcome {
            scarab_engine::GateStopOutcome::Rejected => GateFailureOutcome::Rejected,
            scarab_engine::GateStopOutcome::Expired => GateFailureOutcome::Expired,
        },
        by: people.handle_opt(v.by.as_deref()),
        via,
        reason: v.reason.clone(),
    }
}

/// A plugin's latest note on its gate's open wait.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateNoteDto {
    /// Text the plugin wrote, at most 1024 bytes. Shown as plain text.
    pub note: String,
    /// Unix-ms the note was stored.
    pub at: i64,
}

/// How a `manual` gate's `gate.approve_when` decided its current reach: the
/// gate is **approved by condition** (`approved`), or it waits for a person.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateConditionDto {
    /// `true`: the condition was true and the `gate.resolve` Policies
    /// allowed it, so the gate passed with no one deciding. `false`: the
    /// gate waits for a person, as any `manual` gate.
    pub approved: bool,
    /// The condition as written.
    pub expression: String,
    /// The values the condition read, by the path it read them at
    /// (`outputs.coverage.percent`). A read with no value is absent.
    pub values: std::collections::BTreeMap<String, serde_json::Value>,
    /// Why it did not approve, when that was not a plain `false`: a value it
    /// read was missing or of the wrong type, it did not evaluate, or a
    /// `gate.resolve` Policy refused the approval.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// How a gate's wait resolved: its `GateResolved` journal entry.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateResolutionDto {
    /// `true`: the gate passed and its dependents may run.
    pub passed: bool,
    /// Why — a timer elapsing, an expiry, a rejection's reason.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Unix-ms the verdict was journalled.
    pub at: i64,
    /// The gate Attempt the verdict closed (`a1`, `a2`, …).
    pub attempt: String,
    /// Who rejected it, for a rejection by request (`external:{step}` for an
    /// external gate's token). Absent for a verdict the engine reached.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// When a token or a plugin installation rejected it for `by`, which.
    /// Absent for a rejection from the person's own session.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub via: Option<DelegationTrailDto>,
}

/// Where a gate's current wait stands. A Retry or a Rerun re-arms a resolved
/// gate: it is `not_reached` again until its new wait opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum GateStateDto {
    /// No wait is open: a need has not finished, or the gate was re-armed and
    /// its new wait has not opened.
    NotReached,
    /// The wait is open.
    Open,
    /// Released.
    Passed,
    /// Rejected, or failed by its releaser.
    Failed,
    /// Failed because its `gate.expires_after` deadline passed.
    Expired,
    /// The Run was cancelled before the wait resolved.
    Cancelled,
    /// A need failed, so the gate does not run in this Run.
    Skipped,
}

impl From<GateWaitState> for GateStateDto {
    fn from(state: GateWaitState) -> Self {
        match state {
            GateWaitState::NotReached => GateStateDto::NotReached,
            GateWaitState::Open => GateStateDto::Open,
            GateWaitState::Passed => GateStateDto::Passed,
            GateWaitState::Failed => GateStateDto::Failed,
            GateWaitState::Expired => GateStateDto::Expired,
            GateWaitState::Cancelled => GateStateDto::Cancelled,
            GateWaitState::Skipped => GateStateDto::Skipped,
        }
    }
}
