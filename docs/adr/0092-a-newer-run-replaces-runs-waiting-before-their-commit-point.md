# 0092. A newer Run replaces Runs waiting before their commit point

- **Status:** Accepted
- **Date:** 2026-12-13
- **Deciders:** thulasi.ram (architect)
- **Amends:** [0032](0032-slices-3-5-implementation-decisions.md) §Slice 4 ("Auto-cancel
  superseded … OFF when the pipeline targets an Environment") and
  [0074](0074-deployments-leave-core.md) §2 ("no newest-wins cancel … its concurrency group
  always queues"), for a concurrency group whose policy is `replace-waiting`. Both stand for
  every other policy.
- **Builds on:** [0011](0011-durable-scheduler.md) (concurrency groups),
  [0078](0078-the-environment-adds-its-approval-gate.md) (Environment approval gates,
  Environment authority), [0087](0087-a-human-intervention-is-one-commit.md) (a cancel is
  one guarded commit)

## Context

A Pipeline that deploys through an Environment with approvers usually has the shape
plan → approval gate → deploy, and a concurrency group so two deploys never overlap. When
pushes arrive faster than people approve, Run A waits at its gate while B and C queue
`Pending` behind it. Each needs its own approval, in order, though only the newest commit
matters. Only a person can cancel the stale Runs, one at a time.

A Run that an Environment governs, or that is a Deploy Run, is never cancelled by another
Run (0032, 0074 §2): it carries no supersede key, and its group queues even under
`cancel-in-progress`. The rule protects every such Run from creation to the end, but the
hazard it guards is narrower: a deploy started and then cut off. A Run that is still
queued, or waiting at its approval gate with no deploy started, has started nothing that
a cancel could cut off.

## Decision

### 1. A new concurrency policy, `replace-waiting`

```yaml
environment: production
concurrency: { group: deploy-payments, policy: replace-waiting }
```

When a Run of the group is admitted, it cancels every older Run of the group that has not
reached its **commit point** (§2), whatever its status: queued, waiting at a gate, or
running Steps before the commit point. Each one is recorded as replaced by the newer Run.
A Run past its commit point is never cancelled: the newer Run waits for it, as under
`queue`.

- **Both Runs opt in.** An older Run is replaced only when its own stored policy is also
  `replace-waiting`. A Pipeline changed on a branch cannot cancel Runs whose Pipeline never
  asked for this.
- **The group is the scope.** The supersede key (repo, ref, pipeline) is not used and stays
  limited to push, pull request and upstream Runs. A tag, manual or api Run of the group
  replaces like any other. A group shared by several branches replaces across them; the
  author chose that by naming the group.
- **Newest means newest by creation.** A manual rollback dispatched after a waiting forward
  deploy replaces it, though its commit is older.
- **Every older replaceable Run goes**, not only the one holding the slot: B goes when C
  arrives, so nobody is asked to approve it later.
- In a Run that is neither governed nor a Deploy Run, no Step is a commit point, so
  `replace-waiting` cancels every older Run of the group, as `cancel-in-progress` does.
- `cancel-in-progress` keeps its 0074 §2 treatment: a governed or deploy Run holds it as
  `queue`.

### 2. The commit point

A Run stops being replaceable when the first of these happens:

1. one of its **Environment approval gates** is released;
2. a **commit-point Step** gets its first Attempt. In a Run an Environment governs, the
   commit-point Steps are those that use the Environment's authority (0078 §1), which
   include every Deploy Step and, when the Pipeline is marked `deploy: true`, every
   non-gate Step. In a Run with no Environment they are its Deploy Steps, or every
   non-gate Step when the Pipeline is marked.

A released approval counts because it is a person's decision to ship that commit: a Run
someone approved is never cancelled in the second before its deploy Step launches. Which
gates and Steps count is decided at Run creation and stored with the Run. A Rerun or Retry
reads the stored set and never decides it again. A Run stored without the set, including
every Run created before this ADR, is never replaceable.

### 3. The Environment can refuse it

An Environment's baseline has a setting, *newer Runs replace waiting Runs*: `allow` (the
default) or `refuse`. It is read when the newer Run is admitted. When the newer Run's
Environment or the older Run's refuses, the newer Run waits as under `queue`. Changing it
to `allow` loosens governance and needs a step-up. A Project overlay has no such setting.

The default is `allow`: fork pull requests cannot reach an Environment, `allowed_refs`
already limits who can create a governed Run, and a replaced Run can be rerun.

### 4. A race has one winner

The cancel is one guarded commit (0087). It is planned from one read of the Run, and the
commit point is checked on that same read. Every Step the cancel moves is written only
if it still has the status and latest Attempt it was read with:

- an approval that commits first moves the gate out of `Pending`, so the cancel finds a
  changed Step, writes nothing, and plans again from a new read, where the gate is
  released and the Run is past its commit point;
- a cancel that commits first leaves the gate `Cancelled`, and the approval finds no
  waiting gate (409: the gate is no longer pending);
- a commit-point Step claimed first is `Running` with an Attempt, and the cancel writes
  nothing. A cancel first leaves the Step `Cancelled`, and it is never claimed.

The replacing Run is marked on the older Run before the commit and cleared when the cancel
does not end it, as for every cancel by another Run today.

### 5. What the Run shows

In the Runs list a replaced Run reads *Replaced*, under the newer Run, as today, and its
card says where it was stopped: **while queued**, **while waiting for approval**, or
**before it started deploying** (Steps before its commit point were running). Nothing was
deployed in any of the three. The runs list API carries it as `replaced_while`. Its gate
leaves the approvers' inbox, because a cancelled gate waits for nobody.

## Considered options

- **A key on the gate (`gate: { replaceable: true }`).** Rejected: it misses Runs that are
  only queued and deploy Runs with no gate, and puts a scheduling rule on a Step.
- **Only an Environment setting.** Rejected: Pipelines in one Environment could not differ,
  and a Deploy Run with no Environment could not opt in.
- **Only the newer Run's policy decides, as for `cancel-in-progress`.** Rejected: a single
  changed Pipeline file could cancel every waiting Run of the group.
- **Only a Deploy Step's Attempt is the commit point.** Rejected: a Run could be cancelled
  between its approval and its deploy, losing the approval with nothing deployed.
- **Cancel only the Run holding the slot.** Rejected: B would still wait for an approval
  nobody wants to give.
- **Extend the supersede key to tags and dispatches.** Rejected: their scope is unclear
  (per tag? per dispatch ref?), and the group already says it.
- **Carry A's approval forward to C.** Rejected: C's commit was never reviewed.

## Consequences

- The rule "an Environment-governed or Deploy Run is never cancelled by another Run" now
  reads "… unless both opted in with `replace-waiting` and the older one has not reached
  its commit point".
- A server older than this ADR reads `replace-waiting` as `queue` and the new columns are
  unused, so an older and a newer server can run side by side.
- A Rerun of a replaced Run reopens it; it competes for the slot again and never replaces a
  newer Run, because only older Runs are replaced.
