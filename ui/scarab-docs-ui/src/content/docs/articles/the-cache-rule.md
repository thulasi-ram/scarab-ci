---
title: The cache that isn't allowed to matter
description: One rule, that the service holding build files may keep nothing irreplaceable, saved us from writing replication. Our own code broke it in four places.
sidebar:
  label: The cache rule
---

*Published 2 January 2027. The decisions are from 3 and 24 August 2026.*

The service that holds your build files may not keep anything we can't replace. That rule saved us from writing
replication, and our own code broke it in four places.

The service is called the Data Depot. Steps run in separate Pods, and the Depot carries files from one to the
next. At the start of August it was a single Pod with a disk, and if it was away for 20 to 30 seconds while a step was
starting, the run failed.

We wanted to run several of them. The usual way is to make the replicas agree with each other: consensus,
replication, and a plan for when they disagree. That is a lot of code to get right, for a CI.

## One rule instead

On 3 August we wrote down a rule. The Depot is a cache, and anything that makes it more than a cache is a bug.

If you hold to that, three hard problems get small:

| Problem | With the rule |
|---|---|
| **Losing a replica** | The files are still in object storage. The next read is slower. |
| **A full disk** | Delete whatever you like. Nothing on it is irreplaceable. |
| **Running on spot nodes** | A node that disappears takes a warm cache with it, and that's all. |

The irreplaceable things live in Postgres and in object storage. Their authors have thought about replication for
longer than we have.

## We were already breaking it

The rule wasn't new. A design document of ours from the week before said the same: "the service's volume is a cache". Since
then, two changes had put things on that volume that existed nowhere else. Neither was careless. Each solved a
real problem, and nobody had gone back to the sentence.

So we wrote it again, more firmly, with a plan for the exceptions. Three weeks later we looked again. None of the plan
had been built, and when we counted properly there were four:

| Kept only on one replica's disk | What a second replica would do |
|---|---|
| The note saying a step's upload had finished | Not find it, and fail the step for good, blaming the user's image |
| The list of files a step was allowed to refer to | Find it empty, and refuse every upload |
| The uploaded files, until a later copy to object storage | Have some of them |
| The answer to "do you already have this file?" | Say no to everything. An upload of 2,000 files that took 642 ms takes 5,360 ms |

A rule in a document had changed nothing. What the code allowed is what we had.

## Removing the state

The August 3 plan was to route each step back to the replica that held its state. The August 24 plan was to have
no state to go back to.

Uploads now stream through the Depot into object storage in one pass, grouped into
[packs](/scarab-ci/articles/sharing-files-between-pods/#what-we-do-now). The last object written lists what
the upload contained, and a row in Postgres says that it finished. Any replica can read both. It took one more fix, the next day, before two replicas could share a single upload.

The price was a requirement. Until then you could run Scarab without object storage, with fewer guarantees. That mode
existed for installs where the Depot *was* the only copy, which is what the rule forbids. So we dropped
it, and Scarab doesn't start without an object store. (You can point it at a local directory for development, if you
ask for that by name.)

## How we hold ourselves to it now

Our fault tests run two Depot replicas and delete one with no grace period while a step is uploading, or while one is downloading.
The runs have to succeed anyway. We run these by hand against a local cluster, and the chart still starts
one replica unless you ask for more.

If you have a service you call a cache, here is a quick check. Delete its disk in a test environment, in the middle of
the day, and see who complains. Anything that breaks is something you were storing.

The two design records are [the rule](/scarab-ci/tech/adr/0066-the-depot-is-a-cache/) and
[what it took to follow it](/scarab-ci/tech/adr/0067-the-pack-is-the-record/).

---

**Next in the chronicle:** in October we deleted something that worked,
[the deployment tracker](/scarab-ci/articles/deleting-the-deployment-tracker/).
