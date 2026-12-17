# 0095. A matrix need reads as a list, and `approve_when` approves only from Steps that succeeded

- **Status:** Accepted
- **Date:** 2026-12-17
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0041](0041-named-results-and-interpolation.md) (Results),
  [0085](0085-a-library-matrix-takes-its-values-from-an-input-and-an-invoke-places-each-instance.md)
  (`outputs` of a matrix Step is a list of its instances, in a library),
  [0088](0088-allowed-failures-and-check-lanes.md) (allowed failure), [0091](0091-gate-settings-and-approve-when.md)
  (`approve_when`), [0094](0094-skip-when-a-step-is-skipped-by-condition-when-reached.md) (`skip_when`)

## Context

A matrix Step is written once and compiled into one Step per combination, its **legs**:
`plan` with `phase: [base, app]` becomes `plan[phase=base]` and `plan[phase=app]`. A Step that
needs `plan` reads its Results in one of two ways today:

| Where the read is written | `outputs.plan` |
|---|---|
| A library (0085 §3), and `skip_when` in a Pipeline file (0094 §3) | a list, one `{matrix, results, status}` per leg; one leg stays readable as `outputs['plan[phase=base]']` |
| Anything else in a Pipeline file: `env`, `command`, `approve_when` | absent; only `outputs['plan[phase=base]']` and `outputs['plan[phase=app]']` exist |

0085 left Pipeline files out with one line and no reason. In a Pipeline file
`outputs.plan.changes` and `outputs.plan.all(...)` pass `scarab validate`, and at run time they
have no value: a container Step fails at launch, and an `approve_when` gate always waits for a
person. Writing every leg by id works until someone adds a leg, which the condition then does
not read.

An audit of the list reading found two faults that are on main today, in libraries:

1. **No legs approve.** A matrix whose `exclude` removes every combination compiles. A Step that
   needs it is left with no needs, is reached when the Run starts, and reads `outputs.plan` as
   `[]`. In CEL `[].all(...)` is `true`, so `approve_when: "outputs.plan.all(i, ...)"`
   approves.
2. **An allowed failure approves.** A leg that is an allowed failure (0088) publishes no
   Results and reads as `results: {}`. In CEL `has()` of a field of `{}` is `false`, so
   `!has(i.results.changes) || i.results.changes == 0`,
   `!outputs.plan.exists(i, has(i.results.changes) && i.results.changes != 0)` and
   `size(outputs.plan.filter(i, has(i.results.changes) && i.results.changes > 0)) == 0` all
   approve. For a plain need, `approve_when` avoids this by giving a need that published nothing
   no value (0091), so `has()` is an error. Lists did not get that rule.

A third finding: inside a list, a read of a Result through the loop variable
(`outputs.plan.all(i, i.results.chnges == 0)`) is not checked against the Results `plan`
declares, while `outputs.plan.chnges` is refused.

The docs state what `approve_when` must keep: a Step that breaks never lets a Run through
without a person deciding.

## Decision

### 1. A matrix need reads as a list everywhere

In a Pipeline file as in a library, for every template and condition (`env`, `command`,
`approve_when`, `skip_when`, and the rest):

- `outputs.<id>` of a matrix Step among the reader's `needs` is the list of its legs in
  expansion order, each `{matrix, results, status}`, the shape of 0085 §3.
- `outputs['<leg id>']` stays readable: that leg's Results.
- `run.steps.<id>` of a matrix Step is the list of its legs, each `{matrix, status}`, and
  `run.steps['<leg id>'].status` stays readable. A direct need's status is in both
  `outputs.<id>[i].status` and `run.steps.<id>`; only `run.steps` reaches a matrix Step further
  upstream.
- A field read on the list (`outputs.plan.changes`) is a compile error whose message shows the
  `map` form, as `skip_when` does today.

Not a map keyed by leg: CEL macros on a map bind keys, not values, and map order is not
stable, so `.map(...).join()` over a map gives a different string from one Run to the next.

This replaces the `skip_when`-only scope of 0094 (`skip_scope`). Stored Runs keep the reading
their Pipeline was compiled with.

### 2. A need on a matrix Step with no legs is a compile error

The number of legs is known when the Pipeline compiles: `exclude` reads only the matrix
values, and a library's matrix value from `with:` cannot hold a template. A Step whose `needs`
names a matrix Step that keeps no leg is refused, in a Pipeline file and in a library, with an
error that names both Steps. To run nothing for some callers, put a `when:` on the invoke.

At run time a condition that reads an empty list does not approve and does not skip, for Runs
compiled before this check.

### 3. `approve_when` approves only from Steps that succeeded

An `approve_when` approves only when every Step whose `outputs` it reads succeeded: each leg
of a matrix need it reads as a list, the leg it reads by id, each plain need it reads. When one
of them is an allowed failure, the condition is not decided, and the gate waits for a person
with the reason (`plan[phase=app]` was an allowed failure).

The rule follows what the condition reads, not how it is written, so no `!`, `filter` or `in`
form gets past it. Reads of `run.steps.<id>.status` are not covered: a status is not a Result,
and `approve_when: "run.steps.trivy.status == 'succeeded'"` keeps working.

A Result nobody published then reads the same in every template and condition: `{}` for a leg,
and for a plain need the same. `status` says why. The `NoValue` reading of 0091 for an
unpublished need is no longer needed for safety; whether its code goes is a build detail.

`skip_when` gets no such rule. Its worst outcome is a deploy that does not run, shown as
skipped by condition with the values it read.

Considered and rejected:

- **No value in `approve_when` only** (a leg with nothing published has no `results` key).
  Two readings of the same data, and it covers only conditions that read the missing field.
- **Refuse `!has(outputs...)` at compile.** `!exists`, `size(filter(...)) == 0` and De Morgan
  forms get past it.
- **Docs only.** The failure is a deploy released with no person deciding.

### 4. Reads through a loop variable are checked

A read of `i.results.<name>`, where `i` is bound by a macro over `outputs.<id>` of a matrix
need, is checked against the Results that Step declares, as `outputs.<id>.<name>` is. With
§3, a succeeded leg always has every Result a condition can read, so `{}` means the leg is an
allowed failure.

### 5. Docs examples check `status` first

Examples over a list are written `outputs.plan.all(i, i.status == 'succeeded' && ...)`, so a
failed leg reads as `false` with a reason rather than an error.

### 6. Order of work

§2, §3, §4 and §5 ship first, before release 0.23.0: they fix the two faults on main and keep
`skip_when` from shipping with them. §1 follows in its own change.

### 7. Older servers

A Pipeline whose `approve_when` reads `outputs` compiles at a new IR version, so a server that
predates §3 does not decide the condition (it waits) and refuses the Run's container Steps, as
0094 §9 describes for `skip_when`.

## Consequences

- Pipelines that compile today and stop compiling: a need on a matrix Step with no legs (§2),
  a loop read of an undeclared Result (§4), and with §1 a field read on a matrix need in
  `env`, `command` or `approve_when`. The last two never had a value at run time.
- A Run whose `approve_when` read an allowed failure and approved now waits for a person.
- With §1, `outputs.plan.all(...)` in a Pipeline-file `approve_when` waits on every Run today
  and can approve after the change. The release notes say so.
- A condition's recorded values can hold a whole list, in the Run's events, the Run page and
  the `gate.resolve` Policy input.
