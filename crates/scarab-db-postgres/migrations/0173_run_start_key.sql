-- git-bug 5a02e90: a request that starts a Run may carry an Idempotency key.
-- `start_key` is the SHA-256, in hex, of the key with the caller, the route
-- and the Project it was sent for; `start_request` is the SHA-256 of the
-- request it came with. The key itself is not stored. The Run's first write
-- sets both; a Run that ends before its creation finished gives them back in
-- the write that ends it. NULL for every other Run.
--
-- Expand step (ADR-0003): nullable columns with no default, which Postgres
-- adds in the catalog without rewriting a row. The ALTER takes an ACCESS
-- EXCLUSIVE lock on `runs` for that moment and waits at most 5 s for it; on a
-- busy database the start then fails with `canceling statement due to lock
-- timeout` and the Pod's restart runs it again. A server from before this
-- migration neither reads nor writes the columns, so while one still runs a
-- key sent to it is ignored. `rollback/0173_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs
    ADD COLUMN start_key TEXT,
    ADD COLUMN start_request TEXT;
