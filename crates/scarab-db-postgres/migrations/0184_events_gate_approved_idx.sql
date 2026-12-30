-- no-transaction
--
-- The approvals of Gates, by Run. The daily report on old Runs asks for each of
-- them whether somebody approved a Gate in it, and `events` had only its
-- `(run_id, seq)` index, so that read every event of each old Run. The index
-- holds the `GateApproved` events only, so it stays small. The report repeats
-- the predicate word for word. `rollback/0184_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS events_gate_approved_idx
    ON events (run_id)
    WHERE payload ? 'GateApproved';
