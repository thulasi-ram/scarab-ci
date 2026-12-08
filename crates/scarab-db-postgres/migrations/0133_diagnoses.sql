-- Diagnoses (git-bug 38f1443): problems the server found with a Project and
-- does not fix on its own, each stored with the facts it saw, and the
-- Repair an Org admin or an operator applies by the Diagnosis's id.
--
-- The first kind is `repository_recreated`: a repository deleted on the
-- forge and created again under a Project's name, so the forge answers
-- another id for the name than `forge_repos.forge_repo_id` (migration
-- 0131). Its Runs are refused by that comparison, not by this table: a
-- Diagnosis is the record of what was seen and the handle a Repair is
-- applied by.
--
-- `subject` is what the Diagnosis is about (for `repository_recreated`,
-- `owner/name` as the `forge_repos` row spells it) and `fingerprint` the
-- condition (`<recorded id>-><new id>`). One open Diagnosis per kind and
-- subject: the partial unique index keeps two detections of one problem to
-- one row. `facts` is the kind's facts as JSON, tagged by `kind`.
--
-- `diagnosis_checks` holds when each periodic check last ran, so one pass
-- runs per interval across every replica, and a restart does not run
-- another.
--
-- Expand step (ADR-0003): two new tables. A server built before this
-- migration does not read them.

SET LOCAL lock_timeout = '5s';

CREATE TABLE diagnoses (
    id              TEXT PRIMARY KEY,
    kind            TEXT NOT NULL,
    org             TEXT NOT NULL,
    subject         TEXT NOT NULL,
    fingerprint     TEXT NOT NULL,
    facts           JSONB NOT NULL,
    state           TEXT NOT NULL DEFAULT 'open'
                    CHECK (state IN ('open', 'repaired', 'cleared')),
    opened_at       BIGINT NOT NULL,
    last_seen_at    BIGINT NOT NULL,
    closed_at       BIGINT,
    repaired_by     TEXT,
    cleared_because TEXT CHECK (cleared_because IN
                    ('condition_gone', 'superseded', 'project_disabled', 'project_moved',
                     'repository_gone')),
    superseded_by   TEXT,
    CHECK (facts->>'kind' = kind),
    CHECK ((state = 'open') = (closed_at IS NULL)),
    CHECK ((state = 'repaired') = (repaired_by IS NOT NULL)),
    CHECK ((state = 'cleared') = (cleared_because IS NOT NULL))
);

CREATE UNIQUE INDEX diagnoses_one_open ON diagnoses (kind, subject) WHERE state = 'open';
CREATE INDEX diagnoses_org_idx ON diagnoses (org, opened_at DESC);

CREATE TABLE diagnosis_checks (
    name         TEXT PRIMARY KEY,
    last_pass_at BIGINT NOT NULL
);
