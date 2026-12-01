# gate-model

An experiment for git-bug ticket `6460a7d`: a [Stateright](https://github.com/stateright/stateright)
model of the scheduler's gate and rerun state machine, judged by whether the
model checker finds the five bugs reviewers found by reading the code on
2026-11-28.

It found all five (seven failure modes, counting the ticket's two-part bugs 2
and 4) in under 5 ms each, with counterexamples of 1 to 10 actions. The
model of the code as it is now also found four gaps that are not in git-bug
and not covered by the engine's tests (G1 to G4 below). The fixed model passes
only with the four gap switches off and one exemption in P4; both are
described below. The verdict is at the end.

## Run it

```sh
cd experiments/gate-model
cargo run --release              # the result tables below
cargo run --release -- --traces  # plus every counterexample
cargo test --release             # fixed model passes; each bug and each gap is reached
```

The whole run takes under a second. This is its own Cargo workspace: it is not
a member of the Scarab workspace, not in its `Cargo.lock`, and not run by CI.
It builds into `experiments/gate-model/target`. It does not depend on any
Scarab crate; the model restates the scheduler's rules, and the table under
"Mapping to the scheduler" says where each one comes from.

Stateright is pinned to `=0.31.0` (released 2025-07-27).

## What it models

A Run of fork code, its Steps and their `needs`, the Fork Run approval gate,
an Environment approval gate, `when:`-excluded Steps, shared services and
their readiness deadline, Takes, Reruns and Retries.

**State.** Per Step: its status (`Pending`, `Running`, `Succeeded`, `Failed`,
`Skipped`) and, for a gate, whether `settle_unneeded_gates` skipped it. Per
shared service of the current Take: `Unborn`, `Born` (a `Starting` row with no
handle), `Launched` (`Starting` with a handle), `Ready`, `Failed`, `TornDown`,
and the readiness clock in ticks. The Take number, and counters that bound
Reruns (2) and Retries (1).

**Ghost state** (read only by the properties): the Take each Step and service
was last armed in, the Take of each gate's latest release, the time a service
could have been starting, and a bit for each violation seen on a transition.

**Actions.**

| Action | Who | What it does |
|---|---|---|
| `Admit` | scheduler | `settle_unneeded_gates`, the gate pre-pass, and promotion of Pending Steps (with the service readiness hold) |
| `ReconcileServices` | scheduler | teardown of a settled Run; birth, launch and readiness deadline of the current Take's services, under `fork_approval_hold` |
| `TimePasses` | clock | one tick on every `Starting` service's clock |
| `Finish(step, ok)` | Pod | a Running Step succeeds, or fails if the scenario allows it |
| `ServiceReady(svc)` | Pod | a launched service becomes ready |
| `Release(gate)` | human | approve a waiting gate |
| `Reject(gate)`, `Expire(gate)` | human, clock | fail a waiting gate |
| `Rerun(step)` | human | `rerun_step_widened` |
| `RerunPartial(step)` | human + crash | a Rerun that stops after re-arming the gate |
| `Retry(step)` | human | `retry_step_widened` |

`Admit` and `ReconcileServices` are offered only when they change the state,
so the checker interleaves them with everything else. In the ticket's terms:
*create* is the initial state (the gate added, `when:`-excluded Steps
`Skipped`); *tick* is split into `Admit`, `ReconcileServices` and
`TimePasses`; *service-timeout* is the deadline check inside
`ReconcileServices`; *service-ready* is `ServiceReady`.

**Scenarios.** Each is a small pipeline. "Creator" scenarios list no gate;
the model adds it the way `add_fork_run_approval_gate` does.

| Scenario | Steps (needs) | Services |
|---|---|---|
| S1 creator | `docs` (root, `when:` false, uses `db`), `report` (docs), `build` (root), `test` (build, uses `db`, may fail) | `db` |
| S2 as written | `approve` (fork gate), `test` (approve, uses `db`), `lint` (no needs, uses `db`) | `db` |
| S3 creator | `prod-approval` (Environment gate), `deploy` (prod-approval) | none |
| S4 creator | `build`, `docs` (build, `when:` false), `report` (docs) | none |
| S5 creator | `build`, `test` (build, uses `db`), `lint` (root, uses `db`) | `db` |
| S6 creator | `build`, `test` (build, may fail) | none |

S2 is the IR of the engine's own test
`a_service_used_outside_the_fork_gate_starts_at_run_start`: `lint` has no gate
upstream. Run creation never writes that IR. Another release or a hand-written
IR can, and `fork_approval_hold` documents what it does with one.

**Properties** (all `always`). P1 to P4 are the ticket's. P5 to P7 were added
for the seeded bugs.

| Property | Meaning |
|---|---|
| P1 | A Step behind the fork gate starts only after a release of that gate in the Take the Step was armed in |
| P2 | A shared service launches only after a release of the fork gate in the Take it was born for. A service some Step outside every gate uses is exempt |
| P3 | A fork gate is released only by the plain rule, and an Environment gate only by the Environment's rules |
| P4 | A Run that is not settled can always move without a human Rerun or Retry. A Run whose latest Rerun stopped partway is exempt: repeating the Rerun is the expected recovery |
| P5 | A `when:`-excluded Step never runs |
| P6 | A service fails its readiness deadline only after it could have been starting for longer than the deadline |
| P7 | A launched service does not stay `Starting` past its deadline |

P4's exemption lasts until the next full Rerun, which clears it.

**Reachability.** The gap switches and P4's exemption prune moves, so a pass
could be a pass over a space with the interesting states cut out. Five
`sometimes` properties check that they are still reached with every switch
off:

| Property | Reached in |
|---|---|
| R1 a Step runs in a later Take after a new release | every scenario |
| R2 a Retry runs a Step again | S1, S2, S5, S6 |
| R3 a service fails its readiness deadline | S1, S2, S5 (the scenarios with services) |
| R4 a gate is skipped as unneeded | S1, S2, S5, S6 |
| R5 a gate skipped as unneeded goes back to Pending | S2, S5 |

S3 and S4 have no Step that can fail, so R2, R4 and R5 cannot happen there.

P1 and P2 read the ticket's "before a release" per Take, as the scheduler's
own comments do ("A release covers the Take it was given in, not the next
one", `rerun.rs`). A per-Run reading would not catch bug 3.

## What it leaves out

- Workspace snapshots, input signatures and skip-if-unchanged: a re-armed Step
  always runs again. The Rerun plan's widening for expired snapshots is gone.
- Leases, terms, replicas and crash recovery (ADR-0077), except the one crash
  modelled as `RerunPartial`.
- The event log, Attempts, wait timers and the run budget. With a run budget
  set, the hangs below end as a failed Run when the budget runs out.
- Who may approve: `Release` is any approval, and P3 checks only which rule
  released the gate. The approve route's authorization is not modelled.
- A plain `manual` gate (no Environment mark, no fork `origin`). The fork gate
  is a `manual` gate, and the Environment gate covers the other approval
  rule; a third kind would add states without a property to check.
- A Rerun or Retry of a gate, a Rerun of a Running Step, mid-run service death,
  the service launch errors, plugin and timer gates.
- One fork gate per Run, as Run creation writes it (S2 included).
- Time is a tick count with a deadline of 1 tick, and the scheduler polls
  before more time passes.

## Mapping to the scheduler

Line numbers are at commit `b8b07349`. Paths are under
`crates/scarab-engine/src/scheduler/` unless given in full.

| Model | Scheduler | Where |
|---|---|---|
| `add_fork_run_approval_gate` | `add_fork_run_approval_gate` | `crates/scarab-policy/src/fork_run_approval_gate.rs:49` |
| `fork_approval_hold` | `Scheduler::fork_approval_hold` (`may_run` from gate statuses) | `services.rs:53`, `:133` |
| `reconcile_services` | `reconcile_services_as_leader`: teardown, hold, birth, launch, deadline | `services.rs:294`, `:308`, `:343`, `:351`, `:370`, `:405` |
| `time_passes` + the clock | `service_clock_start` (the deadline's start) | `services.rs:175` |
| `admit` | `admit_as_leader`: gate pre-pass, readiness hold, promotion, dead-need skip | `admit.rs:32`, `:154`, `:222`, `:244`, `:289`, `:296` |
| `admit` (first part) | `settle_unneeded_gates` | `gates.rs:1021` |
| `release`, P3 | `release_gate`; `gate_settings` decides the Environment rule | `gates.rs:24`, `:1185`; `crates/scarab-pipeline/src/step.rs:534` |
| `Reject`, `Expire` | `reject_gate`; expiry in `gate_verdict` | `gates.rs:68`, `:1152` |
| `rerun_allowed` | `blocking_dep`, `RerunError::WhenExcluded` | `rerun.rs:803`, `:611` |
| `plan_rerun_over` | `plan_rerun_over` (fork gates, `stays_skipped`, `fork_rearm`) | `rerun.rs:202`, `:298`, `:314`, `:330` |
| `fork_run_approval_rearm` | `fork_run_approval_rearm` | `rerun.rs:167` |
| `when_excluded`, `skipped_by_when` | same names | `rerun.rs:789`, `:768` |
| `cascade` | `invalidation_set` | `crates/scarab-engine/src/inputs.rs:140` |
| `rerun` | `rerun_step_widened`: Take boundary, early gate re-arm, next Take's services, re-arm | `rerun.rs:578`, `:641`, `:680`, `:684` |
| `RerunPartial` | `rerun_step_widened` stopping after the early gate re-arm | `rerun.rs:649` |
| `retry` | `retry_step_widened` (no gate re-arm, no new services) | `rerun.rs:711`, `:760` |
| `run_terminal` | `advance` (a Run settles when every Step is terminal) | `advance.rs:23` |

## The seeded bugs

Each flag in `Flags` puts back the pre-fix branch, read from the fix's diff:

| Bug (ticket) | Fixed in | Flag puts back |
|---|---|---|
| 1 service starts before release, excluded root | 5440858e | the creator gates only roots whose `when:` is true |
| 2a rerun of an excluded root runs it | 4e8cd19e | no `WhenExcluded` refusal |
| 2b rerun below an excluded Step runs it | 2dde89c7 | no `stays_skipped` in the plan |
| 3 partial rerun leaves the gate pending | 4e8cd19e | only a `Succeeded` gate re-arms, and the early re-arm covers every gate of the plan |
| 4a deadline runs while held | 3be66bdf | the clock runs from the birth while held |
| 4b launched service's deadline restarted | b15f5015 | a release restarts every `Starting` service's clock |
| 5 skipped gate holds services forever | 3be66bdf | `reconcile_services` returns early while any fork gate is not `Succeeded` |
| 6 (extra) fork gate counts as an Environment gate | a14ca619 | an unmarked fork gate counts as one |

## Results

With every flag off, the model passes in every scenario (whole state space,
one thread, breadth-first):

| Scenario | States | Max depth | Time |
|---|---|---|---|
| S1 | 1,124 | 20 | 18 ms |
| S2 | 366 | 24 | 4 ms |
| S3 | 90 | 13 | 0.7 ms |
| S4 | 78 | 10 | 0.6 ms |
| S5 | 948 | 27 | 15 ms |
| S6 | 217 | 15 | 1.9 ms |

One flag at a time, stopping at the first failed property. "States" is the
number of states visited when the violation was reached; the checker is
breadth-first on one thread, so no shorter counterexample exists. The table
shows one row per bug; `cargo run --release` prints every scenario that
finds it.

| Bug | Found? | Scenario | Caught by | States | Time | Trace length |
|---|---|---|---|---|---|---|
| 1 | yes | S1 | P2 (ticket) | 3 | 0.04 ms | 1 |
| 2a | yes | S4 | P1 (ticket) and P5 | 22 | 0.15 ms | 5 |
| 2b | yes | S1 (Rerun of `report`, below `docs`) | P5 | 309 | 3.8 ms | 10 |
| 3 | yes | S6 | P1 (ticket) | 61 | 0.43 ms | 8 |
| 4a | yes | S1 | P6 | 179 | 2.1 ms | 9 |
| 4b | yes | S2 | P7 | 39 | 0.25 ms | 5 |
| 5 | yes | S2 | P4 (ticket) | 5 | 0.03 ms | 2 |
| 6 (extra) | by construction | S3 | P3 (ticket) | 2 | 0.03 ms | 1 |

Two of the counterexamples, as the checker prints them:

```text
bug 3:  Release(fork-run-approval) -> Admit -> Finish(build, ok) -> Admit
        -> RerunPartial(build) -> Finish(test, ok) -> Rerun(test) -> Admit   # test runs, gate Pending
bug 4a: Release(fork-run-approval) -> Admit -> ReconcileServices -> Finish(build, ok)
        -> Rerun(build) -> TimePasses -> TimePasses -> Release(fork-run-approval)
        -> ReconcileServices                                       # db fails at launch
```

Notes on how each bug was found:

- Bug 6 counts for nothing as evidence: its flag sets the classification P3
  reads back, so it is found by construction. It is there to show P3 can
  fail.
- Bug 3: the pre-fix early re-arm put every gate of the plan back to
  `Pending`, an Environment gate included. With an Environment gate between
  the fork gate and the target (S3), that gate holds the target after a
  partial Rerun, and the bug does not show. S6 has no gate in between.
- The ticket's four invariants caught bugs 1, 2a, 3, 5 and 6. Bugs 2b, 4a and
  4b needed P5 to P7, which were written knowing what those bugs do. P5 states
  the rule in the ADR (a Rerun does not evaluate `when:`); P6 and P7 state the
  readiness deadline's contract. A future bug in the same areas would be
  caught by them too, but they were not blind.
- Bug 2b: the shortest trace in S4 reruns `build`, above `docs`, and `docs`
  is re-armed as part of the cascade. The S1 trace reruns `report`, below
  `docs`, the ticket's case. The fix in 2dde89c7 covers both.
- Bug 4b: in a Run as Run creation writes it, every Step is behind the gate,
  so no service launches before a release unless a Rerun stopped partway (S1
  trace: `RerunPartial`, then a second release restarts the clock of a service
  launched in the first Take). S2 reaches it directly through `lint`.
- Bug 5: the hang needs a Step outside the gate (S2's `lint`), which Run
  creation does not write since 5440858e. The trace goes through `Reject`
  (the gate `Failed`), not a `Skipped` gate; the pre-fix code held services
  for any status other than `Succeeded`, so both hang the same way.
- Bugs 2a and 3 are found only in scenarios without services (S4, S6). In S1
  and S5 the switches for G1 and G4 withhold the Reruns that reach them, so
  that the fixed model can pass there. In S6, 2a shows up without a
  `when:`: after a rejected gate is reopened by a partial Rerun and released,
  `build` is `Skipped` with every need `Succeeded`, which `when_excluded`
  reads as excluded.

## Gaps in the current code

The model of the code as it is now failed in four ways. Each was then checked
by reading the code (the files and lines below, and the Run creation code that
marks `when:`-excluded Steps `Skipped`, `crates/scarab-server/src/launch/persist.rs:654`);
none has been reproduced against the engine yet. None is in git-bug, and the
engine tests for Fork Run approval reruns
(`crates/scarab-db-postgres/tests/db/gates/fork_gate_rerun_inmemory.rs`) seed
the Run after its first Take, with no services in the `when:` cases, so they
do not reach these states. To let the fixed model pass, each gap has a switch
in `Gaps` that withholds the human move that reaches it. The switch changes no
scheduler rule. With one switch on, the fixed model fails as follows:

| Gap | Scenario | Caught by | States | Trace length |
|---|---|---|---|---|
| G1 | S1 | P2 | 3,864 | 4 (5 in the trace below) |
| G2 | S4 | P5 | 230 | 6 |
| G3 | S1 | P4 | 1,190 | 9 |
| G4 | S5 | P4 | 5,030 | 9 |

**G1: a Rerun that re-arms no fork gate starts the next Take's services on the
previous Take's release.**

```text
Admit -> Release(fork-run-approval) -> ReconcileServices -> Rerun(report)
  -> ReconcileServices   # db of Take 2 launches; the gate's only release was in Take 1
```

`report` is behind `docs`, which `when:` excluded. The plan keeps both Skipped
and re-arms no gate ("the gate re-arms only in front of a Step that can run",
`rerun.rs:314`). `rerun_step_widened` still births the next Take's services
(`rerun.rs:680`), and `fork_approval_hold` lets them start because the gate is
still `Succeeded` from the first Take (`services.rs:133`). The comment at
`rerun.rs:636` says no service of the new Take launches on the old Take's
release, and the test `a_rerun_re_arms_only_a_fork_run_approval_gate` names
the same rule. The test `g1_relaunches_on_the_previous_takes_release` replays this
trace. The checker's shortest trace (4 actions) is the same Rerun before any
service was born, where the first launch then happens in the second Take. S5
reaches the state through a rejected gate that a partial Rerun reopened.

The Steps behind `docs` are skipped again, so what runs early is the service
alone, on code the gate's approver already released once.

**G2: `when_excluded` reads a Step as excluded only once all its needs have
`Succeeded`, so a Rerun can re-arm and run a `when:`-excluded Step.**

```text
Admit -> Rerun(report) -> Release(fork-run-approval) -> Admit -> Finish(build, ok) -> Admit   # docs runs
```

In S4 (`build` -> `docs`, excluded -> `report`) the Run is still waiting at the
gate when `report` is rerun. `docs` is `Skipped` but `build` has not run, so
`when_excluded(docs)` is false (`rerun.rs:789`), `skipped_by_when` leaves it
out, and `fork_run_approval_rearm` re-arms the path gate -> `build` -> `docs`.
After the release, admission runs `docs`. S1 reaches it after a rejected gate:
the rejected gate is not `Succeeded`, so the excluded root is not recognised
either.

**G3: a Retry after the Run settled waits forever on a torn-down service.**

```text
Release(fork-run-approval) -> Admit -> ReconcileServices -> Finish(build, ok) -> ServiceReady(db)
  -> Admit -> Finish(test, fail) -> ReconcileServices -> Retry(test)   # test Pending, db TornDown
```

A settled Run's services are torn down (`services.rs:308`). A Retry reopens the
Run (`rearm_invalidation_set`, `rerun.rs:822`) but stays in its Take and births
no services (`rerun.rs:711`).
`reconcile_services` does nothing for a `TornDown` row (`services.rs:456`), and
admission holds a Step until its services are `Ready` (`admit.rs:244`). This
does not depend on the fork gate.

**G4: a Rerun that re-arms the gate holds the service of a Step on another
branch that already passed the gate; if the gate is then rejected, that Step
waits forever.**

```text
Release(fork-run-approval) -> ReconcileServices -> ServiceReady(db) -> Admit
  -> Finish(build, ok) -> Finish(lint, ok) -> Rerun(lint) -> Reject(fork-run-approval) -> Admit   # test hangs
```

`test` needs only `build`, which `Succeeded` in the first Take. The Rerun of
`lint` re-arms the gate and births the next Take's `db`. `fork_approval_hold`
decides "may run" from gate statuses alone (`services.rs:133`), so it holds
`db` for `test`. After the rejection `test` is not behind a dead need, so
admission neither runs nor skips it.

## Effort

About 1,060 lines of Rust that are not comments or blank lines: 760 for the
model, 220 for the scenarios, the checker wrapper and the tests, 80 for the
report. Reading the
code and the fix diffs took longer than writing the model. Most of the
modelling time went into the gap switches, after the first run of the fixed
model failed.

One Stateright detail cost time: its discovery map keeps the latest violating
state it checked, which after a breadth-first pass is often a deeper one. The
wrapper records the first violation per property through a `CheckerVisitor`
instead (`FirstViolation` in `src/lib.rs`).

## Verdict

Worth keeping and extending.

- It found every seeded bug, each within 400 states and 5 ms, with
  counterexamples of 1 to 10 actions that read as a reproduction script.
- The model still resembles the scheduler: its functions carry the
  scheduler's names and each maps to a function and line above. The flags
  port the pre-fix branches from each fix's diff, at the level of detail the
  model keeps.
- It found four gaps in the current code that are not in git-bug or the
  engine's tests. They need a test against the engine before anyone fixes
  them, but each trace matched the code when read.

The limits:

- Nothing ties the model to the Rust. When the scheduler changes, the mapping
  table goes stale and the model with it. Sharing types would mean building
  the engine, which this experiment avoided.
- Three of the seven properties were written with the bugs in view, and bug
  6 is found by construction.
- The fixed model passes only with the four gap switches off and P4's
  exemption for a partial Rerun. The reachability checks show the states
  around them are still explored.
- The gap switches restrict which human moves the checker tries. Turning one
  off hides some interleavings from the seeded-bug checks too (bugs 2a and 3
  are found only in scenarios without services).

Next, if this is kept: reproduce G1 to G4 as engine tests, decide whether the
model runs in CI, and, per the ticket, try the same approach on lease and term
fencing (ADR-0077).
