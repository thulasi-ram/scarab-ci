-- A role binding's Project is matched by its name ignoring ASCII case
-- (flow audit 0.14.0 M7), as overlays, privilege grants (0126), secrets
-- (0127), eligibility and Policies are. Before, a binding stored as
-- `web-api` granted nothing on `Web-API`: every Project route asks for the
-- Project as it is spelled, and the store compared the name exactly. From
-- this migration on such a row applies to its Project, so a person granted
-- a role there under another spelling holds it from the upgrade on.
--
-- The key is `lower(project COLLATE "C")`, which folds ASCII only, as the
-- server's `project_name_key` does. An Org binding's project is '' and
-- folds to itself. One row per (subject, org, key): the unique index below
-- refuses a second spelling, and the server writes with it as the conflict
-- target, so a grant or revoke for `Web-API` replaces the row stored as
-- `web-api`.
--
-- Rows that already share a key cannot all stay. In each such group one is
-- kept, failing closed: the row spelled exactly as a Project bound in the
-- org (the only one in force until now), then a native row before an
-- import row (a native grant or revoke is authoritative), then a revoke
-- before the lowest role, then the first in byte order. The table records
-- no update time. The others are moved, whole, to
-- `rbac_binding_case_duplicates`, so nothing is lost and
-- `rollback/0129_revert.sql` puts them back.
--
-- Expand step (ADR-0003): a server built before this migration still reads
-- and writes bindings by the exact name. Its write of a second spelling for
-- a subject that holds a row now fails on the unique index (the request
-- answers an error) instead of adding a row nobody reads.

SET LOCAL lock_timeout = '5s';

CREATE TABLE rbac_binding_case_duplicates (
    -- The `rbac_bindings` row as it was stored (`to_jsonb`).
    row_data     JSONB  NOT NULL,
    set_aside_at BIGINT NOT NULL
);

WITH ranked AS (
    SELECT b.subject, b.org, b.project,
           row_number() OVER (
               PARTITION BY b.subject, b.org, lower(b.project COLLATE "C")
               ORDER BY EXISTS (SELECT 1 FROM forge_repos r
                                WHERE r.org = b.org AND r.project = b.project) DESC,
                        (b.origin = 'native') DESC,
                        CASE b.role
                            WHEN 'viewer' THEN 1
                            WHEN 'member' THEN 2
                            WHEN 'admin' THEN 3
                            WHEN 'owner' THEN 4
                            ELSE 0
                        END,
                        b.project COLLATE "C") AS rank
    FROM rbac_bindings b
), set_aside AS (
    DELETE FROM rbac_bindings b
    USING ranked k
    WHERE k.rank > 1
      AND b.subject = k.subject AND b.org = k.org AND b.project = k.project
    RETURNING b.*
)
INSERT INTO rbac_binding_case_duplicates (row_data, set_aside_at)
SELECT to_jsonb(s), (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
FROM set_aside s;

CREATE UNIQUE INDEX rbac_bindings_project_key
    ON rbac_bindings (subject, org, lower(project COLLATE "C"));
