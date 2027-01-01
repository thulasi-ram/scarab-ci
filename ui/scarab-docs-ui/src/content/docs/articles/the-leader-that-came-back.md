---
title: The leader that came back
description: A lease tells you who the leader is. It doesn't stop the old one from writing. How we fenced Scarab's scheduler with one Postgres row, and the two versions we threw away first.
sidebar:
  label: The leader that came back
---

*Published 2 January 2027. The work is from 1 November 2026.*

A lease in a database tells you who the leader is. It doesn't stop the previous leader from writing. We had
this bug, and it took us three tries to fix.

Say you run two copies of a server and one of them is the leader. It holds a 30-second lease in the database and keeps
renewing it. If it dies, the lease runs out and the other copy takes over.

Now don't kill the leader. Pause it. A virtual machine gets suspended, or someone sends the process `SIGSTOP`. It
stops between two lines of code, for a minute.

1. **0 s.** The leader checks its lease. It is valid. The leader decides to start a step.
2. **0 s.** It is paused.
3. **30 s.** The lease runs out. The other copy takes over and gets to work.
4. **60 s.** The first one wakes up. By its own account no time has passed. It has already checked, so it writes.

You now have two leaders for the length of one write. In a CI, that write might admit a run or open
an approval, based on what was true a minute ago.

## Checking again doesn't help

You can move the check closer to the write, and the gap gets smaller. It never closes, because the process can
be paused between any two instructions. The check has to happen where the write happens.

The known answer is a fencing token. Martin Kleppmann's
[article on distributed locks](https://martin.kleppmann.com/2016/02/08/how-to-do-distributed-locking.html) is the best
explanation of it we know. Each new leader gets a higher number, and the storage refuses a write that carries
an old one.

We found ours by reading our own code, while planning which faults to test. The three tries were all on the same day.

## Try one: a lock on the side

We added a `term` to the lease, going up by one each time a different copy takes over. Around each write, the leader
held a lock on the lease row using a second database connection, so nobody could take over halfway.

Before we ran it against a cluster, a review found two holes:

- A leader paused *while holding that lock* blocked the takeover. In that case we had made things worse than before.
- Each write needed two connections from one pool. With enough writes at once, each held one and waited
  forever for its second.

## Try two: patch it

We gave the locks a pool of their own, and a time limit, and had a live leader ping its lock to keep it. A second
review broke that as well. The lock was on one connection and the write was on another, so a write could wait
on a row lock, lose its guard, and commit anyway after the takeover.

That was the lesson. A guard in one transaction can't protect a write in another.

## Try three: one transaction

The version we kept is shorter. The write and the check share a transaction, which starts like this:

```sql
SELECT 1 FROM leases
 WHERE resource = $1 AND owner = $2 AND term = $3
   FOR SHARE;
```

If no row comes back, you aren't the leader, and nothing is written. If a row does come back, `FOR SHARE` holds it
until you commit. A takeover has to update that row, so it waits. Your write lands before the new leader starts, or
it doesn't land.

One more piece is needed, for a leader paused inside the transaction. Each of these transactions sets
`lock_timeout`, `statement_timeout` and `idle_in_transaction_session_timeout` to 5 seconds, so Postgres itself
rolls back a leader that has gone quiet.

The separate pool, the pings and a 538-line wrapper were all deleted. Not every write needs the fence: one that says
"change this from X to Y" already fails if somebody else got there first.

The same review turned up a plainer bug beside it. We marked a step as running, and recorded the attempt in a
separate write. A leader that stopped between the two left a run that hung forever. Those are one transaction
now too.

## Trying it for real

We have a test that stops the leader with `SIGSTOP`, waits until the other copy takes over, and wakes the first one
up. Then a checker reads the event log to see whether any step started twice. It passed on a local cluster the
same day.

The pause lands wherever it lands, so that test can't show that a late write was refused. Separate tests against
Postgres do that: they stop a leader inside its transaction, let another take over, and check that the old write is
turned away.

What this doesn't cover is the world outside the database. Postgres can refuse a late write. It can't call
back a request that has already left for another system. For that, each attempt of a step gets
[its own token](/scarab-ci/tech/adr/0021-double-effect-fencing/) to pass along, and the other system has to check it.

If you have a lease somewhere, try this: pause the holder for twice the lease time, wake it, and read what it writes.

---

**Next in the chronicle:** the same month, a delivery that was marked as done before it was.
[The webhook that was only half delivered](/scarab-ci/articles/half-delivered-webhooks/).
