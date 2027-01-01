---
title: Scarab vs Woodpecker CI
description: Woodpecker is small, community-run and works with six forges on almost any machine. Scarab needs Kubernetes, and adds approval steps, single-step reruns and cloud credentials. How to choose.
sidebar:
  label: Woodpecker
---

[Woodpecker](https://woodpecker-ci.org/) is the CI that Scarab owes the most to, and for many teams it
is the right answer. Its README says an idle server takes about 100 MB of RAM and an agent 30 MB. It
starts with SQLite, runs on a Raspberry Pi, and has been the main CI at Codeberg for years.

Scarab asks for more: Kubernetes, Postgres and a bucket. What you get for that is a pipeline that can
stop halfway for an approval, a single step you can run again, and cloud credentials without stored
keys.

**Choose Woodpecker if** you

- want a CI on one machine, or don't run Kubernetes;
- use GitLab, Gitea or Bitbucket. It supports [six
  forges](https://woodpecker-ci.org/docs/administration/configuration/forges/overview), and GitHub and
  Forgejo are two of them;
- build on [Windows, macOS, BSD or an unusual
  CPU](https://woodpecker-ci.org/docs/administration/installation/supported-platforms);
- want a permissive licence and a community project that [elects its
  owners](https://github.com/woodpecker-ci/.github/blob/main/GOVERNANCE.md).

**Choose Scarab if** you

- already run Kubernetes, and use GitHub or Forgejo;
- want a deploy to wait for a named person in the middle of a pipeline;
- want to rerun one step without the ones before it;
- want org rules, such as "no deploys from a fork", kept outside the pipeline file;
- can accept beta software.

## Side by side

| | Woodpecker | Scarab |
|---|---|---|
| Licence | Apache-2.0; it "[will stay free and open source forever](https://woodpecker-ci.org/about)" | AGPL-3.0 |
| Status | [v3.21.0](https://github.com/woodpecker-ci/woodpecker/releases/tag/v3.21.0), November 2026 | beta |
| Runs on | Docker, Kubernetes, or [directly on the host](https://woodpecker-ci.org/docs/administration/configuration/backends/local) | Kubernetes |
| State lives in | [SQLite, Postgres or MySQL](https://woodpecker-ci.org/docs/administration/configuration/server) | Postgres, and an S3-compatible bucket |
| Pipeline | `.woodpecker/*.yaml` | `.scarab/*.yaml`, with CEL expressions |
| On Kubernetes | [one Pod per step](https://woodpecker-ci.org/docs/administration/configuration/backends/kubernetes), sharing a volume | one Pod per step, no shared volume |
| The shared volume | ReadWriteMany by default; ReadWriteOnce is a setting | none |
| Approval | [for a whole pipeline](https://woodpecker-ci.org/docs/usage/security-boundaries), before it starts; on for forks by default | in front of any step, by [approvers named on an Environment](/scarab-ci/usage/environments/) |
| Rerun | the pipeline | a step, and the steps after it |
| Cloud credentials without stored keys | not built in ([discussion](https://github.com/woodpecker-ci/woodpecker/discussions/2285)) | [cloud identities](/scarab-ci/usage/cloud-identities/) |
| Run a pipeline on your laptop | [`woodpecker-cli exec`](https://woodpecker-ci.org/docs/usage/local-execution) | `scarab validate` checks the file; running it takes a server |
| Add-ons | container plugins, and most of Drone's | [libraries](/scarab-ci/usage/libraries/) and a few plugins |

Woodpecker is ahead of us on that second-to-last row. Running a pipeline with no server at all is a good
way to debug one.

## Where they differ most

**The workspace decides the rest.** In Woodpecker the steps of a workflow share one workspace. It is
simple and quick, and it is the reason a step can't be rerun alone. A maintainer
[explains it](https://github.com/woodpecker-ci/woodpecker/issues/6118): "Restarting a single step is not
possible as they share the workspace."

Scarab saves the files at the end of each step and gives the next step its own copy. So a rerun of step
four can start from what step three left behind. The cost is the copying, which we
[measured](/scarab-ci/articles/sharing-files-between-pods/).

**Approvals answer different questions.** Woodpecker's asks "should this code run on our machines?", before
the pipeline starts. Scarab has that one too, for forks, but
the defaults differ: Woodpecker holds a fork's pull request, and Scarab runs it without secrets unless an
org admin sets [Fork Run approval](/scarab-ci/usage/fork-run-approval/) to `all`. It also has a second: "should this build go to
production?", asked after the tests pass. Woodpecker users have
[asked for it](https://github.com/woodpecker-ci/woodpecker/discussions/3638), and there are workarounds in
that thread.

**Many backends, or one.** Woodpecker supports Docker, Kubernetes and plain hosts with the same workflow
files. Scarab supports Kubernetes only, so it can rely on what Kubernetes has: resource requests, node
placement, Pod security. That is a trade. Woodpecker's choice is why it runs in places Scarab never will.

## If you know Woodpecker

| Woodpecker | Scarab |
|---|---|
| `.woodpecker/*.yaml` | `.scarab/*.yaml` |
| workflow | pipeline |
| `steps` with `commands` | `steps` with `command` |
| `depends_on` between steps | `needs` |
| `depends_on` between workflows | `on: upstream`, or one pipeline with `needs` |
| `when` with `event`, `branch`, `path` | `on:` and `when:`, in CEL |
| `matrix` for a workflow | `matrix` for a step |
| `services` | `services:` on the pipeline, and `uses:` on each step that needs it; or on one step, for that step only |
| `from_secret` | `secrets:`, delivered as files unless you ask for a variable; the pipeline must name an `environment:` |
| plugin with `settings` | a library, used with `invoke` and `with` |
| `Require approval for: forks` | [Fork Run approval](/scarab-ci/usage/fork-run-approval/) set to `all` |

A pipeline that tests, then waits for approval, then deploys:

```yaml
# .scarab/deploy.yaml
name: deploy
on:
  push: { when: "event.branch == 'main'" }
environment: prod

steps:
  - id: checkout
    invoke: lib:scarab-ci::source::clone

  - id: test
    image: rust:1-bookworm
    needs: [checkout]
    security: { run_as_root: true }
    command: ["cargo", "test"]

  - id: approve
    gate: manual
    needs: [test]

  - id: ship
    image: google/cloud-sdk:slim
    needs: [test, approve]
    deploy: true
    identities: [deploy-gcp]
    security: { run_as_root: true }
    command: ["sh", "deploy/ship.sh"]
```

An org admin sets up two things first: the [clone library](/scarab-ci/usage/libraries/#install-scarabs-clone-library)
and the `deploy-gcp` [cloud identity](/scarab-ci/usage/cloud-identities/).

A Rerun starts from saved files, which Scarab [keeps for 14 days](/scarab-ci/get-started/deploy-helm/#what-the-data-depot-keeps)
by default. After that, it runs the earlier steps again.

Woodpecker is moving quickly. Work on
[restarting failed workflows](https://github.com/woodpecker-ci/woodpecker/pull/7354) and on
[recovering after an agent restarts](https://github.com/woodpecker-ci/woodpecker/pull/6077) was open when
we wrote this, so check whether it has landed.

---

*Checked on 1 January 2027 against Woodpecker v3.21.0. Found a mistake?
[Tell us](https://github.com/thulasi-ram/scarab-ci/issues).
[All comparisons](/scarab-ci/compare/).*
