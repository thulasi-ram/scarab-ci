---
title: Scarab vs Jenkins
description: Jenkins runs anywhere and has a plugin for almost everything. Scarab runs only on Kubernetes and builds approvals, secrets and cloud credentials in. What each does better, and how the concepts map.
sidebar:
  label: Jenkins
---

Jenkins is the better choice if you need Windows or macOS builds, a source host Scarab doesn't
support, or one of its two thousand plugins. Scarab is worth a look if everything you build runs in
containers on Kubernetes and you would rather have one Helm release than a controller and a set of
plugins to keep in step.

If your Jenkins works and nobody complains about it, we wouldn't move.

**Choose Jenkins if** you

- build on [Windows](https://www.jenkins.io/doc/book/platform-information/support-policy-windows/),
  macOS or any machine that runs Java;
- rely on [plugins](https://plugins.jenkins.io/) for tools that Scarab has never heard of;
- want pipelines in a programming language, shared through
  [Shared Libraries](https://www.jenkins.io/doc/book/pipeline/shared-libraries/);
- want a project with a long record, foundation governance, and vendors who sell support.

**Choose Scarab if** you

- already run Kubernetes, and use GitHub or Forgejo;
- want deploy approvals, scoped secrets and short-lived cloud credentials without choosing plugins
  for them;
- can live with beta software.

## Side by side

| | Jenkins | Scarab |
|---|---|---|
| Licence | [MIT](https://github.com/jenkinsci/jenkins/blob/master/LICENSE.txt) | AGPL-3.0 |
| Status | LTS 2.580.3, [November 2026](https://www.jenkins.io/changelog-stable/) | beta |
| Runs on | any OS with Java, with or without Kubernetes | Kubernetes |
| State lives in | files under the controller's `JENKINS_HOME` | Postgres, and an S3-compatible bucket |
| Pipeline | `Jenkinsfile`, in [Groovy](https://www.jenkins.io/doc/book/pipeline/) | `.scarab/*.yaml`, with CEL expressions |
| On Kubernetes | [one Pod per agent](https://github.com/jenkinsci/kubernetes-plugin), usually shared by many steps | one Pod per step |
| Files between steps | the agent's workspace; [`stash`](https://www.jenkins.io/doc/pipeline/steps/workflow-basic-steps/) between agents | each step inherits the files of the steps it `needs` |
| Approval | [`input`](https://www.jenkins.io/doc/pipeline/steps/pipeline-input-step/), with an optional `submitter` list in the Jenkinsfile | [an Environment](/scarab-ci/usage/environments/) names the approvers, outside the pipeline file |
| Run part of a build again | [from a top-level stage](https://www.jenkins.io/doc/book/pipeline/running-pipelines/) of a Declarative Pipeline, as a new build | from any step, in the same Run |
| Cloud credentials without stored keys | [a plugin](https://github.com/jenkinsci/oidc-provider-plugin) | [cloud identities](/scarab-ci/usage/cloud-identities/), with a plugin for AWS |
| Fork pull requests | [trust settings](https://github.com/jenkinsci/github-branch-source-plugin) per repository source | no secrets, and [an optional approval](/scarab-ci/usage/fork-run-approval/) before anything runs |

Both survive a restart of the controller. Jenkins documents that a Pipeline can "survive both
planned and unplanned restarts", with
[durability settings](https://www.jenkins.io/doc/book/pipeline/scaling-pipeline/) that trade some of
that for speed. So this is not a reason to switch.

## Where they differ most

**Who can change the rule that guards production.** In Jenkins the `input` step and its
`submitter` list are part of the Jenkinsfile, so whoever can merge a change to that file can change
who approves. A Shared Library or folder permissions can tighten this. In Scarab, `prod` is an object
an org admin owns. A pipeline asks to run in it. Once `prod` has approvers, the Environment puts a gate in front of
any step that deploys or uses its credentials, even if the YAML leaves the gate out.

**Where extra features come from.** In Jenkins they come from plugins, which is why it can do so
much. The price is upkeep: the
[Configuration as Code](https://github.com/jenkinsci/configuration-as-code-plugin) README says that
"both Jenkins and its plugins require some tuning". Scarab has a few plugins of its own (AWS, Argo
CD, MCP) and builds the rest in. That leaves less to look after, and less you can add.

## If you know Jenkins

| Jenkins | Scarab |
|---|---|
| `Jenkinsfile` | `.scarab/ci.yaml` |
| stage, step | step (a container and a command) |
| `parallel` | steps with no `needs` between them run in parallel |
| `input` | `gate: manual`, or an Environment's own gate |
| Shared Library | [a library](/scarab-ci/usage/libraries/), used with `invoke` |
| `stash` and `unstash` | nothing to write: files follow `needs` |
| `archiveArtifacts` | `artifacts:` |
| `withCredentials` | `secrets:` on the step that needs them; the pipeline must name an `environment:` |
| `cron` trigger | `on: cron` |

## An example

This pipeline tests every push to `main`, waits for approval, and deploys:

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

## Moving

There is no converter. A Jenkinsfile is a program, and we don't think an automatic translation would
give you a pipeline you'd want to keep. Move one small repository first, and leave Jenkins running
beside it.

---

*Checked on 1 January 2027 against Jenkins LTS 2.580.3. Found a mistake?
[Tell us](https://github.com/thulasi-ram/scarab-ci/issues).
[All comparisons](/scarab-ci/compare/).*
