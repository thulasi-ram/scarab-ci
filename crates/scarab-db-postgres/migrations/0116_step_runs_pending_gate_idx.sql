-- no-transaction
--
-- The waiting-gates list (`GET /v1/gates/waiting`, git-bug ffedf7e) reads
-- the `manual` gate steps still `pending`, with their open waits, on each
-- dashboard load. Without an index that was a scan of the whole `step_runs`
-- table. The index holds only the pending `manual` gate steps, so it stays
-- small; the list's query repeats this predicate word for word so the
-- planner uses it.
--
-- Built CONCURRENTLY, so writes to `step_runs` go on while it builds; that
-- cannot run in a transaction, hence the directive on the first line and one
-- statement in this file. A build that fails or is stopped leaves an invalid
-- index behind, which `IF NOT EXISTS` passes over when this file runs again;
-- the server drops it and builds it again at start, after the migrations
-- (`CONCURRENT_INDEXES` in src/lib.rs).
CREATE INDEX CONCURRENTLY IF NOT EXISTS step_runs_pending_gate_idx
    ON step_runs (run_id, step_id)
    WHERE status = 'pending' AND gate_kind = 'manual';
