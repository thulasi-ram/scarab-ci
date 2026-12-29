-- no-transaction
--
-- The Runs that ended, by when: `updated_at` of a Run that ended is when it
-- did. The CAS GC asks every 5 minutes for those of the last days, and read
-- every Run, Step and Attempt for it. `status` is in the index so that
-- `/metrics` counts Runs without reading their rows.
-- `rollback/0181_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS runs_finished_idx
    ON runs (updated_at) INCLUDE (status)
    WHERE status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered');
