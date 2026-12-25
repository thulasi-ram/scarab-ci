//! The gate and rerun state machine of the Scarab scheduler, as a Stateright
//! model. Function names follow the scheduler's (`fork_approval_hold`,
//! `plan_rerun_over`, `fork_run_approval_rearm`, `guarded_off`,
//! `skipped_by_when`, `settle_unneeded_gates`, `reconcile_services`); the
//! README maps each one to where the scheduler has it.
//!
//! A step set is a `u16` bit mask (bit `i` is step `i`), so a scenario has at
//! most 16 Steps.

use stateright::{Model, Property};

// ---------------------------------------------------------------- the pipeline

/// What a Step is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// A Step that runs a Pod.
    Work,
    /// The Fork Run approval gate (a `manual` gate with an `origin` link of
    /// kind `fork_run_approval_gate`).
    ForkGate,
    /// An Environment approval gate (a `manual` gate the Environment added).
    EnvGate,
}

/// One Step of a scenario's pipeline.
#[derive(Clone, Debug)]
pub struct StepDef {
    pub name: &'static str,
    pub kind: Kind,
    pub needs: Vec<usize>,
    /// Indices into the scenario's services.
    pub uses: Vec<usize>,
    /// Its `when:` is false: Run creation makes it `Skipped`, and it stays
    /// `Skipped` for the whole Run (ADR 0093).
    pub guarded_off: bool,
    /// The environment may finish it `Failed` (only Steps marked so, to keep
    /// the state space small).
    pub can_fail: bool,
}

/// Where the Fork Run approval gate comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Placement {
    /// Run creation adds it (`add_fork_run_approval_gate`): the scenario's
    /// Steps have no gate, and the model inserts one in front of the roots.
    Creator,
    /// The scenario lists the gate itself: an IR written by another release,
    /// or by hand, as the engine's own tests do.
    AsWritten,
}

#[derive(Clone, Debug)]
pub struct Scenario {
    pub name: &'static str,
    pub steps: Vec<StepDef>,
    pub services: Vec<&'static str>,
    pub placement: Placement,
}

// ---------------------------------------------------------------- the flags

/// One switch per seeded bug. Each puts back the pre-fix branch of the code.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags {
    /// Bug 1 (fixed in 5440858e): Run creation puts the gate only in front of
    /// roots whose `when:` is true, and adds no gate when no root starts.
    pub bug1_gate_skips_excluded_roots: bool,
    /// Bug 2a (fixed in 4e8cd19e): no refusal; a Rerun of a guarded-off
    /// Step is accepted.
    pub bug2a_rerun_excluded_accepted: bool,
    /// Bug 2b (fixed in 2dde89c7): the Rerun plan re-arms `when:` skips on
    /// the path from the gate (no `skipped_by_when`).
    pub bug2b_rerun_rearms_when_skips: bool,
    /// Bug 3 (fixed in 4e8cd19e): only a `Succeeded` gate re-arms on a Rerun,
    /// and the early re-arm covers every gate of the plan, not only fork
    /// gates.
    pub bug3_rearm_only_released_gate: bool,
    /// Bug 4a (fixed in 3be66bdf): a service's readiness deadline runs from
    /// its birth, also while the gate holds it.
    pub bug4a_deadline_runs_while_held: bool,
    /// Bug 4b (fixed in b15f5015): a release of the gate restarts the
    /// readiness deadline of every `Starting` service, launched ones
    /// included.
    pub bug4b_release_restarts_every_deadline: bool,
    /// Bug 5 (fixed in 3be66bdf): `reconcile_services` returns early, holding
    /// every service, while any Fork Run approval gate is not `Succeeded`.
    pub bug5_hold_all_while_any_gate_unreleased: bool,
    /// Extra (fixed in a14ca619, not in the ticket): a Fork Run approval gate
    /// with no mark counts as an Environment approval gate.
    pub bug6_fork_gate_counts_as_env_gate: bool,
    /// G3 (ee1ac2c): a Retry is accepted while a Step it re-arms uses a
    /// shared service the settled Run tore down (no
    /// `RerunError::ServicesTornDown`), and admission holds a Step whose
    /// service is torn down instead of failing it.
    pub g3_retry_uses_torn_down_service: bool,
    /// G1 (04ff087): a Rerun births the next Take's services even when its
    /// plan re-arms no fork gate and has no Step outside every gate that
    /// uses one.
    pub g1_rerun_births_without_gate: bool,
    /// G4 (9f602b4): admission promotes a Step whose needs have Succeeded
    /// while a fork gate upstream of it waits again or has failed, and the
    /// service hold alone keeps it Pending.
    pub g4_admit_ignores_upstream_gate: bool,
    /// G2 (21006b9): `when_excluded` reads a Step as excluded only while it
    /// is `Skipped` with every need `Succeeded`, and a Retry applies no
    /// `when:` rule.
    pub g2_when_excluded_from_statuses: bool,
    /// G5 (9f602b4, review): `settle_unneeded_gates` reads a fork gate's
    /// direct dependents only, so it skips the gate while a Step on another
    /// branch behind it can still run, and admission Skips the Steps behind
    /// a gate skipped as no longer needed.
    pub g5_unneeded_reads_direct_dependents: bool,
    /// G6 (438c98c): the suspend check reads only a Step's direct `needs`,
    /// so a Step held only by a fork gate upstream keeps the Run Running.
    pub g6_suspend_reads_direct_needs: bool,
    /// G7 (9f602b4, recheck): a `RunRerunRequested` that names a gate ends
    /// its "no longer needed" skip, so a gate a stale Rerun named without
    /// re-arming it ([`Action::RerunStale`]) reads as refused: admission
    /// Skips what is behind it, and settle does not put it back to Pending.
    pub g7_rerun_naming_gate_refuses_it: bool,
    /// G8 (05a9dc5): the settle commits without checking the Run's
    /// intervention count, so a settle that read the Run before a Rerun
    /// committed lands after it.
    pub g8_settle_without_count: bool,
    /// G9 (05a9dc5, 9e01721): a Rerun is several commits and adds nothing
    /// to the intervention count. It re-arms the fork gate, births the next
    /// Take's services and reopens the Run, then re-arms the rest in a later
    /// commit ([`Action::RerunRest`]), and it can stop after the gate's
    /// re-arm ([`Action::RerunPartial`]).
    pub g9_rerun_several_commits: bool,
    /// A1 (fixed in 18d5284f): an admission pass commits what it decided without checking the
    /// Run's intervention count, so a Rerun that commits between the pass's
    /// read and its writes is not seen: it re-armed what a Step needs, and
    /// the Step, `Pending` before and after, is Skipped or started all the
    /// same.
    pub a1_admit_without_count: bool,
    /// A2 (bb19af6, ADR 0093): a guarded-off Step stays Skipped,
    /// and a Rerun of it is refused, only in a Run with a fork gate.
    pub a2_guarded_off_only_in_fork_runs: bool,
}

impl Flags {
    pub fn all() -> Vec<(&'static str, Flags)> {
        let f = Flags::default;
        vec![
            ("1  service starts before release (excluded root ungated)", Flags { bug1_gate_skips_excluded_roots: true, ..f() }),
            ("2a rerun of an excluded root runs it", Flags { bug2a_rerun_excluded_accepted: true, ..f() }),
            ("2b rerun below an excluded Step runs it", Flags { bug2b_rerun_rearms_when_skips: true, ..f() }),
            ("3  partial rerun leaves the gate pending", Flags { bug3_rearm_only_released_gate: true, ..f() }),
            ("4a deadline runs while held", Flags { bug4a_deadline_runs_while_held: true, ..f() }),
            ("4b release restarts a launched service's deadline", Flags { bug4b_release_restarts_every_deadline: true, ..f() }),
            ("5  unreleased gate holds services forever", Flags { bug5_hold_all_while_any_gate_unreleased: true, ..f() }),
            ("6  fork gate counts as Environment gate (extra)", Flags { bug6_fork_gate_counts_as_env_gate: true, ..f() }),
            ("G1 rerun re-arming no gate births services", Flags { g1_rerun_births_without_gate: true, ..f() }),
            ("G2 when: exclusion read from statuses", Flags { g2_when_excluded_from_statuses: true, ..f() }),
            ("G3 retry waits on a torn-down service", Flags { g3_retry_uses_torn_down_service: true, ..f() }),
            ("G4 admission ignores an upstream gate", Flags { g4_admit_ignores_upstream_gate: true, ..f() }),
            ("G5 unneeded gate skips a Step behind it", Flags { g5_unneeded_reads_direct_dependents: true, ..f() }),
            ("G6 suspend check ignores an upstream gate", Flags { g6_suspend_reads_direct_needs: true, ..f() }),
            ("G7 a stale rerun naming an unneeded gate refuses it", Flags { g7_rerun_naming_gate_refuses_it: true, ..f() }),
            ("G8 a settle lands over a Rerun it did not read", Flags { g8_settle_without_count: true, ..f() }),
            ("G9 a Rerun is several commits", Flags { g9_rerun_several_commits: true, ..f() }),
            ("A1 an admission pass commits over a Rerun it did not read", Flags { a1_admit_without_count: true, ..f() }),
            ("A2 a guarded-off Step comes back in a Run with no fork gate", Flags { a2_guarded_off_only_in_fork_runs: true, ..f() }),
        ]
    }
}

// ---------------------------------------------------------------- the state

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Status {
    Pending,
    Running,
    Succeeded,
    Failed,
    Skipped,
}

impl Status {
    fn terminal(self) -> bool {
        matches!(self, Status::Succeeded | Status::Failed | Status::Skipped)
    }
}

/// How a gate was released.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rule {
    /// A plain release: the first approval of someone with write.
    Plain,
    /// The Environment's approval rules.
    Environment,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StepRow {
    pub status: Status,
    /// Ghost: the Take this Step was last armed in (creation or a Rerun; a
    /// Retry stays in the Step's Take).
    pub armed_take: u8,
    /// A gate `Skipped` by `settle_unneeded_gates` ("no longer needed").
    pub unneeded: bool,
    /// A Rerun named this gate in its `invalidated` after that skip without
    /// re-arming it ([`Action::RerunStale`]).
    pub rerun_named: bool,
    /// Ghost: the Take of this gate's latest release.
    pub released_in: Option<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Phase {
    /// No row for the current Take.
    Unborn,
    /// `Starting`, no handle: born, not launched.
    Born,
    /// `Starting` with a handle: launched, not ready.
    Launched,
    Ready,
    Failed,
    TornDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SvcRow {
    pub phase: Phase,
    /// What the scheduler's readiness deadline has counted (ticks).
    pub clock: u8,
    /// Ghost: ticks since the service could start (the hold let it go).
    pub startable: u8,
    /// Ghost: the Take this generation was born for.
    pub armed_take: u8,
}

/// Ghost bits: a violation seen on a transition.
pub mod ghost {
    pub const STEP_BEFORE_RELEASE: u16 = 1 << 0;
    pub const SVC_BEFORE_RELEASE: u16 = 1 << 1;
    pub const EXCLUDED_RAN: u16 = 1 << 2;
    pub const STAND_IN: u16 = 1 << 3;
    pub const FAILED_EARLY: u16 = 1 << 4;
    /// After a fork gate's re-arm and a services pass, a service of an
    /// earlier Take is live.
    pub const OLD_TAKE_LIVE: u16 = 1 << 7;
    /// Not a violation: a gate skipped as unneeded went back to Pending.
    pub const UNNEEDED_REARMED: u16 = 1 << 5;
    /// A Step was Skipped for a gate skipped as no longer needed: nobody
    /// refused it, and it had something behind it to run.
    pub const SKIPPED_BEHIND_UNNEEDED: u16 = 1 << 6;
    /// An admission pass Skipped a Step, or failed it for a service, for a
    /// reason that no longer held when it committed.
    pub const STALE_SKIP: u16 = 1 << 8;
    /// An admission pass started a Step whose needs were not all met, or
    /// whose fork gates were not all released, when it committed.
    pub const STALE_START: u16 = 1 << 9;
}

/// An admission pass that has read the Run and not yet committed: the
/// intervention count it read and what it decided for each `Pending` Step.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Pass {
    pub seq: u8,
    /// Steps to move to `Skipped`.
    pub skip: u16,
    /// Steps to move to `Failed`: a service they use is gone.
    pub fail: u16,
    /// Steps to start.
    pub start: u16,
    /// Ghost: some Step is to be Skipped only for a gate skipped as no
    /// longer needed.
    pub behind_unneeded: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    pub steps: Vec<StepRow>,
    pub svcs: Vec<SvcRow>,
    /// The Take, from the event log: each `RunRerunRequested` starts one.
    pub take: u8,
    pub reruns: u8,
    pub retries: u8,
    pub ghost: u16,
    /// The Run's own status is terminal (`advance` settled it).
    pub settled: bool,
    /// `runs.rearm_seq`: each Rerun and Retry commit adds one.
    pub rearm_seq: u8,
    /// A settle that has read the Run (all Steps terminal) and not yet
    /// committed: the count it read.
    pub settle_read: Option<u8>,
    /// G9: the Steps a Rerun still has to re-arm in its next commit.
    pub pending_rearm: u16,
    /// The admission pass between its read and its writes, if any.
    pub pass: Option<Pass>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    /// `settle_unneeded_gates`, the first writes of an admission pass.
    SettleGates,
    /// An admission pass reads the Steps and the intervention count, and
    /// decides (`admit_as_leader`).
    AdmitRead,
    /// The same pass commits what it decided.
    AdmitCommit,
    /// The scheduler's services pass (`reconcile_services`).
    ReconcileServices,
    /// A Running Step's Pod ends.
    Finish(usize, bool),
    /// A waiting gate is approved (`approve_gate` / `release_gate`).
    Release(usize),
    Reject(usize),
    /// `gate_expires_after` passed.
    Expire(usize),
    ServiceReady(usize),
    /// One tick of wall-clock time.
    TimePasses,
    /// A human Rerun (`rerun_step_widened`).
    Rerun(usize),
    /// A Rerun that stops after re-arming the gate (a crash, a lost
    /// connection) and before re-arming the rest.
    RerunPartial(usize),
    /// A Rerun that read the Steps while a fork gate of its plan was
    /// `Pending` with no wait (a concurrent Rerun had just re-armed it), and
    /// commits after a pass skipped that gate as no longer needed: it names
    /// the gate in `invalidated` and writes nothing for it.
    RerunStale(usize),
    /// A human Retry of a Failed Step (`retry_step_widened`).
    Retry(usize),
    /// `advance` reads the Run: every Step terminal, and the intervention
    /// count.
    SettleRead,
    /// `advance` commits the Run's verdict, guarded on the count it read,
    /// and marks the services torn down.
    SettleCommit,
    /// G9: the later commit of a Rerun, re-arming the rest of its plan.
    RerunRest,
}

impl Action {
    fn is_human(self) -> bool {
        matches!(
            self,
            Action::Rerun(_) | Action::RerunPartial(_) | Action::RerunStale(_) | Action::Retry(_)
        )
    }
}

// ---------------------------------------------------------------- the model

#[derive(Clone, Debug)]
pub struct GateModel {
    pub scenario: &'static str,
    /// The IR the Run was created with (the flags applied).
    pub ir: Vec<StepDef>,
    /// The IR the fixed creator writes: what "behind the gate" means.
    pub intended: Vec<StepDef>,
    pub services: Vec<&'static str>,
    pub flags: Flags,
    pub max_reruns: u8,
    pub max_retries: u8,
    /// Readiness timeout, ticks: a service fails once its clock passes it.
    pub deadline: u8,
}

fn bit(i: usize) -> u16 {
    1 << i
}

fn members(mask: u16) -> impl Iterator<Item = usize> {
    (0..16).filter(move |i| mask & bit(*i) != 0)
}

/// `add_fork_run_approval_gate`: one gate, first, in the `needs` of every
/// root. With `skip_excluded` (bug 1) only roots whose `when:` is true, and no
/// gate when none is.
fn add_fork_run_approval_gate(steps: &[StepDef], skip_excluded: bool) -> Vec<StepDef> {
    let roots: Vec<usize> = (0..steps.len())
        .filter(|&i| steps[i].needs.is_empty() && !(skip_excluded && steps[i].guarded_off))
        .collect();
    if roots.is_empty() {
        return steps.to_vec();
    }
    let mut out = vec![StepDef {
        name: "fork-run-approval",
        kind: Kind::ForkGate,
        needs: vec![],
        uses: vec![],
        guarded_off: false,
        can_fail: false,
    }];
    for (i, s) in steps.iter().enumerate() {
        let mut s = s.clone();
        s.needs = s.needs.iter().map(|n| n + 1).collect();
        if roots.contains(&i) {
            s.needs.push(0);
        }
        out.push(s);
    }
    out
}

impl GateModel {
    pub fn new(scenario: &Scenario, flags: Flags) -> Self {
        let (ir, intended) = match scenario.placement {
            Placement::Creator => (
                add_fork_run_approval_gate(&scenario.steps, flags.bug1_gate_skips_excluded_roots),
                add_fork_run_approval_gate(&scenario.steps, false),
            ),
            Placement::AsWritten => (scenario.steps.clone(), scenario.steps.clone()),
        };
        GateModel {
            scenario: scenario.name,
            ir,
            intended,
            services: scenario.services.clone(),
            flags,
            max_reruns: 2,
            max_retries: 1,
            deadline: 1,
        }
    }

    fn n(&self) -> usize {
        self.ir.len()
    }

    fn is_gate(&self, i: usize) -> bool {
        self.ir[i].kind != Kind::Work
    }

    fn fork_gates(&self) -> u16 {
        (0..self.n())
            .filter(|&i| self.ir[i].kind == Kind::ForkGate)
            .fold(0, |m, i| m | bit(i))
    }

    /// Transitive `needs` of `i` in `steps`, `i` left out.
    fn upstream_in(steps: &[StepDef], i: usize) -> u16 {
        let mut seen = 0u16;
        let mut stack: Vec<usize> = steps[i].needs.clone();
        while let Some(j) = stack.pop() {
            if seen & bit(j) != 0 {
                continue;
            }
            seen |= bit(j);
            stack.extend(steps[j].needs.iter().copied());
        }
        seen
    }

    /// `invalidation_set`: `i` and every Step downstream of it.
    fn cascade(&self, i: usize) -> u16 {
        let mut set = bit(i);
        let mut changed = true;
        while changed {
            changed = false;
            for (j, s) in self.ir.iter().enumerate() {
                if set & bit(j) == 0 && s.needs.iter().any(|n| set & bit(*n) != 0) {
                    set |= bit(j);
                    changed = true;
                }
            }
        }
        set
    }

    /// Whether the scheduler and the approve route count gate `i` as an
    /// Environment approval gate (`gate_settings`,
    /// `counts_as_environment_approval_gate`).
    fn counts_as_env_gate(&self, i: usize) -> bool {
        match self.ir[i].kind {
            Kind::EnvGate => true,
            Kind::ForkGate => self.flags.bug6_fork_gate_counts_as_env_gate,
            Kind::Work => false,
        }
    }

    /// The fork gates the fixed creator puts upstream of Step `i`: what a
    /// release must cover before `i` starts.
    fn intended_gates_of_step(&self, i: usize) -> u16 {
        Self::upstream_in(&self.intended, i) & self.fork_gates()
    }

    /// The fork gates a service must wait for: those upstream of every Step
    /// that uses it (each must be behind one), or every fork gate for a
    /// service no Step uses. Zero when some user is outside every gate.
    fn intended_gates_of_svc(&self, s: usize) -> u16 {
        let users: Vec<usize> = (0..self.n())
            .filter(|&i| self.intended[i].kind == Kind::Work && self.intended[i].uses.contains(&s))
            .collect();
        if users.is_empty() {
            return self.fork_gates();
        }
        let mut gates = 0u16;
        for u in users {
            let g = self.intended_gates_of_step(u);
            if g == 0 {
                return 0;
            }
            gates |= g;
        }
        gates
    }

    fn released_since(st: &State, gates: u16, take: u8) -> bool {
        members(gates).all(|g| st.steps[g].released_in.is_some_and(|t| t >= take))
    }

    // ------------------------------------------------------------ the hold

    /// `fork_approval_hold` (services.rs): the services not to birth or launch
    /// yet. A service may start once a Step that uses it may run (every fork
    /// gate upstream of it `Succeeded`); a gate's own `uses:` starts nothing;
    /// a service no Step uses waits for every gate. Bug 5 puts back the early
    /// return: everything held while any gate is not `Succeeded`.
    fn fork_approval_hold(&self, st: &State) -> u16 {
        let gates = self.fork_gates();
        if gates == 0 {
            return 0;
        }
        let released = |g: usize| st.steps[g].status == Status::Succeeded;
        let all_released = members(gates).all(released);
        if self.flags.bug5_hold_all_while_any_gate_unreleased {
            return if all_released { 0 } else { (1u16 << self.services.len()) - 1 };
        }
        let mut used = 0u16;
        let mut runnable = 0u16;
        for i in 0..self.n() {
            if self.is_gate(i) {
                continue;
            }
            let up = Self::upstream_in(&self.ir, i) & gates;
            let may_run = members(up).all(released);
            for &s in &self.ir[i].uses {
                used |= bit(s);
                if may_run {
                    runnable |= bit(s);
                }
            }
        }
        let mut held = 0u16;
        for s in 0..self.services.len() {
            let startable = runnable & bit(s) != 0 || (used & bit(s) == 0 && all_released);
            if !startable {
                held |= bit(s);
            }
        }
        held
    }

    // ------------------------------------------------------------ admission

    /// `settle_unneeded_gates` (gates.rs). One move: the scheduler checks the
    /// intervention count here too.
    fn settle_unneeded_gates(&self, st: &mut State) {
        if st.settled {
            return; // a settled Run leaves the active set
        }
        let n = self.n();
        let run_has_failure = st.steps.iter().any(|r| r.status == Status::Failed);
        for g in (0..n).filter(|&g| self.is_gate(g)) {
            if !(0..n).any(|d| self.ir[d].needs.contains(&g)) {
                continue; // a leaf gate
            }
            let all_finished = members(self.held_by(g)).all(|d| st.steps[d].status.terminal());
            match st.steps[g].status {
                Status::Pending if all_finished && run_has_failure => {
                    st.steps[g].status = Status::Skipped;
                    st.steps[g].unneeded = true;
                    st.steps[g].rerun_named = false;
                }
                Status::Skipped
                    if !all_finished
                        && st.steps[g].unneeded
                        && !(self.flags.g7_rerun_naming_gate_refuses_it
                            && st.steps[g].rerun_named) =>
                {
                    st.steps[g].status = Status::Pending;
                    st.steps[g].unneeded = false;
                    st.steps[g].rerun_named = false;
                    st.ghost |= ghost::UNNEEDED_REARMED;
                }
                _ => {}
            }
        }
    }

    /// A Step that ended and was not `Succeeded`, so nothing behind it can
    /// run: a gate skipped as no longer needed is not one, since nobody
    /// refused it.
    fn dead(st: &State, d: usize) -> bool {
        let r = &st.steps[d];
        r.status.terminal() && r.status != Status::Succeeded && !r.unneeded
    }

    /// Whether shared service `s` can no longer serve a Step of this Take: it
    /// failed or, unless G3's flag puts back the hold, was torn down.
    fn service_gone(&self, st: &State, s: usize) -> bool {
        match st.svcs[s].phase {
            Phase::Failed => true,
            Phase::TornDown => !self.flags.g3_retry_uses_torn_down_service,
            _ => false,
        }
    }

    /// The fork gates upstream of Step `i` (`fork_gates_upstream`).
    fn fork_gates_upstream(&self, i: usize) -> u16 {
        Self::upstream_in(&self.ir, i) & self.fork_gates()
    }

    /// The read half of `admit_as_leader` (admit.rs): the count, and what the
    /// pass decides for each `Pending` Step. `None` when it moves nothing.
    /// Promotion and launch are one move here (Pending to Running).
    fn admit_read(&self, st: &State) -> Option<Pass> {
        if st.settled {
            return None;
        }
        let mut pass = Pass { seq: st.rearm_seq, skip: 0, fail: 0, start: 0, behind_unneeded: false };
        let succeeded = |d: usize| st.steps[d].status == Status::Succeeded;
        // A gate skipped as no longer needed is not refused: what is behind
        // it waits, and the next pass puts it back to Pending. G5's and G7's
        // flags put back the skip; `dead` is the fixed rule, for the ghost.
        let refused = |d: usize| {
            Self::dead(st, d)
                || (st.steps[d].unneeded
                    && (self.flags.g5_unneeded_reads_direct_dependents
                        || (self.flags.g7_rerun_naming_gate_refuses_it && st.steps[d].rerun_named)))
        };
        for i in 0..self.n() {
            if st.steps[i].status != Status::Pending {
                continue;
            }
            let needs = &self.ir[i].needs;
            let need_refused = needs.iter().any(|&d| refused(d));
            let need_dead = needs.iter().any(|&d| Self::dead(st, d));
            // Gate pre-pass: a gate behind a dead need is Skipped.
            if self.is_gate(i) {
                if need_refused {
                    pass.skip |= bit(i);
                    pass.behind_unneeded |= !need_dead;
                }
                continue;
            }
            // Behind a fork gate a Step starts only while every such gate
            // upstream of it has Succeeded, and is Skipped once one has ended
            // otherwise.
            let mut gate_waits = false;
            if !self.flags.g4_admit_ignores_upstream_gate {
                let up = self.fork_gates_upstream(i);
                if members(up).any(refused) {
                    pass.skip |= bit(i);
                    pass.behind_unneeded |= !need_dead && !members(up).any(|g| Self::dead(st, g));
                    continue;
                }
                gate_waits = !members(up).all(succeeded);
            }
            if needs.iter().all(|&d| succeeded(d)) && !gate_waits {
                let uses = &self.ir[i].uses;
                if uses.iter().any(|&s| self.service_gone(st, s)) {
                    pass.fail |= bit(i);
                } else if uses.iter().all(|&s| st.svcs[s].phase == Phase::Ready) {
                    pass.start |= bit(i);
                } // else the readiness hold
            } else if need_refused {
                pass.skip |= bit(i);
                pass.behind_unneeded |= !need_dead;
            }
        }
        (pass.skip | pass.fail | pass.start != 0).then_some(pass)
    }

    /// The write half of `admit_as_leader`: each decision lands only on a
    /// Step still `Pending`, and only while the Run's intervention count is
    /// the one read with the Steps (`holds_rearm_seq`). A1's flag drops the
    /// count check. The ghosts ask whether each decision still holds.
    ///
    /// The scheduler commits Step by Step. One commit here loses nothing: a
    /// Rerun between two of those commits is this commit coming after it.
    fn admit_commit(&self, st: &mut State) {
        let Some(pass) = st.pass.take() else { return };
        if pass.seq != st.rearm_seq && !self.flags.a1_admit_without_count {
            return; // Conflict: the next pass decides again
        }
        if pass.behind_unneeded {
            st.ghost |= ghost::SKIPPED_BEHIND_UNNEEDED;
        }
        let now = st.clone();
        let pending = |i: &usize| now.steps[*i].status == Status::Pending;
        for i in members(pass.skip).filter(pending) {
            let dead_need = self.ir[i].needs.iter().any(|&d| Self::dead(&now, d));
            let dead_gate = members(self.fork_gates_upstream(i)).any(|g| Self::dead(&now, g));
            if !dead_need && !dead_gate {
                st.ghost |= ghost::STALE_SKIP;
            }
            st.steps[i].status = Status::Skipped;
            st.steps[i].unneeded = false;
            st.steps[i].rerun_named = false;
        }
        for i in members(pass.fail).filter(pending) {
            if !self.ir[i].uses.iter().any(|&s| self.service_gone(&now, s)) {
                st.ghost |= ghost::STALE_SKIP;
            }
            st.steps[i].status = Status::Failed;
        }
        for i in members(pass.start).filter(pending) {
            let gates = self.intended_gates_of_step(i);
            if !Self::released_since(&now, gates, now.steps[i].armed_take) {
                st.ghost |= ghost::STEP_BEFORE_RELEASE;
            }
            if self.ir[i].guarded_off {
                st.ghost |= ghost::EXCLUDED_RAN;
            }
            let succeeded = |d: usize| now.steps[d].status == Status::Succeeded;
            if !self.ir[i].needs.iter().all(|&d| succeeded(d))
                || !members(self.fork_gates_upstream(i)).all(succeeded)
            {
                st.ghost |= ghost::STALE_START;
            }
            st.steps[i].status = Status::Running;
        }
    }

    /// The Steps gate `g` holds (`held_by`, gates.rs): its dependents and,
    /// for a fork gate, every Step it is upstream of. A gate is needed while
    /// one of them is not terminal. G5's flag puts back direct dependents
    /// only.
    fn held_by(&self, g: usize) -> u16 {
        let direct = (0..self.n())
            .filter(|&d| self.ir[d].needs.contains(&g))
            .fold(0, |m, d| m | bit(d));
        if self.ir[g].kind != Kind::ForkGate || self.flags.g5_unneeded_reads_direct_dependents {
            return direct;
        }
        (0..self.n())
            .filter(|&d| Self::upstream_in(&self.ir, d) & bit(g) != 0)
            .fold(direct, |m, d| m | bit(d))
    }

    /// `only_waits_outstanding` (gates.rs): some gate waits, nothing runs,
    /// and every other Step not terminal is behind a waiting gate, through
    /// non-terminal `needs` or a fork gate upstream that has not Succeeded.
    /// G6's flag puts back the direct `needs` alone.
    pub fn only_waits_outstanding(&self, st: &State) -> bool {
        let n = self.n();
        let waiting: Vec<bool> = (0..n).map(|g| self.gate_waiting(st, g)).collect();
        if !waiting.iter().any(|w| *w) {
            return false;
        }
        // Behind a waiting gate through non-terminal needs (a DAG: a fixed
        // point over the topological order is enough).
        let mut behind = vec![false; n];
        for _ in 0..n {
            for i in 0..n {
                behind[i] = self.ir[i].needs.iter().any(|&d| {
                    waiting[d] || (!st.steps[d].status.terminal() && behind[d])
                });
            }
        }
        (0..n).all(|i| {
            let s = st.steps[i].status;
            if s.terminal() || waiting[i] {
                return true;
            }
            if s != Status::Pending {
                return false;
            }
            let fork_held = !self.flags.g6_suspend_reads_direct_needs
                && members(self.fork_gates_upstream(i))
                    .any(|g| st.steps[g].status != Status::Succeeded);
            behind[i] || fork_held
        })
    }

    /// Whether the scheduler has nothing left to do and only a gate's
    /// approver can move the Run: the state in which it suspends.
    pub fn only_gate_actions(&self, st: &State) -> bool {
        if Self::run_terminal(st) {
            return false;
        }
        let mut acts = Vec::new();
        self.actions(st, &mut acts);
        let gate_action = |a: &Action| matches!(a, Action::Release(_) | Action::Reject(_) | Action::Expire(_));
        acts.iter().any(gate_action) && acts.iter().all(|a| gate_action(a) || a.is_human())
    }

    // ------------------------------------------------------------ services

    /// `reconcile_services_as_leader` (services.rs): teardown of a terminal
    /// Run, then birth, launch and the readiness deadline of the current
    /// Take's services.
    fn reconcile_services(&self, st: &mut State) {
        if st.settled {
            Self::tear_down(st);
            return;
        }
        let held = self.fork_approval_hold(st);
        for s in 0..self.services.len() {
            let is_held = held & bit(s) != 0;
            let row = st.svcs[s];
            match row.phase {
                Phase::Unborn | Phase::Born if !is_held => {
                    let gates = self.intended_gates_of_svc(s);
                    if !Self::released_since(st, gates, row.armed_take) {
                        st.ghost |= ghost::SVC_BEFORE_RELEASE;
                    }
                    if row.phase == Phase::Unborn {
                        st.svcs[s].clock = 0;
                        st.svcs[s].startable = 0;
                    }
                    st.svcs[s].phase = Phase::Launched;
                }
                _ => {}
            }
            // The readiness deadline, polled in the same pass as the launch.
            if st.svcs[s].phase == Phase::Launched && st.svcs[s].clock > self.deadline {
                if st.svcs[s].startable <= self.deadline {
                    st.ghost |= ghost::FAILED_EARLY;
                }
                st.svcs[s].phase = Phase::Failed;
            }
        }
        // A fork gate re-armed in this Take waits for a new release: no
        // service of an earlier Take may still be live behind it. A Take's
        // own rows replace the earlier Take's, which this pass tears down.
        let rearmed = members(self.fork_gates())
            .any(|g| st.steps[g].status == Status::Pending && st.steps[g].armed_take == st.take);
        let old_live = st.svcs.iter().any(|v| {
            matches!(v.phase, Phase::Launched | Phase::Ready) && v.armed_take < st.take
        });
        if st.take >= 2 && rearmed && old_live {
            st.ghost |= ghost::OLD_TAKE_LIVE;
        }
    }

    /// Mark every service that is not terminal torn down.
    fn tear_down(st: &mut State) {
        for s in st.svcs.iter_mut() {
            if !matches!(s.phase, Phase::Failed | Phase::TornDown | Phase::Unborn) {
                s.phase = Phase::TornDown;
            }
        }
    }

    /// `advance`'s read: every Step terminal, and the count it decides on.
    fn settle_read(&self, st: &mut State) {
        st.settle_read = Some(st.rearm_seq);
    }

    /// `advance`'s commit (`commit_run_transition` against the guard read
    /// first): it lands only while the Run is not settled and its count is
    /// the one read. G8's flag drops the count check. The commit marks the
    /// services torn down.
    fn settle_commit(&self, st: &mut State) {
        let read = st.settle_read.take();
        let holds = self.flags.g8_settle_without_count || read == Some(st.rearm_seq);
        if !st.settled && holds {
            st.settled = true;
            Self::tear_down(st);
        }
    }

    /// One tick of time for every `Starting` service. The fixed scheduler's
    /// deadline runs from the birth or, for a service the gate held, from
    /// the release that let it start (`service_clock_start`): a held service's
    /// clock does not move. Bug 4a moves it from birth.
    fn time_passes(&self, st: &mut State) {
        if st.settled {
            return;
        }
        let held = self.fork_approval_hold(st);
        let cap = self.deadline + 2;
        for s in 0..self.services.len() {
            let is_held = held & bit(s) != 0;
            let row = &mut st.svcs[s];
            let (clock, startable) = match row.phase {
                Phase::Launched => (true, true),
                Phase::Born => (!is_held || self.flags.bug4a_deadline_runs_while_held, !is_held),
                _ => (false, false),
            };
            if clock {
                row.clock = (row.clock + 1).min(cap);
            }
            if startable {
                row.startable = (row.startable + 1).min(cap);
            }
        }
    }

    // ------------------------------------------------------------ gates

    fn gate_waiting(&self, st: &State, g: usize) -> bool {
        self.is_gate(g)
            && st.steps[g].status == Status::Pending
            && self.ir[g].needs.iter().all(|&d| st.steps[d].status == Status::Succeeded)
    }

    fn release(&self, st: &mut State, g: usize) {
        let rule = if self.counts_as_env_gate(g) { Rule::Environment } else { Rule::Plain };
        let expected = match self.ir[g].kind {
            Kind::EnvGate => Rule::Environment,
            _ => Rule::Plain,
        };
        if rule != expected {
            st.ghost |= ghost::STAND_IN;
        }
        st.steps[g].status = Status::Succeeded;
        st.steps[g].released_in = Some(st.take);
        if self.ir[g].kind == Kind::ForkGate && self.flags.bug4b_release_restarts_every_deadline {
            for s in st.svcs.iter_mut() {
                if matches!(s.phase, Phase::Born | Phase::Launched) {
                    s.clock = 0;
                }
            }
        }
    }

    // ------------------------------------------------------------ rerun

    /// `guarded_off_steps` (rerun.rs): a Step Run creation skipped for its
    /// `when:`, a fact the code reads from the event log. G2's flag puts
    /// back the pre-fix reading from statuses: a non-gate Step, `Skipped`,
    /// every need `Succeeded`.
    fn guarded_off(&self, st: &State, i: usize) -> bool {
        if !self.flags.g2_when_excluded_from_statuses {
            return self.ir[i].guarded_off;
        }
        !self.is_gate(i)
            && st.steps[i].status == Status::Skipped
            && self.ir[i].needs.iter().all(|&d| st.steps[d].status == Status::Succeeded)
    }

    /// Whether the Run keeps its guarded-off Steps Skipped: every Run does
    /// (ADR 0093). A2's flag puts back a Run with a fork gate only.
    fn keeps_guarded_off(&self) -> bool {
        self.fork_gates() != 0 || !self.flags.a2_guarded_off_only_in_fork_runs
    }

    /// `skipped_by_when` (rerun.rs).
    fn skipped_by_when(&self, st: &State) -> u16 {
        let mut out = 0u16;
        for e in (0..self.n()).filter(|&e| self.guarded_off(st, e)) {
            for d in members(self.cascade(e)) {
                if st.steps[d].status == Status::Skipped {
                    out |= bit(d);
                }
            }
        }
        out
    }

    /// `fork_run_approval_rearm` (rerun.rs): each gate upstream of `base`, and
    /// every Step both below such a gate and upstream of `base`.
    fn fork_run_approval_rearm(&self, gates: u16, base: u16) -> u16 {
        let mut upstream = 0u16;
        for b in members(base) {
            upstream |= Self::upstream_in(&self.ir, b);
        }
        upstream &= !base;
        let mut rearm = 0u16;
        for g in members(gates & upstream) {
            rearm |= upstream & self.cascade(g);
        }
        rearm
    }

    /// `plan_rerun_over` (rerun.rs), less the snapshot widening: the set a
    /// Rerun (`rearm_fork_gates`) or a Retry re-arms.
    fn plan_rerun_over(&self, st: &State, target: usize, rearm_fork_gates: bool) -> u16 {
        let base = self.cascade(target);
        let mut invalid = base;
        let fork_gates = if rearm_fork_gates { self.fork_gates() } else { 0 };
        // Bug 3: only a released gate re-arms.
        let rearmable = if self.flags.bug3_rearm_only_released_gate {
            members(fork_gates)
                .filter(|&g| st.steps[g].status == Status::Succeeded)
                .fold(0, |m, g| m | bit(g))
        } else {
            fork_gates
        };
        if self.flags.bug2b_rerun_rearms_when_skips {
            invalid |= self.fork_run_approval_rearm(rearmable, invalid);
            return invalid;
        }
        // A Rerun and a Retry both leave `when:` skips alone; before G2's
        // fix a Retry did not.
        let when_rule = self.keeps_guarded_off()
            && (rearm_fork_gates || !self.flags.g2_when_excluded_from_statuses);
        let stays_skipped = if when_rule { self.skipped_by_when(st) } else { 0 };
        invalid &= !stays_skipped | bit(target);
        let behind_skipped = members(stays_skipped).fold(0, |m, e| m | self.cascade(e));
        let can_run = invalid & !behind_skipped;
        let fork_rearm = self.fork_run_approval_rearm(rearmable, can_run) & !stays_skipped;
        invalid | fork_rearm
    }

    /// `blocking_dep` (rerun.rs): every need `Succeeded` or `Skipped`.
    fn needs_settled(&self, st: &State, i: usize) -> bool {
        self.ir[i]
            .needs
            .iter()
            .all(|&d| matches!(st.steps[d].status, Status::Succeeded | Status::Skipped))
    }

    /// Whether a Rerun of `t` is accepted (`rerun_step_widened`'s checks).
    /// The model only reruns a terminal Step.
    fn rerun_allowed(&self, st: &State, t: usize) -> bool {
        if self.is_gate(t)
            || !st.steps[t].status.terminal()
            || st.reruns >= self.max_reruns
            || st.pending_rearm != 0
        {
            return false;
        }
        if !self.needs_settled(st, t) {
            return false;
        }
        // `refuse_kept_skipped`: a guarded-off Step, or one skipped behind it.
        if self.keeps_guarded_off() && st.steps[t].status == Status::Skipped {
            if self.guarded_off(st, t) {
                return self.flags.bug2a_rerun_excluded_accepted; // RerunError::GuardedOff
            }
            if members(Self::upstream_in(&self.ir, t)).any(|e| self.guarded_off(st, e)) {
                return false; // RerunError::BehindGuardedOff
            }
        }
        true
    }

    /// Whether a Retry of `t` is accepted: `retry_step_widened`'s checks.
    /// A Retry whose plan has a Step that uses a torn-down service is
    /// refused (`RerunError::ServicesTornDown`); G3's flag accepts it.
    fn retry_allowed(&self, st: &State, t: usize) -> bool {
        if self.is_gate(t)
            || st.steps[t].status != Status::Failed
            || st.retries >= self.max_retries
            || st.pending_rearm != 0
            || !self.needs_settled(st, t)
        {
            return false;
        }
        let plan = self.plan_rerun_over(st, t, false);
        let uses_torn_down = members(plan)
            .any(|i| self.ir[i].uses.iter().any(|&s| st.svcs[s].phase == Phase::TornDown));
        !uses_torn_down || self.flags.g3_retry_uses_torn_down_service
    }

    /// `rerun_step_widened`: the Take boundary, the early re-arm of the fork
    /// gates in the plan, the next Take's services, then the rest of the set.
    /// `partial` stops after the early re-arm.
    fn rerun(&self, st: &mut State, t: usize, partial: bool, stale: bool) {
        // One commit (05a9dc5): the reopen and the count ride the re-arm.
        // G9's flag splits it and adds nothing to the count.
        let split = self.flags.g9_rerun_several_commits;
        if !partial {
            st.settled = false;
            if !split {
                st.rearm_seq += 1;
            }
        }
        // The plan, as journalled: what decides the births below.
        let planned = self.plan_rerun_over(st, t, true);
        let mut invalid = planned;
        if stale {
            // It read these gates `Pending`: it names them and writes
            // nothing for them.
            for g in members(invalid & self.stale_gates(st)) {
                st.steps[g].rerun_named = true;
                invalid &= !bit(g);
            }
        }
        st.take += 1;
        st.reruns += 1;
        // The early re-arm: the fork gates of the plan. Before 4e8cd19e it
        // covered every gate of the plan (bug 3's flag puts that back too).
        let early = if self.flags.bug3_rearm_only_released_gate {
            (0..self.n()).filter(|&g| self.is_gate(g)).fold(0, |m, g| m | bit(g))
        } else {
            self.fork_gates()
        };
        for g in members(invalid & early) {
            if st.steps[g].status.terminal() {
                st.steps[g].status = Status::Pending;
                st.steps[g].unneeded = false;
                st.steps[g].rerun_named = false;
                st.steps[g].armed_take = st.take;
            }
        }
        if partial {
            return;
        }
        // In a Run with a fork gate, a new generation only for a plan that
        // re-arms a fork gate or has a Step outside every gate that uses a
        // service; otherwise the current one carries over.
        let gates = self.fork_gates();
        let serves_outside = members(invalid).any(|i| {
            !self.is_gate(i)
                && !self.ir[i].uses.is_empty()
                && Self::upstream_in(&self.ir, i) & gates == 0
        });
        let births = gates == 0
            || planned & gates != 0
            || serves_outside
            || self.flags.g1_rerun_births_without_gate;
        if births {
            // A new generation only when the current one has rows.
            // (With none, the unborn rows still belong to the new Take.)
            let born = st.svcs.iter().any(|s| s.phase != Phase::Unborn);
            for s in st.svcs.iter_mut() {
                let phase = if born { Phase::Born } else { Phase::Unborn };
                *s = SvcRow { phase, clock: 0, startable: 0, armed_take: st.take };
            }
        }
        if split {
            st.pending_rearm = invalid & !early;
            return;
        }
        Self::rearm(st, invalid);
    }

    /// Re-arm each Step of `set` to `Pending` in the current Take.
    fn rearm(st: &mut State, set: u16) {
        for i in members(set) {
            st.steps[i].status = Status::Pending;
            st.steps[i].unneeded = false;
            st.steps[i].rerun_named = false;
            st.steps[i].armed_take = st.take;
        }
    }

    /// G9: a Rerun's later commit, re-arming the rest of its plan.
    fn rerun_rest(&self, st: &mut State) {
        let rest = std::mem::take(&mut st.pending_rearm);
        Self::rearm(st, rest);
    }

    /// The fork gates Skipped as no longer needed: a Rerun that read one of
    /// them `Pending` just before that skip may commit now.
    fn stale_gates(&self, st: &State) -> u16 {
        members(self.fork_gates())
            .filter(|&g| st.steps[g].status == Status::Skipped && st.steps[g].unneeded)
            .fold(0, |m, g| m | bit(g))
    }

    /// `retry_step_widened`: re-arm the cascade within the Take.
    fn retry(&self, st: &mut State, t: usize) {
        let invalid = self.plan_rerun_over(st, t, false);
        st.retries += 1;
        st.settled = false;
        if !self.flags.g9_rerun_several_commits {
            st.rearm_seq += 1;
        }
        for i in members(invalid) {
            st.steps[i].status = Status::Pending;
            st.steps[i].unneeded = false;
            st.steps[i].rerun_named = false;
        }
    }

    /// The Run's status is terminal: `advance` settled it.
    fn run_terminal(st: &State) -> bool {
        st.settled
    }

    /// Whether the Run can still move without a human Rerun or Retry.
    pub fn can_progress(&self, st: &State) -> bool {
        let mut acts = Vec::new();
        self.actions(st, &mut acts);
        acts.into_iter().any(|a| !a.is_human())
    }
}

impl Model for GateModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        let steps = self
            .ir
            .iter()
            .map(|s| StepRow {
                status: if s.guarded_off { Status::Skipped } else { Status::Pending },
                armed_take: 1,
                unneeded: false,
                rerun_named: false,
                released_in: None,
            })
            .collect();
        let svcs = self
            .services
            .iter()
            .map(|_| SvcRow { phase: Phase::Unborn, clock: 0, startable: 0, armed_take: 1 })
            .collect();
        vec![State {
            steps,
            svcs,
            take: 1,
            reruns: 0,
            retries: 0,
            ghost: 0,
            settled: false,
            rearm_seq: 0,
            settle_read: None,
            pending_rearm: 0,
            pass: None,
        }]
    }

    fn actions(&self, st: &State, out: &mut Vec<Action>) {
        // Scheduler passes: offered only when they change something. One
        // leader runs them one after another, so none starts while an
        // admission pass is between its read and its writes, and a pass is
        // shorter than a tick of the readiness clock.
        let passes: &[Action] = if st.pass.is_some() {
            out.push(Action::AdmitCommit);
            &[]
        } else {
            &[Action::SettleGates, Action::AdmitRead, Action::ReconcileServices, Action::TimePasses]
        };
        for &a in passes {
            if a == Action::TimePasses
                && st.svcs.iter().any(|s| s.phase == Phase::Launched && s.clock > self.deadline)
            {
                continue; // the scheduler polls before more time passes
            }
            if self.next_state(st, a).is_some_and(|n| &n != st) {
                out.push(a);
            }
        }
        for i in 0..self.n() {
            if st.steps[i].status == Status::Running {
                out.push(Action::Finish(i, true));
                if self.ir[i].can_fail {
                    out.push(Action::Finish(i, false));
                }
            }
            if self.gate_waiting(st, i) {
                out.push(Action::Release(i));
                out.push(Action::Reject(i));
                if self.ir[i].kind == Kind::ForkGate {
                    out.push(Action::Expire(i));
                }
            }
            if self.rerun_allowed(st, i) {
                out.push(Action::Rerun(i));
                if self.fork_gates() != 0 && self.flags.g9_rerun_several_commits {
                    out.push(Action::RerunPartial(i));
                }
                if self.plan_rerun_over(st, i, true) & self.stale_gates(st) != 0 {
                    out.push(Action::RerunStale(i));
                }
            }
            if self.retry_allowed(st, i) {
                out.push(Action::Retry(i));
            }
        }
        for s in 0..self.services.len() {
            if st.svcs[s].phase == Phase::Launched {
                out.push(Action::ServiceReady(s));
            }
        }
        if !st.settled && st.settle_read.is_none() && st.steps.iter().all(|r| r.status.terminal()) {
            out.push(Action::SettleRead);
        }
        if st.settle_read.is_some() {
            out.push(Action::SettleCommit);
        }
        if st.pending_rearm != 0 {
            out.push(Action::RerunRest);
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut st = last.clone();
        match action {
            Action::SettleGates => self.settle_unneeded_gates(&mut st),
            Action::AdmitRead => st.pass = self.admit_read(&st),
            Action::AdmitCommit => self.admit_commit(&mut st),
            Action::ReconcileServices => self.reconcile_services(&mut st),
            Action::TimePasses => self.time_passes(&mut st),
            Action::Finish(i, ok) => {
                st.steps[i].status = if ok { Status::Succeeded } else { Status::Failed };
            }
            Action::Release(g) => self.release(&mut st, g),
            Action::Reject(g) | Action::Expire(g) => st.steps[g].status = Status::Failed,
            Action::ServiceReady(s) => st.svcs[s].phase = Phase::Ready,
            Action::Rerun(t) => self.rerun(&mut st, t, false, false),
            Action::RerunPartial(t) => self.rerun(&mut st, t, true, false),
            Action::RerunStale(t) => self.rerun(&mut st, t, false, true),
            Action::Retry(t) => self.retry(&mut st, t),
            Action::SettleRead => self.settle_read(&mut st),
            Action::SettleCommit => self.settle_commit(&mut st),
            Action::RerunRest => self.rerun_rest(&mut st),
        }
        Some(st)
    }

    fn format_action(&self, a: &Action) -> String {
        let name = |i: usize| self.ir[i].name;
        match *a {
            Action::Finish(i, ok) => format!("Finish({}, {})", name(i), if ok { "ok" } else { "fail" }),
            Action::Release(i) => format!("Release({})", name(i)),
            Action::Reject(i) => format!("Reject({})", name(i)),
            Action::Expire(i) => format!("Expire({})", name(i)),
            Action::ServiceReady(s) => format!("ServiceReady({})", self.services[s]),
            Action::Rerun(i) => format!("Rerun({})", name(i)),
            Action::RerunPartial(i) => format!("RerunPartial({})", name(i)),
            Action::RerunStale(i) => format!("RerunStale({})", name(i)),
            Action::Retry(i) => format!("Retry({})", name(i)),
            other => format!("{other:?}"),
        }
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            // The ticket's invariants.
            Property::always("P1 no Step starts before a fork-gate release in its Take", |_: &GateModel, s: &State| {
                s.ghost & ghost::STEP_BEFORE_RELEASE == 0
            }),
            Property::always("P2 no shared service launches before a fork-gate release in its Take", |_: &GateModel, s: &State| {
                s.ghost & ghost::SVC_BEFORE_RELEASE == 0
            }),
            Property::always("P3 a fork gate and an Environment gate never stand in for each other", |_: &GateModel, s: &State| {
                s.ghost & ghost::STAND_IN == 0
            }),
            Property::always("P4 no Run hangs (non-terminal, nothing but a human can move it)", |m: &GateModel, s: &State| {
                GateModel::run_terminal(s) || m.can_progress(s)
            }),
            // Added for the seeded bugs.
            Property::always("P5 a guarded-off Step never runs", |_: &GateModel, s: &State| {
                s.ghost & ghost::EXCLUDED_RAN == 0
            }),
            Property::always("P6 a readiness timeout counts only time the service could start", |_: &GateModel, s: &State| {
                s.ghost & ghost::FAILED_EARLY == 0
            }),
            Property::always("P7 a launched service fails within its deadline", |m: &GateModel, s: &State| {
                s.svcs
                    .iter()
                    .all(|v| v.phase != Phase::Launched || v.startable <= m.deadline + 1)
            }),
            // Added with the review of the G1 to G4 fixes.
            Property::always("P8 no Step is skipped for a gate skipped as unneeded", |_: &GateModel, s: &State| {
                s.ghost & ghost::SKIPPED_BEHIND_UNNEEDED == 0
            }),
            Property::always("P9 a Run left with only gate waits suspends", |m: &GateModel, s: &State| {
                !m.only_gate_actions(s) || m.only_waits_outstanding(s)
            }),
            // Added with the one-commit Rerun (05a9dc5, 9e01721).
            Property::always("P10 no settled Run holds a Step re-armed by a Rerun", |_: &GateModel, s: &State| {
                !s.settled || s.steps.iter().all(|r| r.status.terminal())
            }),
            Property::always("P11 after a gate re-arm and a services pass, no service of an earlier Take is live", |_: &GateModel, s: &State| {
                s.ghost & ghost::OLD_TAKE_LIVE == 0
            }),
            // Added with the admission pass in two moves (A1).
            Property::always("P12 no Step is skipped or failed for a need, gate or service a Rerun replaced", |_: &GateModel, s: &State| {
                s.ghost & ghost::STALE_SKIP == 0
            }),
            Property::always("P13 a Step starts only while its needs are met and its fork gates released", |_: &GateModel, s: &State| {
                s.ghost & ghost::STALE_START == 0
            }),
            // Reachability: states the switches and exemptions must leave
            // reachable, so that a pass is not a pass over a pruned space.
            Property::sometimes("R1 a Step runs in a later Take after a new release", |m: &GateModel, s: &State| {
                (0..m.n()).any(|i| {
                    s.steps[i].status == Status::Running
                        && s.steps[i].armed_take >= 2
                        && GateModel::released_since(s, m.intended_gates_of_step(i), s.steps[i].armed_take)
                        && m.intended_gates_of_step(i) != 0
                })
            }),
            Property::sometimes("R2 a Retry runs a Step again", |_: &GateModel, s: &State| {
                s.retries >= 1 && s.steps.iter().any(|r| r.status == Status::Running)
            }),
            Property::sometimes("R3 a service fails its readiness deadline", |_: &GateModel, s: &State| {
                s.svcs.iter().any(|v| v.phase == Phase::Failed)
            }),
            Property::sometimes("R4 a gate skipped as unneeded", |_: &GateModel, s: &State| {
                s.steps.iter().any(|r| r.unneeded)
            }),
            Property::sometimes("R5 a gate skipped as unneeded goes back to Pending", |_: &GateModel, s: &State| {
                s.ghost & ghost::UNNEEDED_REARMED != 0
            }),
            Property::sometimes("R6 a Rerun or Retry lands between a pass's read and its writes", |_: &GateModel, s: &State| {
                s.pass.is_some_and(|p| p.seq != s.rearm_seq)
            }),
            Property::sometimes("R7 a Rerun above a guarded-off Step, with no fork gate", |m: &GateModel, s: &State| {
                m.fork_gates() == 0
                    && (0..m.n()).any(|i| {
                        m.ir[i].guarded_off && m.ir[i].needs.iter().any(|&d| s.steps[d].armed_take >= 2)
                    })
            }),
        ]
    }
}
