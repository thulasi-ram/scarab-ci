---
title: Scarab vs Drone
description: Drone CI is still maintained in 2026 and runs without Kubernetes. Its free and commercial editions differ, and its Kubernetes runner is in beta. How it compares with Scarab, and how the concepts map.
sidebar:
  label: Drone
---

Drone made "every step is a container, and the config is a short YAML file in your repo" feel
obvious. Woodpecker started as a fork of it, and Scarab's design learned from both. If Drone runs your
builds today and you are happy, you don't need to leave: it still gets releases, with
[v2.28.4](https://github.com/harness/harness/releases/tag/v2.28.4) out on 29 December 2026.

Scarab is worth a look if you run your builds on Kubernetes, where Drone's own docs say
[its runner is in beta](https://docs.drone.io/runner/kubernetes/overview/), or if Drone's licence
doesn't suit you.

**Choose Drone if** you

- don't want Kubernetes: one server with SQLite and a Docker runner is a complete install;
- build on Windows or macOS machines, or [over SSH](https://docs.drone.io/runner/overview/);
- use GitLab, Bitbucket, Gitea or another of [its supported
  providers](https://docs.drone.io/server/provider/);
- generate pipelines with [Starlark or Jsonnet](https://docs.drone.io/pipeline/scripting/).

**Choose Scarab if** you

- run on Kubernetes and want that to be the main path;
- use GitHub or Forgejo;
- want to rerun one step, or hold one step until someone approves;
- want every feature under one open-source licence, and can accept beta software.

## Is Drone free?

It depends on the edition, and the sources don't quite agree, so read them yourself:

- The **Community Edition** is Apache-2.0. Drone's docs say there is
  ["no official distribution"](https://docs.drone.io/enterprise/) of it: you build it yourself. It leaves
  out the Kubernetes runner, cron, organisation secrets and several other features.
- The **Enterprise Edition** is the one in the published images. The
  [docs](https://docs.drone.io/enterprise/) say it is under the Polyform Small Business licence, free for
  companies under $1 million in annual revenue, with a 5,000-build trial for others. The
  [LICENSE file](https://github.com/harness/harness/blob/drone/LICENSE) names a "Drone Non-Commercial
  License" that limits commercial use to a 32-day trial.
- **Harness Open Source**, from the same repository's `main` branch, is Apache-2.0. It is a larger
  product with code hosting, and its README says the aim is to reach parity with Drone over time.

Scarab is free as in beer, with one edition under the AGPL-3.0. Whether AGPL suits your company is its
own question ([more on that](/scarab-ci/compare/#free-as-in-beer)).

## Side by side

| | Drone | Scarab |
|---|---|---|
| Status | maintained; 2.28.4, December 2026 | beta |
| Runs on | Docker, a plain host, SSH, VMs; Kubernetes [in beta](https://docs.drone.io/runner/kubernetes/overview/) | Kubernetes |
| State lives in | [SQLite, Postgres or MySQL](https://docs.drone.io/server/storage/database/) | Postgres, and an S3-compatible bucket |
| Pipeline | `.drone.yml`, Starlark or Jsonnet | `.scarab/*.yaml`, with CEL expressions |
| On Kubernetes | one Pod for the whole pipeline | one Pod per step |
| Files between steps | a volume the steps share | each step inherits the files of the steps it `needs` |
| Approval | for a whole build, [when the config's signature doesn't verify](https://docs.drone.io/signature/) | in front of any step, by [approvers named on an Environment](/scarab-ci/usage/environments/) |
| Deploys | [promotion](https://docs.drone.io/promote/): a new build for a target environment | `deploy: true`, in a Run an Environment governs |
| Rerun | [the build](https://docs.drone.io/cli/build/drone-build-restart/) | a step, and the steps after it |
| Secrets | in Drone, or [from Vault, AWS or Kubernetes](https://docs.drone.io/secret/external/) | in Scarab, encrypted in Postgres |
| Cloud credentials without stored keys | we found nothing in the docs | [cloud identities](/scarab-ci/usage/cloud-identities/) |

## Where they differ most

**Restarts on Kubernetes.** Drone's docs say its Kubernetes runner "must not be restarted while
pipelines are running": a running pipeline would be "stuck in a running state, and the associated Pod
must be manually removed". When Scarab's server restarts, it finds the step's Pod again and carries on.
We test that on a local cluster with a server killed mid-step. We haven't tested a server moving to
another node. Our article on
[CI server restarts](/scarab-ci/articles/ci-server-restart/) covers seven tools.

**One Pod or many.** Drone puts the whole pipeline in one Pod, so steps share files for free, and the
Pod needs a node with room for all of it. Scarab starts a Pod per step and copies files between them.
That is slower for many tiny steps. It lets each step ask for its own resources, and run again alone.

## If you know Drone

| Drone | Scarab |
|---|---|
| `.drone.yml` | `.scarab/ci.yaml` |
| `kind: pipeline` | a file in `.scarab/` |
| `steps` with `commands` | `steps` with `command` |
| `depends_on` | `needs` |
| `trigger` and `when` | `on:` and `when:` |
| `services` | `services:` on the pipeline, and `uses:` on each step that needs it; or on one step, for that step only |
| `from_secret` | `secrets:`, delivered as files unless you ask for a variable; the pipeline must name an `environment:` |
| plugin with `settings` | [a library](/scarab-ci/usage/libraries/), used with `invoke` and `with` |
| `drone build promote` | a pipeline with `environment:` and `deploy: true` |
| protected repository | [Fork Run approval](/scarab-ci/usage/fork-run-approval/) set to `all`, and [Policies](/scarab-ci/usage/policies/) |

One difference will catch you first: steps in a Drone pipeline run in order by default, and steps in
Scarab run in parallel unless one `needs` another.

A Rerun starts from saved files, which Scarab [keeps for 14 days](/scarab-ci/get-started/deploy-helm/#what-the-data-depot-keeps)
by default. After that, it runs the earlier steps again.

If you want to stay close to Drone and don't need Kubernetes, look at
[Woodpecker](/scarab-ci/compare/woodpecker/) before Scarab. It is the shorter move.

---

*Checked on 1 January 2027 against Drone 2.28.4. Found a mistake?
[Tell us](https://github.com/thulasi-ram/scarab-ci/issues).
[All comparisons](/scarab-ci/compare/).*
