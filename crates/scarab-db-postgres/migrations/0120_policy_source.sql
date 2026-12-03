-- The YAML a Policy was saved from, so its comments and layout come back
-- when it is read. `policies.source` and `policy_versions.source` hold the
-- exact text a create or update took as `yaml`; both are NULL for a Policy
-- saved as JSON. `body` stays the Policy the engine reads: the source is
-- what an author edits, never what is evaluated.
--
-- `policies.source_hash` is the `content_hash` of the body the source was
-- saved with. A reader returns the source only while it equals the row's
-- `content_hash`. A server built before this migration ignores both
-- columns, so during a rolling upgrade its update writes a new body and
-- leaves the old source in place; the hash no longer matches, and the
-- stale text is not shown as the Policy's YAML.
--
-- Expand step (ADR-0003): nullable columns, which Postgres adds in the
-- catalog without rewriting a row. Existing Policies have no source. Each
-- ALTER takes an ACCESS EXCLUSIVE lock on its table for that moment and
-- waits at most 5 s for it; on a busy database the start then fails with
-- `canceling statement due to lock timeout` and the Pod's restart runs it
-- again.

SET LOCAL lock_timeout = '5s';

ALTER TABLE policies
    ADD COLUMN source TEXT,
    ADD COLUMN source_hash TEXT;

ALTER TABLE policy_versions ADD COLUMN source TEXT;
