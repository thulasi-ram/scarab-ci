//! Reclaiming what drains leave behind: the fence residue sweep and the pack
//! reclaimer (git-bug ad79c90), which deletes stale staging rows and orphan
//! pack objects.

use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::{Arc, PoisonError};

use scarab_storage::{ObjectStore, StoredObject};
use scarab_storage_s3::S3Storage;

use crate::depot::workspaced::pack::PackSession;
use crate::depot::workspaced::{
    now_secs, WorkspaceState, FENCE_RESIDUE_TTL_SECS, PACK_RECLAIM_ADVISORY_LOCK,
    PACK_RECLAIM_ORPHAN_BYTES, PACK_RECLAIM_ORPHAN_OBJECTS, PACK_RECLAIM_PACKS,
    PACK_RECLAIM_PASS_SKIPPED, PACK_RECLAIM_ROWS, PACK_RECLAIM_STALE_SECS,
};

/// One pass of the residue sweep: expired fence rows, then abandoned pack
/// sessions — everything a dead drain leaves behind that nothing else will
/// ever collect.
pub(super) async fn sweep_residue_once(state: &WorkspaceState) {
    let now = now_secs();

    // Fence residue (git-bug `212bb13`): write-ledger and drain-record
    // rows older than any token that could still touch them. Failure here
    // leaks a few rows until the next pass, so it is logged and never fatal —
    // and with the rows in Postgres (ADR-0067 part 2), N replicas sweeping is
    // N races to delete the same expired rows, which DELETE settles for free.
    match sweep_fence_residue(&state.db, now).await {
        Ok((0, 0)) => {}
        Ok((ledgers, records)) => tracing::info!(
            ledgers,
            records,
            "swept expired fence residue — write-ledger and drain-record rows no live \
             token can reach (git-bug 212bb13)"
        ),
        Err(e) => tracing::error!(
            error = %e,
            "the fence-residue sweep did not complete; stale ledger and drain-record \
             rows will wait for the next pass"
        ),
    }

    // Abandoned pack sessions (ADR-0067 parts 4–8), on the same TTL
    // discipline: a session untouched for a whole token lifetime belongs to a
    // drain that never came back — its fence can neither append nor seal any
    // more, so the open multipart upload is aborted (best-effort reclamation
    // of staged parts; an incomplete upload publishes nothing either way) and
    // the session forgotten. Sealed-but-uncommitted body packs stay behind as
    // unreachable bytes for the pack reclaimer (git-bug ad79c90):
    // [`reclaim_stale_staging_once`] collects their rows once the fence is
    // stale and quiet — error POSTs never flip `committed`, so `NOT
    // committed` staging with no fresh ledger touch and no success record is
    // exactly "staging of a drain that never finished" — and
    // [`reclaim_orphan_packs_once`] collects the bytes a cadence later.
    // `try_lock` skips any session a request is actively using, and the
    // session is TOMBSTONED under its own lock before the map entry goes
    // (git-bug 022aec8): a racer holding the `Arc` from before the removal
    // errs loudly on its next append instead of writing into a ghost.
    let stale: Vec<(String, Arc<tokio::sync::Mutex<PackSession>>)> = {
        let map = state.packs.lock().unwrap_or_else(PoisonError::into_inner);
        map.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    };
    let cutoff_ms = (now - FENCE_RESIDUE_TTL_SECS) * 1000;
    for (key, session) in stale {
        let Ok(mut guard) = session.try_lock() else {
            continue;
        };
        if guard.aborted || guard.last_touched_ms >= cutoff_ms {
            continue;
        }
        guard.aborted = true;
        state
            .packs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&key);
        let sealed = guard.sealed.len();
        guard.abort_open_pack().await;
        tracing::warn!(
            fence_key = %key,
            sealed_packs = sealed,
            "aborted an abandoned pack session — its fence outlived every token that \
             could seal it (drain never came back); sealed-but-uncommitted packs remain \
             as unreachable bytes"
        );
    }
}

/// Collect fence residue older than [`FENCE_RESIDUE_TTL_SECS`]: write-ledger
/// rows (`depot_fence_writes`) and drain-record rows (`depot_drain_records`).
/// Answers `(ledger_rows_removed, records_removed)`.
///
/// Staleness is per row — a ledger row's own `written_at`, a record's
/// `posted_at` (refreshed when an error record is overwritten) — so only
/// residue *nothing has touched* for a whole token lifetime goes. Sweeping a
/// live fence's row is impossible by the TTL bound; sweeping a dead fence's
/// ledger only re-restricts reads, the safe direction.
///
/// **The borrow-anchor exemption** (git-bug ec294b7, audit A1): drain-record
/// rows are no longer uniformly residue. A SUCCESS record posted at/after
/// `depot_borrow_tracking_epoch` is the anchor of its fence's borrow edges —
/// "borrower still has a record" is the committed-expiry gate's whole
/// predicate, so borrower-record lifetime must equal borrower-FENCE lifetime,
/// and fence expiry (the ec294b7 successor ticket) is that record's only
/// deleter. ERROR records stay TTL-swept (they commit no evidence and pin
/// nothing), and PRE-epoch success records keep the TTL sweep too: their
/// drains predate edge recording, their borrows were never protected — no
/// regression — and sweeping them is exactly what drains the epoch floor
/// that holds committed expiry shut (a permanent exemption there would
/// deadlock expiry forever).
pub(super) async fn sweep_fence_residue(
    db: &sqlx::PgPool,
    now: i64,
) -> Result<(u64, u64), sqlx::Error> {
    let cutoff = now - FENCE_RESIDUE_TTL_SECS;
    let ledgers = sqlx::query("DELETE FROM depot_fence_writes WHERE written_at < $1")
        .bind(cutoff)
        .execute(db)
        .await?
        .rows_affected();
    let epoch: i64 = sqlx::query_scalar("SELECT epoch FROM depot_borrow_tracking_epoch")
        .fetch_one(db)
        .await?;
    // Two statements, each with an index of its own: as one, the OR reads the
    // JSON of every record older than the cutoff (git-bug 06f4c08).
    let errors = sqlx::query(
        "DELETE FROM depot_drain_records \
         WHERE posted_at < $1 AND record->>'error' IS NOT NULL",
    )
    .bind(cutoff)
    .execute(db)
    .await?
    .rows_affected();
    let pre_epoch = sqlx::query("DELETE FROM depot_drain_records WHERE posted_at < $1")
        .bind(cutoff.min(epoch))
        .execute(db)
        .await?
        .rows_affected();
    Ok((ledgers, errors + pre_epoch))
}

// ---------------------------------------------------------------------------
// The pack reclaimer (git-bug ad79c90)
// ---------------------------------------------------------------------------
//
// STOP LINE — read before touching anything below. `NOT committed` is a HARD
// boundary: everything in this reclaimer deletes only STAGED rows (staging of
// a drain that never finished) and rowLESS bytes. COMMITTED rows are deleted
// ONLY by the control plane's expiry pass in `crate::depot::depot_expiry` (git-bug
// 6499fb1), which alone holds the license: per victim fence, one transaction
// that takes FOR UPDATE on the victim's `depot_packs` rows first, re-reads
// the full candidate predicate, re-checks that no borrow edge
// (`depot_fence_borrows`, written in every success record's transaction —
// git-bug ec294b7) has a borrower whose drain record still lives, honours the
// `depot_borrow_tracking_epoch` reachability floor for pre-epoch content, and
// deletes POINTERS only (the bytes go rowless for this reclaimer's byte
// scan). Nothing in THIS file may ever delete a committed row or the bytes a
// committed row points at.

/// One pass of the pack reclaimer: the stale-staging ROW pass (pointers),
/// then the orphan BYTE scan behind it. Serialised across replicas by
/// [`PACK_RECLAIM_ADVISORY_LOCK`] (economy only; every delete is
/// idempotent).
///
/// `pending_rowless` is this replica's first-seen-rowless map (see
/// [`reclaim_orphan_packs_once`]), owned by the loop and carried between
/// passes.
///
/// Fail-closed: a Postgres error ABORTS the pass — the reclaimer must never
/// infer "nothing to keep" from a database that could not answer
/// (the same rule as [`pack_rows_error`]). A skipped pass increments
/// `scarab_workspace_pack_reclaim_pass_skipped_total` and logs why; losing
/// the advisory-lock race is not a skip (another replica is running the
/// pass) and only logs at debug.
pub(super) async fn pack_reclaim_pass(
    state: &WorkspaceState,
    pending_rowless: &mut HashSet<String>,
) {
    // The advisory lock lives on ONE dedicated pooled connection for the
    // whole pass — session-scoped locks release with the session, so the
    // connection is held, and if the explicit unlock fails the connection is
    // closed rather than returned to the pool still holding the lock.
    let mut conn = match state.db.acquire().await {
        Ok(conn) => conn,
        Err(e) => {
            PACK_RECLAIM_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                error = %e,
                "pack reclaim: pass SKIPPED — no database connection for the advisory \
                 lock; nothing was deleted, the next pass retries (git-bug ad79c90)"
            );
            return;
        }
    };
    let locked: bool = match sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(PACK_RECLAIM_ADVISORY_LOCK)
        .fetch_one(&mut *conn)
        .await
    {
        Ok(locked) => locked,
        Err(e) => {
            PACK_RECLAIM_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                error = %e,
                "pack reclaim: pass SKIPPED — the advisory-lock query failed; nothing \
                 was deleted, the next pass retries (git-bug ad79c90)"
            );
            return;
        }
    };
    if !locked {
        tracing::debug!(
            "pack reclaim: another replica holds the pass lock — not a skip, the \
             work is happening elsewhere"
        );
        return;
    }

    match reclaim_stale_staging_once(&state.db).await {
        Ok((member_rows, pack_keys)) => {
            if member_rows > 0 || !pack_keys.is_empty() {
                PACK_RECLAIM_ROWS.fetch_add(member_rows, Ordering::Relaxed);
                PACK_RECLAIM_PACKS.fetch_add(pack_keys.len() as u64, Ordering::Relaxed);
                tracing::info!(
                    member_rows,
                    packs = pack_keys.len(),
                    stale_after_secs = PACK_RECLAIM_STALE_SECS,
                    "pack reclaim: deleted stale STAGED pack rows — staging of drains \
                     that never finished, quiet past the staleness bound (git-bug \
                     ad79c90); their bytes become rowless orphans for the byte scan"
                );
            }
            // The byte scan runs only behind a row pass that ANSWERED: its
            // skip set is that pass's deletions, so bytes outlive pointers by
            // at least one cadence even for rows deleted seconds ago.
            let skip: HashSet<String> = pack_keys.into_iter().collect();
            match reclaim_orphan_packs_once(&state.db, &state.cold, &skip, pending_rowless).await {
                Ok((0, _)) => {}
                Ok((objects, bytes)) => {
                    PACK_RECLAIM_ORPHAN_OBJECTS.fetch_add(objects, Ordering::Relaxed);
                    PACK_RECLAIM_ORPHAN_BYTES.fetch_add(bytes, Ordering::Relaxed);
                    tracing::info!(
                        objects,
                        bytes,
                        stale_after_secs = PACK_RECLAIM_STALE_SECS,
                        "pack reclaim: deleted rowless pack objects — bytes no index \
                         row points at, past the staleness bound and seen rowless on \
                         two consecutive scans (git-bug ad79c90)"
                    );
                }
                Err(why) => {
                    PACK_RECLAIM_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
                    tracing::error!(
                        why,
                        "pack reclaim: byte scan SKIPPED — nothing was deleted \
                         (fail-closed); the next pass retries (git-bug ad79c90)"
                    );
                }
            }
        }
        Err(e) => {
            PACK_RECLAIM_PASS_SKIPPED.fetch_add(1, Ordering::Relaxed);
            tracing::error!(
                error = %e,
                "pack reclaim: pass ABORTED on a Postgres error — nothing was deleted \
                 (fail-closed: absence of an answer is never absence of rows); the \
                 next pass retries (git-bug ad79c90)"
            );
        }
    }

    match sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(PACK_RECLAIM_ADVISORY_LOCK)
        .execute(&mut *conn)
        .await
    {
        Ok(_) => {}
        Err(e) => {
            tracing::warn!(
                error = %e,
                "pack reclaim: advisory unlock failed — closing the connection so the \
                 pool never re-serves a session that still holds the pass lock"
            );
            let _ = sqlx::Connection::close(conn.detach()).await;
        }
    }
}

/// The stale-staging ROW pass (git-bug ad79c90, slice 1): delete the
/// `NOT committed` pack rows — members first, then packs — of every fence
/// that is BOTH stale (its newest staged pack is older than
/// [`PACK_RECLAIM_STALE_SECS`]) and quiet (no ledger touch since the cutoff,
/// and no drain record that is either recent or a SUCCESS). Success records
/// are protected unconditionally: their staging was flipped committed in the
/// record transaction, and any uncommitted remainder under a success record
/// is a state this pass must leave for a human, never collect. Seal-time
/// staging refuses to write rows once a fence has a success record (git-bug
/// 10502a1), so no code path is known to produce that state.
///
/// Answers `(member_rows_deleted, pack_keys_deleted)`; the keys are the
/// pass's in-memory SKIP SET — the byte scan must not touch objects whose
/// rows died this pass, so bytes outlive pointers by at least one cadence.
///
/// One transaction, and the cutoff comes from Postgres `now()` on that same
/// transaction — one clock authority; replica clocks never decide staleness.
/// See the STOP LINE above: `NOT committed` in every DELETE is the boundary.
///
/// `pub` for one caller class only: the cross-crate acceptance tests
/// (`crates/scarab-workspace-client/tests/drain_roundtrip/`), which prove a
/// reclaim pass mid-drain cannot damage a live scattered drain. Production
/// entry is [`pack_reclaim_pass`].
pub async fn reclaim_stale_staging_once(
    db: &sqlx::PgPool,
) -> Result<(u64, Vec<String>), sqlx::Error> {
    let mut tx = db.begin().await?;
    let cutoff: i64 = sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM now())::bigint - $1")
        .bind(PACK_RECLAIM_STALE_SECS)
        .fetch_one(&mut *tx)
        .await?;

    // Step 1 — LOCK the doomed pack rows (`FOR UPDATE`) before touching any
    // member row. This is what makes the slice-0 interleaving argument hold
    // on THIS side: the drain path's committed-flip UPDATE and this SELECT
    // contend on the same `depot_packs` rows, so flip-first means this
    // re-evaluates `NOT committed` on unblock and drops the row from the
    // doomed set, while reclaim-first means the flip misses the row and the
    // drain's in-transaction re-check sees the absence (422 re-drive). A
    // member DELETE that only joined `depot_packs` would take no row locks
    // there and could interleave with a live flip.
    //
    // `stale` keys on the newest STAGED pack per fence (0044's `created_at`,
    // preserved across re-staging by ON CONFLICT DO NOTHING, is
    // first-staging time); `quiet` then demands no ledger write since the
    // cutoff (a live drain re-PUTs every closure tree and `ledger_append`
    // refreshes `written_at` — slice 0) and no drain record that is either
    // recent (a crash-resume may still re-drive it) or a SUCCESS (protected
    // unconditionally).
    let doomed: Vec<String> = sqlx::query_scalar(
        "WITH stale AS ( \
             SELECT p.fence_key FROM depot_packs p \
             WHERE NOT p.committed \
             GROUP BY p.fence_key \
             HAVING max(p.created_at) < $1 \
         ), quiet AS ( \
             SELECT s.fence_key FROM stale s \
             WHERE NOT EXISTS ( \
                     SELECT 1 FROM depot_fence_writes w \
                     WHERE w.fence_key = s.fence_key AND w.written_at >= $1) \
               AND NOT EXISTS ( \
                     SELECT 1 FROM depot_drain_records r \
                     WHERE r.fence_key = s.fence_key \
                       AND (r.posted_at >= $1 OR r.record->>'error' IS NULL)) \
         ) \
         SELECT p.pack_key FROM depot_packs p \
         JOIN quiet q ON q.fence_key = p.fence_key \
         WHERE NOT p.committed \
         FOR UPDATE OF p",
    )
    .bind(cutoff)
    .fetch_all(&mut *tx)
    .await?;
    if doomed.is_empty() {
        tx.commit().await?;
        return Ok((0, Vec::new()));
    }

    // Steps 2 and 3 — members first, then the packs themselves, both keyed by
    // the exact locked set (never by re-evaluating the predicate: the locks
    // are on these rows).
    let member_rows = sqlx::query("DELETE FROM depot_pack_members WHERE pack_key = ANY($1)")
        .bind(&doomed)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    // `AND NOT committed` is redundant under the FOR UPDATE locks — nothing
    // can have flipped these rows — and stays anyway: the stop line above is
    // enforced mechanically in every DELETE, not by an argument.
    let pack_keys: Vec<String> = sqlx::query_scalar(
        "DELETE FROM depot_packs \
         WHERE pack_key = ANY($1) AND NOT committed \
         RETURNING pack_key",
    )
    .bind(&doomed)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((member_rows, pack_keys))
}

/// The orphan BYTE scan (git-bug ad79c90, slice 2): delete `packs/` objects
/// that no `depot_packs` row names — the byte half of pointers-before-bytes.
/// That is crash debris (a drain that died between multipart-complete and
/// row staging), commit packs whose record transaction never ran (a
/// succeeded drain ALWAYS has a `kind = 'commit'` row, so a rowless old
/// commit pack is a pre-record crash or a POST that lost), and the bytes
/// behind rows the row pass deleted. See the STOP LINE above [`pack_reclaim_pass`]: an object
/// with ANY row is untouchable here — committed-pack expiry is ec294b7's,
/// not this scan's.
///
/// An object is deleted only when ALL of:
/// - not in `skip` — the row pass's same-pass deletions, so bytes outlive
///   pointers by at least one full cadence;
/// - older than [`PACK_RECLAIM_STALE_SECS`] by its own `modified_ms`,
///   against Postgres `now()` (one clock authority);
/// - rowless in `depot_packs` (batched lookups; a query error aborts the
///   scan — absence of an answer is never absence of rows, the
///   [`pack_rows_error`] rule);
/// - its fence is quiet (no fresh ledger write, no recent-or-success drain
///   record, no fresh pack row — a mid-drain fence's staging failure must
///   not cost it the pack another of its seals just landed);
/// - and it was ALREADY seen rowless by this replica's PREVIOUS scan
///   (`pending_rowless`, the per-replica first-seen-rowless map). The hazard
///   this map answers is the RECENCY of another replica's row deletion —
///   that replica's skip set is local to it, so this replica defers every
///   first observation one full cadence. A restart empties the map, which
///   only lengthens the grace (fails safe). Deliberately NOT an
///   object-age or process-start bound: those encode the wrong fact.
///
/// Fail-closed: a list error or a Postgres error skips the whole scan
/// (`Err(why)` — the caller counts and logs it); a single delete failure is
/// logged and the object stays pending, so the next scan retries it.
///
/// `pub` for the same one caller class as [`reclaim_stale_staging_once`].
pub async fn reclaim_orphan_packs_once(
    db: &sqlx::PgPool,
    cold: &S3Storage,
    skip: &HashSet<String>,
    pending_rowless: &mut HashSet<String>,
) -> Result<(u64, u64), String> {
    let listed = cold.list_objects("packs/").await.map_err(|e| {
        format!("listing packs/ failed — cannot tell orphaned from live without a listing: {e}")
    })?;
    let pg_now: i64 = sqlx::query_scalar("SELECT EXTRACT(EPOCH FROM now())::bigint")
        .fetch_one(db)
        .await
        .map_err(|e| format!("reading the clock authority failed: {e}"))?;
    let cutoff = pg_now - PACK_RECLAIM_STALE_SECS;
    let candidates: Vec<&StoredObject> = listed
        .iter()
        .filter(|o| !skip.contains(&o.key))
        .filter(|o| o.modified_ms < cutoff * 1000)
        .collect();

    // Which candidates have a row — batched, fail-closed on error.
    let mut rowed: HashSet<String> = HashSet::new();
    for chunk in candidates.chunks(500) {
        let keys: Vec<String> = chunk.iter().map(|o| o.key.clone()).collect();
        let present: Vec<String> =
            sqlx::query_scalar("SELECT pack_key FROM depot_packs WHERE pack_key = ANY($1)")
                .bind(&keys)
                .fetch_all(db)
                .await
                .map_err(|e| format!("the rowed-object lookup failed: {e}"))?;
        rowed.extend(present);
    }
    let rowless: Vec<&StoredObject> = candidates
        .into_iter()
        .filter(|o| !rowed.contains(&o.key))
        .collect();

    // Which rowless objects belong to a fence that is still making noise —
    // batched over the distinct fence keys parsed from
    // `packs/<fence_key>/<name>`. An unparseable key has no fence to vouch
    // for it AND no fence to indict; it is kept (fail-closed) and logged.
    let fences: Vec<String> = rowless
        .iter()
        .filter_map(|o| o.key.split('/').nth(1))
        .map(str::to_string)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut live_fences: HashSet<String> = HashSet::new();
    for chunk in fences.chunks(500) {
        let keys: Vec<String> = chunk.to_vec();
        let live: Vec<String> = sqlx::query_scalar(
            "SELECT f.fence_key FROM UNNEST($1::text[]) AS f(fence_key) \
             WHERE EXISTS (SELECT 1 FROM depot_fence_writes w \
                           WHERE w.fence_key = f.fence_key AND w.written_at >= $2) \
                OR EXISTS (SELECT 1 FROM depot_drain_records r \
                           WHERE r.fence_key = f.fence_key \
                             AND (r.posted_at >= $2 OR r.record->>'error' IS NULL)) \
                OR EXISTS (SELECT 1 FROM depot_packs p \
                           WHERE p.fence_key = f.fence_key AND p.created_at >= $2)",
        )
        .bind(&keys)
        .bind(cutoff)
        .fetch_all(db)
        .await
        .map_err(|e| format!("the quiet-fence lookup failed: {e}"))?;
        live_fences.extend(live);
    }

    let mut deleted_objects = 0u64;
    let mut deleted_bytes = 0u64;
    let mut next_pending: HashSet<String> = HashSet::new();
    for obj in rowless {
        let Some(fence) = obj.key.split('/').nth(1) else {
            tracing::warn!(
                key = %obj.key,
                "pack reclaim: an object under packs/ has no fence path component — \
                 kept, and worth a human look"
            );
            continue;
        };
        if live_fences.contains(fence) {
            continue;
        }
        if !pending_rowless.contains(&obj.key) {
            // First rowless observation by this replica: defer one cadence.
            next_pending.insert(obj.key.clone());
            continue;
        }
        match cold.delete(&obj.key).await {
            Ok(()) => {
                deleted_objects += 1;
                deleted_bytes += obj.size;
            }
            Err(e) => {
                // Per-object failure: logged, kept pending so the next scan
                // retries without another first-seen deferral.
                tracing::warn!(
                    key = %obj.key,
                    error = %e,
                    "pack reclaim: deleting a rowless pack object failed — it stays \
                     pending for the next scan"
                );
                next_pending.insert(obj.key.clone());
            }
        }
    }
    *pending_rowless = next_pending;
    Ok((deleted_objects, deleted_bytes))
}
