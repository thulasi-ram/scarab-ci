-- no-transaction
--
-- The rejected-gates list (`GET /v1/gates/rejected`, git-bug ffedf7e) reads
-- the gate verdicts that failed in a window of at most 30 days, by their
-- `at`. `events` has only its `(run_id, seq)` index, so without this the
-- list was a scan of the whole journal. The index holds only the failed
-- `GateResolved` events, so it stays small. The list's query repeats this
-- predicate word for word so the planner uses it.
--
-- Built CONCURRENTLY, so appends to `events` go on while it builds; that
-- cannot run in a transaction, hence the directive on the first line and one
-- statement in this file. A build that fails or is stopped leaves an invalid
-- index behind, which `IF NOT EXISTS` passes over when this file runs again;
-- the server drops it and builds it again at start, after the migrations
-- (`CONCURRENT_INDEXES` in src/lib.rs).
CREATE INDEX CONCURRENTLY IF NOT EXISTS events_gate_failed_idx
    ON events (at)
    WHERE payload ? 'GateResolved' AND payload->'GateResolved'->>'passed' = 'false';
