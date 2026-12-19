//! The drain's wire types: the fence key, the record the drain helper posts,
//! its outcome and errors, and the ingest report.

use scarab_storage::Snapshot;
use serde::{Deserialize, Serialize};

use crate::labels::CacheSaveRoute;

/// One fence — `{run, step, attempt}` — as the Depot's **fence key**: SHA-256
/// over a length-prefixed encoding, lowercase hex, one safe URL path segment.
///
/// The byte layout is a wire contract shared with `scarab-server`'s
/// `workspaced::fence_key`, which delegates here precisely so the two cannot
/// drift: the Depot stores each drain record under this key, and the control
/// plane's [`WorkspaceClient::drain_record`] addresses the record by it.
/// Length prefixes rather than separators because nothing validates the
/// charset of an authored step id — an id containing `/`, `\n` or `:` must
/// neither collide with another fence's key nor escape the path segment.
pub fn drain_fence_key(run: &str, step: &str, attempt: &str) -> String {
    scarab_storage::sha256_hex(
        format!(
            "{}:{}\n{}:{}\n{}:{}",
            run.len(),
            run,
            step.len(),
            step,
            attempt.len(),
            attempt
        )
        .as_bytes(),
    )
}

/// The fence attempt of a Run-level file (ADR 0096 §3): empty, which no
/// Step Attempt's `a<n>` ever is.
pub const RUN_FILE_FENCE_ATTEMPT: &str = "";

/// The fence step under which a Run's creation drains the file its input
/// `param` took, placed at `path`: `param:<param>@<path>`. With
/// [`RUN_FILE_FENCE_ATTEMPT`] the fence `(run, this, "")` is the Run's own,
/// never a Step's: [`drain_fence_key`] length-prefixes each part, and no
/// Step's fence has an empty attempt. Input names are identifiers, so the
/// first `@` ends the name.
pub fn run_file_fence_step(param: &str, path: &str) -> String {
    format!("param:{param}@{path}")
}

/// One in-Pod drain's outcome, as posted to and read back from the Depot
/// (stage-1 drain: `POST /v1/drains` / `GET /v1/drains/{fence_key}`).
///
/// Field names are the wire contract, shared with `scarab-server`'s
/// `workspaced` handlers — renaming one here forks the rendezvous.
///
/// - `root` is the full ingested snapshot; `pruned_root` is present only when
///   `outputs:` narrowed the publish. The **effective published root** is
///   `pruned_root` when present, else `root` — the closure the Depot validated
///   before accepting this record.
/// - `identity` is the published root's content identity (ADR-0061 s8), absent
///   only on an error record that never got that far.
/// - The tallies are the helper's receipts for ws-timing v2 (`files`,
///   `tree_bytes`, `blobs_uploaded`, `bytes_uploaded`, `have_hits`,
///   `ingest_ms`, `prune_ms`); the control plane keeps its own clock for the
///   exec.
/// - `error: None` **is** the success claim. An error record carries the kind
///   the CP classifies on — `OutputContract` is the only Fatal(Config) one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainRecord {
    pub root: String,
    pub pruned_root: Option<String>,
    pub identity: Option<String>,
    pub files: u64,
    pub tree_bytes: u64,
    pub blobs_uploaded: u64,
    pub bytes_uploaded: u64,
    pub have_hits: u64,
    pub ingest_ms: u64,
    pub prune_ms: u64,
    /// Keyed-cache saves (ADR-0065 s1): declared cache dir → its subtree
    /// root, for the dirs the step actually produced. **Additive, serde-
    /// defaulted** (the 212bb13 wire rule: the pinned shape evolves
    /// additively) — an older helper simply reports none. The Depot verifies
    /// every named root against this fence's own write ledger before
    /// accepting the record (a forged root 422s the whole drain); the
    /// control plane then upserts the key→root mapping best-effort.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub cache_roots: std::collections::BTreeMap<String, String>,
    pub error: Option<DrainErrorRecord>,
}

/// The `code` field of the Depot's retryable drain-record 422 (git-bug
/// afb13c2). Mirrors `workspaced`'s constant verbatim — the wire contract is
/// this string, and matching anything else (status alone, prose) is exactly
/// what [`WorkspaceClient::post_drain_record_classified`] must not do.
pub const DRAIN_STATE_INCOMPLETE_CODE: &str = "drain_state_incomplete";

/// How one drain-record POST ended, for the in-process retry decision (see
/// [`WorkspaceClient::post_drain_record_classified`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrainPostOutcome {
    /// 2xx — the record is deposited; the drain is done.
    Posted,
    /// 409 — a success record ALREADY stands under this fence, and the fence
    /// key includes the attempt, so it is this attempt's own (a retried POST
    /// whose first 2xx was lost). Success, kept distinct from
    /// [`Posted`](Self::Posted) only so the caller can log what happened.
    AlreadyPosted,
    /// The durable-presence gate's machine-readable 422: not everything the
    /// record publishes is in the shared pack index YET. Retryable in-process
    /// — every retry sees a strictly larger index — and bounded by the
    /// caller; the exit-12 outer re-drive stays the correctness path.
    StateIncomplete(String),
}

/// Why a drain did not publish. `detail` is what the operator reads off the
/// failed Attempt, so it names the first offending path/address, not a class.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DrainErrorRecord {
    pub kind: DrainErrorKind,
    pub detail: String,
}

/// The drain error classes the control plane switches on. Serialised by
/// variant name — `"OutputContract" | "Ingest" | "RecordPost"` on the wire,
/// exactly as the contract spells them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DrainErrorKind {
    /// A declared `outputs:` path the step did not produce (or an unsafe one).
    /// Permanent: re-running the identical drain cannot make the path appear.
    OutputContract,
    /// The ingest leg failed after enough progress that a record was still
    /// postable. Transient class.
    Ingest,
    /// Reserved for the record-POST leg itself failing; a helper that cannot
    /// POST obviously cannot post this, so it exists for a later writer (the
    /// CP annotating what it inferred), not for `scarab-wsfetch`.
    RecordPost,
}

/// What one `ingest` actually did — the [`Cas::ingest`] result plus the scan's
/// canonical trees and the transfer tallies. See
/// [`WorkspaceClient::ingest_report`].
pub struct IngestReport {
    pub snapshot: Snapshot,
    /// `(tree hash, canonical bytes)`, children before parents — every tree in
    /// the snapshot, exactly as hashed. Feed these to [`MemoCas`] and the
    /// prune+identity walk never issues an HTTP tree GET.
    pub trees: Vec<(String, Vec<u8>)>,
    /// Non-directory entries scanned (files and symlinks).
    pub files: u64,
    /// Total canonical tree bytes in the snapshot.
    pub tree_bytes: u64,
    /// Blobs actually uploaded (the `/have` misses).
    pub blobs_uploaded: u64,
    /// Bytes of those uploads.
    pub bytes_uploaded: u64,
    /// Distinct hashes the dedup skipped uploading — against the answer that
    /// matches each hash's promise (ADR-0067 part 4: durable content dedups
    /// on the pack index, cache-only and feed-path seeding on warm). Blobs +
    /// trees for [`ingest_report`](WorkspaceClient::ingest_report), blobs
    /// only for [`drain_ingest_report`](WorkspaceClient::drain_ingest_report)
    /// (which never asks the tree question — see its doc).
    pub have_hits: u64,
    /// Declared cache dir → its subtree root, for the dirs present in the
    /// scan (ADR-0065 s1). Empty outside the drain, and for steps that
    /// declared no cache.
    pub cache_roots: std::collections::BTreeMap<String, String>,
    /// Where the cache-dir content went (git-bug 12e2f6b).
    pub cache_route: CacheSaveRoute,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Run-level file's fence never shares a key with a Step's fence,
    /// even one whose authored step id spells the same text.
    #[test]
    fn a_run_file_fence_differs_from_every_step_fence() {
        let step = run_file_fence_step("notes", "notes/release.md");
        assert_eq!(step, "param:notes@notes/release.md");
        let file = drain_fence_key("r1", &step, RUN_FILE_FENCE_ATTEMPT);
        assert_ne!(file, drain_fence_key("r1", &step, "a1"));
        assert_ne!(
            file,
            drain_fence_key("r1", &run_file_fence_step("notes", "other.md"), "")
        );
    }

    /// The DrainRecord wire shape, field for field, against the stage-1
    /// contract. The Depot's handlers deserialize these exact names — this
    /// test kills the mutation where a field here is renamed (or an error
    /// kind's spelling drifts from `OutputContract|Ingest|RecordPost`) and the
    /// rendezvous silently forks: the helper would post records the CP-side
    /// deserializer drops or defaults.
    #[test]
    fn a_drain_record_serialises_to_the_contract_field_names_exactly() {
        let rec = DrainRecord {
            root: "aa".into(),
            pruned_root: Some("bb".into()),
            identity: None,
            files: 3,
            tree_bytes: 512,
            blobs_uploaded: 2,
            bytes_uploaded: 1024,
            have_hits: 7,
            ingest_ms: 41,
            prune_ms: 5,
            cache_roots: std::collections::BTreeMap::from([(
                "node_modules".to_string(),
                "cc".to_string(),
            )]),
            error: Some(DrainErrorRecord {
                kind: DrainErrorKind::OutputContract,
                detail: "declared output path not produced by the step: dist".into(),
            }),
        };
        let v: serde_json::Value = serde_json::to_value(&rec).unwrap();
        for field in [
            "root",
            "pruned_root",
            "identity",
            "files",
            "tree_bytes",
            "blobs_uploaded",
            "bytes_uploaded",
            "have_hits",
            "ingest_ms",
            "prune_ms",
            "error",
        ] {
            assert!(v.get(field).is_some(), "missing wire field: {field}");
        }
        assert_eq!(v["error"]["kind"], "OutputContract");
        assert_eq!(v["identity"], serde_json::Value::Null);
        assert_eq!(v["cache_roots"]["node_modules"], "cc");
        // And the round trip back — the CP reads what the helper wrote.
        let back: DrainRecord = serde_json::from_value(v).unwrap();
        assert_eq!(back, rec);
        // The 212bb13 wire rule: the shape evolves ADDITIVELY. A record from
        // an older helper — no `cache_roots` — must still parse, defaulting
        // to empty; and an empty map serialises to nothing (skip), keeping
        // old readers agnostic.
        let mut old = serde_json::to_value(&rec).unwrap();
        old.as_object_mut().unwrap().remove("cache_roots");
        let back: DrainRecord = serde_json::from_value(old).unwrap();
        assert!(back.cache_roots.is_empty(), "serde default on absence");
        let empty = DrainRecord {
            cache_roots: Default::default(),
            ..rec
        };
        let v = serde_json::to_value(&empty).unwrap();
        assert!(
            v.get("cache_roots").is_none(),
            "an empty map is skipped on the wire"
        );
    }
}
