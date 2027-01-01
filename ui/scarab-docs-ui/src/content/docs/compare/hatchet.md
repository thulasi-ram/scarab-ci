---
title: Scarab vs Hatchet
description: Hatchet runs background tasks, AI agents and durable workflows from your application's code. Scarab is a CI engine. Both use Postgres, and they do different jobs. Which one you need, and when you might want both.
sidebar:
  label: Hatchet
---

These two are neighbours more than rivals. [Hatchet](https://github.com/hatchet-dev/hatchet) calls
itself "an orchestration engine for background tasks, AI agents, and durable workflows". Scarab is a CI
engine. They get compared because both keep their state in Postgres and both run steps in a graph.

If the work starts in your application (a user signs up, a document needs processing, an agent has a job
to do), use Hatchet. If the work starts with a commit, use a CI engine. A company could run both and never
find them in each other's way.

**Choose Hatchet if** you

- write tasks in Python, TypeScript, Go or Ruby, next to the code that calls them;
- care about latency. Its docs say a task is often dispatched in under 50 ms, while Scarab starts a Pod
  for each step, which takes seconds;
- need high volume, fairness between customers, or rate limits;
- want [a managed cloud](https://hatchet.run/pricing), or an MIT-licensed server that doesn't need
  Kubernetes.

**Choose Scarab if** you

- want to build, test and deploy code from GitHub or Forgejo;
- need checks on pull requests, and rules for forks;
- need approvals in front of production;
- can accept beta software.

## Side by side

| | Hatchet | Scarab |
|---|---|---|
| Made for | background tasks, agents, durable workflows | CI |
| Licence | MIT, and a paid cloud | AGPL-3.0, no paid version |
| Status | [v0.123.4](https://github.com/hatchet-dev/hatchet/releases), December 2026, with customers in production | beta |
| State lives in | [Postgres](https://docs.hatchet.run/v1/architecture-and-guarantees), with RabbitMQ as an option | Postgres, and an S3-compatible bucket |
| What runs a step | [a worker process you keep running](https://docs.hatchet.run/v1/workers) | a new Pod, from any image |
| Written in | your language, through an SDK | YAML with CEL, in the repository |
| Data between steps | return values | files, and small named results |
| GitHub | [receives webhooks](https://docs.hatchet.run/cookbooks/webhooks-github); checkout and checks are yours to write | webhook, checkout, checks and fork rules built in |
| Waiting for a person | [a durable wait for an event](https://docs.hatchet.run/v1/durable-event-waits) | [a gate with named approvers](/scarab-ci/usage/environments/) |
| Running a step twice | possible, so [make tasks idempotent](https://docs.hatchet.run/v1/architecture-and-guarantees) | possible after a retry, so the same advice holds |

Both servers are designed to restart without losing track of the work.

## Can you build a CI on Hatchet?

Yes. Hatchet's docs list ["CI/CD-style
workflows"](https://docs.hatchet.run/v1/directed-acyclic-graphs) among the uses of its graphs, and a
graph of build, test and deploy is a natural fit.

You would write the rest: check out the commit, run untrusted code somewhere safe, post a status to
GitHub, decide what a fork's pull request may see, keep the logs, and hand out cloud credentials. If your
builds are unusual, or your product *is* a build service, that control could be worth it. For an ordinary
team that wants its tests to run on each push, it is a lot to own.

## Can you run background jobs on Scarab?

You can start a pipeline from the API, or on a schedule, and some teams will use that for a nightly backup
or a one-off migration. We wouldn't put customer work on it. Every step starts a Pod, schedules fire at
most every five minutes, and nothing in Scarab knows who your customers are. Hatchet, or a job queue in
your own language, will serve you better.

---

*Checked on 1 January 2027 against Hatchet v0.123.4. Found a mistake?
[Tell us](https://github.com/thulasi-ram/scarab-ci/issues).
[All comparisons](/scarab-ci/compare/).*
