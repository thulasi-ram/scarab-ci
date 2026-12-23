-- git-bug 488444c: a cloud identity limited to the Steps of one library: the
-- library's source (`<host>/<owner>/<repo>//<path>`, no `@<commit>`, compared
-- by 0130's `scarab_library_trust_key`) and the forge's id of its repository
-- (0158). Both NULL: any Step that asks for the identity may have it, as
-- before.
--
-- Expand step (ADR-0003): nullable columns, no backfill. A server from before
-- this migration does not read them and gives a limited identity to any Step
-- that asks: set a limit only once every server runs 0.27.0. See
-- rollback/0159_revert.sql.

SET LOCAL lock_timeout = '5s';

ALTER TABLE cloud_identities
    ADD COLUMN library_source TEXT,
    ADD COLUMN library_repository_id BIGINT,
    ADD CONSTRAINT cloud_identities_library_limit CHECK (
        (library_source IS NULL) = (library_repository_id IS NULL)
        AND library_source <> ''
    );
