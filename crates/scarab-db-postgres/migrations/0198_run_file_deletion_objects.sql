-- What an early deletion of a Run's files found in the bucket, and one more look
-- after it finished.
--
-- - `run_file_deletion_objects`: each object that a pass of the deletion found,
--   once, however many passes or servers found it. The counts and the digest of the
--   record come from it. The rows go when their kind is finished.
-- - `run_file_deletion_rechecks`: a deletion of artifacts that is finished. A
--   server that hung can store one after the last listing, so the bucket is looked at
--   once more at `due_at`. `objects` and `bytes` say what was found then.
-- - `run_file_deletion_kinds.listed_at`: when the bucket was last listed for stored
--   outputs, which is done at most once an hour.
--
-- A server from before it writes neither table, nor the column.
--
-- Locks: the foreign keys take a SHARE ROW EXCLUSIVE lock on `run_file_deletions`, and
-- the column an ACCESS EXCLUSIVE one on `run_file_deletion_kinds`, both briefly.
-- `rollback/0198_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

CREATE TABLE run_file_deletion_objects (
    deletion_id TEXT   NOT NULL REFERENCES run_file_deletions (id),
    kind        TEXT   NOT NULL,
    object_key  TEXT   NOT NULL,
    bytes       BIGINT NOT NULL,
    PRIMARY KEY (deletion_id, kind, object_key)
);

CREATE TABLE run_file_deletion_rechecks (
    deletion_id TEXT   PRIMARY KEY REFERENCES run_file_deletions (id),
    run_id      TEXT   NOT NULL,
    due_at      BIGINT NOT NULL,
    checked_at  BIGINT,
    objects     BIGINT NOT NULL DEFAULT 0,
    bytes       BIGINT NOT NULL DEFAULT 0
);

CREATE INDEX run_file_deletion_rechecks_due_idx
    ON run_file_deletion_rechecks (due_at) WHERE checked_at IS NULL;

ALTER TABLE run_file_deletion_kinds ADD COLUMN listed_at BIGINT;

COMMENT ON COLUMN run_file_deletion_kinds.digest IS
    'SHA-256 over the lines `<key> <bytes>` of every object found, sorted by key';
