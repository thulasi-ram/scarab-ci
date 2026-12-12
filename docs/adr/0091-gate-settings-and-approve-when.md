# 0091. Gate settings under `gate:`, and `approve_when`

- **Status:** Proposed
- **Date:** 2026-12-12
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0008](0008-step-contract.md) (gates are a built-in Step kind), [0033](0033-transitive-skip.md)
  (a `when:false` step skips its descendants), [0041](0041-named-results-and-interpolation.md)
  (Results and `${{ outputs.<id>.<name> }}`), [0047](0047-retry-classification-and-attempt-model.md)
  (gate expiry), [0075](0075-policy-engine.md) (`gate.resolve`),
  [0078](0078-the-environment-adds-its-approval-gate.md) (Environment approval gates),
  [0088](0088-allowed-failures-and-check-lanes.md) (allowed failures, `run.steps.<id>.status`)

## Context

Users want an approval that is asked only when a step's result calls for one:
ask when test coverage is under 80%, or when a Trivy scan found something, and
otherwise go on without anyone deciding.

Scarab could not express this. A `when:` is decided once, at Run creation,
before any step has run, so it cannot read `outputs`; the compiler refuses a
guard that does. A `gate: manual` always waits. A Policy cannot add or lift a
gate, and `step.admit` does not see Results.

Two workarounds exist and both are wrong. A plugin gate, or an external gate a
step releases itself, can pass at once when coverage is high, but when a person
must decide, the decision is made outside Scarab, without the Environment's
approvers, step-up or `gate.resolve` Policies.

A gate's settings were also written as flat keys with a `gate_` prefix beside
the step's other keys (`gate_after`, `gate_expires_after`). A third would have
followed the same pattern.

## Decision

### 1. A gate's settings live under `gate:`

`gate:` takes the short form it has today or a map. The map's `kind` is the
gate kind; the other keys are the gate's settings, each valid on the kinds it
was valid on before.

```yaml
- id: approve
  needs: [build]
  gate: manual                              # short form, unchanged

- id: cool-off
  gate: { kind: timer, after: 600 }          # was gate_after: 600

- id: sign-off
  gate: { kind: manual, expires_after: 86400 } # was gate_expires_after

- id: live
  invoke: plugin:argocd-prod/wait-live
  gate: { expires_after: 1800 }             # a plugin gate: no `kind`, the plugin sets it
```

`gate_after` and `gate_expires_after` are compile errors whose message shows the
`gate:` form to write, as the removed `build:` and `clone:` keys are. This move
ships first and changes no behaviour.

### 2. `approve_when` on a `manual` gate

`gate.approve_when` is a CEL condition decided once when the gate is reached.
When it is true, the gate is **approved by condition** and the steps after it
run. When it is anything else, the gate waits for a person, as today.

```yaml
- id: coverage
  image: tester                             # writes /scarab/results/percent.json
- id: trivy
  image: aquasec/trivy
  command: [trivy, image, --exit-code, "1", app]
  allow_failure: { exit_codes: [1] }

- id: approve-coverage
  needs: [coverage]
  gate:
    kind: manual
    approve_when: "outputs.coverage.percent >= 80"

- id: approve-vulns
  needs: [trivy]
  gate:
    kind: manual
    approve_when: "run.steps.trivy.status == 'succeeded'"

- id: deploy
  needs: [approve-coverage, approve-vulns]
```

1. **Only true approves.** False, a Result the step did not publish (an allowed
   failure publishes none), a value of the wrong type, or an expression that
   errors: the gate waits for a person, and the reason is shown on it. A step
   that breaks never lets a Run through without a person deciding.
2. **It is an approval.** The gate passes, as when a person approves. Its actor
   is the condition, never a Principal, and the record holds the expression and
   the values it read, for example `outputs.coverage.percent = 91.2`. It is
   never shown as Skipped, so the rule of 0033 (a Skipped step skips the steps
   after it) is unchanged.
3. **`gate.resolve` Policies decide it.** An approval by condition goes through
   the `gate.resolve` checkpoint like a person's. Its input has no `actor`, and
   a new optional field names the condition and the values read. `actor` is a
   top-level variable, null here, so a rule guards a read of it with
   `actor != null`. A rule that reads `actor.principal` without that guard
   errors, and an error denies, so in an org with such a rule the gate waits for
   a person. An org can write a rule that allows
   or refuses approvals by condition per Project or per gate.
4. **Decided once per reach.** The gate is reached when every need has
   succeeded or is an allowed failure; a need that failed skips the gate as
   today, and the condition is not decided. The decision is journaled once, with
   the values read, so a replay of the Run's events gives the same answer
   without evaluating it again. When the condition does not approve, the wait
   opens then, and its expiry clock starts as it does today.
5. **Only upstream steps.** `approve_when` reads `outputs` of the gate's
   direct `needs`, the same rule as every other template, and `run.steps` of
   any step upstream of it through `needs`, plus `event`, `inputs` and
   `matrix`. An `outputs` read names a result its step declares. Reading any
   other step is a compile error. It cannot read `secrets` or `env`.
6. **Never on an Environment approval gate.** A Run whose Environment approval
   gate (0078 §1) has `approve_when` is refused at creation, with an error that
   names the gate. Results are written by the commit's own code, so anyone who
   can push could approve the gate and receive the Environment's authority
   without its approvers.
7. **Rerun and matrix.** A Rerun that re-arms the gate decides again, from the
   new Results; approvals from an earlier wait do not carry over (approvals
   already count per wait). A gate in a matrix decides once per combination,
   from that combination's values.
8. **`manual` gates only.** `approve_when` on any other kind is a compile error.
9. **Where it shows.** A gate approved by condition opens no wait, so it is
   not listed in the approvals inbox and the Run does not suspend on it. The
   Run page shows it as approved, with the condition and the values it read.

## Considered options

- **Let `when:` read `outputs`, decided late when it does.** Rejected: a false
  `when:` skips the gate and, by 0033, every step after it, so `deploy` would
  not run when coverage is good. The same key would also mean two things
  depending on what the expression reads.
- **A new `when_dynamic:` whose false value skips the gate but counts as met.**
  Rejected: two kinds of Skipped, one that skips the steps after it and one
  that does not, is a rule every reader has to learn and the Run page has to
  explain.
- **`block_when:`, the condition under which a person must decide.** Rejected:
  "block" reads as reject as well as wait, and failing safe would need a special
  rule (an error counts as true). With `approve_when`, only a true value
  approves, so an error asks a person without any special rule.
- **A false condition fails the gate, as a rejection.** Rejected: good coverage
  would fail the Run, and the record would say something was rejected when no
  one rejected it. Failing on a bad result is already the step's job: it exits
  non-zero.
- **An `extra:` map for every kind's own settings.** Rejected: the name says
  nothing about what it holds. Gates are the only kind with settings written as
  prefixed flat keys; a container step's keys are most of a step, and `invoke:`
  already pairs with `with:`.

## Consequences

- Every pipeline that uses `gate_after` or `gate_expires_after` must be edited,
  including libraries that use them; the compile error says how.
- A non-Environment `manual` gate is released by anyone with write on the
  Project (0078 §1). A push that forges a Result to approve such a gate gains
  nothing that person could not already do, so these gates need no extra check.
- An approval by condition is not a security control. A gate that must always
  ask a person has no `approve_when`; one that guards an Environment's authority
  cannot have one; an org that wants a person on other gates writes a
  `gate.resolve` rule.
- Extending conditional release to `timer`, `external` and `plugin` gates is
  left open. A `plugin` gate approved by condition would never receive the
  outputs its plugin returns, so a step that reads `outputs.<gate>.*` would fail
  before it launches.
