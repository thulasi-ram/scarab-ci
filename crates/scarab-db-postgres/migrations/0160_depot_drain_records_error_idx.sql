-- no-transaction
--
-- git-bug 06f4c08: every two minutes the Depot deletes the error records older
-- than a day (`sweep_fence_residue`). Without this index the DELETE reads the
-- JSON of every drain record older than a day to find the few with an error.
-- The index holds the error records only. `rollback/0160_revert.sql` undoes it.
--
-- Built CONCURRENTLY, so drains are recorded while it builds; that cannot run
-- in a transaction, hence the directive on the first line and one statement in
-- this file. A build that fails or is stopped leaves an invalid index behind,
-- which `IF NOT EXISTS` passes over when this file runs again; the server drops
-- it and builds it again at start, after the migrations (`CONCURRENT_INDEXES`
-- in src/lib.rs).
CREATE INDEX CONCURRENTLY IF NOT EXISTS depot_drain_records_error_idx
    ON depot_drain_records (posted_at) WHERE (record->>'error') IS NOT NULL;
