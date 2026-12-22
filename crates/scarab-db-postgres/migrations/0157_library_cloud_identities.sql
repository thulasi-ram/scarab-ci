-- ADR-0099 (git-bug a970d55): the cloud identity an org chose for an entry of
-- a library's `permissions.cloud_identities`. Kept like the trust grants of
-- 0095 and 0130: per org and library source without its commit, compared by
-- `scarab_library_trust_key`, and per entry name. Written by an install or
-- by an org admin on the library's page.
--
-- A new table, nothing to fill in. A server from before this migration does
-- not read it, and refuses a library that has a list by its `requires:`.

SET LOCAL lock_timeout = '5s';

CREATE TABLE library_cloud_identities (
    org           TEXT   NOT NULL,
    -- `<host>/<owner>/<repo>//<path>`, no `@<commit>`.
    source        TEXT   NOT NULL,
    -- The entry's name in the library file.
    request       TEXT   NOT NULL,
    -- The name of a cloud identity, looked up per Project and Environment
    -- when a Run is created; none by the name need exist.
    identity_name TEXT   NOT NULL,
    chosen_by     TEXT   NOT NULL,
    chosen_at     BIGINT NOT NULL,
    step_up_ref   TEXT
);
CREATE UNIQUE INDEX library_cloud_identities_key
    ON library_cloud_identities (org, scarab_library_trust_key(source), request);
