-- git-bug 899d10e: when a Run last took over the commit status name it posts
-- under. Of the Runs of one pipeline on one commit, the one started, rerun or
-- retried last owns the name, and its status is the one the commit shows. A
-- Run's creation, a Rerun and a Retry write the column.
--
-- NULL only for a Run created before this migration, or by a server built
-- before it, and not rerun since: its claim is the time of the last Rerun or
-- Retry request in its journal, else its `created_at`.
--
-- Expand step (ADR-0003): a nullable column with no default, which Postgres
-- adds in the catalog without rewriting a row. The ALTER takes an ACCESS
-- EXCLUSIVE lock on `runs` for that moment and waits at most 5 s for it; on a
-- busy database the start then fails with `canceling statement due to lock
-- timeout` and the Pod's restart runs it again. `rollback/0171_revert.sql`
-- undoes it.

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs ADD COLUMN status_claimed_at BIGINT;
