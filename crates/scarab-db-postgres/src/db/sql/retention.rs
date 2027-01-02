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
/// again, and a pinned Run keeps its own. A Run that ended while it was being
/// created never runs a Step, so its values are due at once.
pub const SECRET_INPUTS_DUE: &str = concat!(
    "(SELECT DISTINCT f.run_id AS run FROM run_secret_inputs f JOIN runs r ON r.id = f.run_id
      WHERE f.sealed IS NOT NULL AND r.creating AND r.status IN ",
    ended!(),
    " LIMIT $7)
     UNION
     (",
    due!(
        "run_secret_inputs",
        " AND f.sealed IS NOT NULL AND r.snapshots_pinned_at IS NULL"
    ),
    ")"
);

/// Delete the values of Run `$1` if it ended while it was being created. Such a
/// Run stays as it is, so nothing has to be locked.
pub const DELETE_SECRET_INPUTS_OF_UNFINISHED: &str = concat!(
    "UPDATE run_secret_inputs SET sealed = NULL
     WHERE run_id = $1 AND sealed IS NOT NULL
       AND EXISTS (SELECT 1 FROM runs WHERE id = $1 AND creating AND status IN ",
    ended!(),
    ")"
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

/// A row in `log_streams`, `closed` and `pruned` at `$2`, for each log unit of Run
/// `$1` that has none: its Attempts, the shared services of its Takes, and what has
/// a ledger. Such a unit takes no new stream (`scarab_log_unit_pruned`).
pub const TOMBSTONE_UNITS: &str =
    "INSERT INTO log_streams (run_id, step_id, attempt_id, next_seq, byte_len,
                          state, pruned, updated_at)
     SELECT $1, u.step_id, u.attempt_id, 0, 0, 'closed', true, $2
     FROM (SELECT step_id, attempt_id FROM attempts WHERE run_id = $1
           UNION SELECT 'service:' || name, 't' || take FROM run_services WHERE run_id = $1
           UNION SELECT step_id, attempt_id FROM log_units WHERE run_id = $1
           UNION SELECT step_id, attempt_id FROM log_legacy_units WHERE run_id = $1) u
     ON CONFLICT (run_id, step_id, attempt_id) DO NOTHING";

/// Queue Run `$1`, pruned at `$2`, for the second delete of its bodies.
pub const QUEUE_LOG_REDELETE: &str = "INSERT INTO log_redeletes (run_id, pruned_at) VALUES ($1, $2)
     ON CONFLICT (run_id) DO UPDATE SET pruned_at = $2";
