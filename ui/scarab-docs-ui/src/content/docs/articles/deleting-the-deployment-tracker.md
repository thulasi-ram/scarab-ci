---
title: We built a deployment tracker, merged it, and deleted it
description: Scarab kept a record of what was live in every environment for six days. Why a CI system shouldn't, what we deleted, and the one need that was left.
sidebar:
  label: The deployment tracker we deleted
---

*Published 2 January 2027. The decision is from 28 October 2026.*

We deleted our deployments board six days after we started building it.

It showed what was live in each environment, which run had put
it there, and whether somebody had changed it by hand since. An Argo CD plugin fed it.

<figure>

![The old Deployments page: for each target in production and staging, the live version, the run that made it live, and what is in flight](../../../assets/chronicle-deployments-board.jpg)

<figcaption>The board, started again from the old code with demo data. “Unexplained” means no run asked for the version that is live.</figcaption>
</figure>

The first commit was on 22 October 2026. The one that removed it was on the 28th.

## It worked

The code wasn't the problem. The core of it was about 1,300 lines with 13 numbered rules, such as "at most one
version is live per target" and "no report is lost". Twelve of them had a property test, which
feeds in random sequences of requests and reports and checks the rule after each one. The type system enforced the
other. Those tests found six
ordering bugs while we were building.

Then we looked at the finished screen and at what the roadmap said came next: a resync button, promote and abort
for rollouts, more buttons on each target.

Each of those was a sensible next step, and together they made a CD tool. Argo CD, Flux, Kargo and Spinnaker
already answer "what is in production", and they can see the cluster while they do it. We would have been
answering from reports, second-hand.

## Three ways out

**Keep it, and promise to stop there.** We could have written down that Scarab only watches. But a record of
what is live was the part we objected to, and the promise left it in place.

**Move it into the plugin.** This sounds tidy. But a run could wait on "is my version live?", and answering that
means matching reports to requests, which *is* the record. Every CD plugin would have had to
rebuild those 13 rules, including the ones that took us six bugs to get right.

**Delete it.** The commit removed 11,482 lines, tests included, and added 799.

We also turned down a separate `scarab-cd` product. That would have been the same CD tool in another repository.

## The need that was left

Deleting the board didn't delete the reason people wanted it. With GitOps, a deploy step succeeds when its
commit is merged. Argo CD applies it later, and that can still fail: an image that can't be pulled, a migration
that breaks. The run is green and production isn't.

So a run has to be able to wait until its change is live. That turned out to need no record at all, only a step
that blocks:

```yaml
steps:
  - id: bump
    image: registry.example.com/ci/gitops-bump:1.0
    deploy: true
    # ...commits the new image to the gitops repository
  - id: live
    image: registry.example.com/ci/argocd-jq:v2.13.0
    needs: [bump]
    # ...asks Argo CD until the change is live or has failed
```

[Deploying with Argo CD](/scarab-ci/usage/deploying-with-argo-cd/) has the whole script, with the two ways a
plain `argocd app wait` gets this wrong. Later we added a plugin gate that does the same wait without holding a Pod.

## What it cost

- **Three releases had it.** 0.2.0, 0.2.1 and 0.2.2 all shipped with the board. Upgrading to 0.3.0
  deleted the stored records, and a pipeline that used the old settings stopped passing its check.
- **Scarab can't see what happens after a run ends.** A deploy that falls over an hour later, or a hotfix applied by
  hand, is for the CD tool to report.
- **We lost a lock.** The tracker stopped two repositories from deploying one service at the same time.
  The concurrency groups we kept only work inside one repository.

The rule we wrote down afterwards: Scarab runs and governs the run that deploys, and keeps no state about deployments
between runs.

The old code is at the tag
[`archive/deployment-record`](https://github.com/thulasi-ram/scarab-ci/tree/archive/deployment-record) if you
want to see it, and the full argument is in
[the design record](/scarab-ci/tech/adr/0074-deployments-leave-core/).
