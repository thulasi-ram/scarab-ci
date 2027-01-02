---
title: Chronicle
description: How Scarab got to be the way it is, in order. What we chose, what we built and deleted, and what we got wrong.
sidebar:
  label: Start here
---

How Scarab got to be the way it is, oldest first. Most of these are about a time we changed our minds.

The dates are when things happened. We wrote most of it up later, and each article says when it was published.

## Choosing what to leave out

**12 July 2026.** The first commit has 30 design decisions in it and no product. One of them is that
[Kubernetes is the only place you can deploy it](/scarab-ci/tech/adr/0005-tenancy-and-k8s-only/). No Docker socket, no SSH.
If you don't have a cluster, Scarab isn't for you, and we'd rather say so on day one. (There is a local executor, for
development and tests.)

It also hands us our first problem. Steps in separate Pods don't share a disk.

## Moving files

**July to August 2026.** We measure, guess wrong about which half is slow, and build 10,000 lines to speed up the
fast half.\
→ [Passing files between CI steps on Kubernetes without a shared volume](/scarab-ci/articles/sharing-files-between-pods/)

**3 August 2026.** The service that carries those files needs to survive losing a replica. We write one rule in place
of a replication protocol, and find our own code breaking it.\
→ [The cache that isn't allowed to matter](/scarab-ci/articles/the-cache-rule/)

## Saying no to something that worked

**28 October 2026.** The deployments board is six days old, tested and merged. It is also turning us into a
different product.\
→ [We built a deployment tracker, merged it, and deleted it](/scarab-ci/articles/deleting-the-deployment-tracker/)

## When something stops halfway

A server can stop between any two lines of code. These are two places where that mattered.

**1 November 2026.** A leader is paused, replaced, and wakes up with a write still in its hand. The fix takes three
tries.\
→ [The leader that came back](/scarab-ci/articles/the-leader-that-came-back/)

**22 November 2026.** A webhook is marked as done before it is, and pressing Redeliver does nothing.\
→ [The webhook that was only half delivered](/scarab-ci/articles/half-delivered-webhooks/)

## Trying every order

**1 December 2026.** Reviewers find five bugs in the same corner. We write a model of it, to see if a program would have
found them.\
→ [A model checker found four bugs our tests missed](/scarab-ci/articles/four-bugs-from-a-model-checker/)

**25 December 2026.** The model has passed for three weeks. We split one of its moves in two and find what it was
hiding.\
→ [Model checking a race in 72 lines of Rust](/scarab-ci/articles/model-checking-a-race/)

## Checking our own claims

**1 January 2027.** Our README says two other tools lose builds when they restart. We go and read the issues it links to.\
→ [What happens to a running build when the CI server restarts?](/scarab-ci/articles/ci-server-restart/)

## Not a chapter, but useful

- [Forgejo CI on Kubernetes: your options in 2027](/scarab-ci/articles/forgejo-ci-on-kubernetes/). Four ways to do it,
  and what each asks of your cluster.
- [How Scarab compares](/scarab-ci/compare/) with six other tools, and when to choose them.
- [Every design record](/scarab-ci/tech/adr/readme/), including the ones we reversed.
