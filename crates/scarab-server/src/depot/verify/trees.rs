//! What the directories name: kept from the packs that were read, and read again
//! when it was dropped.
//!
//! A pack is hashed whole before a member of it counts as good. So a directory
//! that was dropped is not looked for again: it is read at its place in the pack
//! that was found good, together with others of the same pack, and hashed again.

use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::sync::Arc;

use futures::StreamExt as _;
use scarab_storage_s3::S3Storage;
use sqlx::PgPool;

use super::recent::Recent;
use super::{entries_of, Member, Pace, Pieces, Sha};

/// Memory for what was read. With ten entries for each directory it holds
/// 380,000 directories, and with a hundred 57,000 of them with 5.7 million
/// entries.
const BYTES_KEPT: usize = 192 * 1024 * 1024;

/// What a directory takes beside its entries: its place in a map that is up to
/// half empty, and its allocation.
const BYTES_EACH: usize = 200;

/// Bytes of directories read again at once, unless one alone has more, and the
/// reads that run at a time.
const AGAIN_BYTES: u64 = 8 * 1024 * 1024;
const AGAIN_AT_ONCE: usize = 8;

/// Directories no further apart than this in a pack are one read.
const GAP: u64 = 64 * 1024;

/// What a tree names.
pub(super) type Entries = Arc<[Member]>;

/// The entries of trees already read, up to [`BYTES_KEPT`].
pub(super) struct Trees(Recent<Sha, Entries>);

impl Trees {
    /// `bytes` in place of [`BYTES_KEPT`].
    pub fn within(bytes: Option<usize>) -> Self {
        Self(Recent::within(bytes.unwrap_or(BYTES_KEPT)))
    }

    pub fn get(&mut self, tree: &Sha) -> Option<Entries> {
        self.0.get(tree).cloned()
    }

    pub fn has(&self, tree: &Sha) -> bool {
        self.0.peek(tree).is_some()
    }

    pub fn keep(&mut self, tree: Sha, entries: Entries) {
        let bytes = entries.len() * size_of::<Member>() + BYTES_EACH;
        self.0.put(tree, entries, bytes);
    }
}

/// Where a tree is.
pub(super) struct Span {
    pack: String,
    start: u64,
    end: u64,
    sha: Sha,
}

/// The places of the first of `wanted`, each with a pack that has it, and how
/// many those are: as many as fit into [`AGAIN_BYTES`], and one at least.
pub(super) async fn places(
    db: &PgPool,
    wanted: &[(Member, String)],
) -> Result<(usize, Vec<Span>), sqlx::Error> {
    let at: Vec<i64> = (0..wanted.len() as i64).collect();
    let addresses: Vec<String> = wanted.iter().map(|(tree, _)| tree.address()).collect();
    let packs: Vec<&str> = wanted.iter().map(|(_, pack)| pack.as_str()).collect();
    // By the primary key, whatever Postgres thinks of the arrays.
    let found: Vec<(i64, i64, i64)> = sqlx::query_as(
        "SELECT w.at, o.byte_offset, o.byte_len \
         FROM unnest($1::bigint[], $2::text[], $3::text[]) AS w(at, address, pack) \
         CROSS JOIN LATERAL ( \
             SELECT byte_offset, byte_len FROM depot_pack_members \
             WHERE address = w.address AND pack_key = w.pack LIMIT 1) o \
         ORDER BY w.at",
    )
    .bind(&at)
    .bind(&addresses)
    .bind(&packs)
    .fetch_all(db)
    .await?;
    let mut spans = Vec::with_capacity(found.len());
    let mut bytes = 0;
    for (at, offset, len) in found {
        let (Ok(start), Ok(len)) = (u64::try_from(offset), u64::try_from(len)) else {
            continue;
        };
        if !spans.is_empty() && bytes + len > AGAIN_BYTES {
            return Ok((at as usize, spans));
        }
        bytes += len;
        let (tree, pack) = &wanted[at as usize];
        spans.push(Span {
            pack: pack.clone(),
            start,
            end: start.saturating_add(len),
            sha: tree.sha,
        });
    }
    Ok((wanted.len(), spans))
}

/// Start, end and hash of a tree in its pack.
type InPack = (u64, u64, Sha);

/// Read the trees at `spans`. One that cannot be read, or is not what it was, is
/// left out: the caller looks for another copy and says what is wrong.
pub(super) async fn read_again(
    bucket: &S3Storage,
    pace: &Pace,
    spans: Vec<Span>,
) -> HashMap<Sha, Entries> {
    let mut of: BTreeMap<String, Vec<InPack>> = BTreeMap::new();
    for Span {
        pack,
        start,
        end,
        sha,
    } in spans
    {
        of.entry(pack).or_default().push((start, end, sha));
    }
    let mut reads: Vec<(Arc<str>, Vec<InPack>)> = Vec::new();
    for (pack, mut spans) in of {
        spans.sort_unstable();
        let pack: Arc<str> = pack.into();
        let near = |a: &InPack, b: &InPack| b.0 <= a.1.saturating_add(GAP);
        let runs = spans.chunk_by(near);
        reads.extend(runs.map(|run| (pack.clone(), run.to_vec())));
    }
    let mut reads = futures::stream::iter(reads)
        .map(|(pack, run)| async move { read_run(bucket, pace, &pack, &run).await })
        .buffer_unordered(AGAIN_AT_ONCE);
    let mut trees = HashMap::new();
    while let Some(read) = reads.next().await {
        trees.extend(read);
    }
    trees
}

/// Read trees that lie near each other in `pack`.
async fn read_run(
    bucket: &S3Storage,
    pace: &Pace,
    pack: &str,
    run: &[InPack],
) -> Vec<(Sha, Entries)> {
    let last = run.last().map_or(0, |&(_, end, _)| end);
    let mut pieces = Pieces::of(bucket, pace, pack, last);
    let mut trees = Vec::with_capacity(run.len());
    for &(start, end, want) in run {
        let Ok(Some((sha, bytes))) = pieces.hash(start, end, true).await else {
            break;
        };
        let entries = bytes.filter(|_| sha == want).and_then(|b| entries_of(&b));
        trees.extend(entries.map(|entries| (want, entries)));
    }
    trees
}
