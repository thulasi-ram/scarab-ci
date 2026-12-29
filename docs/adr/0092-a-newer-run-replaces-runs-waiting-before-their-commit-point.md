# 0092. A newer Run replaces Runs waiting before their commit point

- **Status:** Accepted
- **Date:** 2026-12-13
- **Deciders:** thulasi.ram (architect)
- **Amends:** [0032](0032-slices-3-5-implementation-decisions.md) §Slice 4 ("Auto-cancel
  superseded … OFF when the pipeline targets an Environment") and
  [0074](0074-deployments-leave-core.md) §2 ("no newest-wins cancel … its concurrency group
  always queues"), for a concurrency group whose policy is `replace-waiting`. Both stand for
  every other policy. Also tightens 0032's `cancel-in-progress`: it cancels only a holder
  that holds it too, and fork code has a namespace of its own in every group (§1).
- **Builds on:** [0011](0011-durable-scheduler.md) (concurrency groups),
  [0078](0078-the-environment-adds-its-approval-gate.md) (Environment approval gates,
  Environment authority), [0087](0087-a-human-intervention-is-one-commit.md) (a cancel is
  one guarded commit)

> **Note (2026-12-29):** [0107](0107-a-cloud-identity-can-be-usable-before-approval.md) changes §2: a Step whose only
> Environment authority is cloud identities usable before approval is not a commit point, so a Run that has started such
> a `plan` and waits at its gate can still be replaced.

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
- **Both Runs carry the same Environment** (the same name and id), or neither has one. A
  newer Run that the Environment did not admit, so did not pass its eligibility and
  `allowed_refs`, never replaces a Run it governs: a pipeline that drops `environment:` and
  names the same group replaces nothing of it.
- **Both are deploy Runs, or neither.** A CI Run that names the deploy group replaces no
  deploy.
- **Only a Run that builds the repository's own code holds the policy.** A Run of fork code
  (a fork pull request, or a dispatch at a commit no branch or tag names) and a Run a
  comment started store `replace-waiting`, and `cancel-in-progress` too, as `queue`: whoever
  wrote or asked for them did not have to be able to push, so they neither cancel nor are
  replaced. A Run of fork code also takes its own namespace of the group (`fork:` before the
  repository), so it never holds, or waits on, the repository's own slot.
- **`cancel-in-progress` is two-sided too.** A Run that holds it cancels the Run holding the
  slot only when that Run holds it as well; before this ADR a Run of any Pipeline naming the
  group could cut off a governed deploy past its commit point.
- **The group is the scope.** The supersede key (repo, ref, pipeline) is not used and stays
  limited to push, pull request and upstream Runs. A tag, manual or api Run of the group
  replaces like any other. A group shared by several branches replaces across them; the
  author chose that by naming the group.
- **Newest means arrived last.** A webhook Run arrives when its delivery first did (its
  row's time, a later try included); any other Run when it is created. Both times are the
  database's clock. A delivery handled slowly does not make its Run
  look newer than one that arrived after it. A manual rollback dispatched after a waiting
  forward deploy replaces it, though its commit is older.
- **Every older replaceable Run goes**, not only the one holding the slot: B goes when C
  arrives, so nobody is asked to approve it later.
- **A Run a person reopened is never replaced.** A Rerun or Retry of an ended Run, a
  replaced one included, is that person's choice. A Run of a group that never started (no
  Step has an Attempt) reopens queued, and waits for the slot.
- An older Run still being created is waited for: the newer Run stays queued for a pass, and
  the creation sweep ends a creation that never finishes. So does an older Run that keeps
  changing under each plan.
- In a Run that is neither governed nor a Deploy Run, no Step is a commit point, so
  `replace-waiting` cancels every older Run of the group, as `cancel-in-progress` does.
- `cancel-in-progress` keeps its 0074 §2 treatment: a governed or deploy Run holds it as
  `queue`.

### 2. The commit point

A Run stops being replaceable when the first of these happens:

1. a **commit-point Step** gets its first Attempt. In a Run an Environment governs, the
   commit-point Steps are those that use the Environment's authority (0078 §1), which
   include every Deploy Step and, when the Pipeline is marked `deploy: true`, every
   non-gate Step. In a Run with no Environment they are its Deploy Steps, or every
   non-gate Step when the Pipeline is marked;
2. a `manual` gate with a commit-point Step after it, through `needs`, is released. In a
   governed Run these are its **Environment approval gates**. A Fork Run approval gate never
   counts;
3. such a gate's approvals are met while the Environment's wait timer still holds it: the
   Run is approved, though the gate releases later.

A released approval counts because it is a person's decision to ship that commit: a Run
someone approved is never cancelled in the second before its deploy Step launches. Which
gates and Steps count is decided at Run creation and stored with the Run. A Rerun or Retry
reads the stored set and never decides it again. A Run stored without the set, including
every Run created before this ADR, is never replaceable.

### 3. The Environment can refuse it

An Environment's baseline has a setting, *newer Runs replace waiting Runs*: `allow` (the
default) or `refuse`. It is read when the newer Run is admitted. When the newer Run's
Environment or the older Run's refuses, the newer Run waits as under `queue`. Changing it
to `allow` loosens governance and needs a step-up. A write that leaves the setting out keeps
what is stored. A Project overlay has no such setting.

The default is `allow`: only a Run the same Environment admitted can replace a Run it
governs (§1), so a newer Run has already passed the Environment's eligibility and
`allowed_refs`; fork code never replaces; and a replaced Run can be rerun.

### 4. A race has one winner

The cancel is one guarded commit (0087). It is planned from one read of the Run, and the
commit point is checked on that same read. Every Step the cancel moves is written only
if it still has the status and latest Attempt it was read with:

- an approval that commits first moves the gate out of `Pending`, so the cancel finds a
  changed Step, writes nothing, and plans again from a new read, where the gate is
  released and the Run is past its commit point;
- a cancel that commits first leaves the gate `Cancelled`, and the approval finds no
  waiting gate (409: the gate is no longer pending);
- approvals met under a wait timer (§2, rule 3) are read from the Run's journal, not from
  the gate's status, so the guard does not cover them: one met in the same moment as the
  cancel can lose, and the approver then finds the Run replaced;
- a commit-point Step claimed first is `Running` with an Attempt, and the cancel writes
  nothing. A cancel first leaves the Step `Cancelled`, and it is never claimed.

The replacing Run is marked on the older Run before the commit and cleared when the cancel
does not end it, as for every cancel by another Run today.

### 5. What the Run shows

In the Runs list a replaced Run reads *Replaced*, under the newer Run, as today, and its
card says where it was stopped: **while queued**, **while waiting for approval**, or
**before it started deploying** (Steps before its commit point were running). Nothing was
deployed in any of the three. A Run with no commit point (neither governed nor a deploy Run)
is replaced with no stage said. On the Run page, a policy the Run does not get is named with
why: held as `queue` (a governed or deploy Run's `cancel-in-progress`; any policy of fork
code or a comment trigger), or refused by the Run's Environment. The runs list API carries it as `replaced_while`. Its gate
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
  reads "… unless both opted in with `replace-waiting`, both carry the same Environment,
  and the older one has not reached its commit point".
- A server older than this ADR reads `replace-waiting` as `queue` and the new columns are
  unused, so an older and a newer server can run side by side.
- A Rerun of a replaced Run reopens it, and it is never replaced again (§1). One that never
  started queues for the slot; one that started does not wait for it, as for any Rerun in a
  concurrency group.
- A Run of fork code no longer shares the repository's slot of its group, and a
  `cancel-in-progress` Run no longer cancels a holder that does not hold the policy. The
  trade: a Run of fork code that an Environment admits (one whose `allowed_refs` lets
  `refs/pull/*` in) can run beside a deploy of the repository's own code to that
  Environment, where it used to wait for it. It gets none of the Environment's secrets or
  cloud identities either way. Every outsider's Run of a group shares the one `fork:` slot.
- A reopened Run (a Rerun or Retry of an ended one) cancels and replaces nothing on its way
  back through admission: it only queues.
