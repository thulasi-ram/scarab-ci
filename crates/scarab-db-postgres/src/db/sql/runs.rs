//! The statements that look for Runs by whether they ended. Each repeats the
//! predicate of `runs_active_idx` (migration 0180) or `runs_finished_idx`
//! (0181), or one that is in it, so Postgres reads that index and not every
//! Run ever made.

/// The statuses of a Run that ended: the predicate of both indexes, word for
/// word.
macro_rules! ended {
    () => {
        "('succeeded', 'failed', 'cancelled', 'dead_lettered')"
    };
}

/// `active_runs`'s statement. Priority order (higher first, then oldest) so
/// the admission pass hands scarce capacity to higher-priority work before
/// lower (ADR-0011, 0032).
pub const ACTIVE: &str = "SELECT id FROM runs
     WHERE status IN ('pending', 'running', 'suspended') AND NOT creating
     ORDER BY priority DESC, created_at";

/// The creations before `$1` that never finished, oldest first.
pub const UNFINISHED_CREATIONS: &str = "SELECT id FROM runs
     WHERE creating AND status = 'pending' AND created_at < $1
     ORDER BY created_at";

/// How many Runs of Project `$1` (NULL: of all) are running or suspended.
pub const COUNT_IN_FLIGHT: &str = "SELECT count(*) AS n FROM runs
     WHERE status IN ('running', 'suspended')
       AND ($1::text IS NULL
            OR (split_part(project, '/', 1) = split_part($1, '/', 1)
                AND lower(project COLLATE \"C\") = lower($1 COLLATE \"C\")))";

/// How many Runs of Project `$1` are running.
pub const COUNT_RUNNING: &str = "SELECT count(*) AS n FROM runs
     WHERE status = 'running'
       AND split_part(project, '/', 1) = split_part($1, '/', 1)
       AND lower(project COLLATE \"C\") = lower($1 COLLATE \"C\")";

/// How many Runs have each status. In two halves, one per index; every Run is
/// in one of them.
pub const COUNT_BY_STATUS: &str = concat!(
    "SELECT status, count(*) AS n FROM runs WHERE status NOT IN ",
    ended!(),
    " GROUP BY status
     UNION ALL
     SELECT status, count(*) AS n FROM runs WHERE status IN ",
    ended!(),
    " GROUP BY status"
);

/// `gc_workspace_roots`'s statement, `$1` its cutoff. The Runs whose
/// snapshots stay are found first, by one index each: not ended, ended since
/// the cutoff, pinned. Written as one condition with `OR`, it read every Step
/// and Attempt ever made.
pub const WORKSPACE_ROOTS: &str = concat!(
    "WITH live AS (
         SELECT id FROM runs WHERE status NOT IN ",
    ended!(),
    "    UNION
         SELECT id FROM runs WHERE status IN ",
    ended!(),
    "      AND updated_at >= $1
         UNION
         SELECT id FROM runs WHERE snapshots_pinned_at IS NOT NULL)
     SELECT root, MIN(at) AS recorded_at FROM (
         SELECT sr.output_snapshot AS root, sr.updated_at AS at
         FROM live JOIN step_runs sr ON sr.run_id = live.id
         WHERE sr.output_snapshot IS NOT NULL
         UNION ALL
         SELECT a.output_snapshot AS root, a.started_at AS at
         FROM live JOIN attempts a ON a.run_id = live.id
         WHERE a.output_snapshot IS NOT NULL
     ) refs
     GROUP BY root"
);
