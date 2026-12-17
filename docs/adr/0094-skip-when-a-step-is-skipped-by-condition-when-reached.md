# 0094. `skip_when`: a Step skipped by condition when it is reached

- **Status:** Accepted
- **Date:** 2026-12-17
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0033](0033-transitive-skip.md) (a Skipped Step skips the Steps after it),
  [0041](0041-named-results-and-interpolation.md) (Results), [0078](0078-the-environment-adds-its-approval-gate.md)
  (Environment approval gates), [0085](0085-a-library-matrix-takes-its-values-from-an-input-and-an-invoke-places-each-instance.md)
  (`outputs` of a matrix Step is a list of its instances), [0091](0091-gate-settings-and-approve-when.md)
  (`approve_when`), [0092](0092-a-newer-run-replaces-runs-waiting-before-their-commit-point.md) (commit point),
  [0093](0093-guarded-off-steps-are-decided-once-per-run.md) (guarded off)

## Context

A common deploy Pipeline runs on every push or tag:

```
plan (matrix, publishes `changes`) ─► manual gate ─► apply (deploy: true)
```

Most Runs plan no change, and each of them still waits at the approval gate. Approvers either
approve a no-op or let the gate expire, which leaves a failed Run for nothing.

Scarab could not end such a Run early. A `when:` is decided at Run creation and cannot read
`outputs`. `approve_when` (0091) releases a gate, which is the opposite of what is wanted here,
and it is refused on an Environment approval gate because Results come from the commit's own
code. 0091 also rejected `when_dynamic`, a Skipped Step that counts as met, because it creates
a second kind of Skipped.

The request differs from `approve_when` in direction. Here the deploy Steps do not run and no
authority is granted, so a forged Result can only suppress a deploy. A person who can push can
already do that by editing the Pipeline.

## Decision

### 1. `skip_when` is decided once when the Step is reached

```yaml
- id: plan
  matrix: { phase: [base, app] }
  results: [changes]                       # writes /scarab/results/changes.json
- id: approve
  needs: [plan]
  gate:
    kind: manual
    expires_after: 86400
  skip_when: "outputs.plan.all(i, has(i.results.changes) && i.results.changes == 0)"
- id: apply
  needs: [approve]
  deploy: true
```

`skip_when` is a CEL condition on a Step. It is decided once, when the Step is **reached**:
every need has succeeded or is an allowed failure (0088). It is decided before the Step
launches, opens a wait, or checks its shared services, and before skip-if-unchanged.

When it is true, the Step is **Skipped by condition**. The decision, with the expression and
the values it read, is written in the same commit as the move to Skipped, so a replay gives the
same answer without evaluating again.

### 2. It is an ordinary Skipped

A Step skipped by condition is `Skipped`. The cascade of 0033 applies unchanged: every Step
after it is Skipped, and a Skipped Step is not a failure, so a Run with no other failure
settles `Succeeded`. Nothing in Scarab runs because a Step was skipped: there is no `always()`
and no cleanup Step.

This adds a reason for Skipped, not a kind. The Steps after it see one kind of Skipped, as
0091 asked. The reasons differ only in when they are decided and what a Rerun does:

| Reason | Decided | Rerun or Retry |
|---|---|---|
| Guarded off (0093) | at Run creation | never brings it back |
| Skipped by the cascade | when a need ends without success | of that need brings it back |
| Skipped by condition | when the Step is reached | that reaches it again decides again |

The skip is recorded with its own reason, never read as guarded off.

### 3. What it reads

The same scope as `approve_when` (0091 §5): `outputs` of the Step's direct `needs`, `run.steps`
of any Step upstream of it, `event`, `inputs` and `matrix`. It cannot read `secrets` or `env`.
`outputs` of a matrix need is the list of its instances, each `{matrix, results, status}`, as
inside a library (0085 §3). For `skip_when` this holds in a Pipeline file too, which 0085 left
unchanged; other templates and `approve_when` in a Pipeline file keep their current reading. An
instance with no Results reads as `{}`, so `has()` works on it.

A `skip_when` that reads neither `outputs` nor `run.steps` is a compile error that says to use
`when:`, which is decided at Run creation.

### 4. Only true skips

- **On a gate:** false, a missing Result, a value of the wrong type or an error: the gate does
  not skip and is decided as it would be without the key (its `approve_when`, then a wait for a
  person). The reason is shown on the gate.
- **On a container Step:** false runs the Step. An error or a missing Result fails the Step with
  failure class `config`, not retried, before it launches, and the reason names the expression. A container Step
  with `skip_when` usually guards work the author wanted to avoid, so a typo must not run it.

Write `has(...)` to turn a missing Result into false.

### 5. Where it is allowed

- `manual`, `timer`, `external` and plugin gates, and container Steps.
- A plugin-gate `invoke:` is one Step and takes it.
- A library `invoke:` refuses it at compile time. It has no Step at run time; its Steps are
  copied into the Pipeline, and no one of them owns the condition. 0088 §5 refused
  `allow_failure` on an invoke for the same reason.
- An Environment approval gate takes it (the opposite of 0091 §6). A skip grants nothing: the
  Steps after it, which hold the Environment's authority, are Skipped.
- A matrix Step that another Step needs refuses it at compile time. A need on a matrix Step
  waits for every instance, and one skipped instance would skip that Step while the others ran.
  A gate that reads a matrix need's instances, as above, is fine.

When a gate has both `skip_when` and `approve_when`, `skip_when` is decided first.

### 6. Policies

A skip resolves nothing, so it does not pass through `gate.resolve`. The `run.create` Policy
input gains optional fields: `skip_when` on each Step and gate; on each gate whether it is an
Environment approval gate, and `upstream_skip_when`, the Steps upstream of it through `needs`
that carry `skip_when`. A skip on a Step in front of a gate skips the gate by the cascade, so an
org that wants a person on every prod gate refuses both `skip_when` on the gate and a non-empty
`upstream_skip_when`.

### 7. Rerun, Retry and "Ask anyway"

- A Rerun that reaches the Step again decides again from the new Results. A Rerun of the Step
  itself does too.
- A Rerun or Retry of a Step behind a Step skipped by condition is refused. It would be
  skipped again and still count as an intervention and a new Take. The refusal names the
  skipped Step.
- **Ask anyway** on a `manual` gate skipped by condition re-arms the gate for one reach without
  deciding `skip_when` or `approve_when`: the gate waits for a person, and the Steps after it
  come back. It only adds a person: an approval still needs the approvers, the step-up and the
  `gate.resolve` Policies. Other gate kinds refuse it, because a timer, an external token or a
  plugin would then release the gate with no person. It is a Rerun of the gate, recorded with
  who asked, and it needs the same permission and step-up as a Rerun. Like any Rerun in a Fork
  Run, it re-arms the Fork Run approval gate too.

A matrix Step without dependents decides per instance, from that instance's values.

### 8. Where it shows

- A gate skipped by condition opens no wait. It is not listed in the approvals inbox, and the
  Run does not suspend on it.
- The Run page shows the Step as Skipped by condition, with the expression and the values it
  read, and offers Ask anyway on a gate.
- The forge commit status of a Run that settles `Succeeded` names how many Steps were skipped
  by condition or behind one, and the `on: upstream` event carries their ids in an optional
  `skipped_by_condition` list (the Steps carrying the condition first, then the Steps skipped
  behind them; `skipped_by_condition_truncated` says when the list was cut), so a follower can
  tell a skipped deploy from a finished one.
- `scarab validate` shows the condition.

### 9. Older servers

A Run whose Pipeline uses `skip_when` is stored with a new IR version. A server that does not
know it refuses to launch the Run's container Steps (the existing IR version check). It can still
open a gate's wait, ignoring `skip_when`, so a manual gate asks a person and a timer gate passes;
the container Steps behind either are refused. No server launches a container Step whose skip it
cannot decide.

## Considered options

- **Let `when:` read `outputs`, decided late when it does.** 0091 rejected it: one key would
  mean two things depending on what it reads. A separate key keeps `when:` decided at Run
  creation.
- **`end_run_when`: end the whole Run successfully.** It would also stop unrelated branches,
  such as a notify Step. The cascade ends only what is behind the Step.
- **Only true skips on a container Step too, an error runs it.** Rejected: the condition usually
  guards the work, and a typo would run it.
- **Allow it on a library invoke, copied to every Step.** Each copy would decide at a different
  moment, and the result depends on the library's shape.
- **A Rerun of the skipped gate forces it.** A Rerun decides again from the same Results and
  skips again. Ask anyway says what it does.

## Consequences

- A push can suppress the Steps after a `skip_when` by forging a Result. It cannot cause any
  Step to run or receive authority.
- A Run that skipped its deploy is green. The commit status, the upstream event and the Run
  page say what was skipped.
- A Run stays replaceable under `replace-waiting` (0092) until it settles: a skipped gate is
  never released and the Steps behind it get no Attempt.
- CONTEXT.md defines **Skipped by condition**.
