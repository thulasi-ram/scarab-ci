-- no-transaction
--
-- The Runs that have not ended. The scheduler asks for them several times a
-- second, and no index held a Run's status, so each look read the whole `runs`
-- table, which keeps every Run. The index holds the Runs not ended only, so it
-- stays small. `NOT IN` the ended ones, so a status that a later release adds
-- is in it. `created_at` never changes, and the look for creations that never
-- finished goes by it. `rollback/0180_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS runs_active_idx
    ON runs (created_at)
    WHERE status NOT IN ('succeeded', 'failed', 'cancelled', 'dead_lettered');
