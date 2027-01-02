//! The statements of the early deletion of a Run's files.

/// Whether somebody approved a Gate of the Run `r`.
macro_rules! approved_gate {
    () => {
        "EXISTS (SELECT 1 FROM events e
                    WHERE e.run_id = r.id AND e.payload ? 'GateApproved')"
    };
}

/// The Caches whose content Run `$1` saved: those it was the last to save, and those
/// that a later Run restored and saved again unchanged.
///
/// A Run that began over an hour after the request restored none of them, as each pass
/// forgets what was saved since. It made the same content itself, in files of its own,
/// and its Cache stays: an output can be kept for months, and each pass until then
/// would take that Cache again.
macro_rules! caches_of_the_run {
    () => {
        "project = (SELECT project FROM runs WHERE id = $1)
         AND (run_id = $1 OR NOT EXISTS (
             SELECT 1 FROM runs saver
             JOIN run_file_deletions asked ON asked.run_id = $1 AND asked.finished_at IS NULL
             WHERE saver.id = cache_entries.run_id
               AND saver.created_at > asked.requested_at + 3600000)
           AND tree_root IN (
             SELECT saved.value FROM depot_drain_records dr
             CROSS JOIN LATERAL jsonb_each_text(
                 CASE jsonb_typeof(dr.record->'cache_roots')
                     WHEN 'object' THEN dr.record->'cache_roots' ELSE '{}' END) saved
             WHERE dr.run = $1))"
    };
}

/// What `depot_packs.dedup_scope` says of a pack that no new record may stand on: an
/// admin asked to delete it. It is the scope of no Run, and the Depot leaves it out of
/// the directories it shares between Orgs too. A Depot from before it still lets a
/// record stand on a directory in such a pack, and on no file.
pub const CLOSED_TO_BORROWERS: &str = "closed";

/// Close the committed packs of Run `$1` to new borrowers, as `$2`
/// ([`CLOSED_TO_BORROWERS`]). Without this an output that is kept for one Run gets new
/// Runs that need it for as long as its repository is active.
///
/// It passes over a pack that a record is claiming, or expiry is deleting, now: a claim
/// locks packs in an order of its own, so waiting here could end in a deadlock. The
/// next pass closes what this one left.
pub const CLOSE_PACKS: &str = "UPDATE depot_packs SET dedup_scope = $2
     WHERE pack_key IN (
         SELECT p.pack_key FROM depot_packs p
         WHERE p.fence_key IN (SELECT fence_key FROM depot_drain_records WHERE run = $1)
           AND p.committed AND p.dedup_scope IS DISTINCT FROM $2
         FOR NO KEY UPDATE OF p SKIP LOCKED)";

/// The deletions of Run `$1`, the first one first, each with its kinds.
pub const OF_RUN: &str = "SELECT d.id, d.requested_by, d.requested_at, d.reason, d.attempts,
            d.last_take, d.finished_at, d.run_status, d.run_ended_at, d.approved_gate,
            d.deploy_run, COALESCE(c.objects, 0) AS late_objects,
            k.kind, k.state, k.objects, k.bytes,
            k.finished_at AS kind_finished_at, k.kept, k.needed_by
     FROM run_file_deletions d
     JOIN run_file_deletion_kinds k ON k.deletion_id = d.id
     LEFT JOIN run_file_deletion_rechecks c ON c.deletion_id = d.id
     WHERE d.run_id = $1
     ORDER BY d.requested_at, d.id";

/// Run `$1`, its row locked against a Rerun, a Retry and a pin until the
/// transaction ends, and against a Run that takes a file of it ([`LOCK_SOURCES`]):
/// `FOR NO KEY UPDATE` would let that one pass.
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

/// What the record keeps of Run `$1`, and how many Caches, uploaded files and typed
/// secrets would go.
pub const FACTS: &str = concat!(
    "SELECT r.status, r.updated_at, r.is_deploy_run, ",
    approved_gate!(),
    " AS approved_gate,
            (SELECT count(*) FROM cache_entries WHERE ",
    caches_of_the_run!(),
    ") AS caches,
            (SELECT count(*) FROM run_file_inputs WHERE run_id = $1) AS uploaded_files,
            (SELECT count(*) FROM run_secret_inputs
             WHERE run_id = $1 AND sealed IS NOT NULL) AS secret_inputs
     FROM runs r WHERE r.id = $1"
);

/// Forget the Caches whose content Run `$1` saved: no later Run starts from one.
pub const FORGET_CACHES: &str = concat!("DELETE FROM cache_entries WHERE ", caches_of_the_run!());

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
pub const INSERT: &str = concat!(
    "INSERT INTO run_file_deletions
         (id, run_id, org, project, requested_by, session_hash, confirmation_id,
          requested_at, reason, run_status, run_ended_at, deploy_run,
          approved_gate, attempts, last_take)
     SELECT $1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
            ",
    approved_gate!(),
    ",
            COALESCE((SELECT jsonb_object_agg(a.step_id, a.ids)
                      FROM (SELECT step_id, jsonb_agg(attempt_id) AS ids
                            FROM attempts WHERE run_id = $2 GROUP BY step_id) a),
                     '{}'::jsonb),
            (SELECT max(take) FROM run_services WHERE run_id = $2)
     FROM runs r WHERE r.id = $2"
);

/// The unfinished kinds among `$2` of at most `$1` deletions, the one looked at
/// longest ago first: an output that another Run needs can keep one unfinished for
/// weeks, and it holds up no other.
pub const UNFINISHED: &str = "SELECT d.id, d.run_id, k.kind
     FROM (SELECT id, run_id, requested_at FROM run_file_deletions
           WHERE finished_at IS NULL
             AND EXISTS (SELECT 1 FROM run_file_deletion_kinds w
                         WHERE w.deletion_id = run_file_deletions.id
                           AND w.kind = ANY ($2) AND w.state <> 'finished')
           ORDER BY (SELECT min(w.checked_at) FROM run_file_deletion_kinds w
                     WHERE w.deletion_id = run_file_deletions.id
                       AND w.kind = ANY ($2) AND w.state <> 'finished') NULLS FIRST,
                    requested_at, id
           LIMIT $1) d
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

/// Whether the borrow rows are whole; how many stored outputs of Run `$1`, and how
/// many of the files it was given, other Runs need; and for each of its records up to
/// `$2` of the living records of other Runs that borrow from it.
///
/// An output counts also when only another output of the Run borrows from it, and
/// that one is needed: both stay.
///
/// Each record's borrowers are read up to that number and not all of them: an
/// output that many Runs build on can have a hundred thousand.
pub const BORROWERS: &str = concat!(
    "WITH RECURSIVE mine AS (
         SELECT fence_key, attempt = '' AS given FROM depot_drain_records WHERE run = $1),
     direct AS (
         SELECT mine.fence_key, b.run FROM mine
         CROSS JOIN LATERAL (
             SELECT dr.run FROM depot_fence_borrows e
             JOIN depot_drain_records dr ON dr.fence_key = e.borrower_fence
             WHERE e.owner_fence = mine.fence_key AND dr.run <> $1
             LIMIT $2) b),
     held AS (
         SELECT fence_key FROM direct
         UNION
         SELECT mine.fence_key FROM held
         JOIN depot_fence_borrows e ON e.borrower_fence = held.fence_key
         JOIN mine ON mine.fence_key = e.owner_fence)
     SELECT ",
    borrows_are_complete!(),
    " AS complete,
            (SELECT count(*) FROM held JOIN mine USING (fence_key) WHERE NOT given) AS outputs,
            (SELECT count(*) FROM held JOIN mine USING (fence_key) WHERE given) AS files,
            (SELECT count(*) FROM mine WHERE NOT given AND EXISTS (
                 SELECT 1 FROM depot_fence_borrows e WHERE e.borrower_fence = mine.fence_key
                   AND e.owner_fence NOT IN (SELECT fence_key FROM mine))) AS from_others,
            COALESCE((SELECT jsonb_agg(jsonb_build_array(
                          d.fence_key, d.run, r.run_number, r.tenant_org, r.tenant_project,
                          r.ir->>'retention_profile',
                          CASE WHEN r.snapshots_pinned_at IS NULL
                                AND r.status IN ",
    ended!(),
    "                          THEN r.updated_at END))
                      FROM direct d LEFT JOIN runs r ON r.id = d.run),
                     '[]'::jsonb) AS borrowers"
);

/// What is left of the stored outputs (`$2` false) or of the files it was given
/// (`$2` true) of Run `$1`: the keys of its drains, those of `$3` among them; whether
/// the Depot has a row of one; and how long ago the Run ended, in ms.
///
/// A record with an error stores nothing and does not count. A pack that a failed
/// Attempt left does.
pub const OUTPUTS_LEFT: &str = "WITH fences AS (
         SELECT fence_key FROM depot_drain_records WHERE run = $1 AND (attempt = '') = $2
         UNION SELECT unnest($3::text[]))
     SELECT ARRAY(SELECT fence_key FROM fences ORDER BY 1) AS fences,
            EXISTS (SELECT 1 FROM fences JOIN depot_packs USING (fence_key))
            OR EXISTS (SELECT 1 FROM fences JOIN depot_drain_records r USING (fence_key)
                       WHERE r.record->>'error' IS NULL) AS stored,
            (extract(epoch FROM clock_timestamp()) * 1000)::bigint - ru.updated_at
                AS ended_ms_ago
     FROM runs ru WHERE ru.id = $1";

/// Write down the objects `$3`, of `$4` bytes, as found by kind `$2` of deletion
/// `$1`. One that was found before is not counted again.
pub const NOTE_FOUND: &str = "INSERT INTO run_file_deletion_objects
         (deletion_id, kind, object_key, bytes)
     SELECT $1, $2, * FROM unnest($3::text[], $4::bigint[])
     ON CONFLICT DO NOTHING";

/// The counts of kind `$2` of deletion `$1`, from what was found.
pub const COUNT_FOUND: &str = "UPDATE run_file_deletion_kinds k
     SET state = 'deleting', checked_at = $3, objects = f.n, bytes = f.b,
         listed_at = (extract(epoch FROM clock_timestamp()) * 1000)::bigint,
         started_at = COALESCE(started_at, (extract(epoch FROM clock_timestamp()) * 1000)::bigint)
     FROM (SELECT count(*) AS n, COALESCE(sum(bytes), 0)::bigint AS b
           FROM run_file_deletion_objects WHERE deletion_id = $1 AND kind = $2) f
     WHERE k.deletion_id = $1 AND k.kind = $2";

/// Kind `$2` of deletion `$1` is done at `$3`.
pub const FINISH_KIND: &str = "UPDATE run_file_deletion_kinds
     SET state = 'finished', checked_at = $3, finished_at = $3, kept = 0, needed_by = '{}',
         digest = (SELECT sha256(convert_to(
                              string_agg(object_key || ' ' || bytes || chr(10), ''
                                         ORDER BY object_key COLLATE \"C\"), 'UTF8'))
                   FROM run_file_deletion_objects WHERE deletion_id = $1 AND kind = $2)
     WHERE deletion_id = $1 AND kind = $2";

/// Forget the Workspace Snapshots of Run `$1`, which has ended and whose stored
/// outputs are gone. One with no identity of its own keeps its root as that, so it
/// reads as "made a workspace that is gone" and a Rerun makes it again.
pub const FORGET_ROOTS: [&str; 2] = [
    "UPDATE step_runs SET output_identity = COALESCE(output_identity, output_snapshot),
                          output_snapshot = NULL
     WHERE run_id = $1 AND output_snapshot IS NOT NULL",
    "UPDATE attempts SET output_identity = COALESCE(output_identity, output_snapshot),
                         output_snapshot = NULL
     WHERE run_id = $1 AND output_snapshot IS NOT NULL",
];
