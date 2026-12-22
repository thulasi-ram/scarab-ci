# Handoff: ADR 0095 §1 (matrix needs read as lists) and git-bug 92fb685 (suspend), for 0.24.0

Written 2026-12-19, when origin/main was at `f4ba06d4d` (tag `v0.23.3`). **Nothing is built**: no worktree, branch or subagent exists for this work.

## State: waiting on the owner

The owner was given a plan and three picks (below) and has **not** answered. An ambiguous reply is not approval: get an explicit go before building.

## Task 1: ADR 0095 §1

Read `docs/adr/0095-a-matrix-need-reads-as-a-list-and-approve-when-reads-only-succeeded-steps.md` §1 and §6. §2–§5 and §7 shipped in v0.23.0 (PR #315).

The owner's decision, in their words: **"list plus leg-id keys, same as libraries, same for run.steps"**.

- `outputs.<matrix id>` is a list `[{matrix, results, status}]` in expansion order, in **every** Pipeline-file template and condition (`env`, `command`, `approve_when`, `skip_when`, …), the shape libraries use (ADR 0085 §3).
- `outputs['<leg id>']` stays readable: that leg's Results map.
- `run.steps.<matrix id>` is a list of `{matrix, status}`; `run.steps['<leg id>'].status` stays readable.
- A field read on the list (`outputs.plan.changes`) is a compile error whose hint shows the `.map(...)` form, as `skip_when` does today.
- Stored Runs keep the reading they were compiled with, so this needs IR version 7.

**Removing `skip_scope` is not an owner decision.** `StepSpec.skip_scope` (`crates/scarab-pipeline/src/step.rs`) is a second scope, added in #314 so that only `skip_when` sees the list. Once the Step's main scope holds the list, it is redundant. Delete it (users see no change), but don't present that as the owner's choice.

### Where the code is (verify the lines; they were taken at `e2744072a`)

- `crates/scarab-pipeline/src/render/mod.rs`:
  - `bind_inputs`: its `None`-scope branch builds `outputs` keyed by leg id, from `scarab-engine/src/render.rs` `needs_results`, so `outputs.plan` is absent. The scoped branch builds `OutputSource::Instances` lists.
  - `run_value` builds `run.steps`.
- `crates/scarab-pipeline/src/compile/mod.rs`:
  - `skip_when_instances` writes `skip_scope`;
  - `instances_view` gives library scopes their lists.
  - §1 probably writes an `Instances` view into the Step's own `scope` for every Pipeline-file Step that needs a matrix Step, then deletes `skip_when_instances` and `skip_scope`.
- `crates/scarab-pipeline/src/render/condition.rs`:
  - `skip_when_scope`;
  - the `approve_when`/`skip_when` evaluation: rule B, the older-IR reading, the empty-list guard `empty_list_read`.
- Validation:
  - `validate/checks.rs`: declared Results, loop reads, the field-on-list error;
  - `validate/condition_reads.rs`;
  - `validate/status_reads.rs`: today it refuses `run.steps.<matrix id>` as "is a matrix Step".
- `crates/scarab-pipeline/src/cel.rs`:
  - `loop_reads` and `list_uses` (the allowed list forms in `approve_when`);
  - `render` (~1064) turns a non-string value into JSON text;
  - `check_condition`, added by PR #319.
- `scope::condition_exprs` (`scope.rs`) follows `with:` bindings into callers.
- `crates/scarab-pipeline/src/ir.rs`: `IR_VERSION_MAX` is 6 today. The engine's `known_ir_version` makes an older server wait.
- Docs:
  - `ui/scarab-docs-ui/src/content/docs/usage/pipeline-syntax.mdx`: the matrix, `approve_when` and `skip_when` sections, and "Reading a step's status";
  - `usage/libraries.mdx`;
  - `CHANGELOG.md` under a fresh `[Unreleased]` (0.23.2 and 0.23.3 are already released).

### Rules from 0.23.0 that §1 must keep (all on main, with tests)

- **Rule B:** `approve_when` approves only when every Step whose `outputs` it reads succeeded, including reads through a caller's `with:`.
- **Declared Results:** `approve_when` reads only Results a Step declares in `results:`, including invoke-exposed outputs, whose backing Step must declare them.
- **Allowed list forms in `approve_when`:**
  - on the list: `size(list)`, and `all`/`exists`/`exists_one`/`filter`/`map` over the list or over a `filter` of it;
  - on an entry: `.status`, `.matrix.<dim>`, `.results.<declared>`.
- **Loop reads** of Results and dimensions are checked against declarations.
- **No-leg needs:** a need on a matrix Step with no legs, or on an invoke that inlines no Step, is a compile error. An empty list never approves or skips.
- **Older Runs:** Runs stored below IR 6 keep the no-value reading.
- **A rejection holds** for the rest of the Run (engine; unaffected by §1).

### Picks proposed for the §1 open points (unconfirmed)

1. **`run.steps.<matrix id>` lists in `approve_when`:** the same allowed list forms as `outputs` lists (on an entry, `.status` and `.matrix.<dim>`), so `run.steps.plan[0].status` is refused. No rule B, which by design does not cover status reads.
   - Why: an index read quietly misses a leg someone adds later.
   - Not a safety issue: `run.steps` reaches only upstream Steps, and every upstream matrix Step is some Step's need, so §2 already rules out an empty list.
   - Still extend `empty_list_read` to `run.steps` as defence in depth.
2. **A whole list in a text template** (`env: X: ${{ outputs.plan }}`): render it as JSON text, as libraries already do. Document it. The alternative (refuse at compile) loses the `jq` use.
3. **The Run page:** `conditionReads` (`ui/scarab-web-ui/src/gates.ts`) prints `path = JSON.stringify(v)` on one line. Wrap long values in `RunGateBar`.
   - This already happens for `skip_when` and libraries.
   - Recorded data and the `gate.resolve` Policy input stay unchanged.

These need tests, not decisions:
- a condition mixing `outputs.plan.all(...)` with `outputs['plan[phase=base]']`. The `skip_scope` from #314 started from `Scope::run()` and added only the list, so the leg-id keys must now sit next to the list.

### Behaviour changes for the CHANGELOG

- `outputs.<matrix>.<field>` in `env`, `command` or `approve_when` becomes a compile error. Today it compiles and never has a value.
- `approve_when: outputs.plan.all(...)` in a Pipeline file waits on every Run today; after §1 it can approve.
- A condition's recorded values can hold a whole list: in the Run journal, on the Run page, and in the `gate.resolve` Policy input.
- Every replica must be upgraded before Pipelines compile at IR 7.

## Task 2: git-bug 92fb685, a Run with a waiting gate and a rejected gate stays Suspended

See `git bug bug show 92fb685`. The ticket states the expected outcome: `deploy` is Skipped, gate `a` is settled as no longer needed, and the Run ends Failed. No owner decision is needed.

- **Cause:** `GateHolds::only_waits_outstanding` (`crates/scarab-engine/src/scheduler/gates.rs`, ~692) counts `deploy` as held behind waiting gate `a` via `behind_waiting_gate`. It never checks that `deploy`'s other need `b` was refused. So the Suspended branch in `admit.rs` (~142) returns early on every pass.
  - The function's own doc comment already says a Pending Step that a dead upstream will Skip keeps the Run Running.
- **Fix:** in that loop, a Step with `self.need_refused(s)` counts as outstanding work (`return false`).
- **Trap:** `only_gate_waits` (gates.rs ~531) builds `GateHolds` **without** `reading_unneeded`. A gate Skipped as no longer needed would read as refused, and the Run would reopen and suspend again on every pass, writing events each time. Read the unneeded marks there too.
- **Tests (engine):**
  - `deploy` needs [`a` waiting, `b` rejected]: `deploy` Skipped, `a` Skipped as no longer needed, Run Failed;
  - a Run Suspended next to a gate Skipped as no longer needed does not switch back and forth.

## Proposed plan (unconfirmed)

- **Setup:** one worktree `.workspaces/matrix-lists` from current origin/main, one branch.
  - Commit 1: the suspend fix. Then: §1.
- **Build:** one Opus implementer subagent; stay a thin orchestrator.
- **Review:** an Opus review, then a Fable red team. Fix every Fable finding, low ones included, and re-check the fixes with Fable.
- **Gates:** targeted tests only, never the full workspace suite; `just --justfile "$PWD/Justfile" check all`; `just check slop`.
- **Commits:** commit often with `git commit --no-verify <paths>`.
- **Merge:** one PR labelled `ci:full`; merge once `just pr <n>` is green (authorized).
- **Release:** 0.24.0 needs the owner's go.

## Coordination

- **PR #319** (`fix/when-inputs`, by the session "scr2", merged as `c32974a`, released v0.23.2) touched `cel.rs` (`check_condition`), `validate/mod.rs`, `validate/approve_when.rs` and `when.rs`.
  - **A `${{` inside any `when:`, `approve_when` or `skip_when` is now a compile error**, so §1 tests and docs examples must use bare CEL there.
- Only one worktree compiles at a time. scr2 or another session may be active: check `ListAgents` and message it before compiling.

## Known follow-ups (not part of this work)

- **`scarab-ci/image`:** the build library's `push` Step should declare `results: [push]`, so an `approve_when` can read it.
- **e2e:** the Cloudflare quick-tunnel DNS took 13–20 minutes on 2026-12-17, but `deploy/kind/forgejo.sh` probes for only 3 minutes. Raising the probe time is undecided.

## Suggested skills

- `grill-with-docs`, or plain prose questions: to settle the three picks. Use prose, not option menus; give the stakes, options and a pick, with concrete examples.
- `afk`: if the owner hands the build off to run unattended.
- `bro`: if the owner asks for plain-language explanations.
- `code-review`: optional extra pass on the diff before the PR.
