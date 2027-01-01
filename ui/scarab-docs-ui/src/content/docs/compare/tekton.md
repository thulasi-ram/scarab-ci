---
title: Scarab vs Tekton
description: Tekton gives you Kubernetes building blocks for a CI platform, with signed provenance. Scarab is one CI you install and use. What each does better, with Pipelines-as-Code included in the comparison.
sidebar:
  label: Tekton
---

Tekton is a set of Kubernetes resources for building a CI/CD platform. Scarab is a CI you install.
If you have a platform team that wants to choose each part, Tekton gives it more to work with. If you want webhooks, checks, approvals, logs and a login that were built as one product, that is
what Scarab is for.

The comparison that matters is with Tekton **plus**
[Pipelines-as-Code](https://pipelinesascode.com/), which reads pipelines from `.tekton/` in your
repository and reports checks to the forge. Tekton Pipelines alone doesn't try to do that.

**Choose Tekton if** you

- need signed [SLSA provenance](https://tekton.dev/docs/chains/slsa-provenance/), which Tekton
  Chains produces and Scarab doesn't yet;
- host code on GitLab or Bitbucket, which Pipelines-as-Code supports;
- want pipelines to be Kubernetes resources that your existing tools can manage;
- want a CNCF project with [large users](https://github.com/tektoncd/community/blob/main/adopters.md)
  and LTS releases, or already have it through OpenShift Pipelines.

**Choose Scarab if** you


- want to rerun one failed step and keep the results of the others;
- want approvals tied to an environment such as `prod`;
- use GitHub or Forgejo, and can accept beta software.

## Side by side

| | Tekton | Scarab |
|---|---|---|
| Licence | Apache-2.0, a [CNCF incubating project](https://www.cncf.io/projects/tekton/) | AGPL-3.0 |
| Status | Pipelines [v1.20.0](https://github.com/tektoncd/pipeline/releases/tag/v1.20.0), December 2026 | beta |
| Installing it | the [Tekton Operator](https://github.com/tektoncd/operator/blob/main/docs/TektonConfig.md) installs Pipelines, Triggers, Dashboard, Results (history) and Chains (provenance), and Pipelines-as-Code if you ask | one chart; you bring Postgres and a bucket |
| State lives in | Kubernetes objects, so etcd | Postgres |
| What a Pod is | [a Task](https://tekton.dev/docs/pipelines/tasks/); its steps are containers in that Pod | a step |
| Files between Pods | [workspaces](https://tekton.dev/docs/pipelines/workspaces/), usually a PersistentVolumeClaim | object storage; no shared volume |
| Forges | GitHub, GitLab, Bitbucket, and [Forgejo as a tech preview](https://pipelinesascode.com/docs/providers/forgejo/) | GitHub, Forgejo |
| Fork pull requests | wait for an authorised `/ok-to-test` comment | no secrets, and [an optional approval](/scarab-ci/usage/fork-run-approval/) in the UI |
| Approval | [Manual Approval Gate](https://github.com/openshift-pipelines/manual-approval-gate), an add-on from OpenShift Pipelines | built in |
| Rerun | the whole PipelineRun; continuing from the failed task is [an open issue](https://github.com/tektoncd/pipeline/issues/50) | any step, and the steps after it |
| Login to the UI | [you put a proxy in front](https://tekton.dev/docs/dashboard/install/) | through your forge or an OIDC provider |
| Signed provenance | yes, with Chains | no |

Both keep a run's state outside the controller, so neither loses it when the controller restarts.

## Where they differ most

**What a step is.** A Tekton Task is one Pod, and the steps inside share its disk. Ten small steps
on the same files cost one Pod start and no copying. Scarab starts a Pod for every step and moves
the files between them through object storage. That gives each step its own image, resources, retry
and rerun, and it costs seconds per step. If your pipeline is a long chain of two-second commands,
Tekton's shape is better. In Scarab you would put those commands in one step.

**How you share files between Pods.** Tekton gives you a volume and puts the Pods that share it
[on the same node](https://tekton.dev/docs/pipelines/affinityassistants/) by default. We went another
way, and wrote up [what it cost us](/scarab-ci/articles/sharing-files-between-pods/).

## If you know Tekton

| Tekton | Scarab |
|---|---|
| Pipeline, PipelineRun | pipeline, Run |
| Task (one Pod) | step (one Pod) |
| step in a Task | a line in the step's `command` |
| `runAfter` | `needs` |
| Workspace | files follow `needs` |
| Task results | [results](/scarab-ci/usage/pipeline-syntax/#results--interpolation) |
| `when` expressions | `when:`, in CEL |
| remote Tasks and resolvers | [libraries](/scarab-ci/usage/libraries/), installed per org at a commit |
| `.tekton/` with Pipelines-as-Code | `.scarab/` |
| `/retest` | **Rerun** or **Retry** on the Run page, or `scarab rerun` |

A Rerun starts from saved files, which Scarab [keeps for 14 days](/scarab-ci/get-started/deploy-helm/#what-the-data-depot-keeps)
by default. After that, it runs the earlier steps again.

Both run on the same cluster without trouble, so you can try one repository with Scarab and leave
the rest where it is.

---

*Checked on 1 January 2027 against Tekton Pipelines v1.20.0 and Pipelines-as-Code v0.55.0. Found a
mistake? [Tell us](https://github.com/thulasi-ram/scarab-ci/issues).
[All comparisons](/scarab-ci/compare/).*
