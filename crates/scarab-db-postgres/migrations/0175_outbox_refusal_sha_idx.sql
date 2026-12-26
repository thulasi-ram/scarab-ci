-- no-transaction
--
-- git-bug d993241: before a commit status is posted, and again after it, the
-- server looks for the refused Runs of the same commit. Without this index
-- each look reads the whole `outbox` table. `rollback/0175_revert.sql` undoes
-- it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS outbox_refusal_sha_idx
    ON outbox ((payload->>'sha')) WHERE kind = 'refusal_status';
