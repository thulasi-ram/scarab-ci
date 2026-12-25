//! The pure state machine of a Run and its steps.
//!
//! Every public method in this module is a *pure* function of `(self, args)` — it never
//! touches a port, a clock, or the outside world. It mutates the aggregate and
//! returns the [`EventKind`]s a caller must durably append (state tables are the
//! source of truth, the event log is the derived-but-durable record — ADR-0013).
//! A caller wires these into the [`Db`](crate::Db) port; the machine itself is I/O-free so
//! it can be exhaustively unit-tested with no infra (ADR-0002 / ADR-0017).

use crate::{
    Attempt, AttemptId, AttemptOutcome, EventKind, EventPayload, FailureKind, Run, RunId,
    RunStatus, StepId, StepRun, StepStatus, Timestamp, TransitionError, EVENT_VERSION,
};

/// Build an event stamped with the current [`EVENT_VERSION`].
fn event(run: &RunId, kind: EventPayload, at: Timestamp) -> EventKind {
    EventKind {
        version: EVENT_VERSION,
        run: run.clone(),
        kind,
        at,
    }
}

impl RunStatus {
    /// Terminal states are sinks: no transition leaves them. This is what makes
    /// "forward progress or explicit dead-letter" (invariant 1) hold — a run
    /// cannot loop back out of `Succeeded`/`Failed`/`Cancelled`/`DeadLettered`.
    pub fn is_terminal(self) -> bool {
        use RunStatus::*;
        matches!(self, Succeeded | Failed | Cancelled | DeadLettered)
    }

    /// The declared legal edges of the run state machine.
    fn can_transition_to(self, to: RunStatus) -> bool {
        use RunStatus::*;
        matches!(
            (self, to),
            (Pending, Running)
                | (Pending, Cancelled)
                | (Running, Suspended)
                | (Running, Succeeded)
                | (Running, Failed)
                | (Running, Cancelled)
                | (Running, DeadLettered)
                | (Suspended, Running)
                | (Suspended, Cancelled)
        )
    }
}

impl Run {
    /// Mint a fresh run in `Pending` together with its `RunCreated` event.
    pub fn new(id: RunId, created_at: Timestamp) -> (Run, EventKind) {
        let run = Run {
            id: id.clone(),
            status: RunStatus::Pending,
            created_at,
        };
        let ev = event(&id, EventPayload::RunCreated, created_at);
        (run, ev)
    }

    /// Move the run to `to`, returning the transition event to append.
    ///
    /// Rejected (leaving `self` untouched) if `self` is already terminal or the
    /// edge is not declared legal — including a no-op `from == to`, so a crashed
    /// worker replaying the same transition is refused rather than double-counted.
    pub fn transition(
        &mut self,
        to: RunStatus,
        at: Timestamp,
    ) -> Result<EventKind, TransitionError> {
        let from = self.status;
        if from.is_terminal() {
            return Err(TransitionError::RunTerminal(from));
        }
        if !from.can_transition_to(to) {
            return Err(TransitionError::IllegalRun { from, to });
        }
        self.status = to;
        Ok(event(
            &self.id,
            EventPayload::RunTransitioned { from, to },
            at,
        ))
    }
}

impl StepStatus {
    /// Terminal step states — no attempt may start from here.
    pub fn is_terminal(self) -> bool {
        use StepStatus::*;
        matches!(self, Succeeded | Failed | Skipped | Cancelled)
    }
}

impl StepRun {
    /// A step with no attempts yet and no dependencies, in `Pending`.
    pub fn new(run: RunId, step: StepId) -> StepRun {
        StepRun {
            run,
            step,
            status: StepStatus::Pending,
            attempts: Vec::new(),
            needs: Vec::new(),
            gate_kind: None,
            check_lane: None,
            key: None,
        }
    }

    /// Whether this step is a gate (suspends the run rather than launching).
    pub fn is_gate(&self) -> bool {
        self.gate_kind.is_some()
    }

    /// Mark a `Pending` step as `Ready` for admission.
    pub fn mark_ready(&mut self, at: Timestamp) -> Result<EventKind, TransitionError> {
        let from = self.status;
        if from != StepStatus::Pending {
            return Err(TransitionError::IllegalStep {
                from,
                to: StepStatus::Ready,
            });
        }
        self.status = StepStatus::Ready;
        Ok(self.step_transition(from, StepStatus::Ready, at))
    }

    /// Begin a (re)attempt: push a fresh [`Attempt`] and move to `Running`.
    ///
    /// Legal only from `Pending` or `Ready` (a fresh admission or a retry that
    /// re-armed the step). Returns the `StepTransitioned` + `AttemptStarted`
    /// events. Each restart mints a *new* attempt — the at-least-once unit.
    pub fn start_attempt(
        &mut self,
        attempt: AttemptId,
        at: Timestamp,
    ) -> Result<Vec<EventKind>, TransitionError> {
        let from = self.status;
        match from {
            StepStatus::Pending | StepStatus::Ready => {}
            s if s.is_terminal() => return Err(TransitionError::StepTerminal(s)),
            other => {
                return Err(TransitionError::IllegalStep {
                    from: other,
                    to: StepStatus::Running,
                })
            }
        }
        self.status = StepStatus::Running;
        self.attempts.push(Attempt {
            id: attempt.clone(),
            started_at: at,
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        });
        Ok(vec![
            self.step_transition(from, StepStatus::Running, at),
            event(
                &self.run,
                EventPayload::AttemptStarted {
                    step: self.step.clone(),
                    attempt,
                },
                at,
            ),
        ])
    }

    /// Finish the in-flight attempt with an optional [`FailureKind`].
    ///
    /// Outcome — and hence the *bounded* retry that guarantees forward progress:
    /// - success (`None`)            → `Succeeded`.
    /// - `Step` / `Timeout` failure  → `Failed` (a verdict was produced; retry
    ///   is only ever the author's opt-in `retry:` assertion, ADR-0047).
    /// - never-started `Infra`, attempts left (`< max_attempts`) → back to
    ///   `Ready` for an auto-retry (no side effect was possible).
    /// - never-started `Infra`, attempts exhausted → `Failed` (poison; caller
    ///   dead-letters the run).
    /// - post-start `Infra` → `Failed` (a side effect may exist; assertion-gated
    ///   retry lands with the ADR-0047 retry-loop slice).
    ///
    /// A never-started failure on an unavailable Data Depot (GH 298) is not
    /// modelled here: whether it waits depends on the Run's event log and the
    /// time, so the scheduler's settle path decides it with the pure
    /// [`DepotWait`](crate::DepotWait).
    pub fn finish_attempt(
        &mut self,
        failure: Option<FailureKind>,
        max_attempts: u32,
        at: Timestamp,
    ) -> Result<Vec<EventKind>, TransitionError> {
        if self.status != StepStatus::Running {
            return Err(TransitionError::IllegalStep {
                from: self.status,
                to: StepStatus::Succeeded,
            });
        }
        let attempt = match self.attempts.last_mut() {
            Some(a) => {
                a.failure = failure;
                a.id.clone()
            }
            None => return Err(TransitionError::NoAttempt),
        };
        let from = StepStatus::Running;
        let to = match failure {
            None => StepStatus::Succeeded,
            // A verdict (Step/Timeout) or a permanent rejection (Config, or
            // inputs gone from every tier — MissingInputs, ticket e140121)
            // fails the step outright — never auto-retried.
            Some(
                FailureKind::Step
                | FailureKind::Timeout
                | FailureKind::Config
                | FailureKind::MissingInputs
                | FailureKind::Gate,
            ) => StepStatus::Failed,
            Some(FailureKind::Infra {
                never_started: true,
            }) => {
                if (self.attempts.len() as u32) < max_attempts {
                    StepStatus::Ready
                } else {
                    StepStatus::Failed
                }
            }
            // A started (or possibly-started, for Lost) process may have
            // side-effected: retry only on the author's `retry:` assertion —
            // the scheduler's settle path owns that decision (ADR-0047).
            Some(
                FailureKind::Infra {
                    never_started: false,
                }
                | FailureKind::Lost,
            ) => StepStatus::Failed,
        };
        self.status = to;
        Ok(vec![
            event(
                &self.run,
                EventPayload::AttemptFinished {
                    step: self.step.clone(),
                    attempt,
                    failure,
                    // The pure state machine has no executor to ask; the
                    // scheduler's settle path is where causes are known.
                    cause: None,
                    exit_code: None,
                    allowed_failure: false,
                },
                at,
            ),
            self.step_transition(from, to, at),
        ])
    }

    /// Cancel a non-terminal step (e.g. its run was cancelled).
    pub fn cancel(&mut self, at: Timestamp) -> Result<EventKind, TransitionError> {
        let from = self.status;
        if from.is_terminal() {
            return Err(TransitionError::StepTerminal(from));
        }
        self.status = StepStatus::Cancelled;
        Ok(self.step_transition(from, StepStatus::Cancelled, at))
    }

    /// Number of attempts made so far.
    pub fn attempt_count(&self) -> usize {
        self.attempts.len()
    }

    /// The in-flight (latest) attempt, i.e. the current fence for execution.
    pub fn current_attempt(&self) -> Option<&Attempt> {
        self.attempts.last()
    }

    fn step_transition(&self, from: StepStatus, to: StepStatus, at: Timestamp) -> EventKind {
        event(
            &self.run,
            EventPayload::StepTransitioned {
                step: self.step.clone(),
                from,
                to,
            },
            at,
        )
    }
}
