//! Experiment for git-bug 6460a7d: does a model checker find the gate and
//! rerun bugs reviewers found by reading the code on 2026-11-28? See README.md.

pub mod lanes;
pub mod model;

use model::{Flags, GateModel, Kind, Placement, Scenario, StepDef};
use stateright::{Checker, CheckerVisitor, Expectation, HasDiscoveries, Model, Path};
use std::fmt::Debug;
use std::hash::Hash;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

fn step(name: &'static str, kind: Kind, needs: &[usize], uses: &[usize]) -> StepDef {
    StepDef {
        name,
        kind,
        needs: needs.to_vec(),
        uses: uses.to_vec(),
        guarded_off: false,
        can_fail: false,
    }
}

fn guarded_off(mut s: StepDef) -> StepDef {
    s.guarded_off = true;
    s
}

fn can_fail(mut s: StepDef) -> StepDef {
    s.can_fail = true;
    s
}

/// The scenarios. Indices in `needs` and `uses` are into the scenario's own
/// lists; a `Creator` scenario lists no gate (the model adds it at index 0).
pub fn scenarios() -> Vec<Scenario> {
    use Kind::*;
    vec![
        // A fork-code Run as Run creation writes it. `docs` is a root its
        // `when:` excludes, and it uses the service `db`, as does `test`;
        // `report` is behind `docs`.
        Scenario {
            name: "S1 creator: excluded root uses a service",
            steps: vec![
                guarded_off(step("docs", Work, &[], &[0])),
                step("report", Work, &[0], &[]),
                step("build", Work, &[], &[]),
                can_fail(step("test", Work, &[2], &[0])),
            ],
            services: vec!["db"],
            placement: Placement::Creator,
        },
        // The engine's own regression test
        // (a_service_used_outside_the_fork_gate_starts_at_run_start): `lint`
        // has no gate upstream. Run creation never writes this; another
        // release or a hand-written IR can.
        Scenario {
            name: "S2 as written: a Step outside the gate",
            steps: vec![
                step("approve", ForkGate, &[], &[]),
                step("test", Work, &[0], &[0]),
                step("lint", Work, &[], &[0]),
            ],
            services: vec!["db"],
            placement: Placement::AsWritten,
        },
        // A fork gate in front of an Environment approval gate.
        Scenario {
            name: "S3 creator: Environment gate behind the fork gate",
            steps: vec![
                step("prod-approval", EnvGate, &[], &[]),
                step("deploy", Work, &[0], &[]),
            ],
            services: vec![],
            placement: Placement::Creator,
        },
        // A chain behind an excluded Step, with no services.
        Scenario {
            name: "S4 creator: chain behind an excluded Step",
            steps: vec![
                step("build", Work, &[], &[]),
                guarded_off(step("docs", Work, &[0], &[])),
                step("report", Work, &[1], &[]),
            ],
            services: vec![],
            placement: Placement::Creator,
        },
        // Two branches behind the gate share a service.
        Scenario {
            name: "S5 creator: two branches share a service",
            steps: vec![
                step("build", Work, &[], &[]),
                step("test", Work, &[0], &[0]),
                step("lint", Work, &[], &[0]),
            ],
            services: vec!["db"],
            placement: Placement::Creator,
        },
        // S5 with a `lint` that may fail: a Rerun of it re-arms the gate
        // while `test`, on the other branch, may still wait for `db`.
        Scenario {
            name: "S7 creator: one branch fails, the other waits for a service",
            steps: vec![
                step("build", Work, &[], &[]),
                step("test", Work, &[0], &[0]),
                can_fail(step("lint", Work, &[], &[0])),
            ],
            services: vec!["db"],
            placement: Placement::Creator,
        },
        // A chain with no gate between the fork gate and the target, and no
        // services.
        Scenario {
            name: "S6 creator: a chain, no services",
            steps: vec![step("build", Work, &[], &[]), can_fail(step("test", Work, &[0], &[]))],
            services: vec![],
            placement: Placement::Creator,
        },
        // A trusted Run: no fork gate. `docs` is guarded off behind `build`,
        // so a Rerun of `build` is a Rerun above a guarded-off Step.
        Scenario {
            name: "S8 as written: no fork gate, a guarded-off Step",
            steps: vec![
                can_fail(step("build", Work, &[], &[])),
                guarded_off(step("docs", Work, &[0], &[])),
                step("report", Work, &[1], &[]),
                step("test", Work, &[0], &[]),
            ],
            services: vec![],
            placement: Placement::AsWritten,
        },
        // A Step outside the gate that uses no service: a Rerun of it
        // re-arms no gate and needs no new services.
        Scenario {
            name: "S9 as written: a Step outside the gate, with no service",
            steps: vec![
                step("approve", ForkGate, &[], &[]),
                step("test", Work, &[0], &[0]),
                step("lint", Work, &[], &[]),
            ],
            services: vec!["db"],
            placement: Placement::AsWritten,
        },
    ]
}

/// The gate model for one scenario and one set of flags.
pub fn model(sc: &Scenario, flags: Flags) -> GateModel {
    GateModel::new(sc, flags)
}

/// One checker run of the gate model.
pub fn check_gates(sc: &Scenario, flags: Flags, stop_at_first: bool) -> Outcome {
    check(sc.name, model(sc, flags), stop_at_first)
}

/// One checker run of the lane model.
pub fn check_lanes(flags: lanes::Flags, stop_at_first: bool) -> Outcome {
    check(lanes::SCENARIO, lanes::LaneModel::new(flags), stop_at_first)
}

/// The most unique states a scenario of the gate model may have with every
/// flag off, and the lane model. The tests check them, so that a change that
/// multiplies the space is seen.
pub const MAX_GATE_STATES: usize = 20_000;
pub const MAX_LANE_STATES: usize = 300_000;

/// One checker run.
pub struct Outcome {
    pub scenario: &'static str,
    /// Unique states the checker generated before it stopped.
    pub states: usize,
    pub elapsed: Duration,
    pub max_depth: usize,
    /// Each failed property, first violation in breadth-first order.
    pub failures: Vec<Failure>,
    /// The `sometimes` properties some visited state satisfies.
    pub reached: Vec<&'static str>,
}

pub struct Failure {
    pub property: &'static str,
    /// The counterexample, as formatted actions. Breadth-first on one
    /// thread, so no shorter one exists.
    pub trace: Vec<String>,
    /// States the checker had visited when it reached the violation.
    pub states_visited: usize,
    /// Time from the start of the check to the violation.
    pub elapsed: Duration,
}

type Condition<M> = fn(&M, &<M as Model>::State) -> bool;

/// States visited, the failures so far, the `sometimes` properties reached.
type Seen = (usize, Vec<Failure>, Vec<&'static str>);

/// Records, for each property, the first state that violates it in visit
/// order. Stateright's own discovery map keeps the latest violation it
/// checked, which after a breadth-first pass is often a deeper one.
struct FirstViolation<M: Model> {
    properties: Vec<(&'static str, Condition<M>)>,
    witnesses: Vec<(&'static str, Condition<M>)>,
    start: Instant,
    seen: Arc<Mutex<Seen>>,
}

impl<M> CheckerVisitor<M> for FirstViolation<M>
where
    M: Model,
    M::State: Clone + PartialEq,
    M::Action: Clone + PartialEq + Debug,
{
    fn visit(&self, m: &M, path: Path<M::State, M::Action>) {
        let mut seen = self.seen.lock().unwrap();
        seen.0 += 1;
        let state = path.last_state();
        for (name, holds) in &self.witnesses {
            if !seen.2.contains(name) && holds(m, state) {
                seen.2.push(name);
            }
        }
        for (name, holds) in &self.properties {
            if seen.1.iter().any(|f| f.property == *name) || holds(m, state) {
                continue;
            }
            let trace = path.clone().into_actions().iter().map(|a| m.format_action(a)).collect();
            let states_visited = seen.0;
            seen.1.push(Failure {
                property: name,
                trace,
                states_visited,
                elapsed: self.start.elapsed(),
            });
        }
    }
}

/// Breadth-first on one thread. `stop_at_first`: stop soon after the first
/// failed property (Stateright checks the stop condition every 1,500
/// states); otherwise explore the whole space.
pub fn check<M>(scenario: &'static str, m: M, stop_at_first: bool) -> Outcome
where
    M: Model + Send + Sync + 'static,
    M::State: Clone + PartialEq + Hash + Send + Sync + 'static,
    M::Action: Clone + PartialEq + Debug + 'static,
{
    let of = |e: Expectation| -> Vec<(&'static str, Condition<M>)> {
        m.properties()
            .iter()
            .filter(|p| p.expectation == e)
            .map(|p| (p.name, p.condition))
            .collect()
    };
    let properties = of(Expectation::Always);
    let witnesses = of(Expectation::Sometimes);
    let seen = Arc::new(Mutex::new((0, Vec::new(), Vec::new())));
    let start = Instant::now();
    let visitor = FirstViolation { properties, witnesses, start, seen: Arc::clone(&seen) };
    let builder = m.checker().visitor(visitor);
    let builder = if stop_at_first {
        builder.finish_when(HasDiscoveries::AnyFailures)
    } else {
        builder
    };
    let checker = builder.spawn_bfs().join();
    let elapsed = start.elapsed();
    let (failures, reached) = {
        let mut seen = seen.lock().unwrap();
        (std::mem::take(&mut seen.1), std::mem::take(&mut seen.2))
    };
    Outcome {
        scenario,
        states: checker.unique_state_count(),
        elapsed,
        max_depth: checker.max_depth(),
        failures,
        reached,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    /// The first word of each property an outcome failed: `P12`, `L1`.
    fn failed(out: &Outcome) -> BTreeSet<&'static str> {
        out.failures.iter().map(|f| id(f.property)).collect()
    }

    fn id(property: &'static str) -> &'static str {
        property.split(' ').next().unwrap()
    }

    /// No property fails, no scenario outgrows its bound, and the states the
    /// properties are about are reached. R4 and R5 are not: with a Rerun one
    /// commit no pass skips a fork gate as no longer needed (README).
    #[test]
    fn the_fixed_model_passes_every_scenario() {
        let mut reached = BTreeSet::new();
        for sc in scenarios() {
            let out = check_gates(&sc, Flags::default(), false);
            assert!(failed(&out).is_empty(), "{}: {:?}", sc.name, failed(&out));
            assert!(out.states <= MAX_GATE_STATES, "{}: {} states", sc.name, out.states);
            reached.extend(out.reached.into_iter().map(id));
        }
        assert_eq!(reached, BTreeSet::from(["R1", "R2", "R3", "R6", "R7"]));
    }

    /// G1 with a service already launched in the first Take: with the
    /// pre-fix birth the Rerun births the second Take's row, and it launches
    /// on the first release.
    #[test]
    fn g1_relaunches_on_the_previous_takes_release() {
        use model::{ghost, Action};
        let all = scenarios();
        let s9 = all.iter().find(|s| s.name.starts_with("S9 ")).unwrap();
        let flags = Flags { g1_rerun_births_without_gate: true, ..Flags::default() };
        let m = model(s9, flags);
        let lint = m.ir.iter().position(|s| s.name == "lint").unwrap();
        let mut st = m.init_states().remove(0);
        for a in [
            Action::AdmitRead,
            Action::AdmitCommit,
            Action::Finish(lint, true),
            Action::Release(0),
            Action::ReconcileServices,
            Action::Rerun(lint),
        ] {
            let mut offered = Vec::new();
            m.actions(&st, &mut offered);
            assert!(offered.contains(&a), "{a:?} not offered");
            st = m.next_state(&st, a).unwrap();
        }
        assert_eq!(st.ghost & ghost::SVC_BEFORE_RELEASE, 0);
        st = m.next_state(&st, Action::ReconcileServices).unwrap();
        assert_ne!(st.ghost & ghost::SVC_BEFORE_RELEASE, 0);
    }

    /// Every seeded bug is found, except bug 3, G5 and G7. Bug 3: since the
    /// G5 fix a gate is needed while anything behind it can run, and a Step
    /// behind a gate skipped as no longer needed waits for it, so a partial
    /// Rerun that leaves the gate Pending no longer hangs the Run. G5 and
    /// G7: each needs a fork gate re-armed while what is behind it is not,
    /// which only a pass between a Rerun's writes saw, and since 05a9dc5 a
    /// Rerun is one commit. Each flag alone breaks no property; the test
    /// fails if that changes.
    #[test]
    fn each_seeded_bug_is_found() {
        for (bug, flags) in Flags::all() {
            let found = scenarios()
                .iter()
                .any(|sc| !check_gates(sc, flags, true).failures.is_empty());
            let masked = ["3 ", "G5 ", "G7 "].iter().any(|m| bug.starts_with(m));
            assert_eq!(found, !masked, "{bug}: found {found}");
        }
    }

    /// The three things an admission pass does wrong over a Rerun it did not
    /// read: a Step Skipped for a need that runs again (P12), a Step started
    /// before its need (P13), and fork code started on the release of an
    /// earlier Take (P1).
    #[test]
    fn a1_skips_and_starts_steps_a_rerun_re_armed() {
        let flags = Flags { a1_admit_without_count: true, ..Flags::default() };
        let of = |scenario: &str| {
            let all = scenarios();
            let sc = all.iter().find(|s| s.name.starts_with(scenario)).unwrap();
            failed(&check_gates(sc, flags, false))
        };
        assert_eq!(of("S8 "), BTreeSet::from(["P12", "P13"]));
        assert_eq!(of("S6 "), BTreeSet::from(["P1", "P13"]));
    }

    /// G5 and G7 still show on the Rerun of several commits they were found
    /// in (G9's flag), and P8 is what finds each: with G9's flag alone P8
    /// holds. In S6, the smallest scenario that shows both.
    #[test]
    fn g5_and_g7_show_with_a_rerun_of_several_commits() {
        let all = scenarios();
        let s6 = all.iter().find(|s| s.name.starts_with("S6 ")).unwrap();
        let p8 = |flags: Flags| failed(&check_gates(s6, flags, false)).contains("P8");
        let g9 = Flags { g9_rerun_several_commits: true, ..Flags::default() };
        assert!(!p8(g9));
        assert!(p8(Flags { g5_unneeded_reads_direct_dependents: true, ..g9 }));
        assert!(p8(Flags { g7_rerun_naming_gate_refuses_it: true, ..g9 }));
    }

    /// L1 holds, the space keeps its bound, and the states L1 is about are
    /// reached.
    #[test]
    fn the_fixed_lane_model_passes() {
        let out = check_lanes(lanes::Flags::default(), false);
        assert!(failed(&out).is_empty(), "{:?}", out.failures[0].trace);
        assert!(out.states <= MAX_LANE_STATES, "{} states", out.states);
        let reached: BTreeSet<_> = out.reached.into_iter().map(id).collect();
        assert_eq!(reached, BTreeSet::from(["LR1", "LR2", "LR3", "LR4"]));
    }

    #[test]
    fn each_seeded_lane_bug_is_found() {
        for (bug, flags) in lanes::Flags::all() {
            let out = check_lanes(flags, true);
            assert_eq!(failed(&out), BTreeSet::from(["L1"]), "{bug}");
        }
    }
}
