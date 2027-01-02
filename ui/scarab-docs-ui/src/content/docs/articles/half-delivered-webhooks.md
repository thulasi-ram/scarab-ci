---
title: The webhook that was only half delivered
description: Deduplicating webhooks by delivery id is the usual advice. It loses work when a server stops halfway. What we record instead, and the cases we left open.
sidebar:
  label: Half-delivered webhooks
---

*Published 2 January 2027. The decision is from 22 November 2026.*

If your server stops halfway through a webhook, pressing Redeliver may do nothing. Ours did nothing, and the cause was
the usual advice about duplicates.

GitHub sends you a webhook. You might get the same one twice, so you save its id, and if the id comes again you answer
"duplicate" and do nothing. It is common advice, and it's what Scarab did.

It has a hole, which depends on when you save the id:

- **At the end**, and two copies that arrive together both do the work.
- **At the start**, and a server that stops halfway has already written "done" next to something it didn't do.

We saved it at the start. A push to a repository with three pipelines could start two of them, fail to read the
third file because GitHub had a bad minute, and keep the id. Somebody notices the missing build and presses
**Redeliver**. Scarab looks up the id and says, politely, that it has already dealt with that.

## The id was answering the wrong question

We had patched this once. If a delivery had done *nothing*, we deleted its id so that it could come again. That
helps with none and not with some.

The trouble is that one id stood for several pieces of work. So we now keep a row for each pipeline file, saying what this
delivery decided about it: a run, a refusal, or "doesn't apply". A redelivery reads those rows and decides only the
files that have none.

Two details make it hold.

**The row is written in the same transaction as the run.** You can't have the run without the row, or the row without
the run. If two servers race, they both try to insert the same key. One wins, and the other's transaction
rolls back and takes its run with it. Creating a run takes more writes after that first one. If the server stops
among them, a redelivery replaces the unfinished run.

**"Doesn't apply" is written down too.** Our first draft saved only the runs and the refusals, and worked out the rest again. But some
of these answers change. A pipeline can depend on which files a pull request touches, and we ask GitHub for that
at the time. A second try could get a different answer, and start a build the first one had rightly skipped.

## Late is its own problem

GitHub lets you redeliver for three days. Once redelivery worked, Wednesday's
redelivery of Monday's push could have deployed Monday's code over Tuesday's.

So it can't. If a newer push to the same branch has arrived since, the redelivery starts nothing, and the
check on the commit says it is "no longer the head of" the branch.

We order pushes by when they reached us, because that needs no extra call and no knowledge of the commit history.
It also means that if the forge delivers two pushes out of order, we believe the wrong one is newer. We know,
and we have left it.

## What we left open

- **Nobody retries for you.** GitHub [doesn't redeliver failed
  webhooks](https://docs.github.com/en/webhooks/using-webhooks/handling-failed-webhook-deliveries) by itself, and
  Forgejo doesn't either. Scarab now answers 502 for a half-finished delivery, so it shows as failed
  in the forge's list, but a person still has to press the button.
- **Forgejo's Replay normally starts everything again.** It sends the same body with a new id, and a new id is a new
  delivery.
- **The id isn't signed.** It is a header, and the signature covers only the body. Someone who captured a signed
  delivery could send it again under a new id.

## If you receive webhooks

Ask what one id stands for in your system. If it's a single database write, saving the id in that same transaction is all
you need. If it is several things, save what happened to each of them.

To test it, stop your server halfway through a delivery, and press Redeliver. (On Scarab, wait ten minutes first. Until
then it assumes the first try is still running, and answers 409.)

[The webhook answers](/scarab-ci/get-started/deploy-helm/#webhook-deliveries) are in the install guide, and the
[design record](/scarab-ci/tech/adr/0083-a-redelivery-creates-only-the-runs-a-delivery-is-missing/) has the cases we argued about.

---

**Next in the chronicle:** we put five old bugs back to test a tool, and it finds four new ones.
[A model checker found four bugs our tests missed](/scarab-ci/articles/four-bugs-from-a-model-checker/).
