-- git-bug 221ee73: the forge's id of the repository a library version was
-- fetched from, and of the one each trust grant and cloud identity choice was
-- given to. A repository's name can pass to another repository; its id does
-- not. A record applies to a version only when the source key (0130) and the
-- id are equal, two missing ids counting as equal
-- (`IS NOT DISTINCT FROM`), so what an org gave before this migration keeps
-- applying to what it installed before it. The next fetch from the repository
-- fills the ids in.
--
-- The unique keys stay: one row per org, source key and grant (or entry). The
-- id says which repository holds it, and giving it to another one replaces
-- the row.
--
-- Expand step (ADR-0003): nullable columns, no backfill. A server from before
-- this migration goes on by the name alone, and what it fetches or grants has
-- no id: install and trust libraries only once every server runs 0.27.0.

SET LOCAL lock_timeout = '5s';

ALTER TABLE library_versions ADD COLUMN repository_id BIGINT;
ALTER TABLE library_trusted_sources ADD COLUMN repository_id BIGINT;
ALTER TABLE library_source_grants ADD COLUMN repository_id BIGINT;
ALTER TABLE library_cloud_identities ADD COLUMN repository_id BIGINT;
