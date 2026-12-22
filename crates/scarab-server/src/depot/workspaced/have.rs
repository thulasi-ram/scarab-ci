//! Batch existence: which of a list of hashes the Depot already holds, and
//! the borrow edges a dedup against another fence's pack records.

use std::collections::HashSet;

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};

use scarab_storage::{tagged_address, HashAlgo};
use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::auth::{fence_claim, valid_address, Authenticated};
use crate::depot::workspaced::fence_key;
use crate::depot::workspaced::marks::run_marks;
use crate::depot::workspaced::pack::pack_rows_error;
use crate::depot::workspaced::{warm_blob_path, warm_has, warm_tree_path};
use crate::depot::workspaced::{WorkspaceState, WsError, HAVE_MAX_HASHES};

// ---------------------------------------------------------------------------
// Batch existence
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
pub struct HaveRequest {
    #[serde(default)]
    pub blobs: Vec<String>,
    #[serde(default)]
    pub trees: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct HaveResponse {
    pub missing_blobs: Vec<String>,
    pub missing_trees: Vec<String>,
    /// Additive (ADR-0067 part 4, OQ4): what the **warm tier** lacks, blobs
    /// and trees alike — the answer `missing_blobs`/`missing_trees` used to
    /// give before they became durable-set answers. Cache-only dedup keys on
    /// this; a pre-slice-4 client simply never reads it.
    pub missing_warm: Vec<String>,
}

/// `POST /v1/cas/have` — which of these are not yet **durable**, and which
/// the warm tier lacks.
///
/// Returns **missing**, not present, on purpose: missing is what the client acts
/// on, and in the high-hit-rate case the response is nearly empty.
///
/// **`missing_blobs` / `missing_trees` answer the DURABLE index**
/// (`depot_pack_members`, ADR-0067 parts 4 and 9) — not the warm tier, and
/// deliberately not the loose legacy objects either: a durable miss means
/// "upload it", which is the safe direction, and legacy loose content
/// re-uploads exactly once and lands packed. This is what retired the second
/// pass: a drain's durable dedup must key on what the packs hold, because a
/// blob the warm tier has but no pack holds is NOT durable — under the old
/// warm answer the client would skip the upload, nothing would pack it, and
/// the drain record would promise a durability nothing backs.
///
/// **`missing_warm` answers the warm tier** — the old semantics, additive
/// (OQ4). Cache-only content (build scratch) keys on it: scratch is an
/// evictable warm convenience, so warm presence is the whole question.
///
/// **A fenced caller is answered for its own Org only** (git-bug 0543d7c):
/// a blob counts as durable when the caller's fence, its Run or its Org
/// stored it ([`DurableFor`]), and as warm when it is durable for the caller
/// or a drain of its Run or its Org PUT it here ([`run_marks`]).
/// Every tree is reported missing. A drain PUTs all its trees and asks about
/// none, so any other answer about a tree would only tell a token's holder
/// what other Orgs have stored.
///
/// A pack-index query failure is a **500, never a verdict**: answering
/// "missing" off a blinked database would re-upload a workspace (waste, and
/// the drain's own index transaction would fail anyway), and answering
/// "present" would skip an upload — the one unrecoverable direction.
pub(super) async fn have(
    State(state): State<WorkspaceState>,
    Authenticated(claims): Authenticated,
    Json(req): Json<HaveRequest>,
) -> Result<Json<HaveResponse>, WsError> {
    let fence = fence_claim(&claims);
    let caller_key = fence.map(fence_key);
    let asker = match (fence, &caller_key) {
        (Some(fence), Some(key)) => DurableFor::Fence {
            key,
            run: &fence.run,
        },
        _ => DurableFor::Anyone,
    };
    let total = req.blobs.len() + req.trees.len();
    if total > HAVE_MAX_HASHES {
        return Err(WsError::BadRequest(format!(
            "{total} hashes exceeds the {HAVE_MAX_HASHES} per-request cap — chunk the batch"
        )));
    }

    // The response echoes each missing address AS THE CLIENT SPELLED IT —
    // tagged or bare — because the client correlates the answer against its
    // own request set (ADR-0067 part 12). Only the probes are normalized.
    let blobs: Vec<(String, String)> = req
        .blobs
        .iter()
        .map(|h| valid_address(h).map(|bare| (h.clone(), bare)))
        .collect::<Result<_, _>>()?;
    let trees: Vec<(String, String)> = req
        .trees
        .iter()
        .map(|h| valid_address(h).map(|bare| (h.clone(), bare)))
        .collect::<Result<_, _>>()?;

    let durable_blobs = durable_present_of(
        &state.db,
        PackMemberKind::Blob,
        blobs.iter().map(|(_, bare)| bare.as_str()),
        asker,
    )
    .await?;
    let durable_trees = if fence.is_some() {
        HashSet::new()
    } else {
        durable_present_of(
            &state.db,
            PackMemberKind::Tree,
            trees.iter().map(|(_, bare)| bare.as_str()),
            asker,
        )
        .await?
    };

    let missing = |asked: &[(String, String)], present: &HashSet<String>| -> Vec<String> {
        asked
            .iter()
            .filter(|(_, bare)| !present.contains(bare))
            .map(|(spelled, _)| spelled.clone())
            .collect()
    };
    let missing_blobs = missing(&blobs, &durable_blobs);
    let missing_trees = missing(&trees, &durable_trees);

    let mut missing_warm;
    if let Some(fence) = fence {
        let mut marks = run_marks(&state, &fence.run).await.reader();
        let asked: Vec<_> = blobs
            .into_iter()
            .map(|(spelled, bare)| {
                let durable = durable_blobs.contains(&bare);
                (spelled, warm_blob_path(&state, &bare), durable)
            })
            .collect();
        missing_warm = tokio::task::spawn_blocking(move || {
            let mut missing = Vec::new();
            for (spelled, path, durable) in asked {
                match marks.stored_by_us(&path)? {
                    Some(ours) if ours || durable => {}
                    _ => missing.push(spelled),
                }
            }
            Ok::<_, WsError>(missing)
        })
        .await
        .map_err(|e| WsError::Backend(format!("reading warm files' marks: {e}")))??;
        missing_warm.extend(trees.iter().map(|(spelled, _)| spelled.clone()));
    } else {
        missing_warm = Vec::new();
        // `warm_has`, not `metadata(..).is_err()`: a broken volume must not
        // report every object as missing. That direction is not merely
        // wasteful — the client would re-upload the entire workspace over a
        // volume that cannot store it, and each PUT would then fail anyway,
        // one round trip at a time.
        let paths = blobs
            .iter()
            .map(|(spelled, bare)| (spelled, warm_blob_path(&state, bare)))
            .chain(
                trees
                    .iter()
                    .map(|(spelled, bare)| (spelled, warm_tree_path(&state, bare))),
            );
        for (spelled, path) in paths {
            if !warm_has(&path).await? {
                missing_warm.push(spelled.clone());
            }
        }
    }
    Ok(Json(HaveResponse {
        missing_blobs,
        missing_trees,
        missing_warm,
    }))
}

/// Who asks what is durable, which decides whose packs count.
#[derive(Clone, Copy)]
pub(super) enum DurableFor<'a> {
    /// The control plane and the Depot's own warm sweep: every committed pack.
    Anyone,
    /// A drain: its own packs, committed or not, and committed packs as far
    /// as [`durable_present_of`] says.
    Fence { key: &'a str, run: &'a str },
}

/// The packs `p` whose blobs the fence `$2` of Run `$3` may stand on: its
/// own, and the committed ones of its Run or its Org (git-bug 0543d7c).
///
/// The scopes are one uncorrelated subquery, so Postgres reads the Run once
/// per statement. A Run without an Org puts a NULL in the array, which
/// matches nothing. `run:` stays in it for a Run that has an Org: its Run
/// files may be stored before the Org is on its row.
const BLOB_PACK_IN_SCOPE: &str = "(p.fence_key = $2 OR (p.committed AND p.dedup_scope = \
     ANY((SELECT ARRAY['run:' || $3::text, \
       (SELECT 'org:' || r.tenant_org FROM runs r WHERE r.id = $3)])::text[])))";

/// Which of these bare-hex addresses the durable pack index already holds —
/// one query per kind, tagged on the way in, bare on the way out. A query
/// failure is the caller's 500 ([`pack_rows_error`]): presence here licenses
/// SKIPPING an upload, so it must never be guessed.
///
/// **One index probe per address** (git-bug 6daae1d): the query asks, per
/// input address, whether ANY qualifying row exists (`unnest` + `EXISTS`),
/// so each probe walks the `(address, pack_key)` primary key and stops at
/// the first committed row. The earlier `SELECT DISTINCT … address =
/// ANY($1)` had to produce every row of every address: a tree shared by
/// many drains has a row per drain, and with 10,000 addresses the planner
/// chose a parallel sequential scan of the whole members table plus a sort
/// (EXPLAIN on a 6M-row synthetic table: seq scan, 360K rows sorted to
/// disk). The scan grows with the table; on the reported install each
/// 10,000-address question took 13-25 s, and the warm sweep asked 132.
///
/// **The committed predicate** (git-bug afb13c2): a row counts only when its
/// pack is `committed` — sealed AND owned by a drain record transaction that
/// finished — or when it belongs to the asking fence's own staging. Body packs
/// are indexed at seal time now, before any commit pack exists, so an
/// unfiltered read would let another fence dedup against never-committed
/// staging the future reclaimer deletes (the ec294b7 class widened). The one
/// caller allowed to trust staged rows is the fence that staged them: its
/// retried drain must not re-upload what it already sealed, and its own
/// record transaction is the only thing that can commit those rows.
///
/// **A fence's blobs are scoped to its Org, its trees are not** (git-bug
/// 0543d7c). A blob a fence never uploaded is one it may not have, so
/// another Org's copy must not count. A tree reaches this question only
/// after `validate_drain_closure` found it in the fence's write ledger, and
/// a ledger line is written over the tree's hashed bytes: the fence has it.
/// Scoping trees would add nothing and be slow, because a tree many drains
/// share has a row per drain, and an Org that owns none of them reads them
/// all.
pub(super) async fn durable_present_of<'a, 'c>(
    db: impl sqlx::PgExecutor<'c>,
    kind: PackMemberKind,
    bares: impl Iterator<Item = &'a str>,
    asker: DurableFor<'_>,
) -> Result<HashSet<String>, WsError> {
    let tagged: Vec<String> = bares.map(|h| tagged_address(HashAlgo::Sha256, h)).collect();
    if tagged.is_empty() {
        return Ok(HashSet::new());
    }
    let in_scope = match (asker, kind) {
        (DurableFor::Anyone, _) => "p.committed",
        (DurableFor::Fence { .. }, PackMemberKind::Tree) => "(p.committed OR p.fence_key = $2)",
        (DurableFor::Fence { .. }, PackMemberKind::Blob) => BLOB_PACK_IN_SCOPE,
    };
    let sql = format!(
        "SELECT a.address FROM unnest($1::text[]) AS a(address) \
         WHERE EXISTS (SELECT 1 FROM depot_pack_members m \
           JOIN depot_packs p ON p.pack_key = m.pack_key \
           WHERE m.address = a.address AND m.kind = '{}' AND {in_scope})",
        kind.as_str()
    );
    let mut query = sqlx::query_scalar(&sql).bind(&tagged);
    if let DurableFor::Fence { key, run } = asker {
        query = query.bind(key);
        if matches!(kind, PackMemberKind::Blob) {
            query = query.bind(run);
        }
    }
    let rows: Vec<String> = query
        .fetch_all(db)
        .await
        .map_err(|e| pack_rows_error("durable presence", e))?;
    Ok(rows
        .into_iter()
        .filter_map(|t| {
            scarab_storage::parse_address(&t)
                .ok()
                .map(|(_, hex)| hex.to_string())
        })
        .collect())
}

/// The in-transaction re-check's presence query (git-bug ad79c90 slice 0,
/// re-shaped by ec294b7): which of these TAGGED closure addresses the pack
/// index holds under the gate's own predicates ([`durable_present_of`]:
/// blobs in the fence's scope, trees in any committed pack), on the record
/// transaction's own connection. Takes the caller's ONE tagged closure Vec
/// (audit A4) — the same bind the borrow-edge INSERT uses — and answers bare
/// hex for the caller's per-kind missing-member report.
///
/// **`FOR SHARE OF p`** is the record side of the future committed-expiry
/// protocol (ec294b7 slice 2): every `depot_packs` row the closure stands on
/// — foreign COMMITTED owners included — stays share-locked until this
/// transaction commits. Expiry-first: its `FOR UPDATE` already holds the
/// victim's rows, this query blocks, unblocks into the deletion's aftermath,
/// sees the absence, and the caller 422s (re-drive). Record-first: expiry's
/// `FOR UPDATE` blocks on these share locks until the record AND its borrow
/// edges are committed, so its borrower re-check (READ COMMITTED, a later
/// statement) sees the just-committed edge and skips the victim. No
/// `DISTINCT` (audit A3): Postgres refuses `DISTINCT` + `FOR SHARE` (0A000),
/// and the caller dedupes into a `HashSet` anyway.
pub(super) async fn recheck_closure_present(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    closure_tagged: &[String],
    caller_fence: &str,
    run: &str,
) -> Result<HashSet<String>, WsError> {
    if closure_tagged.is_empty() {
        return Ok(HashSet::new());
    }
    let rows: Vec<String> = sqlx::query_scalar(&format!(
        "SELECT m.address FROM depot_pack_members m \
         JOIN depot_packs p ON p.pack_key = m.pack_key \
         WHERE m.address = ANY($1) \
           AND ((m.kind = 'tree' AND p.committed) OR {BLOB_PACK_IN_SCOPE}) \
         FOR SHARE OF p",
    ))
    .bind(closure_tagged)
    .bind(caller_fence)
    .bind(run)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("re-check durable presence", e))?;
    Ok(rows
        .into_iter()
        .filter_map(|t| {
            scarab_storage::parse_address(&t)
                .ok()
                .map(|(_, hex)| hex.to_string())
        })
        .collect())
}

/// Record the borrow edges of one success record (git-bug ec294b7), inside
/// its open record transaction: one `depot_fence_borrows` row per foreign
/// fence whose COMMITTED pack holds any member of the record's published
/// closure. `closure_tagged` is the SAME Vec the in-transaction re-check
/// bound (audit A4) — members are stored tagged, and a bare-hex bind here
/// would record zero edges without erroring. `ON CONFLICT DO NOTHING`:
/// re-driven drains and shared owners are expected, and an existing edge is
/// already the truth.
pub(super) async fn record_borrow_edges(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    borrower_fence: &str,
    run: &str,
    closure_tagged: &[String],
    now: i64,
) -> Result<(), WsError> {
    if closure_tagged.is_empty() {
        return Ok(());
    }
    sqlx::query(
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         SELECT DISTINCT $1, p.fence_key, $2, $3 \
         FROM depot_pack_members m \
         JOIN depot_packs p ON p.pack_key = m.pack_key \
         WHERE m.address = ANY($4) AND p.committed AND p.fence_key <> $1 \
         ON CONFLICT DO NOTHING",
    )
    .bind(borrower_fence)
    .bind(run)
    .bind(now)
    .bind(closure_tagged)
    .execute(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("record borrow edges", e))?;
    Ok(())
}
