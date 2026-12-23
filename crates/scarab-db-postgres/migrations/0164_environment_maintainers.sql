-- ADR-0103 (git-bug 0a5b1b6): the people an org admin lets change one
-- Environment's protection rules.
--
-- The Environment is named by its id (0137), which is never used again, and
-- the org is read from its row. Deleting the Environment deletes its rows, on
-- an older server too. Whether a row counts is decided where it is read: the
-- person needs a role on the org itself.
--
-- Expand step (ADR-0003): a new table and index, read by no older server. The
-- timeout bounds the wait for the locks the foreign keys take, as for every
-- migration since 0110.

SET LOCAL lock_timeout = '5s';

CREATE TABLE environment_maintainers (
    environment_id TEXT   NOT NULL REFERENCES org_environments (id) ON DELETE CASCADE,
    principal_id   TEXT   NOT NULL REFERENCES principals (id),
    granted_by     TEXT   NOT NULL,
    granted_at     BIGINT NOT NULL,
    PRIMARY KEY (environment_id, principal_id)
);
CREATE INDEX environment_maintainers_principal ON environment_maintainers (principal_id);
