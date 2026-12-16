# 0093. Guarded-off Steps are decided once per Run

- **Status:** Accepted
- **Date:** 2026-12-16
- **Deciders:** thulasi.ram (architect)
- **Amends:** [0033](0033-transitive-skip.md) for Rerun and Retry: a Step its own `when:`
  leaves out is not brought back by either. 0033's transitive skip stands as written.
- **Builds on:** [0009](0009-dsl-ir-yaml-cel.md) (`when:` in CEL), [0027](0027-restart-semantics.md)
  (Rerun and Retry).
- **Ticket:** git-bug bb19af6

## Context

A Step can be Skipped for two different reasons. Its own `when:` (or, for a library Step, its
guard) is false for the Event that started the Run, or something it needs failed, was cancelled
or was skipped. Until now the code treated the two alike in some places and differently in
others:

- Run creation left out Steps skipped by their own `when:` for two checks (cloud identity, the
  Environment approval gate) and counted them for every other check, including the check that
  refuses a Run whose Steps read an event field the trigger does not carry. A pull request Run
  was refused because of a Step that would never run on a pull request (bb19af6).
- A Rerun or Retry of an earlier Step brought such a Step back, except in Runs with a Fork Run
  approval gate. A Step written to be skipped on pull requests could then start on one, with a
  field it needs missing.

Fixing bb19af6 makes one more check rely on "this Step will not run". That is only correct if
nothing can start the Step later in the same Run.

## Decision

1. **Guarded off** (CONTEXT.md) names a Step its own `when:` or guard decides not to run. It is
   decided once, when the Run is created, from the Event, the inputs and the changed paths. A
   `when:` is CEL with limits on loops and time and no clock or outside calls, so the decision
   depends only on those inputs; an evaluation that hits a limit refuses the Run instead of
   deciding. It never reads another Step's results or the checked event fields, so the checks
   below cannot feed back into it.
2. **A guarded-off Step stays Skipped for the whole Run.** No Rerun or Retry brings it back, in
   every Run. To run it, start a new Run whose Event or inputs pass its `when:`. A Step skipped by
   the cascade is unchanged: a Rerun or Retry of what it needs brings it back.
3. **Run creation checks the plan and the file.** The guarded-off Steps are computed once and
   passed to every check.
   - Checks about running a Step ignore guarded-off Steps: the event fields it reads, its cloud
     identity, its forge token scope, the build sandbox, privileged image grants and registry
     credentials. The concurrency group is not a Step and is always checked.
   - Checks about the file see every Step: a yanked library version, and `run.create` Policies.
     A Policy's input marks each guarded-off Step so its author can choose.
   Both happen before anything runs. Event values are checked before they are stored whether or
   not a Step reads them, so leaving a Step out of a check never lets an unchecked value through.
4. **The policy test refuses what Run creation refuses.** `scarab validate --server` computes the
   same guarded-off Steps from its test Event for push, pull request, tag, release, manual, API
   and cron triggers, and reports the event field refusal. For comment and follow-up triggers,
   whose test Events hold placeholder values, it treats every Step as running: it may warn where a
   real Event would not, but never passes what Run creation would refuse.

## Considered options

- **Rerun of the guarded-off Step itself is allowed; a Rerun of an earlier Step does not bring it
  back.** Keeps forcing one such Step, but that Step would launch without the Run creation checks
  it skipped, unless they run again at Rerun, which is the next option.
- **An explicit "Run this Step anyway" action** that repeats Run creation's checks for the Step,
  asks for confirmation and is recorded. Brings back the convenience but adds a second admission
  path to keep in step with the first, the kind of drift that caused bb19af6. It can be added
  later without undoing this decision.
- **Keep the event field check over every Step.** Refuses Runs for Steps whose `when:` is
  correct; an authoring mistake (a `when:` that does not rule out a trigger) is already refused,
  because that Step is not guarded off. An early warning belongs in `scarab validate`.

## Consequences

- Forcing a Step that a changed-paths filter skipped by rerunning it is no longer possible; start
  a new Run instead.
- `approve_when` and a plugin Gate's `with:` read event fields that the event field check does not
  count. That gap predates this decision and is tracked separately, as is a validate-time warning
  per trigger kind.
