-- `run_secret_inputs`: the values people typed for a Run's `type: secret`
-- inputs (ADR 0108), one row per (Run, input). Written while the Run is
-- created and read when a Step that names the input launches.
--
-- - `name`: the input's name.
-- - `shown`: what people see in place of the value, e.g. its length.
-- - `sealed`: the value, sealed under the master key and bound to this Run
--   and name. NULL once the Run's period is over: the retention sweep deletes
--   the value and keeps the row.
-- - `created_at`: milliseconds.
--
-- Locks: the new table's foreign key takes a SHARE ROW EXCLUSIVE lock on
-- `runs`, briefly. The timeout bounds the wait, as for every migration since
-- 0110. `rollback/0185_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

CREATE TABLE run_secret_inputs (
    run_id     TEXT   NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    name       TEXT   NOT NULL,
    shown      TEXT   NOT NULL,
    sealed     BYTEA,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (run_id, name)
);
