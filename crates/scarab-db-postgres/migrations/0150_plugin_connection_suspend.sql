-- ADR 0097 §7 (s3): an org admin may suspend one connection of a slot. The
-- broker refuses its calls and cuts its streams; the binding and the open
-- waits that chose it stay, and carry on after a resume. `suspended_by` is
-- the Principal subject that suspended it; `suspended_at` is Unix ms. Both
-- NULL while it is not suspended.
--
-- Expand step: two nullable columns, nothing rewritten. No release from
-- before this one reads this table (migration 0146 created it), so no
-- running server serves a suspended connection's calls.

SET LOCAL lock_timeout = '5s';

ALTER TABLE plugin_slot_connections
    ADD COLUMN suspended_at BIGINT,
    ADD COLUMN suspended_by TEXT;

ALTER TABLE plugin_slot_connections
    ADD CONSTRAINT plugin_slot_connections_suspended_check
    CHECK ((suspended_at IS NULL) = (suspended_by IS NULL));
