-- no-transaction
--
-- git-bug 5a02e90: at most one Run holds an Idempotency key. The insert of a
-- keyed Run names this index in its ON CONFLICT, so while it is missing or
-- invalid no keyed Run is written; a Run without a key is written as before.
-- `rollback/0174_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE UNIQUE INDEX CONCURRENTLY IF NOT EXISTS runs_start_key_idx
    ON runs (start_key) WHERE start_key IS NOT NULL;
