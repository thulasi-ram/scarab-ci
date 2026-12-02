# 0087. A human intervention is one commit

- **Status:** Accepted
- **Date:** 2026-12-02
- **Deciders:** thulasi.ram (architect)
- **Builds on:** [0027](0027-restart-semantics.md) (rerun invalidation),
  [0051](0051-multi-replica-operation.md) and [0077](0077-end-to-end-fault-and-agent-driven-testing.md)
  (several server replicas), [0056](0056-run-takes-and-attempt-grain-evidence.md) (Takes),
  [0058](0058-runtime-service-containers.md) (a Shared service instance per Take),
  [0086](0086-agents-reach-scarab-through-a-plugin-endpoint.md) (the Fork Run approval gate)
- **Tickets:** git-bug 05a9dc5, 9e01721

## Context

A Rerun, a Retry and a cancel each wrote several separate store commits. A Rerun
(`scheduler/rerun.rs`) re-armed the Fork Run approval gate, read and started the next
generation of Shared services, re-armed the rest of the invalidation set, and reopened a
settled Run. Only `commit_step_transition` and `commit_run_transition` wrote more than one
row in one transaction.

Settle runs on every replica, with no lease. Any scheduler pass that sees a Running Run with
nothing left to do settles it. A pass or a crash between a Rerun's writes broke the Rerun:

- **Lost Rerun (05a9dc5).** A pass between the reopen and the re-arm saw a Running Run with
  a Failed Step and nothing to do, and settled it Failed again. The Steps the Rerun then
  re-armed stayed Pending with nothing to pick them up. Moving the reopen after the re-arm
  does not help: a pass on the still-settled Run tears down the services the Rerun has just
  started.
- **Service outlives its approval (9e01721).** A crash after the Fork Run approval gate was
  re-armed and before the next service generation was started left the previous generation
  running until the Run ended, while the gate waited for a new release. Rejecting the gate
  did not stop it.

Two more races came out of the same review. Two Reruns sent at the same time both started
the same Take. A Rerun of a Run that was still Running could be lost to a settle that had
read every Step as terminal before the Rerun re-armed them.

## Decision

1. **One commit.** Every human intervention on a Run (Rerun, Retry, cancel, and any added
   later) is planned outside the store and written in one store commit,
   `RunStore::commit_intervention`. The plan holds every row the intervention changes:
   invalidated Steps and their Attempts, gate waits it closes, service generations it
   starts, the Run's status and its events. A Retry and a cancel use the same commit.
2. **A guard on the Run.** A new column, `runs.rearm_seq`, counts interventions. The engine
   reads it before planning; the commit checks it is unchanged and increments it.
3. **A precondition on every row.** Each row the commit writes carries the state the plan
   read: an invalidated Step's status and Attempt, a gate wait still open, a service
   generation not yet started. A Step the plan leaves alone is skipped only if it is still
   what the plan read.
4. **Re-plan on conflict.** If the guard or any precondition fails, nothing is written and
   the engine reads again and re-plans. After a bounded number of tries it answers 409.
5. **Terminal writers check the guard.** Every writer that ends a Run reads `rearm_seq`
   before it decides, and its write succeeds only if the value is unchanged: settle, the
   Run budget, dead-letter, operator cancel and scheduler cancel. Creation failure is the
   one exception, because no intervention can exist before the Run is created.
   `transition_run` reports whether the write won, and nothing acts on a write that lost:
   no teardown, no forge status, no follow-up. `RunDeadLettered` is written inside that
   commit.
6. **Bounded teardown.** A service teardown covers only the Takes its writer saw, and runs
   only if the Run is still terminal. Settle marks the Takes it tore down in its own commit.
   A Take's teardown never removes what a newer Take of the same service owns.
7. **Lock order.** The run row first (`SELECT ... FOR NO KEY UPDATE`), then Steps by id
   (`FOR NO KEY UPDATE`), then Attempts. Every multi-row Run commit takes locks in this order.
8. **The API stays synchronous.** The 202 response body is the plan the commit executed.

## Consequences

- A new rule for any later Run-level write: if it changes what a Run will do, it goes
  through `commit_intervention`; if it ends a Run, it reads and checks `rearm_seq`.
- Migration 0118 adds `rearm_seq`. Old and new replicas must not run side by side. An old
  replica settles without the check, and its Reruns do not count. An old replica that drains a
  new replica's `CANCEL_SERVICES` skips the rows the new commit already marked `TornDown` and
  retires the message, so every operator cancel in that window leaves its service Pods running:
  an operator cancel tears nothing down inline. A settle, a budget failure, a scheduler cancel
  and a dead-letter that read the services, on a new replica, tear down inline after their
  commit, so they are not affected. An old replica's launch makes the older kind of k8s Service
  (one per Run, or one per service name); a new replica's Steps of that Run fall back to it, and
  a new replica's teardown removes it once no Step that uses it can still run. An old replica
  reads `scarab.io/service` off a service Pod, which a new replica's Pods no longer carry
  (they name the service with `scarab.io/shared-service`), so it cannot adopt or tear down a
  service a new replica launched. The chart's default
  `strategy: Recreate` stops every old replica before a new one starts, so the default install
  has no such window; an install on `RollingUpdate` scales to one replica first. The changelog
  says so and gives the label selector (`app.kubernetes.io/managed-by=scarab`,
  `scarab.io/run=<run id>`) that finds what such a window left behind.
- Each Take of a shared service has its own k8s Service, named like its Pod, whose selector
  and NetworkPolicy match only that Take; a Step resolves the declared name to its own Take's
  Service. A Take's teardown deletes only its own Take's objects, never another Take's or
  another Run's, and keeps the Service and NetworkPolicy while a Step Pod of that Take that
  uses the service may still run; the teardown intent is retried until that Step grace has
  passed. So a Step superseded by a Rerun never reaches the next Take's fresh instance, and a
  late teardown of an earlier Take never removes the name a later Take's Steps resolve.
- A service unit launched after its Run ended still records its handle, and the same commit
  queues that unit's teardown, so the drain retries it.
- A dead-letter lands whatever else fails (ADR-0059), so when it cannot read the services its
  commit names in `CANCEL_SERVICES` the newest Take the Run had at that commit, and the drain
  tears down every Take up to it. A later Rerun's Take is never in that range.
- A Rerun that loses a race with another Rerun re-plans against the Take the other one
  started, so two concurrent Reruns start two Takes in order, or one gets 409.
- `experiments/gate-model` models the Rerun as one atomic action, matching the code.

## Options considered

- **Intent first.** Write a `RunRerunRequested` intent, then apply it in a later pass. The
  event log becomes a command queue, and applying the intent still needs one commit, so the
  problem moves rather than goes away. The API could no longer return the executed plan in
  the 202 body.
- **Guards without one commit.** Settle skips a Run with a Rerun newer than its last
  settle, and the writes stay separate. A crash between them leaves a Run that no settle
  will end, and 9e01721's window stays open.
- **Reuse `reopen_generation` as the guard.** It is bumped only when a terminal Run is
  reopened, and forge status posts compare against it. Bumping it on every Rerun would make
  a Rerun of a Running Run drop the queued Running status post, so the forge would keep
  showing the previous verdict.
