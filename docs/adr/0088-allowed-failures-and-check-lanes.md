# 0088. Allowed failures and Check lanes

- **Status:** Accepted
- **Date:** 2026-12-03
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0007](0007-data-passing-model.md) (workspace snapshots on DAG edges),
  [0020](0020-retry-and-failure.md) and [0047](0047-retry-classification-and-attempt-model.md)
  (failure classes, retry), [0033](0033-transitive-skip.md) (a Skipped step is not a failure),
  [0041](0041-named-results-and-interpolation.md) (launch-time `${{ }}`),
  [0075](0075-policy-engine.md) (`step.admit`), [0076](0076-libraries-and-plugins-through-invoke.md) (template scopes)
- **Tickets:** git-bug c8d3b38 (allow_failure), 1656775 (Check lanes)

## Context

Users ask for a step whose failure does not fail the pipeline: a lint that is
being cleaned up, a flaky suite, a Slack notify. Before this ADR, any `Failed`
or `Cancelled` step failed the Run, and every step that needed it was Skipped.
The workaround was `cmd || true`, which turns the failure into a success and
hides it.

We generated about thirty designs, ran three against the code, and had them
attacked by a reviewer before deciding (session of 2026-12-03).

## Decision

**A Step may allow its own failure.**

```yaml
- id: lint
  allow_failure:
    exit_codes: [1]        # or `any`: 1 to 127
```

An **Allowed failure** (CONTEXT.md) is a Step that failed with an exit code its
author listed. It stays `Failed` on record and in every view, with a mark that
says the failure was allowed. The Run's status ignores it: a Run whose only
failures are allowed settles `Succeeded`.

1. **Only the step's own verdict can be allowed.** The engine decides after the
   `retry:` budget is spent, and only for failure class `Step` with an exit code
   in the list. `exit_codes` is required. `any` means 1 to 127. A code of 128
   or more is a compile error, because those are signal deaths (a SIGKILL from
   a node is 137, a segfault 139): a scanner that crashed must not look like a
   scanner that reported findings. A timeout, an infra, config or
   missing-input failure, a cancellation, a Gate and a policy refusal always
   fail the Run.
2. **The steps after it run, and the allowed failure is a no-op for the
   workspace.** They receive the Workspace Snapshots it was given, in its
   place in their input order, never anything it wrote. It publishes no
   Results, so `${{ outputs.<it>.<name> }}` fails the reading step fast, as a
   Config failure. A step that needed the allowed failure's data fails loudly
   instead of running on nothing.
3. **A step can read an upstream step's status** with
   `${{ run.steps.<id>.status }}`, which renders `succeeded` or `failed`. Only
   steps upstream of the reader (through `needs`) are readable, because only
   they are settled when the reader launches; reading any other step is a
   compile error. A library step reads only its own library's steps, as with
   `outputs`. It is a template value, not a `when:` condition: step guards are
   still decided when the Run is created.
4. **Matrix legs.** `allow_failure.when` is a CEL predicate over the matrix
   dimensions, decided when the matrix expands, as `exclude:` is. Without a
   matrix it is refused.
5. **Where it is refused.** On a Gate (it has no exit code, and a failed Gate
   fails the Run) and on a `deploy: true` step (a failed deploy must not post
   green). It is allowed on steps that use Environment authority, since the
   most common case is a notify step that reads a secret. A library's
   `allow_failure` is honoured as written: the library already controls the
   step's command and could exit 0.
6. **Policy.** `step.admit` receives the step's `allow_failure`, so an org can
   refuse it, for example on Runs of `main`.
7. **What the outside sees.** The forge commit status is `success` (the
   commit-status API has no neutral state) with the description
   "Succeeded, N allowed failures". The `on: upstream` follow-up event carries
   `allowed_failures`, the ids of the allowed failures, so a follower can write
   `when: size(event.allowed_failures) == 0`.
8. **Retry and Rerun** work on an allowed failure as on any Failed step. A
   Retry reopens a `Succeeded` Run, and skip-if-unchanged decides which
   dependents run again.

**End state: Check lanes.** A Check lane is a named verdict of a Run, posted to
the forge as its own commit status (`scarab/<pipeline>/<lane>`); branch
protection decides which lanes are required. A step counts toward exactly one
(`check_lane: advisory`). From the default lane's point of view, a failed step
in another lane is an allowed failure: the semantics above apply, only the
place the failure is reported differs. A step in another lane fails that lane
for any reason, a crash or timeout included, because that lane's own check
shows it. `allow_failure` is built first; Check lanes add the extra commit
statuses on top without new rules for dependents.

## Considered options

- **Skip the dependents of an allowed failure** (the ADR-0033 cascade as it
  was). Required work downstream is skipped and the Run is green. Rejected.
- **Run the dependents with nothing from the allowed failure.** The code would
  have done this by default: a need with no output is dropped from the input
  list, so in `clone → lint → test`, `test` starts with an empty workspace.
  Rejected.
- **Run the dependents on the failed attempt's workspace.** Needs a drain on
  the failure path and hands half-written files downstream. Rejected.
- **A new step status `Tolerated`.** The event log decodes strictly, so an
  older replica fails to read any Run that has one; and code that compares
  with `== Failed` would read it as "not failed". A mark on `Failed` errs the
  other way: code that misses it still treats the step as failed, so the Run
  goes red. Chosen: the mark.
- **Allowing any non-zero exit, or a timeout.** Covers crashes and induced
  hangs. Rejected.
- **A library's `allow_failure` inert unless the caller opts in.** Protects
  nothing, since the library controls the command. Rejected.
- **Reading `allow_failure` from the base branch for fork pull requests.** A
  fork pull request runs its own YAML and can delete the step. Rejected.
- **`${{ needs.<id>.outcome }}`**, then an env var. "Outcome" is the
  Attempt's word, and `needs` would be a second name for the same graph.
  `run.steps.<id>.status` uses words we have.
- **A new upstream status `succeeded_with_allowed_failures`.** Every existing
  follower of `succeeded` would stop firing. Rejected for the event field.
- **Names:** `tolerate`, `continue_on_error` (errors are what we never allow),
  `suppress_error` (the failure is not hidden). `allow_failure` matches GitLab
  and reads well next to `retry: { on: failure }`. For lanes, `lane`, `verdict`
  (a step's verdict is its exit), `check` (also "the lint check") and
  `status`; `check_lane` won.
- **Expiring or budgeted tolerance, auto-quarantine by flake rate, verdicts
  confirmed by later Runs.** Each either makes a Run's status depend on other
  Runs or accepts a broken step without anyone deciding to. Not taken.

## Consequences

- Settlement, the dead-letter scan and the "unneeded gate" check count a
  failure only when it is not allowed.
- An attempt records its exit code, so an allowed failure can be audited.
- The template scope gains a `run` root. A scope written by a newer server is
  refused by an older one (`deny_unknown_fields`), so a step launched by an
  old replica during a rolling upgrade can fail to render.
