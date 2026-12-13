-- no-transaction
--
-- ADR-0092: while a Run of a `replace-waiting` concurrency group is queued,
-- every admission pass looks up the older Runs of its group that hold the
-- policy (`replaceable_by`). This partial index serves that lookup by group
-- and creation time, and holds only the Runs of that policy.
--
-- Built CONCURRENTLY, so Runs are created and updated while it builds; that
-- cannot run in a transaction, hence the directive on the first line and one
-- statement in this file. A build that fails or is stopped leaves an invalid
-- index behind, which `IF NOT EXISTS` passes over when this file runs again;
-- the server drops it and builds it again at start, after the migrations
-- (`CONCURRENT_INDEXES` in src/lib.rs).
CREATE INDEX CONCURRENTLY IF NOT EXISTS runs_replace_waiting_idx
    ON runs (concurrency_group, created_at) WHERE concurrency_policy = 'replace-waiting';
