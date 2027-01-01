---
title: Scarab compared with other CI and workflow tools
description: How Scarab compares with Jenkins, Tekton, Argo Workflows, Drone, Woodpecker and Hatchet, which one fits which job, and when Scarab is the wrong choice.
sidebar:
  label: Which one fits?
---

Scarab is a free, self-hosted CI engine for Kubernetes. It reads pipelines from your repository on
GitHub or Forgejo, runs each step in its own Pod, holds deploys until the right person approves
them, and keeps every run in Postgres.

It is also in beta, and has not carried production load yet. Each tool on this page has been used
by more people than Scarab has. If you need something proven today, pick one of them, and the
table below should help you pick.

## Which one fits?

| If you… | Look at | Our comparison |
|---|---|---|
| build on Windows or macOS, or need a plugin for something unusual | Jenkins | [Scarab vs Jenkins](/scarab-ci/compare/jenkins/) |
| want Kubernetes building blocks for your own CI platform, or signed SLSA provenance | Tekton | [Scarab vs Tekton](/scarab-ci/compare/tekton/) |
| run data, ML or batch DAGs, with CI as one job among them | Argo Workflows | [Scarab vs Argo Workflows](/scarab-ci/compare/argo-workflows/) |
| already run Drone and it does what you need | Drone | [Scarab vs Drone](/scarab-ci/compare/drone/) |
| want a small CI on one machine, with or without Kubernetes | Woodpecker | [Scarab vs Woodpecker](/scarab-ci/compare/woodpecker/) |
| run background jobs from your application's own code | Hatchet | [Scarab vs Hatchet](/scarab-ci/compare/hatchet/) |
| have Kubernetes, use GitHub or Forgejo, and want approvals and cloud credentials built into the CI | Scarab | [Run it locally](/scarab-ci/get-started/run-locally/) |

## At a glance

| | Licence | Needs Kubernetes | Made for CI | Pipeline is written in | Waits for a person mid-pipeline |
|---|---|---|---|---|---|
| **Scarab** | AGPL-3.0 | yes | yes | YAML with CEL | yes, with named approvers |
| **Jenkins** | MIT | no | yes | Groovy | yes, the `input` step |
| **Tekton** | Apache-2.0 | yes | building blocks for it | YAML (Kubernetes resources) | with an add-on |
| **Argo Workflows** | Apache-2.0 | yes | one use among several | YAML (Kubernetes resources) | yes, `suspend` |
| **Drone** | Apache-2.0 and source-available editions | no | yes | YAML, Starlark, Jsonnet | approves whole builds |
| **Woodpecker** | Apache-2.0 | no | yes | YAML | approves whole pipelines |
| **Hatchet** | MIT | no | no, background tasks | Python, TypeScript, Go, Ruby | yes, by waiting for an event |

Each cell is sourced on that tool's own page.

## Free as in beer

Scarab is free as in beer: there is no paid edition, no per-user price and no build limit. Every
feature in these docs is in the one version we publish.

It is free as in speech too, under the
[AGPL-3.0](https://github.com/thulasi-ram/scarab-ci/blob/main/LICENSE). If you change Scarab and let
other people use your version over a network, you have to offer them its source. Running it
unmodified for your own company asks nothing of you. Some companies don't allow AGPL software at
all, so check before you spend an afternoon on it. Jenkins, Tekton, Argo Workflows, Woodpecker and
Hatchet have more permissive licences.

You still pay for what it runs on: a Kubernetes cluster, a Postgres, an S3-compatible bucket
and a small volume for a cache.
Our [live demo](https://demo-scarab.ahiravan.dev/) runs on free tiers for $0 a month, so the floor
is low.

## CI engine or workflow engine?

The two look alike, because both run a graph of steps. The difference is what surrounds the graph.

A **CI engine** starts from a commit. It receives the webhook, reads the pipeline file at that
commit, decides what a pull request from a fork may touch, and reports a check back to the forge.
Jenkins, Drone, Woodpecker and Scarab are CI engines.

A **workflow engine** starts from whatever you hand it: an API call, an event, a schedule. Argo
Workflows and Hatchet are workflow engines. You can build a CI on one, and people do. You then own
the webhook handling, the checks and the rules for forks.

Tekton sits between them. Its core is a set of Kubernetes resources, and
[Pipelines-as-Code](https://pipelinesascode.com/) adds the forge half.

A test for which one you need: if every run belongs to a commit, start with a CI engine. If most
of your runs belong to a customer, a dataset or a timer, start with a workflow engine.

## When Scarab is the wrong choice

- You don't run Kubernetes. Scarab has no other backend, and we don't plan one.
- Your code is on GitLab or Bitbucket. Scarab has adapters for GitHub and Forgejo only.
- You build for macOS or Windows. Every step is a Linux container.
- You need signed SLSA provenance. Scarab doesn't produce it yet.
- You need a tool with years of production behind it, or a vendor to call.

## How we wrote these pages

We make Scarab, so read them with that in mind. We checked the other tools' docs, releases and
source on 1 January 2027, and we link what we read. We did not run benchmarks, and for the other
tools we worked from their documentation, not from running them in production.

All of these projects are moving. If something here is wrong or out of date, please
[tell us](https://github.com/thulasi-ram/scarab-ci/issues), above all if you work on the project we
got wrong.
