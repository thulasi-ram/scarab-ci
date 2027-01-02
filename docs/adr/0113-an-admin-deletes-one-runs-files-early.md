# 0113. An admin deletes one Run's files early

- **Status:** Proposed
- **Date:** 2027-01-02
- **Deciders:** thulasi.ram (architect)
- **Builds on:** 0073 (passkeys), 0065 (retention), 0067 (packs)
- **Changes in 0050 and 0065:** age is no longer the only reason for which a file of a Run is deleted, and a Run whose logs were deleted can store
  new ones
- **Confirmed by the owner, 2027-01-02:** an output goes whole or not at all; uploaded files and typed secrets go with the outputs; an off switch, on
  by default
- **Built:** all of it, with the action on the Run page.

## Context

A Step prints a customer's record or a private key. Its log is deleted after 30 days, and until then everybody who can read the repository can read it. An
operator can delete the object in the bucket by hand. That leaves no record, and the Data Depot's disk may still have a copy of an output.

## Decision

**A row closes the files, and the bytes go after.** `POST /v1/runs/{id}/file-deletions` writes one row in the transaction of its security event. From then
on each read of the Run's logs, artifacts, outputs and uploaded files looks for the row first and answers 410. So it does not matter for a reader
how long the bytes take, or which disk has a copy.

**Who.** An Admin of the Run's own Org, in a browser, with a passkey for this one change. Admin on the repository is not enough, since another Run of the
Org can need what goes. A token cannot ask, so a stolen one cannot send its person a prompt that destroys evidence. Without passkeys on the server
the request is refused.

**The Run stands still.** While a deletion is unfinished, a Rerun, a Retry, a pin and a Run that takes a file from this one are refused. Otherwise a new Attempt would
borrow the files and keep them. A trigger on `runs` holds the same for a server of an older version.

**What it covers** is the Attempts that the Run had at the request, written in the row. After it is finished the Run can be rerun, and the files of the new
Attempt can be read.

**The retention pass deletes.** There is no task beside it. For logs it waits until every unit's ledger is purged, as the ledger has the forge tokens that are
still to be revoked. A kind is finished when a listing of its prefixes is empty, at least 15 minutes after the first delete by the database's clock. A Run is often cancelled right before, and its Pods then have 10 minutes, in which
the server still stores their files.

**Outputs and uploaded files go by the Depot's expiry pass**, which stays the only code that deletes a committed pack. It gets a third arm: a fence that a
deletion asks for is a victim before its age, with every other check as before, in the same transaction and under the same lock. A fence that another Run
borrows from is not, and the request closes the packs to new borrowers: their `dedup_scope` becomes `closed`, which is the scope of no Run, and the
Depot leaves such a pack out of the directories it shares between Orgs. A later Run stores the bytes itself. Without that, each new Run of an active repository
would keep the output for one more period. The statement passes over a pack that another transaction holds, and the next pass closes it, so a request waits for no claim.
Two waits take the place of the age. The Run ended more than 24 hours ago, so no workspace token of it is good and no drain can store the output
again. And the request is an hour old, since a Step of another Run can be restoring a Cache at that moment. The reclaimer deletes the bytes after that, as it
does today. The retention pass writes down which Runs need an output, and the kind is finished when the Depot has no row and a listing of each fence of the Run
is empty, also of an Attempt that failed and left no record. It lists at most once an hour. So a server where `SCARAB_DEPOT_EXPIRY` is not `on` refuses a request for outputs.

**A Cache is forgotten, with the request and in each pass after it.** That is each one the Run was the last to save, and each with the same content as one it
saved. A Cache only saves time, so to forget one is always safe.

**An open debug shell ends.** Its Pod was started with a copy of the files. The server that holds the socket asks every 10 seconds whether the output was
deleted, and ends the shell and the Pod.

**Artifacts get a second look**, an hour after they are finished. A server that hung while it stored one can do it after the last listing. By then the Run may
have been rerun, so the look goes only to the keys of the covered Attempts.

**A pass asks again after it lists.** One that slept through the end of the deletion and a Rerun would list the files of the new Attempt. It is the one
guard of them.

**The record stays.** Postgres refuses to delete the rows, or to change what was asked. They say who, when, why, what was covered, how the Run had ended, whether a Gate of it was approved, and how many objects and bytes went. Each object that a listing finds is written down by its key
before it is deleted, so neither a server that stops in the middle nor two at once count one twice. Those rows go when the kind is finished.

**An Attempt that starts after a prune stores its log** (git-bug 76cbf5b). A prune leaves a tombstone for each unit the Run had, and only those
take no stream.

## What stays

The Run, its Steps, results, parameters and events; outputs that another Run needs, whole, until it no longer does; a Cache that a later Run changed and saved; files that an earlier Run had stored; copies on the Depot's disk,
unreadable through Scarab; old versions and locked objects
in the bucket; backups; what was sent or downloaded.

## Alternatives

- **Delete in the request.** It can take minutes and fail halfway, and a copy on the Depot's disk would still be served.
- **Take one file out of an output.** It means rewriting a pack that other Runs borrow from. A mistake there loses files of other Runs.
- **Keep no reason.** An auditor asks why, and a deletion without one looks like hiding something.

## Consequences

- One Admin can delete evidence. The record and its copy at the event receiver are the limit. `SCARAB_RUN_FILE_DELETION=off` is for an install that has
  to keep everything.
- On a busy repository most outputs are needed by a later Run, so they stay until the outputs of the Runs that need them at the request are old enough. The
  Admin is told before confirming, and about until when, as the Run cannot be rerun for so long.
- A Depot of an older version still lets a new Run borrow a directory of a closed pack. The output then stays until that Run's own is old enough.
- Where a dispatch copied an uploaded file for a new Run and the creation of that Run failed, the copy stays for its whole period. No Run names it, so nobody
  can read it.
- Outputs take 2 to 3 days after the end of the Run, and the deletion is unfinished for that time.
- A Run that took a file before the request keeps its own copy. One that is being created then is failed: the insert of its files and the request
  lock the same row.
- A rollback to 0.37 stops while a deletion is unfinished or the second look at its artifacts is due, since that server would show the files again.
