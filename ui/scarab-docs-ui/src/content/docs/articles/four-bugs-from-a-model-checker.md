---
title: A model checker found four bugs our tests missed
description: We modelled Scarab's approval and rerun rules with Stateright to see if it would find five bugs we already knew. It found those, and four more. It also missed some.
sidebar:
  label: Four bugs from a model checker
---

*Published 2 January 2027. The work is from 1 December 2026.*

In late November, reviewers found five bugs in one corner of Scarab by reading the code. We fixed them, and wondered if a
program could have found them for us. So we wrote a small model of that corner and let a model checker try everything. It
found the five, and then four more.

The corner is what happens when a stranger opens a pull request. Their code must not run on your cluster until somebody
approves it, so the run waits. That is easy until you add the rest of a CI. Steps depend on each other. Some are skipped
by a condition. Some share a database container that has a deadline to start. And at any moment a person can press
Approve, Reject, Rerun or Retry.

<figure>

![A Scarab run of a pull request: a shared postgres service, four steps, a second version from a rerun, and a gate with Reject and Approve buttons](../../../assets/chronicle-run.jpg)

<figcaption>Most of it in one run, with demo data: a pull request, a shared database, a rerun (v2) and a person deciding.</figcaption>
</figure>

Each rule is short. The bugs were in the order things happened.

## What a model checker does

You describe the system as a state and a list of moves. Ours has moves such as "a step finishes", "the scheduler starts
what is ready" and "somebody presses Rerun". Then you write down what must always be true, for example *no step starts
before its approval*.

The checker starts at the beginning and tries every move from every state it reaches. If a rule breaks, it prints the
moves that got there.

We used [Stateright](https://github.com/stateright/stateright), because it is a Rust library and we write Rust. The first
version of the model was a little under 1,000 lines. It covered six small pipelines of two to four steps, and the largest had 1,124
states to visit, which took 18 milliseconds.

## First, the bugs we knew

A checker that reports no problems might be checking nothing. So we put each of the five old bugs back into the model,
one at a time, to see if it would notice.

It found all five, each in under 5 milliseconds. Two of them need a caveat: to catch all of one and half
of another we had to add new rules, and we wrote those rules knowing what the bugs were.

We also ran the model with all the old bugs switched off, as the code was that day. It should have passed. It failed.

## The four we didn't know

1. **An old approval started a new database.** Approve a pull request, then rerun a step in a way that asks for no new approval.
   The next round's database container started on the approval from the round before.
2. **A skipped step ran.** If a condition said to skip `docs`, and the step before it failed, then rerunning that step
   ran `docs` as well.
3. **Retry waited forever.** When a run ends, its database is taken down. Retry didn't start a new one, so the retried
   step waited for a database that was never coming back.
4. **Reject waited forever.** Rerun one branch of an approved pipeline, then reject the new approval. A step on the other
   branch was neither run nor skipped, and the run never ended.

With a time budget set, the third and fourth end as a failed run when the budget runs out.

None of these was in our tracker, and none of our tests covered them. Here is the third as the checker printed it that day,
with our notes on the right (today's model splits some of these moves in two):

```text
Release(fork-run-approval)   somebody approves
Admit                        the scheduler starts build
ReconcileServices            and the database
Finish(build, ok)
ServiceReady(db)
Admit                        test starts
Finish(test, fail)           the run is over
ReconcileServices            so the database goes
Retry(test)                  test waits for it
```

That is nine ordinary events. Nothing crashed and nothing was slow. Our tests for reruns and approvals never put those
events in that order.

A list like that is most of a test already. We turned each of the four into a test of the real scheduler and watched it
fail. Then we fixed the code. The four fixes were committed that same evening.

## What it didn't find

Two reviewers read the fixes that night and found two more bugs, next to the ones we had fixed. The model had passed both.

One of them skipped a step that should have run, so a run could end green without it. We had never told the model that
this was wrong. We added the rule, and a pipeline like the one the reviewers had in mind, and it found the bug.

So we don't read a pass as "no bugs". It means that none of the rules we wrote down can be broken in the pipelines we
described, with at most two reruns and one retry.

It also says nothing about the Rust code. The model is a second, smaller description of the scheduler, written by hand.
Nothing stops the two from drifting apart except a table that says which function each part came from, and us keeping it
up to date. That is why each bug it finds has to become a test of the real code.

## Where it was worth it

It was worth it for this corner. Reading the code closely enough to model it took longer than writing the model.

We wouldn't do it for most of Scarab. We had planned another model, for [the leader that came
back](/scarab-ci/articles/the-leader-that-came-back/), and dropped it. That rule is one row lock and one comparison, and a
test against Postgres covers it.

What made this part a good fit is that several people and machines act on the same few rows, in any order.
If you have code like that, and you keep fixing "one more case" in it, that is the code to model.

The [model and its whole record](https://github.com/thulasi-ram/scarab-ci/tree/main/experiments/gate-model) are in the
repository, including the list of what it leaves out.
