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
//! Cheap by construction: the caller reads the run's journal once and hands it
//! in; the view walks it only when the run has a gate.

use serde::Serialize;
use std::collections::HashMap;
use utoipa::ToSchema;

use scarab_engine::{AttemptOutcome, EventKind, EventPayload, StepRun, StepStatus};

use crate::state::AppState;

/// The gate facts of one step. Every field is `None` for a step with nothing
/// to say.
#[derive(Default)]
pub(crate) struct StepGateView {
    pub gate_resolution: Option<GateResolutionDto>,
    /// A waiting Environment approval gate whose approvals are in: when its
    /// wait timer runs out and the scheduler releases it (Unix ms).
    pub approval_release_at: Option<i64>,
    /// A waiting plugin gate's note on its open wait.
    pub gate_note: Option<crate::api::runs::run_gate_view::GateNoteDto>,
}

/// A gate step whose wait is open: `Pending`, every need `Succeeded`, and its
/// latest Attempt still `Running` (the engine's "waiting gate").
fn is_waiting_gate(s: &StepRun, status_of: &HashMap<&str, StepStatus>) -> bool {
    s.is_gate()
        && s.status == StepStatus::Pending
        && needs_met(s, status_of)
        && s.attempts.last().map(|a| a.outcome) == Some(AttemptOutcome::Running)
}

/// The waiting gates of a run's `steps` ([`is_waiting_gate`]), in step order
/// — what the run list says a Run waits on (git-bug `c489346`).
pub(crate) fn waiting_gates(steps: &[StepRun]) -> Vec<&StepRun> {
    let status_of: HashMap<&str, StepStatus> = steps
        .iter()
        .map(|s| (s.step.0.as_str(), s.status))
        .collect();
    steps
        .iter()
        .filter(|s| is_waiting_gate(s, &status_of))
        .collect()
}

fn needs_met(s: &StepRun, status_of: &HashMap<&str, StepStatus>) -> bool {
    s.needs
        .iter()
        .all(|n| status_of.get(n.0.as_str()) == Some(&StepStatus::Succeeded))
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
    for gate in waiting_gates(steps)
        .into_iter()
        .filter(|s| s.gate_kind.as_deref() == Some("plugin"))
    {
        let Some(open) = gate.attempts.last() else {
            continue;
        };
        match st.db.gate_wait_note(&gate.run, &gate.step, &open.id).await {
            Ok(Some((note, at))) => {
                views.entry(gate.step.0.clone()).or_default().gate_note =
                    Some(crate::api::runs::run_gate_view::GateNoteDto { note, at: at.0 });
            }
            Ok(None) => {}
            // A status line: the page renders without it.
            Err(e) => tracing::warn!(error = %e, step = %gate.step.0, "reading a gate note"),
        }
    }
    for e in &events {
        // `deployment` (ADR-0070) is only ever set on events from before
        // ADR-0074; the view does not show it.
        if let EventPayload::GateResolved {
            step,
            attempt,
            passed,
            reason,
            by,
            ..
        } = &e.kind
        {
            // The journal is in append order: the last one is the latest.
            views.entry(step.0.clone()).or_default().gate_resolution = Some(GateResolutionDto {
                passed: *passed,
                reason: reason.clone(),
                at: e.at.0,
                attempt: attempt.0.clone(),
                by: by.clone(),
            });
        }
    }
    views
}

/// A plugin's latest note on its gate's open wait.
#[derive(Debug, Serialize, ToSchema)]
pub struct GateNoteDto {
    /// Text the plugin wrote, at most 1024 bytes. Shown as plain text.
    pub note: String,
    /// Unix-ms the note was stored.
    pub at: i64,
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
}
