-- The deletion of one ended Run's files before their period is over, asked for by
-- an admin of its org with a passkey and a reason.
--
-- A row closes the files at once: every read of them through the API is refused
-- from then on. The retention pass removes the bytes after. `finished_at` is set
-- when each kind of file that was asked for is deleted.
--
-- The row is the record of who deleted what and why, so no row is ever deleted
-- and only its progress changes. `attempts` and `last_take` say what the request
-- covers: an Attempt of a later Rerun is not part of it.
--
-- A server from before it writes none of these tables. It still shows the files
-- of a Run until their bytes are deleted. The trigger on `runs` holds for it too:
-- its Rerun, Retry or pin of a Run with an unfinished deletion fails.
--
-- Creating the trigger waits at most 5 s for the writers of `runs`; on a busy
-- database the start then fails with `canceling statement due to lock timeout`
-- and the Pod's restart runs it again.

SET LOCAL lock_timeout = '5s';

CREATE TABLE run_file_deletions (
    id              TEXT    PRIMARY KEY,
    run_id          TEXT    NOT NULL,
    org             TEXT    NOT NULL,
    project         TEXT    NOT NULL,
    requested_by    TEXT    NOT NULL,
    session_hash    TEXT,
    confirmation_id TEXT,
    requested_at    BIGINT  NOT NULL,
    reason          TEXT    NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 200),
    -- The Run as it was then.
    run_status      TEXT    NOT NULL,
    run_ended_at    BIGINT  NOT NULL,
    approved_gate   BOOLEAN NOT NULL,
    deploy_run      BOOLEAN NOT NULL,
    -- {"<step id>": ["<attempt id>", …]}
    attempts        JSONB   NOT NULL,
    -- The highest Take of its shared services; NULL when it has none.
    last_take       BIGINT,
    finished_at     BIGINT
);

CREATE INDEX run_file_deletions_run_idx ON run_file_deletions (run_id);
-- One unfinished deletion for each Run, and the work list of the pass.
CREATE UNIQUE INDEX run_file_deletions_unfinished_idx
    ON run_file_deletions (run_id) WHERE finished_at IS NULL;

CREATE TABLE run_file_deletion_kinds (
    deletion_id TEXT    NOT NULL REFERENCES run_file_deletions (id),
    run_id      TEXT    NOT NULL,
    kind        TEXT    NOT NULL
                CHECK (kind IN ('logs', 'artifacts', 'outputs', 'uploaded_files', 'secret_inputs')),
    state       TEXT    NOT NULL DEFAULT 'waiting'
                CHECK (state IN ('waiting', 'deleting', 'finished')),
    -- When the first delete of its objects began.
    started_at  BIGINT,
    -- What the deletes removed. `digest` is the SHA-256 over the digest before
    -- it and the sorted lines `<key> <bytes>` of each pass that removed some.
    objects     BIGINT  NOT NULL DEFAULT 0,
    bytes       BIGINT  NOT NULL DEFAULT 0,
    digest      BYTEA,
    -- When a listing of the bucket was last looked at.
    checked_at  BIGINT,
    finished_at BIGINT,
    -- Stored outputs that stay since another Run needs them, and up to 5 of
    -- those Runs.
    kept        BIGINT  NOT NULL DEFAULT 0,
    needed_by   TEXT[]  NOT NULL DEFAULT '{}',
    PRIMARY KEY (deletion_id, kind)
);

CREATE FUNCTION run_file_deletions_are_a_record() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION '% refuses a DELETE: it is the record of a deletion', TG_TABLE_NAME;
    END IF;
    IF OLD.finished_at IS NOT NULL THEN
        RAISE EXCEPTION '% refuses a change to a finished deletion', TG_TABLE_NAME;
    END IF;
    IF TG_TABLE_NAME = 'run_file_deletions'
       AND to_jsonb(NEW) - 'finished_at' <> to_jsonb(OLD) - 'finished_at' THEN
        RAISE EXCEPTION 'run_file_deletions refuses a change to what was asked';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER run_file_deletions_are_a_record
    BEFORE UPDATE OR DELETE ON run_file_deletions
    FOR EACH ROW EXECUTE FUNCTION run_file_deletions_are_a_record();
CREATE TRIGGER run_file_deletion_kinds_are_a_record
    BEFORE UPDATE OR DELETE ON run_file_deletion_kinds
    FOR EACH ROW EXECUTE FUNCTION run_file_deletions_are_a_record();

-- A Run goes on, or its snapshots are pinned: not while its files are being
-- deleted. The request locks the Run's row, so one of the two sees the other.
CREATE FUNCTION runs_files_being_deleted() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF EXISTS (SELECT 1 FROM run_file_deletions d
               WHERE d.run_id = NEW.id AND d.finished_at IS NULL) THEN
        RAISE EXCEPTION 'the files of Run % are being deleted', NEW.id
            USING ERRCODE = 'SC409';
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER runs_files_being_deleted
    BEFORE UPDATE OF status, snapshots_pinned_at ON runs
    FOR EACH ROW
    WHEN ((OLD.status IN ('succeeded', 'failed', 'cancelled', 'dead_lettered')
           AND NEW.status NOT IN ('succeeded', 'failed', 'cancelled', 'dead_lettered'))
          OR (OLD.snapshots_pinned_at IS NULL AND NEW.snapshots_pinned_at IS NOT NULL))
    EXECUTE FUNCTION runs_files_being_deleted();
