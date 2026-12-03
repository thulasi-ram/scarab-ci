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
//! A rejection a token or a plugin installation made for a person carries
//! its **DelegationTrail** ([`DelegationTrailDto`]), the same shape the gate
//! lists (`GET /v1/gates/failed`) use.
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

/// A gate step whose wait is open: `Pending`, every need met
/// ([`StepRun::meets_needs`]: `Succeeded` or an allowed failure), and its
/// latest Attempt still `Running` (the engine's "waiting gate").
fn is_waiting_gate(s: &StepRun, by_id: &HashMap<&str, &StepRun>) -> bool {
    s.is_gate()
        && s.status == StepStatus::Pending
        && s.needs
            .iter()
            .all(|n| by_id.get(n.0.as_str()).is_some_and(|n| n.meets_needs()))
        && s.attempts.last().map(|a| a.outcome) == Some(AttemptOutcome::Running)
}

/// The waiting gates of a run's `steps` ([`is_waiting_gate`]), in step order
/// — what the run list says a Run waits on (git-bug `c489346`).
pub(crate) fn waiting_gates(steps: &[StepRun]) -> Vec<&StepRun> {
    let by_id: HashMap<&str, &StepRun> = steps.iter().map(|s| (s.step.0.as_str(), s)).collect();
    steps
        .iter()
        .filter(|s| is_waiting_gate(s, &by_id))
        .collect()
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
    /// The token's name, while the token is on record.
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
    /// `trail` as the API shows it. A name that cannot be read (no store
    /// wired, the row gone, a store error) is left out.
    pub(crate) async fn dto(
        &mut self,
        st: &AppState,
        trail: &scarab_engine::DelegationTrail,
    ) -> DelegationTrailDto {
        if !self.tokens.contains_key(&trail.token_id) {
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
                            .installation_by_id(id)
                            .await
                            .ok()
                            .flatten()
                            .map(|i| i.name),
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
            token_name: self.tokens.get(&trail.token_id).cloned().flatten(),
            oauth_client: trail.oauth_client.clone(),
            plugin_installation: trail.plugin_installation.clone(),
            plugin_name,
        }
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

#[cfg(test)]
mod tests {
    use scarab_engine::{
        Attempt, AttemptId, AttemptOutcome, FailureKind, RunId, StepId, StepRun, StepStatus,
        Timestamp,
    };

    fn step(id: &str, status: StepStatus, needs: &[&str]) -> StepRun {
        StepRun {
            run: RunId("r1".into()),
            step: StepId(id.into()),
            status,
            attempts: Vec::new(),
            needs: needs.iter().map(|n| StepId((*n).into())).collect(),
            gate_kind: None,
            key: None,
        }
    }

    fn attempt(outcome: AttemptOutcome) -> Attempt {
        Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(1),
            failure: None,
            failure_detail: None,
            outcome,
            exit_code: None,
            allowed_failure: false,
        }
    }

    /// `lint` (an allowed failure) -> `approve` (a manual gate): the engine
    /// opens the wait, so the runs list and the gates inbox list it too.
    #[test]
    fn a_gate_behind_an_allowed_failure_is_a_waiting_gate() {
        let mut lint = step("lint", StepStatus::Failed, &[]);
        lint.attempts.push(Attempt {
            failure: Some(FailureKind::Step),
            exit_code: Some(1),
            allowed_failure: true,
            ..attempt(AttemptOutcome::Failed)
        });
        let mut hard = step("hard", StepStatus::Failed, &[]);
        hard.attempts.push(Attempt {
            failure: Some(FailureKind::Step),
            exit_code: Some(1),
            ..attempt(AttemptOutcome::Failed)
        });
        let gate = |id: &str, need: &str| {
            let mut g = step(id, StepStatus::Pending, &[need]);
            g.gate_kind = Some("manual".into());
            g.attempts.push(attempt(AttemptOutcome::Running)); // the open wait
            g
        };
        let steps = vec![
            lint,
            hard,
            gate("approve", "lint"),
            gate("after-hard", "hard"),
        ];
        let waiting: Vec<&str> = super::waiting_gates(&steps)
            .into_iter()
            .map(|s| s.step.0.as_str())
            .collect();
        assert_eq!(waiting, vec!["approve"]);
    }
}
