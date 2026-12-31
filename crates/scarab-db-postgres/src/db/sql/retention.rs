//! The statements that find the Runs whose logs or artifacts are due, and look at
//! one again before they go.

/// Ended Runs with rows in `$table` (`f`, of which `$and` holds) whose period is over: `$1` the time on the
/// server's clock, `$2` the shortest period, `$3` the longest, `$4` and `$5` the
/// profiles and their periods, `$6` the period of a Run that names none of them, `$7` the
/// most Runs.
///
/// The period is decided here, so a Run that is not due takes no place in the
/// batch. The profile is in `ir`, the largest column, which Postgres reads whole
/// for it. So it is read only for a Run that still has rows, and whose age is
/// between the two periods. MATERIALIZED keeps that order: without it Postgres may
/// read `ir` of every Run that ended before it looks for rows.
macro_rules! due {
    ($table:literal) => {
        due!($table, "")
    };
    ($table:literal, $and:literal) => {
        concat!(
            "WITH cut AS (
                 SELECT LEAST($1, (extract(epoch FROM now()) * 1000)::bigint) AS clock),
             holding AS MATERIALIZED (
                 SELECT r.id AS run, r.updated_at AS ended_at FROM runs r
                 WHERE r.status IN ",
            ended!(),
            "      AND r.updated_at <= (SELECT clock FROM cut) - $2
                   AND EXISTS (SELECT 1 FROM ",
            $table,
            " f WHERE f.run_id = r.id",
            $and,
            "))
             SELECT h.run FROM holding h
             WHERE CASE
                 WHEN h.ended_at <= (SELECT clock FROM cut) - $3 THEN TRUE
                 ELSE h.ended_at <= (SELECT clock FROM cut) - COALESCE(
                     (SELECT p.kept_ms
                      FROM runs named
                      JOIN unnest($4::text[], $5::bigint[]) AS p (profile, kept_ms)
                        ON p.profile = named.ir->>'retention_profile'
                      WHERE named.id = h.run),
                     $6)
             END
             LIMIT $7"
        )
    };
}

/// `prunable_log_runs`'s statement.
pub const LOGS_DUE: &str = due!("log_chunks");

/// `prunable_artifact_runs`'s statement.
pub const ARTIFACTS_DUE: &str = due!("artifacts");

/// `runs_with_due_secret_inputs`'s statement: a value that went is not due
/// again, and a pinned Run keeps its own.
pub const SECRET_INPUTS_DUE: &str = due!(
    "run_secret_inputs",
    " AND f.sealed IS NOT NULL AND r.snapshots_pinned_at IS NULL"
);

/// Run `$1` if it has ended: when, the profile it names, and the time, `$2` or
/// Postgres's own when that says less. A Rerun waits until the transaction ends.
/// When a Rerun came first this waits for it, and Postgres then checks `status`
/// of the row it left.
pub const LOCK_ENDED_RUN: &str = concat!(
    "SELECT updated_at AS ended_at, ir->>'retention_profile' AS profile,
            LEAST($2, (extract(epoch FROM now()) * 1000)::bigint) AS clock
     FROM runs WHERE id = $1 AND status IN ",
    ended!(),
    " FOR SHARE"
);
