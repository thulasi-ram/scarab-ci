---
title: Scarab vs Argo Workflows
description: Argo Workflows is a general workflow engine for Kubernetes, used for ML, data and CI. Scarab does CI only, from webhook to pull request check. What each does better, and when to run both.
sidebar:
  label: Argo Workflows
---

Argo Workflows runs any graph of containers on Kubernetes: machine learning, data processing, batch
jobs, and CI as well. Scarab runs CI and nothing else. If CI is one of several things you want from
the same engine, use Argo Workflows. If CI is the whole job, Scarab brings the parts around the graph
that you would otherwise write.

Nothing stops you from running both. And if you deploy with Argo **CD**, a different project, Scarab
[works with it](/scarab-ci/usage/deploying-with-argo-cd/).

**Choose Argo Workflows if** you

- run data, ML or batch work, above all with a
  [large fan-out](https://argo-workflows.readthedocs.io/en/latest/running-at-massive-scale/);
- want to start workflows from many kinds of events, through
  [Argo Events](https://github.com/argoproj/argo-events);
- want to write workflows in Python, with [Hera](https://github.com/argoproj-labs/hera);
- want a [CNCF graduated project](https://www.cncf.io/projects/argo/) that lists
  [more than 200 organisations](https://github.com/argoproj/argo-workflows/blob/main/USERS.md) using it.

**Choose Scarab if** you

- want a push to start the pipeline file at that commit, and the pull request to show a check,
  without writing that yourself;
- take pull requests from forks, and need rules for what they may touch;
- want named approvers in front of a deploy;
- can accept beta software.

## Side by side

| | Argo Workflows | Scarab |
|---|---|---|
| Licence | Apache-2.0 | AGPL-3.0 |
| Status | [v4.1.8](https://github.com/argoproj/argo-workflows/releases/tag/v4.1.8), December 2026 | beta |
| Made for | parallel jobs on Kubernetes, of any kind | CI |
| State lives in | Kubernetes objects, with [an optional SQL database](https://argo-workflows.readthedocs.io/en/latest/offloading-large-workflows/) for large workflows and for history | Postgres |
| What a Pod is | a step | a step |
| Files between steps | [artifacts](https://argo-workflows.readthedocs.io/en/latest/walk-through/artifacts/) you declare, in S3 or similar | the whole workspace, along `needs` |
| Starting from a push | [a webhook](https://argo-workflows.readthedocs.io/en/latest/events/) that submits a template stored in the cluster | the webhook reads `.scarab/` at the pushed commit |
| Pull request checks | we found none built in; you can post them from an exit handler | built in |
| Forks | we found no documented rules | no secrets, and [an optional approval](/scarab-ci/usage/fork-run-approval/) |
| Approval | [`suspend`](https://argo-workflows.readthedocs.io/en/latest/walk-through/suspending/), resumed by anyone with permission on the workflow | [approvers named on an Environment](/scarab-ci/usage/environments/) |
| Retry after a failure | [`argo retry`](https://argo-workflows.readthedocs.io/en/latest/cli/argo_retry/), in the same workflow | retry or rerun a step, in the same Run |
| Logs | from the Pod, or your own logging stack | in the bucket, read from the UI, API or CLI |
| Scaling the controller | [one active controller](https://argo-workflows.readthedocs.io/en/latest/scaling/), with a standby; large installs run one per namespace or instance ID | several replicas; one at a time admits new work |

Both resume after a restart. Argo's docs say that if the controller's Pod is lost, "the replacement
Controller Pod will [continue running
Workflows](https://argo-workflows.readthedocs.io/en/latest/high-availability/)". Durability is not
what separates these two.

## Where they differ most

**The distance from a workflow engine to a CI.** To get CI from Argo Workflows you connect webhooks,
store the templates in the cluster, post statuses from an exit handler, decide what forks may do, and
add an artifact store and a log store. That is a reasonable project for a platform team, and it gives
you exactly the CI you want. One person who had done it
[said on Hacker News](https://news.ycombinator.com/item?id=50418942) that they wanted to be "out of the
business of building our own CI product on top of it". Scarab is for people who feel that way.

**Generality.** Argo can loop over ten thousand files, run a daemon beside a workflow, or start a step
from a message queue. Scarab can't, and won't: a pipeline's graph is fixed when the Run is created.
That lets Scarab reject a broken pipeline before any Pod starts, and it makes Scarab a poor data
pipeline tool.

## If you know Argo Workflows

| Argo Workflows | Scarab |
|---|---|
| Workflow | Run |
| WorkflowTemplate | pipeline file in the repository, or [a library](/scarab-ci/usage/libraries/) |
| DAG task and `dependencies` | step and `needs` |
| `withItems` | `matrix` |
| `suspend: {}` | `gate: manual` |
| `suspend` with a duration | `gate: { kind: timer, after: 600 }` |
| output parameters | [results](/scarab-ci/usage/pipeline-syntax/#results--interpolation) |
| input and output artifacts | files follow `needs`; `artifacts:` for what you want to download |
| `retryStrategy` | `retry:` |
| CronWorkflow | `on: cron` |

---

*Checked on 1 January 2027 against Argo Workflows v4.1.8 and Argo Events v1.9.14. Found a mistake?
[Tell us](https://github.com/thulasi-ram/scarab-ci/issues).
[All comparisons](/scarab-ci/compare/).*
