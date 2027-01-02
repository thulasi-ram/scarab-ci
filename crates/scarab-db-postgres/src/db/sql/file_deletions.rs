//! The statements of the early deletion of a Run's files.

/// The deletions of Run `$1`, the first one first, each with its kinds.
pub const OF_RUN: &str = "SELECT d.id, d.requested_by, d.requested_at, d.reason, d.attempts,
            d.last_take, d.finished_at, k.kind, k.state, k.objects, k.bytes,
            k.finished_at AS kind_finished_at, k.kept, k.needed_by
     FROM run_file_deletions d
     JOIN run_file_deletion_kinds k ON k.deletion_id = d.id
     WHERE d.run_id = $1
     ORDER BY d.requested_at, d.id";

/// Run `$1`, its row locked against a Rerun, a Retry and a pin until the
/// transaction ends.
pub const LOCK_RUN: &str = concat!(
    "SELECT status IN ",
    ended!(),
    " AS ended, status, updated_at, is_deploy_run,
            snapshots_pinned_at IS NOT NULL AS pinned, tenant_org, tenant_project
     FROM runs WHERE id = $1 FOR UPDATE"
);

/// Whether a deletion of Run `$1` is not finished.
pub const UNFINISHED_OF_RUN: &str = "SELECT EXISTS (
         SELECT 1 FROM run_file_deletions WHERE run_id = $1 AND finished_at IS NULL)";

/// Lock the Runs `$1` against a request to delete their files until the transaction
/// ends. The weakest lock that conflicts with the `FOR UPDATE` of [`LOCK_RUN`]: the
/// scheduler can still change the status of such a Run.
pub const LOCK_SOURCES: &str = "SELECT 1 FROM runs WHERE id = ANY ($1) ORDER BY id FOR KEY SHARE";

/// Whether the uploaded files of one of the Runs `$1` were asked to be deleted.
pub const SOURCE_DELETED: &str = "SELECT EXISTS (
         SELECT 1 FROM run_file_deletions d
         JOIN run_file_deletion_kinds k ON k.deletion_id = d.id
         WHERE d.run_id = ANY ($1) AND k.kind = 'uploaded_files')";

/// Mark kind `$2` of deletion `$1` as begun, and whether that was `$3` ms ago or more.
pub const BEGIN_KIND: &str = "UPDATE run_file_deletion_kinds
     SET state = 'deleting',
         started_at = COALESCE(started_at, (extract(epoch FROM clock_timestamp()) * 1000)::bigint)
     WHERE deletion_id = $1 AND kind = $2
     RETURNING (extract(epoch FROM clock_timestamp()) * 1000)::bigint - started_at >= $3";

/// Write down a deletion, with the Attempts and the Take that the Run has now.
pub const INSERT: &str = "INSERT INTO run_file_deletions
         (id, run_id, org, project, requested_by, session_hash, confirmation_id,
          requested_at, reason, run_status, run_ended_at, deploy_run,
          approved_gate, attempts, last_take)
     SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
            EXISTS (SELECT 1 FROM events e
                    WHERE e.run_id = $2 AND e.payload ? 'GateApproved'),
            COALESCE((SELECT jsonb_object_agg(a.step_id, a.ids)
                      FROM (SELECT step_id, jsonb_agg(attempt_id) AS ids
                            FROM attempts WHERE run_id = $2 GROUP BY step_id) a),
                     '{}'::jsonb),
            (SELECT max(take) FROM run_services WHERE run_id = $2)";

/// The unfinished deletions, the first asked for first: at most `$1`.
pub const UNFINISHED: &str = "SELECT d.id, d.run_id, k.kind
     FROM (SELECT id, run_id, requested_at FROM run_file_deletions
           WHERE finished_at IS NULL
             AND EXISTS (SELECT 1 FROM run_file_deletion_kinds w
                         WHERE w.deletion_id = run_file_deletions.id
                           AND w.kind = ANY ($2) AND w.state <> 'finished')
           ORDER BY requested_at, id LIMIT $1) d
     JOIN run_file_deletion_kinds k ON k.deletion_id = d.id
     WHERE k.kind = ANY ($2) AND k.state <> 'finished'
     ORDER BY d.requested_at, d.id, k.kind";

/// Lock the kind `$2` of deletion `$1` while it is unfinished. As long as it is, the
/// Run has no Attempt the deletion does not cover (trigger
/// `runs_files_being_deleted`).
pub const LOCK_KIND: &str = "SELECT k.state FROM run_file_deletions d
     JOIN run_file_deletion_kinds k ON k.deletion_id = d.id
     WHERE d.id = $1 AND k.kind = $2 AND d.finished_at IS NULL AND k.state <> 'finished'
     FOR UPDATE";

/// Whether a log unit of Run `$1` has a ledger that is not purged: it may hold forge
/// tokens that are still to be revoked.
pub const LEDGER_LEFT: &str =
    "SELECT EXISTS (SELECT 1 FROM log_units WHERE run_id = $1 AND NOT purged)";

/// Whether the statement it is part of sees `depot_fence_borrows` whole. `depot
/// repair-records` replaces its rows with a `TRUNCATE`, and a statement whose
/// snapshot is older finds the table empty.
macro_rules! borrows_are_complete {
    () => {
        "EXISTS (SELECT 1 FROM depot_fence_borrows \
         WHERE borrower_fence = '#complete' AND owner_fence = '#complete')"
    };
}

/// [`borrows_are_complete`] for the statements about the Depot elsewhere.
pub const BORROWS_ARE_COMPLETE: &str = borrows_are_complete!();

/// Whether the borrow rows are whole, and which Runs need stored outputs of Run
/// `$1`: for each of its records, up to `$2` of the living records of other Runs
/// that borrow from it.
///
/// Each record's borrowers are read up to that number and not all of them: an
/// output that many Runs build on can have a hundred thousand.
pub const BORROWERS: &str = concat!(
    "SELECT ",
    borrows_are_complete!(),
    ", COALESCE((
         SELECT jsonb_agg(jsonb_build_array(
                    mine.fence_key, b.run, r.run_number, r.tenant_org))
         FROM depot_drain_records mine
         CROSS JOIN LATERAL (
             SELECT dr.run FROM depot_fence_borrows e
             JOIN depot_drain_records dr ON dr.fence_key = e.borrower_fence
             WHERE e.owner_fence = mine.fence_key AND dr.run <> $1
             LIMIT $2) b
         LEFT JOIN runs r ON r.id = b.run
         WHERE mine.run = $1), '[]'::jsonb)"
);
