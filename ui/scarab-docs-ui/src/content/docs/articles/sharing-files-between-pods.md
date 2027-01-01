---
title: Passing files between CI steps on Kubernetes without a shared volume
description: If each CI step is its own Pod, the files have to get from one to the next. The options, what we measured when we chose object storage, and the ten thousand lines we deleted.
sidebar:
  label: Files between Pods
---

*1 January 2027*

Step one checks out your code. Step two compiles it. If each step is its own Pod, on whichever node had
room, how does step two get the files?

Every CI on Kubernetes has to answer this, and the answer decides a surprising amount: whether you need
special storage, whether you can rerun one step, and how slow a pipeline of small steps is.

## The options

**Put all the steps in one Pod.** The steps are containers and share a disk. Nothing is copied.
[Drone's Kubernetes runner](https://docs.drone.io/runner/kubernetes/overview/) does this, and so does a
[Tekton Task](https://tekton.dev/docs/pipelines/tasks/). Choose it if you can. The limits are that the Pod
has to fit on one node with everything it needs, and that when it's gone, so are the files.

**Share a ReadWriteMany volume.** Pods on any node mount the same volume. It is
[Woodpecker's default](https://woodpecker-ci.org/docs/administration/configuration/backends/kubernetes).
You need storage that supports it, which usually means NFS or something like it, and that kind of storage is
slowest at what a CI does most: opening many small files.

**Share a ReadWriteOnce volume, and keep the Pods together.** Most clusters already have this kind of
storage. The volume attaches to one node, so the Pods have to follow it. Tekton
[arranges that for you](https://tekton.dev/docs/pipelines/affinityassistants/). You give up spreading one
pipeline across nodes.

**Copy through object storage.** Each step uploads its files when it finishes, and the next one downloads
them. Argo Workflows does this with [artifacts](https://argo-workflows.readthedocs.io/en/latest/walk-through/artifacts/).
It works on any cluster, and a finished step's files are still there tomorrow. You pay for the copying.

Scarab does the last one. We wanted to rerun a single step days later, which needs the files that went into it (we keep
them for 14 days by default), and we didn't want to ask for ReadWriteMany storage. So the question became how slow the copying is.

## Count files, not bytes

Our first version stored each file under the hash of its content and moved them one at a time. We timed a
three-step pipeline with 8.19 MB of files, split two ways. This is the time spent on object storage:

| 8.19 MB as… | Download, before a step | Upload, after a step |
|---|---|---|
| 250 files | 2.3 s | 2.0 s |
| 2,000 files | 11.6 s | 8.9 s |

The same bytes, and four to five times slower. Nearly all of it was waiting: one round trip to the object store per
file, 4 to 6 ms each, one after another. That was against MinIO on the same laptop. A real bucket is further
away.

We had also assumed that storing files by content hash would make the second upload of the same files nearly
free. It didn't. Asking "do you have this one?" costs a round trip, and so does sending a small file.
Deduplication saved us space and no time.

Moving 32 files at once was the obvious fix. With 2,000 files, the object storage part
of a download got 6.2 times faster, and of an upload 1.6 times. The wait before a step only halved, because
unpacking the files had become the slow part.

## The idea we built and deleted

A step rarely reads all of its files. So why download them? We could mount the workspace over the network and
fetch each file when something opens it.

We built it: about 10,000 lines, with a network filesystem, an overlay, and code to work out what a step had
changed. Then we measured the part it was meant to speed up. By that time a download cost 0.54 ms a file, so
2,000 files took about 1.1 seconds. More than half of that was writing to the local disk, which a lazy mount
has to do as well.

Uploading cost 2.68 ms a file, five times as much. We had spent our effort on the cheap half.

We deleted all of it. If we had measured first, we wouldn't have written it.

## What we do now

The price was per request, so we make fewer requests. Small files are grouped into a **pack**, one object with
an index at the end, and large files still go alone. It is the trick git has used for years.

Packs fixed a second thing we hadn't planned on. An object store writes an object whole or not at all, so an
upload that dies halfway leaves no half-finished workspace for the next step to trip over.

Two limits on these numbers. They are from July and August 2026, on one machine, with made-up files of equal size. And
they are from before packs: we haven't published a new set since, so don't read them as Scarab's speed today.
Take the shape from them. File count is what you pay for.

## If you are tuning your own pipelines

This applies whichever CI you use:

- **Count the files you pass on.** `find . -type f | wc -l` at the end of a step. `node_modules`, `.git` and
  `target` are usually most of it.
- **Pass on only what the next step needs.** A compiled binary is one file. In Scarab that is
  `outputs:` on the step; in Argo, a narrower artifact path; in Jenkins, a narrower `stash`.
- **Make one archive of the rest.** A single `tar` turns 20,000 round trips into one.
- **Merge tiny steps.** If three steps each take two seconds and share files, they want to be one step.
- **Try ReadWriteOnce before you buy ReadWriteMany.** If your pipelines fit on one node, you may not need it.

The full notes, with the dead ends, are in our design records:
[the workspace data path](/scarab-ci/tech/adr/0061-workspace-data-path/),
[the lazy mount we deleted](/scarab-ci/tech/adr/0062-workspace-export-lazy-without-node-driver/) and
[packs](/scarab-ci/tech/adr/0067-the-pack-is-the-record/).

---

**Next in the chronicle:** the service that carries these files had to survive losing a copy of itself.
[The cache that isn't allowed to matter](/scarab-ci/articles/the-cache-rule/).
