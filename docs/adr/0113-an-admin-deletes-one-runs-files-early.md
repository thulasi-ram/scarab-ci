# 0113. An admin deletes one Run's files early

- **Status:** Proposed
- **Date:** 2027-01-02
- **Deciders:** thulasi.ram (architect)
- **Builds on:** 0073 (passkeys), 0065 (retention), 0067 (packs)
- **Changes in 0050 and 0065:** age is no longer the only reason for which a file of a Run is deleted, and a Run whose logs were deleted can store
  new ones
- **Confirmed by the owner, 2027-01-02:** an output goes whole or not at all; uploaded files and typed secrets go with the outputs; an off switch, on
  by default
- **Built:** the request, the refusal of every read, and the deletion of logs and artifacts. A request for outputs, uploaded files and secret
  inputs is refused: nothing deletes them early yet, so it would never be finished and its Run never rerun.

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

**A pass asks again after it lists.** One that slept through the end of the deletion and a Rerun would list the files of the new Attempt. It is the one
guard of them.

**The record stays.** Postgres refuses to delete the rows, or to change what was asked. They say who, when, why, what was covered, and about how many objects and bytes went: a server that stops between a delete and its record, or two at once, make the numbers inexact.

**An Attempt that starts after a prune stores its log** (git-bug 76cbf5b). A prune leaves a tombstone for each unit the Run had, and only those
take no stream.

## What stays

The Run, its Steps, results and events; outputs that another Run needs, whole; copies on the Depot's disk, unreadable through Scarab; Caches; old versions and locked objects
in the bucket; backups; what was sent or downloaded.

## Alternatives

- **Delete in the request.** It can take minutes and fail halfway, and a copy on the Depot's disk would still be served.
- **Take one file out of an output.** It means rewriting a pack that other Runs borrow from. A mistake there loses files of other Runs.
- **Keep no reason.** An auditor asks why, and a deletion without one looks like hiding something.

## Consequences

- One Admin can delete evidence. The record and its copy at the event receiver are the limit. `SCARAB_RUN_FILE_DELETION=off` is for an install that has
  to keep everything.
- On a busy repository most outputs are needed by a later Run, so they stay. The preview says so before the Admin confirms.
- A Run that took a file before the request keeps its own copy. One that is being created then is failed: the insert of its files and the request
  lock the same row.
- A rollback to 0.37 stops while a deletion is unfinished, since that server would show the files again.
