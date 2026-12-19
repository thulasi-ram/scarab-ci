//! HTTP client for the ADR-0061 **workspace service**.
//!
//! Adapter crate (ADR-0016): one domain (`scarab-storage`), one piece of infra
//! (`reqwest`), and the implementations of two of that domain's ports.
//!
//! [`WorkspaceClient`] implements **both**:
//!
//! - [`Cas`](scarab_storage::Cas) — so the control plane (Browse, the executor's workspace legs) can
//!   be pointed at the service with **no call-site change**. That is the whole
//!   reason `Cas` was left alone rather than widened.
//! - [`ContentSource`](scarab_storage::content::ContentSource) — so a lazy mount can range-read, size without reading,
//!   ask about existence in batches, and get a whole subtree in one call. Four
//!   things `Cas` structurally cannot express.
//!
//! # The client canonicalises. The service does not.
//!
//! A tree's hash **is** the SHA-256 of its canonical JSON, so exactly one side
//! may decide what canonical means, and it is this one:
//! [`WorkspaceClient::put_tree`] sorts entries by name, serialises with
//! `serde_json`, hashes *those bytes*, and `PUT`s them to the address they
//! hashed to. The service hashes what it receives, stores it verbatim, and
//! returns it verbatim — though it also *checks* the bytes are canonical by its
//! own linked serialiser and refuses a difference (the cross-binary skew
//! tripwire; what it stores is still the received bytes). Keeping the
//! canonicalisation here — byte-identical to
//! `scarab_storage_s3::S3Storage::put_tree` — is what makes a snapshot written
//! through the service and a snapshot written straight to object storage the
//! same snapshot.
//!
//! # Concurrency is the point, not a nicety
//!
//! ADR-0061's s0 measurement found the existing data path costs one sequential
//! round-trip **per file** — 81–88% of a Step boundary, tracking file count
//! rather than bytes. So [`ingest`](WorkspaceClient::ingest) asks
//! `POST /v1/cas/have` once per batch and uploads only what is missing, in
//! parallel; and [`materialize`](WorkspaceClient::materialize) fetches the whole
//! tree with **one** `GET .../flat` and downloads blobs in parallel. A client
//! that walked one file at a time would have reproduced the thing being deleted.
//!
//! # Vocabulary
//!
//! This client moves **Workspace Snapshots** — immutable content-addressed trees
//! (CONTEXT.md §4.2). `materialize` is the one place a *Workspace* appears: the
//! mutable directory it writes.

mod canonical;
mod client;
mod drain;
mod fan_in;
mod inherited;
mod labels;
mod limits;
mod local_fs;
mod memo;
mod scan;
mod wsfetch_contract;

pub use client::{depot_unavailable, depot_warm_full, shared, WorkspaceClient};
pub use drain::{
    drain_fence_key, run_file_fence_step, DrainErrorKind, DrainErrorRecord, DrainPostOutcome,
    DrainRecord, IngestReport, DRAIN_STATE_INCOMPLETE_CODE, RUN_FILE_FENCE_ATTEMPT,
};
pub use fan_in::{
    fold_manifests, parse_termination_summary, termination_summary, FanInKind, FanInReport,
    FetchCollisionSample, FetchTerminationSummary, InputCollision, InputTypeConflict,
    TERMINATION_SUMMARY_MAX_BYTES, TERMINATION_SUMMARY_MAX_SAMPLES,
};
pub use inherited::{inherited_entries, publish_inherited, Inherited, InheritedEntry};
pub use labels::CacheSaveRoute;
pub use limits::{put_timeout, HttpTuning, DEFAULT_TRANSFER_BYTE_BUDGET};
pub use memo::MemoCas;
pub use wsfetch_contract::{
    inherited_upstream, normalise_input_path, parse_run_level_roots, parse_step_timeout_secs,
    retry_window, DrainArgs, RunLevelRoot, DEFAULT_WORKSPACE_TARGET, DEPOT_WARM_FULL_STATUS,
    EXIT_DRAIN_DEPOT_WARM_FULL, EXIT_FETCH_CONFIG, EXIT_FETCH_DENIED, EXIT_FETCH_DEPOT_UNAVAILABLE,
    EXIT_FETCH_INPUT_CONFLICT, EXIT_FETCH_MISSING_INPUTS, EXIT_FETCH_TRANSIENT,
    INHERITED_PATH_FLAG, RUN_LEVEL_ROOTS_ENV, SNAPSHOT_ROOTS_ENV, STEP_TIMEOUT_ENV,
    TRANSFER_BYTE_BUDGET_ENV, WORKSPACE_TARGET_ENV,
};
