-- A secret's Project is matched by its name ignoring ASCII case (owner
-- decision 2026-12-06), as overlays, privilege grants, eligibility and
-- Policies are since 0126. Before, a value set for `web-api` was never
-- delivered to Runs of `Web-API`. From this migration on it is.
--
-- The `secrets` table belongs to the secret store, which creates it after
-- these migrations run (`PostgresSecrets::migrate`), so it may not exist
-- here. A row's `scope` (`repo:{org}/{project}`,
-- `env:{org}/{project}/{environment}`, ...) is also the associated data its
-- value is sealed under, so no row's `scope` changes: a row opens only
-- under the text it was written with. Rows are matched instead by
-- `scarab_secret_scope_match(scope)`, the scope with its Project folded by
-- `lower(... COLLATE "C")` (ASCII only, as the server's `project_name_key`);
-- the org and the Environment stay exact. One row per (folded scope, key):
-- the unique index below refuses a second spelling of a key a Project
-- already holds, and the store overwrites the row it finds, under the
-- spelling it was sealed with.
--
-- Rows that already share a folded scope and key cannot all stay. In each
-- such group one is kept: the row whose Project is spelled exactly as a
-- Project bound in the org (the one Runs of that Project read until now),
-- then the one wrapped last (`wrapped_at`: the store keeps no update time,
-- and a re-wrap under a new master key also sets it), then the first in
-- byte order. The others are moved, whole and still sealed, to
-- `secret_project_case_duplicates`, so nothing is lost and
-- `rollback/0127_revert.sql` puts them back.
--
-- Expand step (ADR-0003): a server built before this migration still reads
-- and writes secrets by the exact scope. Its write of a key a Project
-- already holds under another spelling now fails on the unique index (the
-- request answers an error) instead of adding a row its Runs do not read.

SET LOCAL lock_timeout = '5s';

-- The same function `PostgresSecrets::migrate` creates where this
-- migration did not (a database the secret store set up alone).
CREATE OR REPLACE FUNCTION scarab_secret_scope_match(scope TEXT) RETURNS TEXT
LANGUAGE sql IMMUTABLE STRICT PARALLEL SAFE AS $fn$
    SELECT CASE
        WHEN starts_with(scope, 'repo:') AND strpos(scope, '/') > 0 THEN
            substr(scope, 1, strpos(scope, '/'))
                || lower(substr(scope, strpos(scope, '/') + 1) COLLATE "C")
        WHEN starts_with(scope, 'env:') AND strpos(scope, '/') > 0 THEN
            substr(scope, 1, strpos(scope, '/'))
                || lower(split_part(substr(scope, strpos(scope, '/') + 1), '/', 1) COLLATE "C")
                || substr(substr(scope, strpos(scope, '/') + 1),
                          length(split_part(substr(scope, strpos(scope, '/') + 1), '/', 1)) + 1)
        ELSE scope
    END
$fn$;

CREATE TABLE secret_project_case_duplicates (
    -- The `secrets` row as it was stored (`to_jsonb`; the sealed columns
    -- as hex text).
    row_data     JSONB  NOT NULL,
    set_aside_at BIGINT NOT NULL
);

DO $$
BEGIN
    IF to_regclass('secrets') IS NULL THEN
        RETURN;
    END IF;

    -- A table from before master-key rotation lacks these until the
    -- secret store starts; it adds them the same way.
    ALTER TABLE secrets ADD COLUMN IF NOT EXISTS key_id TEXT;
    ALTER TABLE secrets ADD COLUMN IF NOT EXISTS wrapped_at TIMESTAMPTZ;

    WITH parsed AS (
        SELECT s.scope, s.key, s.wrapped_at,
               -- The org: up to the first `/` after the kind.
               split_part(substr(s.scope, strpos(s.scope, ':') + 1), '/', 1) AS org,
               -- The Project as stored: the rest of a `repo:` scope, the
               -- part up to the next `/` of an `env:` scope.
               CASE WHEN starts_with(s.scope, 'repo:')
                    THEN substr(s.scope, strpos(s.scope, '/') + 1)
                    ELSE split_part(substr(s.scope, strpos(s.scope, '/') + 1), '/', 1)
               END AS project
        FROM secrets s
        WHERE (starts_with(s.scope, 'repo:') OR starts_with(s.scope, 'env:'))
          AND strpos(s.scope, '/') > 0
    ), ranked AS (
        SELECT p.scope, p.key,
               row_number() OVER (
                   PARTITION BY scarab_secret_scope_match(p.scope), p.key
                   ORDER BY EXISTS (SELECT 1 FROM forge_repos r
                                    WHERE r.org = p.org AND r.project = p.project) DESC,
                            p.wrapped_at DESC NULLS LAST,
                            p.scope COLLATE "C") AS rank
        FROM parsed p
    ), set_aside AS (
        DELETE FROM secrets s
        USING ranked k
        WHERE k.rank > 1 AND s.scope = k.scope AND s.key = k.key
        RETURNING s.*
    )
    INSERT INTO secret_project_case_duplicates (row_data, set_aside_at)
    SELECT to_jsonb(a), (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
    FROM set_aside a;

    CREATE UNIQUE INDEX IF NOT EXISTS secrets_scope_match_key
        ON secrets (scarab_secret_scope_match(scope), key);
END
$$;
