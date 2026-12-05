-- A Project's overlay and privilege grant are matched by its name ignoring
-- ASCII case (flow audit B16), as Environment eligibility already was.
-- GitHub and Forgejo name a repository case-insensitively, so `web-api`
-- and `Web-API` are one Project. Before, an overlay or grant stored as
-- `web-api` was never read for Runs of `Web-API`: a grant that never
-- applied, and an overlay whose stricter rules were shown but not in force.
-- From this migration on such a row applies to its Project.
--
-- The key is `lower(project COLLATE "C")`, which folds ASCII only, as the
-- server's `project_name_key` does. One row per (org, environment, key):
-- the unique indexes below refuse a second spelling of a Project that
-- already has a row, and the server writes with them as the conflict
-- target, so a write for `Web-API` replaces the row stored as `web-api`.
--
-- Rows that already share a key cannot all stay. In each such group one is
-- kept: the row spelled exactly as a Project bound in the org (the one
-- Runs of that Project read until now), then the one updated last, then
-- the first in byte order. The others are moved, whole, to
-- `environment_project_case_duplicates`, so nothing is lost and
-- `rollback/0126_revert.sql` puts them back.
--
-- Expand step (ADR-0003): a server built before this migration still reads
-- and writes these tables by the exact name. Its write of a second spelling
-- of a Project now fails on the unique index (the request answers an
-- error) instead of adding a row nobody reads.

SET LOCAL lock_timeout = '5s';

CREATE TABLE environment_project_case_duplicates (
    -- `environment_project_overlays` or `environment_project_privilege_grants`.
    source_table TEXT   NOT NULL,
    -- The row as it was stored (`to_jsonb`).
    row_data     JSONB  NOT NULL,
    set_aside_at BIGINT NOT NULL
);

WITH ranked AS (
    SELECT o.org, o.environment, o.project,
           row_number() OVER (
               PARTITION BY o.org, o.environment, lower(o.project COLLATE "C")
               ORDER BY EXISTS (SELECT 1 FROM forge_repos r
                                WHERE r.org = o.org AND r.project = o.project) DESC,
                        o.updated_at DESC,
                        o.project COLLATE "C") AS rank
    FROM environment_project_overlays o
), set_aside AS (
    DELETE FROM environment_project_overlays o
    USING ranked k
    WHERE k.rank > 1
      AND o.org = k.org AND o.environment = k.environment AND o.project = k.project
    RETURNING o.*
)
INSERT INTO environment_project_case_duplicates (source_table, row_data, set_aside_at)
SELECT 'environment_project_overlays', to_jsonb(s),
       (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
FROM set_aside s;

WITH ranked AS (
    SELECT g.org, g.environment, g.project,
           row_number() OVER (
               PARTITION BY g.org, g.environment, lower(g.project COLLATE "C")
               ORDER BY EXISTS (SELECT 1 FROM forge_repos r
                                WHERE r.org = g.org AND r.project = g.project) DESC,
                        g.updated_at DESC,
                        g.project COLLATE "C") AS rank
    FROM environment_project_privilege_grants g
), set_aside AS (
    DELETE FROM environment_project_privilege_grants g
    USING ranked k
    WHERE k.rank > 1
      AND g.org = k.org AND g.environment = k.environment AND g.project = k.project
    RETURNING g.*
)
INSERT INTO environment_project_case_duplicates (source_table, row_data, set_aside_at)
SELECT 'environment_project_privilege_grants', to_jsonb(s),
       (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT
FROM set_aside s;

CREATE UNIQUE INDEX environment_project_overlays_project_key
    ON environment_project_overlays (org, environment, lower(project COLLATE "C"));

CREATE UNIQUE INDEX environment_project_privilege_grants_project_key
    ON environment_project_privilege_grants (org, environment, lower(project COLLATE "C"));
