---
title: What happens to a running build when the CI server restarts?
description: We read the docs and source of Jenkins, Tekton, Argo Workflows, Drone, Woodpecker and Hatchet to find out, and corrected a claim of our own on the way. Includes a ten-minute test you can run on yours.
sidebar:
  label: When the CI server restarts
---

*1 January 2027*

You upgrade your CI server at 11 in the morning. Six builds are running. What happens to them?

The answer depends less on the brand than on which process you restarted. Most systems have two kinds:

1. **The one that decides what runs next.** The server, or the controller.
2. **The one that runs your commands.** An agent, a runner, a worker, or a Pod.

Losing the first is mostly a solved problem. Losing the second is where builds start over.

## We had this wrong

Until this week, our README said that Woodpecker and Drone strand builds when the server restarts, with a
link to an issue for each. While writing this article we read both issues again.

- The [Woodpecker one](https://github.com/woodpecker-ci/woodpecker/issues/3427) is about a duplicate key
  in MySQL, in a development build, fixed in 2024. It has nothing to do with restarts.
- The [Drone one](https://github.com/harness/harness/issues/2189) is from 2017. In it the maintainer says
  that restarting the server is safe, and that the trouble came from restarting the agent. It was closed
  with Drone 1.0.

So our claim was wrong, and we have removed it. Here is what we found when we looked properly. We read
documentation and source code. We did not run each of these and pull the plug.

## When the server restarts

| Tool | What the project says |
|---|---|
| **Jenkins** | Pipelines "can [survive both planned and unplanned restarts](https://www.jenkins.io/doc/book/pipeline/) of the Jenkins controller". The [scaling guide](https://www.jenkins.io/doc/book/scaling/architecting-for-scale/) is more careful: after an outage you restart by hand "any jobs that were killed". Faster [durability settings](https://www.jenkins.io/doc/book/pipeline/scaling-pipeline/) give up some of the guarantee. |
| **Tekton** | A run is a Kubernetes object, so its state isn't in the controller. With [several replicas](https://tekton.dev/docs/pipelines/enabling-ha/), another takes over. |
| **Argo Workflows** | The replacement controller "will [continue running Workflows](https://argo-workflows.readthedocs.io/en/latest/high-availability/)". |
| **Drone** | In 2017 the maintainer called restarting the server [safe](https://github.com/harness/harness/issues/2189), and we found nothing newer. Its [Kubernetes runner](https://docs.drone.io/runner/kubernetes/overview/) is different: it "must not be restarted while pipelines are running". |
| **Woodpecker** | Tasks are kept in the database so that "queued and running tasks" can be [restored when the system starts](https://github.com/woodpecker-ci/woodpecker/blob/v3.21.0/server/queue/persistent.go). |
| **Hatchet** | The engine is "designed to [restart without losing state](https://docs.hatchet.run/v1/architecture-and-guarantees)". |
| **Scarab** | The run is in Postgres. The new server finds the step's Pod and carries on watching it. |

Seven tools, and each has an answer, though some are better documented than others. If you are choosing a CI, "it survives a server restart" shouldn't
decide it.

Surviving the restart is the easier part. With two servers, the old one can also
[wake up after it has been replaced](/scarab-ci/articles/the-leader-that-came-back/).

## When the thing running your step dies

This is the harder half. A spot node goes away, an agent gets upgraded, a Pod is evicted. Your `deploy.sh`
was on line 40. Nobody can know what it had done, so each tool has to choose between running it again and
giving up.

**Start the whole workflow again.** When a Woodpecker agent stops reporting, the server gives the workflow
to another agent, and it [starts over](https://github.com/woodpecker-ci/woodpecker/issues/220). A
[pull request](https://github.com/woodpecker-ci/woodpecker/pull/6077) to resume from the last finished step
was open when we wrote this.

**Run the task again.** Hatchet requeues the tasks of a worker that has been
[silent for 30 seconds](https://docs.hatchet.run/v1/faq), and tells you to write tasks that can safely run
twice.

**Retry if you asked for it.** Jenkins' [Kubernetes
plugin](https://github.com/jenkinsci/kubernetes-plugin) can retry on a new Pod, and Tekton and Argo have a
retry setting per task.

Scarab is in that last group. If a Pod never got as far as starting your command, Scarab tries again by
itself, because nothing can have happened yet. If the command had started, Scarab retries only when the step
says `retry:`. Writing that line is how you tell us it is safe to run twice. Steps that had already finished
are not run again either way.

<figure>

![The build step's panel: try 1 failed, try 2 passed, marked as an automatic retry](../../../assets/chronicle-tries.jpg)

<figcaption>A step that asked for retries, in Scarab's demo data. Try 1 failed, and its log is still there.</figcaption>
</figure>

## Test yours in ten minutes

Don't take a table's word for it, ours included. Add a step that counts out loud:

```sh
for i in $(seq 1 120); do
  echo "$(date +%T) tick $i on $(hostname)"
  sleep 1
done
```

Put a short step before it and another after it. Then, on a test install:

1. Start the build, and wait for tick 30.
2. Kill the server without ceremony: `kill -9`, or `kubectl delete pod --grace-period=0 --force`.
3. Bring it back, and read the log.

If the ticks go on to 120 and the hostname never changes, the step survived. If they start from 1 on a new
host, it ran again. If the build still says "running" an hour later, you have learned something useful on a
quiet day.

Now do it again, and kill the agent or the Pod.

The result to worry about is a step that runs twice without telling you. For a test suite that's a slow build.
For `terraform apply` it is a second apply.

## What we have tested in Scarab

Our end-to-end suite kills the server with `SIGKILL` while a step's Pod is running. Kubernetes restarts it,
and the new process adopts the Pod without starting the step again.

That covers a server restarted on the same node. We have **not** tested a server that moves to another node
mid-step, or the loss of a whole node, and nobody has run Scarab at production scale yet.

We also run [nine faults](https://github.com/thulasi-ram/scarab-ci/tree/main/crates/scarab-chaos) by hand
against a local cluster, such as cutting Postgres off for 45 seconds, and a checker reads the event log
afterwards.

If you maintain one of these tools and we have described it wrongly, please
[tell us](https://github.com/thulasi-ram/scarab-ci/issues). We have just been through how easy that is.
