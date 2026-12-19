-- `run_file_inputs`: the files a Run took for its `type: file` inputs
-- (ADR-0096 §3), one row per (Run, input, path). While the Run is created
-- the server drains each file to the Data Depot as a one-file tree under the
-- fence (run, 'param:<name>@<path>', ''); `root` is that tree's root. Steps
-- written in the Pipeline file fetch it, and the download endpoint reads the
-- file from it.
--
-- - `param`: the input's name; `path`: where the file sits (its `path:`).
-- - `upload_id`: the Upload the bytes came from. No foreign key: the Upload
--   row is evidence, and the file lives on in the Depot without it.
-- - `from_run`: the Run whose file this Run reused. Not written yet.
-- - `created_at`: milliseconds.
--
-- The Upload a Run claims keeps `claimed_by_run`. Two indexes on `uploads`:
-- a Run's failed creation releases its claims by Run, and the retention
-- sweep releases the claims of Runs that ended while being created, reading
-- recent claimed rows only.
--
-- Locks: the new table's foreign key takes a SHARE ROW EXCLUSIVE lock on
-- `runs`, briefly; `uploads` is new in this release and small, so its index
-- builds are short. The timeout bounds the wait, as for every migration
-- since 0110.

SET LOCAL lock_timeout = '5s';

CREATE TABLE run_file_inputs (
    run_id     TEXT   NOT NULL REFERENCES runs(id) ON DELETE CASCADE,
    param      TEXT   NOT NULL,
    path       TEXT   NOT NULL,
    root       TEXT   NOT NULL,
    upload_id  TEXT,
    from_run   TEXT,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (run_id, param, path)
);

-- A Run's claims, for the release after a failed creation.
CREATE INDEX uploads_claimed_by_run ON uploads (claimed_by_run) WHERE claimed_by_run IS NOT NULL;

-- The sweep's release arm: recent claimed rows by expiry.
CREATE INDEX uploads_claimed_expiry ON uploads (expires_at) WHERE claimed_by_run IS NOT NULL;
