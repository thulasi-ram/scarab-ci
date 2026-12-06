-- A library trust names its source's host, owner and repository ignoring
-- ASCII case (flow audit 0.14.0 L40), as GitHub and Forgejo name a
-- repository and as a Policy's library source pattern does. Before, a trust
-- stored as `github.com/Acme/Libs//build.yaml` gave nothing to a library
-- fetched from `github.com/acme/libs//build.yaml`. From this migration on it
-- does, so a grant stored under another spelling applies from the upgrade
-- on. The file path keeps its case: another case of it is another file.
--
-- The key is `scarab_library_trust_key(source)`: the source with everything
-- up to its third `/` (host, owner, repository) folded by
-- `lower(... COLLATE "C")`, ASCII only, as the server's `trust_match_key`
-- does. One row per (org, key) in `library_trusted_sources` (trust with
-- forge credentials) and per (org, key, grant) in `library_source_grants`:
-- the unique indexes below refuse a second spelling, and the server writes,
-- reads and deletes a trust by its key.
--
-- Each row is one grant, so rows collide only when two spellings hold the
-- same grant: the source then holds every grant any of its spellings held.
-- In a group of one grant the row trusted last (`trusted_at`) is kept, then
-- the first in byte order; the others are moved, whole, to
-- `library_trust_case_duplicates`, so nothing is lost and
-- `rollback/0130_revert.sql` puts them back.
--
-- Expand step (ADR-0003): a server built before this migration still reads
-- and writes trust by the exact source. Its trust of a second spelling of a
-- source that holds the grant now fails on the unique index (the request
-- answers an error) instead of adding a row no library matches.

SET LOCAL lock_timeout = '5s';

CREATE FUNCTION scarab_library_trust_key(source TEXT) RETURNS TEXT
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $fn$
    SELECT CASE
        WHEN source ~ '^[^/]*/[^/]*/[^/]*/' THEN
            lower(substring(source FROM '^[^/]*/[^/]*/[^/]*/') COLLATE "C")
                || substr(source, length(substring(source FROM '^[^/]*/[^/]*/[^/]*/')) + 1)
        ELSE lower(source COLLATE "C")
    END
$fn$;

CREATE TABLE library_trust_case_duplicates (
    -- `library_trusted_sources` or `library_source_grants`.
    source_table TEXT   NOT NULL,
    -- The row as it was stored (`to_jsonb`).
    row_data     JSONB  NOT NULL,
    set_aside_at BIGINT NOT NULL
);

WITH ranked AS (
    SELECT t.org, t.source,
           row_number() OVER (
               PARTITION BY t.org, scarab_library_trust_key(t.source)
               ORDER BY t.trusted_at DESC, t.source COLLATE "C") AS rank
    FROM library_trusted_sources t
), set_aside AS (
    DELETE FROM library_trusted_sources t
    USING ranked k
    WHERE k.rank > 1 AND t.org = k.org AND t.source = k.source
    RETURNING t.*
)
INSERT INTO library_trust_case_duplicates (source_table, row_data, set_aside_at)
SELECT 'library_trusted_sources', to_jsonb(s),
       (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
FROM set_aside s;

WITH ranked AS (
    SELECT g.org, g.source, g.trust_grant,
           row_number() OVER (
               PARTITION BY g.org, scarab_library_trust_key(g.source), g.trust_grant
               ORDER BY g.trusted_at DESC, g.source COLLATE "C") AS rank
    FROM library_source_grants g
), set_aside AS (
    DELETE FROM library_source_grants g
    USING ranked k
    WHERE k.rank > 1
      AND g.org = k.org AND g.source = k.source AND g.trust_grant = k.trust_grant
    RETURNING g.*
)
INSERT INTO library_trust_case_duplicates (source_table, row_data, set_aside_at)
SELECT 'library_source_grants', to_jsonb(s),
       (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
FROM set_aside s;

CREATE UNIQUE INDEX library_trusted_sources_key
    ON library_trusted_sources (org, scarab_library_trust_key(source));
CREATE UNIQUE INDEX library_source_grants_key
    ON library_source_grants (org, scarab_library_trust_key(source), trust_grant);
