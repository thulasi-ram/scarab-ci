//! Batch existence: which of a list of hashes the Depot already holds, and
//! the claim a success record makes on the packs its closure stands on.

use std::collections::{HashMap, HashSet};

use axum::extract::State;
use axum::Json;
use serde::{Deserialize, Serialize};

use scarab_storage::{tagged_address, HashAlgo};
use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::auth::{fence_claim, valid_address, Authenticated};
use crate::depot::workspaced::fence_key;
use crate::depot::workspaced::marks::org_mark;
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
/// stored it ([`DurableFor::Scoped`]), and as warm when it is here and is
/// durable for the caller or was PUT here by its Org ([`org_mark`]).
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
        (Some(fence), Some(key)) => DurableFor::Scoped {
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

    // Each address is probed once, however often it was sent.
    let probes = |asked: &[(String, String)]| -> Vec<String> {
        let mut bares: Vec<String> = asked.iter().map(|(_, bare)| bare.clone()).collect();
        bares.sort_unstable();
        bares.dedup();
        bares
    };
    let blob_probes = probes(&blobs);
    let tree_probes = probes(&trees);
    let missing = |asked: &[(String, String)], present: &HashSet<String>| -> Vec<String> {
        asked
            .iter()
            .filter(|(_, bare)| !present.contains(bare))
            .map(|(spelled, _)| spelled.clone())
            .collect()
    };

    let durable_blobs = durable_present_of(
        &state.db,
        PackMemberKind::Blob,
        blob_probes.iter().map(String::as_str),
        asker,
    )
    .await?;
    let missing_blobs = missing(&blobs, &durable_blobs);

    let (durable_trees, warm_blobs, warm_trees);
    if let Some(fence) = fence {
        let mark = org_mark(&state, &fence.run).await;
        let warm_dir = state.warm_dir.clone();
        durable_trees = HashSet::new();
        warm_trees = HashSet::new();
        warm_blobs = tokio::task::spawn_blocking(move || {
            let blobs_dir = warm_dir.join("blobs");
            let mut marks = mark.reader();
            let mut present = HashSet::new();
            for bare in blob_probes {
                let path = blobs_dir.join(&bare);
                let here = match marks.stored_by_us(&path)? {
                    Some(true) => true,
                    // The index says the caller's scope stored it, so the
                    // Org's mark is due (I1 in `marks`). It stops each later
                    // restore of a Cache that holds it from asking the index.
                    Some(false) if durable_blobs.contains(&bare) => {
                        marks.mark_if_room(&path);
                        true
                    }
                    _ => false,
                };
                if here {
                    present.insert(bare);
                }
            }
            Ok::<_, WsError>(present)
        })
        .await
        .map_err(|e| WsError::Backend(format!("reading warm files' marks: {e}")))??;
    } else {
        durable_trees = durable_present_of(
            &state.db,
            PackMemberKind::Tree,
            tree_probes.iter().map(String::as_str),
            asker,
        )
        .await?;
        // `warm_has`, not `metadata(..).is_err()`: a broken volume must not
        // report every object as missing. That direction is not merely
        // wasteful — the client would re-upload the entire workspace over a
        // volume that cannot store it, and each PUT would then fail anyway,
        // one round trip at a time.
        let (mut blobs_here, mut trees_here) = (HashSet::new(), HashSet::new());
        for bare in blob_probes {
            if warm_has(&warm_blob_path(&state, &bare)).await? {
                blobs_here.insert(bare);
            }
        }
        for bare in tree_probes {
            if warm_has(&warm_tree_path(&state, &bare)).await? {
                trees_here.insert(bare);
            }
        }
        warm_blobs = blobs_here;
        warm_trees = trees_here;
    }
    let missing_trees = missing(&trees, &durable_trees);
    let mut missing_warm = missing(&blobs, &warm_blobs);
    missing_warm.extend(missing(&trees, &warm_trees));
    Ok(Json(HaveResponse {
        missing_blobs,
        missing_trees,
        missing_warm,
    }))
}

/// Who asks what is durable, which decides whose packs count.
#[derive(Clone, Copy)]
pub(super) enum DurableFor<'a> {
    /// The control plane and the Depot's own warm sweep: every committed pack, also one
    /// that is closed to borrowers, as no record comes to stand on the answer.
    Anyone,
    /// A drain, about trees `validate_drain_closure` found in the write ledger
    /// of its fence `key`: its own packs, committed or not and whatever the
    /// kind ([`Self::Publishing`] says why), and every committed one.
    ///
    /// **Not scoped to the Org**, because a ledger line is written over the
    /// tree's hashed bytes: the fence has the tree. Scoping would add nothing
    /// and be slow, because a tree many drains share has a row per drain, and
    /// an Org that owns none of them reads them all.
    Ledgered { key: &'a str },
    /// A fence `key` of Run `run`, about anything it only named: its own
    /// packs, and the committed ones of its Run or its Org
    /// ([`PACK_IN_SCOPE`]). Another Org's copy must not count.
    Scoped { key: &'a str, run: &'a str },
    /// [`Self::Scoped`], for a drain about the blobs of the closure it
    /// publishes: a row of the fence's own packs counts whatever its kind.
    ///
    /// A pack has one row per address, so a file whose bytes are `[]` beside
    /// an empty directory (whose tree object is the same two bytes) has one
    /// row, of the kind that was PUT first. The exact question would refuse
    /// that drain's record each time its POST meets a restarted Depot.
    Publishing { key: &'a str, run: &'a str },
}

/// Is this tree (bare hex) in one of `packs`, the packs of finished drains of
/// its Run ([`run_packs`])? Then a later drain of the Run does not store it
/// again (git-bug 0bd6b39): most directories do not change from one Step to
/// the next, and one that did not was in a pack of each.
///
/// Only the Run's own packs count. A tree borrowed from another Run keeps the
/// packs of that Run, and the empty one is in nearly every Run.
///
/// Asked at each PUT and not kept: when the holder goes before this drain's
/// record commits, the record stands on another Run's copy or is refused. The
/// re-driven drain then PUTs its trees again, and the answer is no by then.
///
/// The scalar subquery makes Postgres probe the `(address, pack_key)` key once
/// for each pack. As a join, or with `pack_key = ANY`, it walks every pack
/// that has the tree, one for each Run of the repository (measured: 113 ms for
/// a tree in 20,000 packs).
pub(super) async fn is_in_packs(
    db: &sqlx::PgPool,
    packs: &[String],
    tree: &str,
) -> Result<bool, WsError> {
    if packs.is_empty() {
        return Ok(false);
    }
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM unnest($2::text[]) AS r(pack_key) \
           WHERE (SELECT m.kind = 'tree' FROM depot_pack_members m \
             WHERE m.address = $1 AND m.pack_key = r.pack_key))",
    )
    .bind(tagged_address(HashAlgo::Sha256, tree))
    .bind(packs)
    .fetch_one(db)
    .await
    .map_err(|e| pack_rows_error("look for a tree in the packs of its Run", e))
}

/// The packs `p` the fence `$2` of Run `$3` may stand on: its own, and the
/// committed ones of its Run or its Org (git-bug 0543d7c).
///
/// The scopes are one uncorrelated subquery, so Postgres reads the Run once
/// per statement. A Run without an Org puts a NULL in the array, which
/// matches nothing. `run:` stays in it for a Run that has an Org: its Run
/// files may be stored before the Org is on its row.
const PACK_IN_SCOPE: &str = "(p.fence_key = $2 OR (p.committed AND p.dedup_scope = \
     ANY((SELECT ARRAY['run:' || $3::text, \
       (SELECT 'org:' || r.tenant_org FROM runs r WHERE r.id = $3)])::text[])))";

/// The packs `p` whose trees any record may stand on: the committed ones, but for those
/// an admin asked to delete (`CLOSED_TO_BORROWERS` of the early deletion).
/// [`PACK_IN_SCOPE`] leaves those out by itself, as no Run has that scope.
///
/// A drain that was told "stored" before the request and posts its record after it is
/// refused, and stores the file itself on its next try. One that holds the pack at the
/// request is a borrower like the earlier ones.
const OPEN_TO_ALL: &str = "p.committed AND p.dedup_scope IS DISTINCT FROM 'closed'";

/// The statement [`durable_present_of`] runs.
///
/// Not `EXISTS`: Postgres turns that into a join, and then reads every member
/// of every pack of the Org (measured 4.6-8.4 s for any question). It cannot
/// do that to a scalar subquery.
pub(super) fn durable_present_sql(kind: PackMemberKind, asker: DurableFor<'_>) -> String {
    let exact = format!("m.kind = '{}'", kind.as_str());
    let counts = match asker {
        DurableFor::Anyone => format!("{exact} AND p.committed"),
        DurableFor::Ledgered { .. } => {
            format!("(({exact} AND {OPEN_TO_ALL}) OR p.fence_key = $2)")
        }
        DurableFor::Scoped { .. } => format!("{exact} AND {PACK_IN_SCOPE}"),
        DurableFor::Publishing { .. } => {
            format!("(({exact} AND {PACK_IN_SCOPE}) OR p.fence_key = $2)")
        }
    };
    format!(
        "SELECT a.address FROM unnest($1::text[]) AS a(address) \
         WHERE (SELECT TRUE FROM depot_pack_members m \
           JOIN depot_packs p ON p.pack_key = m.pack_key \
           WHERE m.address = a.address AND {counts} \
           LIMIT 1)"
    )
}

/// Which of these bare-hex addresses the durable pack index already holds —
/// one query per kind, tagged on the way in, bare on the way out. A query
/// failure is the caller's 500 ([`pack_rows_error`]): presence here licenses
/// SKIPPING an upload, so it must never be guessed.
///
/// **One index walk per address** (git-bug 6daae1d): it walks the
/// `(address, pack_key)` primary key and stops at the first row in scope. It
/// passes over the rows of other Orgs, about 2 µs each. The earlier
/// `SELECT DISTINCT … address = ANY($1)` had to produce every row of every
/// address: a tree shared by many drains has a row per drain, and with 10,000
/// addresses the planner chose a parallel sequential scan of the whole
/// members table plus a sort (EXPLAIN on a 6M-row synthetic table: seq scan,
/// 360K rows sorted to disk). The scan grows with the table; on the reported
/// install each 10,000-address question took 13-25 s, and the warm sweep
/// asked 132.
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
    let sql = durable_present_sql(kind, asker);
    let query = sqlx::query_scalar(&sql).bind(&tagged);
    let query = match asker {
        DurableFor::Anyone => query,
        DurableFor::Ledgered { key } => query.bind(key),
        DurableFor::Scoped { key, run } | DurableFor::Publishing { key, run } => {
            query.bind(key).bind(run)
        }
    };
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

/// What [`claim_closure`] found.
pub(super) enum Claim {
    /// Every member is in a pack that stays while the record lives.
    Stands {
        /// Members the fence's own packs hold.
        own: usize,
        /// Other fences the record now borrows from.
        owners: usize,
    },
    /// No pack the record may stand on holds this member (`blob <hex>`,
    /// `tree <hex>`). No edge was written.
    Lost(String),
}

/// Claim the packs a success record stands on (git-bugs ad79c90, ec294b7,
/// d34026b), inside its open record transaction and after `insert_pack_rows`
/// committed the fence's own packs. For each member of the published closure:
///
/// 1. the fence's own packs hold the address, as either kind: nothing to
///    write, because own packs go only with the own record;
/// 2. otherwise **one** borrow edge, to one fence whose committed pack holds
///    it with the same kind and which the record may stand on (a blob: its own
///    Run or Org; a tree: any), unless an admin asked to delete it;
/// 3. neither: [`Claim::Lost`], and the caller refuses the record.
///
/// So every member stays in at least one pack for as long as the record
/// lives: expiry passes over a fence that a living record borrows from. One
/// edge is enough for that. An edge to every holder is not only waste: the
/// empty tree is in the packs of nearly every Run, so each record borrowed
/// from all the earlier ones and the table grew with their square.
///
/// **An owner of the same Run comes first** ([`claim_of_run`], git-bug
/// 0bd6b39). A drain does not store the trees its Run has ([`is_in_packs`]).
/// With the newest holder of any Run as the owner, the empty tree would tie
/// each Run to the one before, and expiry could delete none of them.
///
/// **The choice of an owner and the lock on its pack are one statement.** Do
/// not read the owners first and lock them after: at READ COMMITTED expiry can
/// delete the chosen owner between the two, and then the edge names a fence
/// whose packs are gone, although another holder was there to choose. The
/// record would commit, and the member would be lost when that other holder
/// expires. Here the row lock is taken below the `LIMIT`: when expiry has
/// deleted the first choice, the statement waits, drops that row and goes on
/// to the next holder. A member has no row only if its last holder went.
///
/// The locks are the record's side of the protocol with
/// [`crate::depot::depot_expiry`], which takes `FOR UPDATE` on the same rows
/// first. Claim first: expiry waits until the record and its edges are
/// committed, then its borrower check sees them. Expiry first: the claim
/// waits, then takes another holder or answers [`Claim::Lost`].
///
/// **The edges of a success record never change** after this transaction: a
/// second success record is refused. A later pass may rely on that.
pub(super) async fn claim_closure(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    fence_key: &str,
    run: &str,
    trees: &HashSet<String>,
    blobs: &HashSet<String>,
    now: i64,
) -> Result<Claim, WsError> {
    // Members are stored TAGGED and the closure is bare hex. A bare address
    // bound below would match nothing, without an error.
    let own: HashSet<String> = sqlx::query_scalar(
        "WITH own AS MATERIALIZED ( \
             SELECT pack_key FROM depot_packs WHERE fence_key = $1 AND committed FOR SHARE) \
         SELECT m.address FROM own JOIN depot_pack_members m USING (pack_key)",
    )
    .bind(fence_key)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("claim own members", e))?
    .into_iter()
    .collect();

    let (mut addresses, mut kinds) = (Vec::new(), Vec::new());
    for (kind, members) in [(PackMemberKind::Tree, trees), (PackMemberKind::Blob, blobs)] {
        for hex in members {
            let address = tagged_address(HashAlgo::Sha256, hex);
            if !own.contains(&address) {
                addresses.push(address);
                kinds.push(kind.as_str());
            }
        }
    }
    let own_members = trees.len() + blobs.len() - addresses.len();
    if addresses.is_empty() {
        return Ok(Claim::Stands {
            own: own_members,
            owners: 0,
        });
    }

    let mut owners = claim_of_run(tx, run, &mut addresses, &mut kinds).await?;

    // The rest from anyone. Newest first keeps the claim away from the packs
    // expiry works on.
    let claimed: Vec<(String, String, String)> = sqlx::query_as(&format!(
        "SELECT w.address, w.kind, o.fence_key \
         FROM unnest($1::text[], $4::text[]) AS w(address, kind) \
         CROSS JOIN LATERAL ( \
             SELECT p.fence_key FROM depot_pack_members m \
             JOIN depot_packs p ON p.pack_key = m.pack_key \
             WHERE m.address = w.address AND m.kind = w.kind \
               AND ((m.kind = 'tree' AND {OPEN_TO_ALL}) OR {PACK_IN_SCOPE}) \
             ORDER BY p.created_at DESC, p.pack_key \
             LIMIT 1 \
             FOR SHARE OF p) o"
    ))
    .bind(&addresses)
    .bind(fence_key)
    .bind(run)
    .bind(&kinds)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("claim an owner per member", e))?;

    if claimed.len() < addresses.len() {
        let found: HashSet<(&str, &str)> = claimed
            .iter()
            .map(|(address, kind, _)| (address.as_str(), kind.as_str()))
            .collect();
        let lost = addresses
            .iter()
            .zip(&kinds)
            .find(|(address, kind)| !found.contains(&(address.as_str(), **kind)));
        if let Some((address, kind)) = lost {
            let hex = scarab_storage::parse_address(address).map_or(address.as_str(), |(_, h)| h);
            return Ok(Claim::Lost(format!("{kind} {hex}")));
        }
    }

    owners.extend(claimed.into_iter().map(|(_, _, owner)| owner));
    owners.remove(fence_key);
    let owners: Vec<String> = owners.into_iter().collect();
    sqlx::query(
        "INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         SELECT $1, owner, $2, $3 FROM unnest($4::text[]) AS o(owner) \
         ON CONFLICT DO NOTHING",
    )
    .bind(fence_key)
    .bind(run)
    .bind(now)
    .bind(&owners)
    .execute(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("record borrow edges", e))?;
    Ok(Claim::Stands {
        own: own_members,
        owners: owners.len(),
    })
}

/// The first choice of [`claim_closure`]: of the wanted members (`addresses`
/// with their `kinds`), those a finished drain of `run` has stored. Takes them
/// off the two lists and answers the fences that hold them.
///
/// Locks the packs of the Run first and reads what is in them after, in two
/// statements. That is safe here: a locked pack stays, and a pack that went
/// before the lock is not among them, so its members stay on the lists for the
/// choice among all holders.
///
/// It reads the packs and looks for the members, because the other way round
/// each member leads to its holders in every Run. `m.address || ''` keeps
/// Postgres from choosing that way.
async fn claim_of_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run: &str,
    addresses: &mut Vec<String>,
    kinds: &mut Vec<&'static str>,
) -> Result<HashSet<String>, WsError> {
    let packs: Vec<(String, String)> = sqlx::query_as(
        "SELECT p.pack_key, p.fence_key FROM depot_packs p \
         WHERE p.committed AND p.kind = 'body' AND p.fence_key = ANY(ARRAY( \
           SELECT d.fence_key FROM depot_drain_records d WHERE d.run = $1)) \
         ORDER BY p.pack_key FOR SHARE OF p",
    )
    .bind(run)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("lock the packs of the Run", e))?;
    if packs.is_empty() {
        return Ok(HashSet::new());
    }
    let (packs, fences): (Vec<String>, Vec<String>) = packs.into_iter().unzip();
    let held: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT m.address, m.kind, m.pack_key FROM depot_pack_members m \
         WHERE m.pack_key = ANY($1) AND m.address || '' = ANY($2)",
    )
    // Planned for these addresses each time: only an array the planner sees
    // is hashed, and a plan kept for any array compares each member with all
    // of them.
    .persistent(false)
    .bind(&packs)
    .bind(&*addresses)
    .fetch_all(&mut **tx)
    .await
    .map_err(|e| pack_rows_error("claim members of the Run", e))?;
    // One holder each: the last by pack key, so two drains choose alike.
    let mut holder: HashMap<(String, String), String> = HashMap::new();
    for (address, kind, pack) in held {
        let chosen = holder.entry((address, kind)).or_default();
        if *chosen < pack {
            *chosen = pack;
        }
    }
    let fence_of: HashMap<&String, &String> = packs.iter().zip(&fences).collect();
    let mut owners = HashSet::new();
    let wanted = std::mem::take(addresses).into_iter();
    for (address, kind) in wanted.zip(std::mem::take(kinds)) {
        let member = (address, kind.to_string());
        match holder.get(&member).and_then(|pack| fence_of.get(pack)) {
            Some(fence) => {
                owners.insert((*fence).clone());
            }
            None => {
                addresses.push(member.0);
                kinds.push(kind);
            }
        }
    }
    Ok(owners)
}
