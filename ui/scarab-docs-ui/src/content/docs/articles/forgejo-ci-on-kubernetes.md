---
title: 'Forgejo CI on Kubernetes: your options in 2027'
description: Four ways to run CI for a Forgejo instance on Kubernetes. Forgejo Actions with Docker-in-Docker or the new runner plugins, Woodpecker, Tekton Pipelines-as-Code, and Scarab, with what each asks of your cluster.
sidebar:
  label: Forgejo CI on Kubernetes
---

*1 January 2027*

You run [Forgejo](https://forgejo.org/) and you have a Kubernetes cluster. You would like a push to start
some Pods. There are four ways to do it that we know of, and one of them is ours.

The short version:

- **Want GitHub Actions syntax?** Forgejo Actions.
- **Want something small that works today?** Woodpecker.
- **Already run Tekton?** Pipelines-as-Code.
- **Want deploy approvals and cloud credentials built in, and fine with a beta?** Scarab.

## Forgejo Actions

It is built into Forgejo, your workflows look like GitHub's, and many existing actions work. Start here unless
you have a reason not to.

The catch is the runner. [Forgejo Runner](https://code.forgejo.org/forgejo/runner) has no Kubernetes backend
of its own. Its [Kubernetes example](https://code.forgejo.org/forgejo/runner/src/branch/main/examples/kubernetes)
runs the runner in a Pod with Docker inside it, and the README is frank about it: Docker-in-Docker needs a
`privileged` Pod, which "has the potential for a malicious application to break out of the container
context". On a cluster where you trust everyone who can push, that may be fine. Many clusters forbid
privileged Pods.

This is changing. A [pull request for a native Kubernetes
backend](https://code.forgejo.org/forgejo/runner/pulls/1472) was closed in August 2026 in favour of a
[plugin interface](https://code.forgejo.org/forgejo/runner/pulls/1500), which came out in runner v13.1.0 that
month. A maintainer's reason is a good one: they didn't want to need "maintainers who understand k8s deeply".
The interface is marked alpha and experimental, so a Kubernetes plugin built on it can break between releases.
If you want Actions syntax and real Pods, that is the work to watch.

## Woodpecker

[Woodpecker](https://woodpecker-ci.org/) supports Forgejo and has a
[Kubernetes backend](https://woodpecker-ci.org/docs/administration/configuration/backends/kubernetes) that
runs each step as its own Pod. It doesn't need Docker on the nodes. Codeberg, the best-known Forgejo host, uses
Woodpecker as its main CI.

Check your storage first. The steps share a volume that is ReadWriteMany by default. If your cluster has no
such storage, there is a setting for ReadWriteOnce.

What it doesn't have is an approval in the middle of a pipeline, or a rerun of a single step
([more on the differences](/scarab-ci/compare/woodpecker/)).

## Tekton with Pipelines-as-Code

[Pipelines-as-Code](https://pipelinesascode.com/) reads Tekton pipelines from `.tekton/` in your repository.
It [works with Forgejo](https://pipelinesascode.com/docs/providers/forgejo/) as a tech preview, through a
webhook and an access token.

If you have Tekton already, this is the natural choice. Installing Tekton only to get CI for a few
repositories is more work than the other three ([Scarab vs Tekton](/scarab-ci/compare/tekton/)).

## Scarab

Scarab is our project. It runs each step as a Pod without Docker or privileged Pods, and it doesn't need
ReadWriteMany storage, because files go through an S3-compatible bucket. It needs that bucket, and a Postgres.

To connect a Forgejo:

1. [Install the chart](/scarab-ci/get-started/deploy-helm/).
2. In the org's settings, add a Forgejo connection with an access token.
3. Enable a repository. Scarab [registers the webhook](/scarab-ci/get-started/deploy-helm/#forgejo-webhooks)
   for you.
4. Commit a file such as this one as `.scarab/ci.yaml`, and push.

```yaml
name: ci
on:
  push: { when: "event.branch == 'main'" }
  pull_request: {}

steps:
  - id: checkout
    invoke: lib:scarab-ci::source::clone   # an org admin installs this once

  - id: test
    image: rust:1-bookworm
    needs: [checkout]
    security: { run_as_root: true }        # the image's user is root
    command: ["cargo", "test"]
```

<figure style="max-width: 30rem">

![The Add forge connection form with Forgejo or Codeberg selected, an instance URL and an access token](../../../assets/chronicle-forgejo.jpg)

<figcaption>Step 2, the connection form.</figcaption>
</figure>

The result shows up on the commit in Forgejo as `scarab/ci`.

What we have tested: our end-to-end suite starts a real Forgejo in the cluster, connects it, pushes, and
checks that a Run starts. It doesn't check that the status arrives back on the commit; we have only done that
by hand. Skipping work by changed files on a push needs Forgejo 16.0.1 or later. And Scarab is in beta, so
don't make it the only thing between you and a release yet.

## Side by side

| | Forgejo Actions | Woodpecker | Tekton + PaC | Scarab |
|---|---|---|---|---|
| Runs as Pods | a Pod per job is possible, with an experimental plugin | yes, a Pod per step | yes, a Pod per Task | yes, a Pod per step |
| Needs privileged Pods | for the Docker-in-Docker example | no | no | no |
| Extra storage | none | a volume, ReadWriteMany by default | a volume, for files between Tasks | a bucket, and a ReadWriteOnce volume for the cache |
| Database | Forgejo's own | SQLite, or Postgres or MySQL | none; Kubernetes stores it | Postgres |
| Forgejo support is | built in | supported | tech preview | supported, in beta |
| Workflow syntax | GitHub Actions | its own YAML | Tekton resources | its own YAML |
| Licence | GPL-3.0 | Apache-2.0 | Apache-2.0 | AGPL-3.0 |

Building container images is a separate question, and on any of these it may need more privilege than the
steps do. For Scarab, see [Building an image](/scarab-ci/usage/pipeline-syntax/#building-an-image).

If you run Forgejo CI on Kubernetes some fifth way, [we'd like to
hear about it](https://github.com/thulasi-ram/scarab-ci/issues).
