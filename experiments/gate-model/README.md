# gate-model

> Predates ADR 0093: the engine now keeps every `when:`-skipped Step skipped in every Run (not only behind a Fork Run approval gate) and refuses a Rerun of a Step behind one; the model still has the earlier rule.

An experiment for git-bug ticket `6460a7d`: a [Stateright](https://github.com/stateright/stateright)
model of the scheduler's gate and rerun state machine, judged by whether the
model checker finds the five bugs reviewers found by reading the code on
2026-11-28.

It found all five (seven failure modes, counting the ticket's two-part bugs 2
and 4) in under 5 ms each, with counterexamples of 1 to 10 actions. The
model of the code as it was then also found four gaps that were not in
git-bug or covered by the engine's tests (G1 to G4 below). They were filed as
04ff087, 21006b9, ee1ac2c and 9f602b4, reproduced as engine tests and fixed
on 2026-12-01. Each is now a seeded-bug flag like the five, and the fixed
model passes with every flag off and no exemption. A review of those fixes
found two more (G5, G6), which the model did not find until it was given a
property for each; they are fixed and seeded the same way. A recheck of the
G5 fix found a seventh (G7), which the model reached once given the
`RerunStale` action. The verdict is at the end.

On 2026-12-02 the model was given a Run status and a two-step settle
(`SettleRead`, `SettleCommit`), and its Rerun became one commit, as the
scheduler's did for 05a9dc5 and 9e01721. The Rerun of several commits and
the settle without the intervention count are seeded flags G8 and G9, each
found through a property added for it (P10, P11). See "G8 and G9" below.

## Run it

```sh
cd experiments/gate-model
cargo run --release              # the result tables below
cargo run --release -- --traces  # plus every counterexample
cargo test --release             # fixed model passes; each seeded bug is found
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

**State.** The Run's own status (settled or not), its intervention count
(`runs.rearm_seq`) and a settle that has read it and not yet committed. Per
Step: its status (`Pending`, `Running`, `Succeeded`, `Failed`,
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
| `Rerun(step)` | human | `rerun_step_widened`: one commit, which reopens a settled Run and adds one to its intervention count |
| `RerunPartial(step)` | human + crash | G9's flag only: a Rerun that stops after re-arming the gate |
| `RerunRest` | the same Rerun | G9's flag only: the later commit that re-arms the rest of the plan |
| `SettleRead` | scheduler | `advance` reads the Run: every Step terminal, and the intervention count |
| `SettleCommit` | scheduler | `advance` commits the verdict against the count it read, and marks the services torn down |
| `RerunStale(step)` | human, twice | a Rerun that read a fork gate `Pending` and commits after a pass skipped it as no longer needed: it names the gate and writes nothing for it |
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
| S7 creator | `build`, `test` (build, uses `db`), `lint` (root, uses `db`, may fail) | `db` |

S2 is the IR of the engine's own test
`a_service_used_outside_the_fork_gate_starts_at_run_start`: `lint` has no gate
upstream. Run creation never writes that IR. Another release or a hand-written
IR can, and `fork_approval_hold` documents what it does with one.

**Properties** (all `always`). P1 to P4 are the ticket's. P5 to P7 were added
for the seeded bugs, P8 and P9 for the review of the G1 to G4 fixes.

| Property | Meaning |
|---|---|
| P1 | A Step behind the fork gate starts only after a release of that gate in the Take the Step was armed in |
| P2 | A shared service launches only after a release of the fork gate in the Take it was born for. A service some Step outside every gate uses is exempt |
| P3 | A fork gate is released only by the plain rule, and an Environment gate only by the Environment's rules |
| P4 | A Run that is not settled can always move without a human Rerun or Retry |
| P5 | A `when:`-excluded Step never runs |
| P6 | A service fails its readiness deadline only after it could have been starting for longer than the deadline |
| P7 | A launched service does not stay `Starting` past its deadline |
| P8 | No Step is Skipped only because a gate was Skipped as no longer needed: nobody refused that gate |
| P9 | A Run that is not settled, in which the scheduler has nothing to do and only a gate's approver can move it, meets the suspend predicate (`only_waits_outstanding`) |
| P10 | No settled Run holds a Step a Rerun re-armed |
| P11 | After a fork gate's re-arm and a services pass, no service of an earlier Take is live |

Until the G1 to G4 fixes, P4 exempted a Run whose latest Rerun stopped
partway. The fixed model passes without that exemption.

**Reachability.** A pass could be a pass over a space with the interesting
states cut out. Five `sometimes` properties check that they are reached with
every flag off:

| Property | Reached in |
|---|---|
| R1 a Step runs in a later Take after a new release | every scenario |
| R2 a Retry runs a Step again | S1, S2, S5, S6, S7 |
| R3 a service fails its readiness deadline | S1, S2, S5, S7 (the scenarios with services) |
| R4 a gate is skipped as unneeded | none since the one-commit Rerun; S1, S2, S5, S6, S7 with G9's flag |
| R5 a gate skipped as unneeded goes back to Pending | as R4 |

S3 and S4 have no Step that can fail, so R2, R4 and R5 cannot happen there.
A fork gate skipped as unneeded needs the gate re-armed while what is behind
it is not, which only a pass between a Rerun's commits saw: with the Rerun
one commit, R4 and R5 are reached only with G9's flag.

P1 and P2 read the ticket's "before a release" per Take, as the scheduler's
own comments do ("A release covers the Take it was given in, not the next
one", `rerun.rs`). A per-Run reading would not catch bug 3.

## What it leaves out

- Workspace snapshots, input signatures and skip-if-unchanged: a re-armed Step
  always runs again. The Rerun plan's widening for expired snapshots is gone.
- Leases, terms, replicas and crash recovery (ADR-0077), except the one crash
  modelled as `RerunPartial` (G9's flag). A Rerun that fails or stops before
  its commit writes nothing, so the fixed model has no crash to model.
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
- `Admit` and a Rerun are each one move. In the scheduler a pass reads the
  Steps more than once, so a Rerun's commit can land between a pass's
  `settle_unneeded_gates` and its admission. The model cannot reach that
  order; the engine test
  `a_step_re_armed_behind_a_gate_skipped_as_unneeded_waits_for_it` builds
  it. The settle is two moves, so a Rerun can land between its read and its
  commit.
- Retries, cancels, budget failures and dead-letters as Run endings: the
  only ending is the settle. The scheduler guards each the same way.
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
| `RerunStale` | a second `rerun_step_widened` whose snapshot saw the gate `Pending` with no wait: `rearm_invalidation_set` writes nothing for it | `rerun.rs` |
| `retry` | `retry_step_widened` (no gate re-arm, no new services) | `rerun.rs:711`, `:760` |
| `run_terminal` | the Run's own status is terminal | `advance.rs` |
| `SettleRead`, `SettleCommit` | `advance`: `run_guard` first, then the Steps; `settle_run` commits against the guard (`commit_run_transition`, which marks the services torn down) | `advance.rs` |
| `rerun` (one commit), `rearm_seq` | `Intervention::plan_rerun`, `RunStore::commit_intervention`, `runs.rearm_seq` (migration 0118) | `rerun.rs`, `ports.rs` |
| P11's services pass | the earlier-Take teardown in `reconcile_services_as_leader` | `services.rs` |

Added with the G1 to G4 fixes (by function name, on `batch/2026-12-01`):

| Model | Scheduler | Where |
|---|---|---|
| `admit`: a Step behind a fork gate waits for it, Skipped once it failed | `fork_gates_upstream`, read by `admit_as_leader` and `fork_approval_hold` | `gates.rs`, `admit.rs`, `services.rs` |
| `rerun`: a new generation of services only with a gate re-armed or a user outside every gate | `serves_outside_fork_gates` in `rerun_step_widened` | `rerun.rs` |
| `retry_allowed`: refused when a re-armed Step uses a torn-down service | `uses_torn_down_service`, `RerunError::ServicesTornDown` | `rerun.rs`, `mod.rs` |
| `when_excluded`: the `when:` skips of Run creation | `when_excluded` over the event log; `plan_rerun_over` applies it for a Rerun and a Retry | `rerun.rs` |

Added with the review of those fixes:

| Model | Scheduler | Where |
|---|---|---|
| `held_by`: a gate's dependents and, for a fork gate, every Step it is upstream of | `GateHolds::held_by`, read by `settle_unneeded_gates` | `gates.rs` |
| `admit`: a gate skipped as unneeded is not refused; what is behind it waits | `GateHolds::need_refused`, `GateHolds::fork_hold` | `gates.rs`, `admit.rs` |
| `admit`: a Step whose service was torn down fails | the unbound-dependency branch of `admit_as_leader` | `admit.rs` |
| `only_waits_outstanding` | `GateHolds::only_waits_outstanding` | `gates.rs` |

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
| G1 rerun re-arming no gate births services (04ff087) | 270eb82e | a Rerun births the next Take's services whatever its plan |
| G2 `when:` exclusion read from statuses (21006b9) | 442cbce9 | `when_excluded` needs every need `Succeeded`, and a Retry applies no `when:` rule |
| G3 retry waits on a torn-down service (ee1ac2c) | c0235ee6, f55fec95 | a Retry is accepted whatever services it needs, and admission holds a Step whose service was torn down |
| G4 admission ignores an upstream gate (9f602b4) | 270eb82e | admission reads only a Step's direct `needs`; the service hold alone holds it |
| G5 unneeded gate skips a Step behind it (9f602b4) | f55fec95 | `settle_unneeded_gates` reads a gate's direct dependents only, and admission Skips a Step behind a gate skipped as unneeded |
| G6 suspend check ignores an upstream gate (438c98c) | f55fec95 | `only_waits_outstanding` reads only a Step's direct `needs` |
| G7 a stale Rerun naming an unneeded gate refuses it (9f602b4) | 93bf7652 | `skipped_as_unneeded` ends the skip at a `RunRerunRequested` that names the gate |
| G8 a settle lands over a Rerun it did not read (05a9dc5) | this change | the settle commits without checking the intervention count |
| G9 a Rerun is several commits (05a9dc5, 9e01721) | this change | the gate re-arm, the birth and the reopen are separate commits from the rest of the re-arm, the Rerun can stop after the gate's, and it adds nothing to the count |

## Results

With every flag off, the model passes in every scenario (whole state space,
one thread, breadth-first; `cargo run --release` on 2026-12-02):

| Scenario | States | Max depth | Time |
|---|---|---|---|
| S1 | 3,240 | 23 | 70 ms |
| S2 | 7,043 | 25 | 58 ms |
| S3 | 132 | 14 | 0.7 ms |
| S4 | 205 | 14 | 1.3 ms |
| S5 | 5,728 | 28 | 68 ms |
| S6 | 203 | 17 | 1.3 ms |
| S7 | 6,368 | 26 | 72 ms |

S1, S6 and S7 shrank with the one-commit Rerun: the states a pass reached
between a Rerun's commits are gone. S2, S3 and S5 grew with the two-step
settle.

One flag at a time, stopping at the first failed property. "States" is the
number of states visited when the violation was reached; the checker is
breadth-first on one thread, so no shorter counterexample exists. The table
shows one row per bug; `cargo run --release` prints every scenario that
finds it.

| Bug | Found? | Scenario | Caught by | States | Time | Trace length |
|---|---|---|---|---|---|---|
| 1 | yes | S1 | P2 (ticket) | 3 | 0.03 ms | 1 |
| 2a | yes | S4 | P1 (ticket) and P5 | 48 | 0.3 ms | 5 |
| 2b | yes | S4 | P5 | 31 | 0.2 ms | 6 |
| 3 | no, since the G5 fix | | | | | |
| 4a | yes | S5 | P6 | 239 | 1.7 ms | 9 |
| 4b | yes | S2 | P7 | 39 | 0.2 ms | 5 |
| 5 | yes | S2 | P9, then P4 (ticket) | 1 | 0.02 ms | 0 |
| 6 (extra) | by construction | S3 | P3 (ticket) | 2 | 0.02 ms | 1 |
| G1 | yes | S1 | P2 (ticket) | 28 | 0.2 ms | 4 |
| G2 | yes | S4 | P5 | 38 | 0.2 ms | 6 |
| G3 | yes | S7 | P4 (ticket) | 571 | 4.6 ms | 11 |
| G4 | yes | S5 | P4 (ticket) | 207 | 1.5 ms | 9 |
| G5 | no, since the one-commit Rerun; yes with G9's flag (P8) | | | | | |
| G6 | yes | S5 | P9 | 95 | 0.7 ms | 7 |
| G7 | no, since the one-commit Rerun; yes with G9's flag (P8) | | | | | |
| G8 | yes | S6 | P10 | 22 | 0.1 ms | 5 |
| G9 | yes | S5 | P10, and P11 | 66 | 0.4 ms | 5 |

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
  partial Rerun, and the bug does not show. Since the G4 fix, admission also
  holds a Step behind a waiting fork gate, so the bug no longer breaks P1: a
  test runs while the gate waits. Until the G5 fix it was found through P4:
  after a partial Rerun, the gate was skipped as unneeded and, with only a
  `Succeeded` gate re-armed, a Rerun of `test` left it Skipped and `test`
  waiting behind it. Since the G5 fix a Step behind a gate skipped as
  unneeded puts the gate back to `Pending`, so its flag alone breaks no
  property. `each_seeded_bug_is_found` checks that it stays that way.
- Bug 5 now fails P9 in its initial state too: `lint`, outside the gate, is
  held for a service the flag holds, while only the gate's approver can
  act.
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
- Before the gap fixes, bugs 2a and 3 were found only in scenarios without
  services (S4, S6), because the gap switches withheld the Reruns that reach
  them in S1 and S5. With the switches gone, 2a is found in S1 and S4 and 3
  in S1 and S5. 2a no longer shows in S6: there it came from `when_excluded`
  reading a Step skipped for a rejected gate as excluded, which the G2 fix
  removed.

## Gaps G1 to G4, now fixed

The model of the code as it was on 2026-12-01 failed in four ways. Each was
checked by reading the code, filed in git-bug, reproduced by an engine test
in `crates/scarab-db-postgres/tests/db/gates/fork_gate_rerun_inmemory.rs`
(each failed before its fix) and fixed. Until then each gap had a switch that
withheld the human move reaching it; each switch is now a flag in `Flags`
that puts back the pre-fix code, and the table above shows each one found.

**G1 (04ff087): a Rerun that re-armed no fork gate started the next Take's
services on the previous Take's release.**

```text
Admit -> Release(fork-run-approval) -> Rerun(report) -> ReconcileServices
  # db of Take 2 launches; the gate's only release was in Take 1
```

`report` is behind `docs`, which `when:` excluded, so the plan re-arms no
gate, yet `rerun_step_widened` birthed the next Take's services and
`fork_approval_hold` let them start on the old release. Fix: in a Run with a
fork gate, a Rerun births the next generation only when its plan re-arms a
fork gate or has a Step outside every gate that uses a service. A plan that
re-arms no gate runs nothing behind it, so the Steps still using the current
generation are the previous Take's, and they keep it. Test:
`a_rerun_that_re_arms_no_gate_starts_no_service`; the model test
`g1_relaunches_on_the_previous_takes_release` replays the trace with a
service already launched in the first Take.

**G2 (21006b9): a Rerun or Retry ran a `when:`-excluded Step when its needs
had not Succeeded.**

```text
Admit -> Rerun(report) -> Release(fork-run-approval) -> Admit -> Finish(build, ok) -> Admit   # docs runs
```

`when_excluded` read a Step as excluded only once all its needs had
`Succeeded`, and a Retry applied no `when:` rule. Fix: the Steps Run
creation skipped for `when:` are read from the event log (their skip comes
before the Run's first `RunTransitioned`), and `plan_rerun_over` leaves them
and the Steps behind them Skipped for a Rerun and a Retry. Test:
`a_rerun_or_retry_of_a_failed_need_leaves_a_when_skipped_step_skipped`.

**G3 (ee1ac2c): a Retry after the Run settled waited forever on a torn-down
service.**

```text
Release(fork-run-approval) -> Admit -> ReconcileServices -> Finish(build, ok) -> ServiceReady(db)
  -> Admit -> Finish(test, fail) -> ReconcileServices -> Retry(test)   # test Pending, db TornDown
```

A Retry stays in its Take and births no services. Fix: a Retry whose re-armed
Steps use a service the Run tore down is refused (409,
`RerunError::ServicesTornDown`); a Rerun starts a new Take with new
services. Tests: `a_retry_after_the_run_settled_never_waits_on_a_torn_down_service`,
`a_retry_after_the_run_settled_runs_when_no_step_uses_a_torn_down_service`.

**G4 (9f602b4): after a Rerun that re-armed the gate and a reject, a Step on
another branch waited forever.**

```text
Release(fork-run-approval) -> Admit -> Finish(build, ok) -> RerunPartial(build)
  -> Reject(fork-run-approval)   # S1: test's needs met, db held, never run or skipped
```

Admission read only a Step's direct `needs`; the service hold read the gates
upstream. Fix: one rule for both (`fork_gates_upstream`): behind a fork gate
a Step starts only while every such gate upstream of it has Succeeded, and is
Skipped once one ended otherwise. Test:
`a_rerun_that_re_arms_the_gate_then_a_reject_stops_the_other_branch`.

## G5 and G6, found in review of those fixes

Two reviewers read the G1 to G4 fixes on 2026-12-01 and found two more
gaps. Each is a flag, found by a property added for it (P8, P9), and fixed
in f55fec95. Scenario S7 is the reviewers' case: one branch fails, the
other waits for a service.

**G5 (9f602b4): a pass between a Rerun's writes skipped a Step behind the
re-armed gate.**

```text
Release(fork-run-approval) -> ReconcileServices -> ServiceReady(db) -> Admit
  -> Finish(build, ok) -> RerunPartial(build) -> Finish(lint, fail) -> Admit   # S7: test Skipped
```

A Rerun re-arms the fork gate in its own commit before the rest, and the
store has no transaction across those writes. A pass in between saw every
dependent of the gate terminal and a failure in the Run, skipped the gate as
no longer needed, and admission skipped `test`, on the other branch, for it.
After the Rerun the gate went back to `Pending`, `test` stayed Skipped, and
the Run could end green without it. Re-arming the rest before the gate
would start fork code on the old release, so the gate stays first, and
each state in between is made safe: a gate is needed while any Step it holds
can still run (a fork gate holds every Step it is upstream of), and a Step
behind a gate skipped as unneeded waits instead of being Skipped. Tests:
`a_pass_inside_a_rerun_never_skips_a_step_behind_the_re_armed_gate`,
`a_step_re_armed_behind_a_gate_skipped_as_unneeded_waits_for_it`.

**G6 (438c98c): a Step held only by a re-armed fork gate kept the Run
Running.**

```text
Release(fork-run-approval) -> Admit -> Finish(build, ok) -> RerunPartial(build)
  # S6: test Pending behind the waiting gate; the Run does not suspend
```

The suspend check read only a Step's direct `needs`, so a Step whose needs
had Succeeded but whose fork gate upstream waited again kept the Run
Running, and a `budget:` billed the wait. Fix: the suspend check reads the
same hold as admission (`GateHolds`). Test:
`a_step_behind_a_re_armed_fork_gate_lets_the_run_suspend`.

## G7, found in a recheck of the G5 fix

**G7 (9f602b4): a Rerun that named a gate skipped as unneeded, without
re-arming it, made the gate read as refused.**

```text
Release(fork-run-approval) -> Admit -> Finish(build, ok) -> Admit -> RerunPartial(build)
  -> Finish(test, fail) -> Admit -> RerunStale(build) -> Admit   # S6: build and test Skipped
```

Two Reruns at once (a double click, or two people): the first re-arms the
fork gate, the second reads the Steps then and sees the gate `Pending` with
no wait open, so it writes nothing for the gate. A pass skips the gate as
no longer needed before the second Rerun journals its request.
`skipped_as_unneeded` ended the skip at any `RunRerunRequested` that named
the gate, so the gate then read as refused: admission Skipped the target
behind it, and the Run could end green without it. Every Rerun and Retry
that re-arms a gate journals its transition to `Pending`, so the fix drops
that arm. Test:
`a_rerun_that_names_a_gate_skipped_as_unneeded_never_skips_its_target`.

## G8 and G9: a Rerun is one commit (05a9dc5, 9e01721)

**G9 (05a9dc5, 9e01721): a Rerun was several commits.** With its flag the
model puts back the old order: the Take boundary, the fork gate's re-arm,
the next Take's services and the reopen, then the rest of the re-arm in a
later commit, with nothing added to the intervention count.

```text
Reject(fork-run-approval) -> Admit -> SettleRead -> Rerun(test) -> SettleCommit
  # S6: the Run settled, `test` Pending, nothing to pick it up (P10)
Release(fork-run-approval) -> Admit -> ReconcileServices -> Finish(build, ok)
  -> RerunPartial(build) -> ReconcileServices
  # S1: the gate waits again, take 1 of `db` still live (P11)
```

**G8 (05a9dc5): the settle committed without checking the count.** Even
with the one-commit Rerun, a settle that read the Run before the Rerun
landed after it.

```text
Reject(fork-run-approval) -> Admit -> SettleRead -> Rerun(test) -> SettleCommit   # S6 (P10)
```

Fix: a Rerun, a Retry and a cancel are each one store commit, which adds
one to `runs.rearm_seq`, and every writer that ends a Run reads the guard
before its decision reads and commits only while the count is the one it
read. Tests: `crates/scarab-db-postgres/tests/db/gates/rerun_one_commit_inmemory.rs`
and `crates/scarab-db-postgres/tests/db/scheduler/rerun_one_commit_pg.rs`.

The fixed model also shows what the one commit removed: G5 and G7 are no
longer reachable, because each needs a fork gate re-armed while what is
behind it is not. `g5_and_g7_show_with_a_rerun_of_several_commits` checks
that P8 still finds each with G9's flag, and that G9's flag alone does not
break P8.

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

- It found every seeded bug but bug 3, each within 400 states and 5 ms,
  with counterexamples of 0 to 10 actions that read as a reproduction
  script. Bug 3's flag alone breaks no property since the G5 fix removed
  the skip its hang went through.
- The model still resembles the scheduler: its functions carry the
  scheduler's names and each maps to a function and line above. The flags
  port the pre-fix branches from each fix's diff, at the level of detail the
  model keeps.
- It found four gaps that were not in git-bug or the engine's tests. Each
  trace matched the code when read, each was reproduced by an engine test,
  and each is fixed.
- It did not find G5 or G6. Reviewers reading the code did; the model
  found each only once given a property for it (P8, P9).

The limits:

- Nothing ties the model to the Rust. When the scheduler changes, the mapping
  table goes stale and the model with it. Sharing types would mean building
  the engine, which this experiment avoided.
- Five of the nine properties (P5 to P9) were written with the bugs in view,
  and bug 6 is found by construction.
- `Admit` and a Rerun are each one move. `RerunStale` is offered whenever
  a fork gate of the plan is skipped as unneeded, a superset of the states
  a stale snapshot reaches; since the one-commit Rerun such a Rerun's commit
  misses its precondition and it plans again, and the fixed model never
  reaches a gate skipped as unneeded.

Next, if this is kept: decide whether the model runs in CI, and, per the
ticket, try the same approach on lease and term fencing (ADR-0077).
