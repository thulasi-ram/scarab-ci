//! What the executor and the `scarab-wsfetch` binary share: the env vars the
//! executor sets on the helper containers and the fetch exit codes it maps.

/// Env override for [`DEFAULT_TRANSFER_BYTE_BUDGET`], read by `scarab-wsfetch`
/// (never by this library — ambient env reads in a lib can neither fail a
/// boot nor be reported; the control plane sets its own via
/// [`WorkspaceClient::with_transfer_byte_budget`]). The executor stamps it onto
/// the egress container, derived from the helper's memory limit, so ONE knob
/// (`workspace.helperMemoryMib`) moves both.
pub const TRANSFER_BYTE_BUDGET_ENV: &str = "SCARAB_WORKSPACE_TRANSFER_BUDGET_BYTES";

/// The step's RESOLVED timeout in seconds, stamped by the executor onto both
/// wsfetch helper containers (fetch init + egress) and read by `scarab-wsfetch`
/// to size its Depot-outage retry window (ticket e140121):
/// `clamp(timeout/10, 5s, 60s)` — proportional cost, per ADR-0066's "a Depot
/// outage delays boundary operations, never fails them".
///
/// Deliberately NOT named `SCARAB_STEP_TIMEOUT_SECS`: that name is already a
/// **server boot knob** (the operator's global DEFAULT step deadline,
/// `scarab-server` config) with a different meaning — this one is the
/// per-step resolved number (`spec.timeout` or that default), the same value
/// the executor writes into `activeDeadlineSeconds`. One meaning per env var.
///
/// Absent (image/CP skew: an old executor driving a new image) the binary
/// assumes 300s → a 30s window — patient enough to ride out a Depot rollout,
/// small next to any real deadline.
pub const STEP_TIMEOUT_ENV: &str = "SCARAB_WORKSPACE_STEP_TIMEOUT_SECS";

/// The step timeout `scarab-wsfetch` assumes when [`STEP_TIMEOUT_ENV`] is
/// absent or garbled: a 30s window.
const UNSTAMPED_STEP_TIMEOUT_SECS: u64 = 300;

/// Parse the executor-stamped step timeout ([`STEP_TIMEOUT_ENV`]). Absent or
/// garbage (image/CP skew: an OLD executor stamps nothing) → 300s, i.e. a
/// 30s window. Never an error: the timeout only sizes the window.
pub fn parse_step_timeout_secs(raw: Option<String>) -> u64 {
    raw.and_then(|v| v.trim().parse::<u64>().ok())
        .filter(|s| *s > 0)
        .unwrap_or(UNSTAMPED_STEP_TIMEOUT_SECS)
}

/// The transient-retry window for one whole leg (fetch OR drain):
/// `clamp(step_timeout / 10, 5s, 60s)`, proportional cost (ADR-0066: a Depot
/// outage delays a boundary; the delay must stay a fraction of the budget it
/// bills). One function, read by the binary that waits and by the executor
/// that reports how long it waited ([`EXIT_FETCH_DEPOT_UNAVAILABLE`]'s cause).
pub fn retry_window(step_timeout_secs: u64) -> std::time::Duration {
    std::time::Duration::from_secs((step_timeout_secs / 10).clamp(5, 60))
}

/// `scarab-wsfetch fetch` exit codes — the wire contract the executor's
/// classification maps from (ticket e140121). Defined here (not in the
/// binary) so the executor and the binary read the SAME constants: the
/// executor already links this crate, while the binary must not link the
/// executor.
///
/// | exit | meaning | executor class |
/// |---|---|---|
/// | 0 | workspace provisioned | — |
/// | 1 | transient, retry window exhausted on anything but the Depot itself
///       (local I/O such as a full or read-only disk, a torn read that stayed
///       torn, the async runtime failing to start) | `Infra { never_started:
///       true }`: uses an attempt |
/// | 2 | an input snapshot is GONE — a live Depot answered 404, meaning warm,
///       the pack index and the cold archive all miss it (`NotFound` ONLY;
///       a cold-tier outage is a 5xx → exit 1) | `MissingInputs` |
/// | 3 | the Depot refused the workspace token (401/403) — retrying with the
///       same token cannot heal; a fresh attempt mints a fresh one | `Infra
///       { never_started: true }` + auth cause |
/// | 4 | this invocation can never work: required env absent, an address
///       shape the binary cannot parse, an unknown subcommand, a permanent
///       4xx the service will answer identically forever — env/image skew,
///       operator-fixable | `Config` |
/// | 5 | fan-in **type conflict** (ticket 2e1a458): two input snapshots carry
///       the same path as incompatible kinds (a directory in one, a file or
///       symlink in the other). Refused BEFORE any write — permanent and
///       author-fixable | `Config` + the termination-log cause naming the
///       path and both roots |
/// | 6 | the Data Depot was unavailable for the whole retry window: its last
///       request got no HTTP answer (connect refused, DNS, a reset, a
///       timeout) or a 5xx/429/408 ([`crate::depot_unavailable`]) |
///       `DepotUnavailable`: launched again after a growing delay without
///       using an attempt, for a bounded time (GH 298) |
///
/// Anything ELSE (137, signals) is not this table's verdict and stays
/// `Infra { never_started: true }` in the executor's pinned default arm.
pub const EXIT_FETCH_TRANSIENT: i32 = 1;
/// See [`EXIT_FETCH_TRANSIENT`]. NotFound-only — the permanent-content exit.
pub const EXIT_FETCH_MISSING_INPUTS: i32 = 2;
/// See [`EXIT_FETCH_TRANSIENT`]. 401/403 from the Depot.
pub const EXIT_FETCH_DENIED: i32 = 3;
/// See [`EXIT_FETCH_TRANSIENT`]. Env/skew permanents (previously exit 2).
pub const EXIT_FETCH_CONFIG: i32 = 4;
/// See [`EXIT_FETCH_TRANSIENT`]. A fan-in type conflict (dir vs file/symlink
/// at one path across two input snapshots, ticket 2e1a458) — refused before a
/// byte is written. This closes a real traversal: before the refusal, root A's
/// symlink `dist → X` + root B's directory `dist` silently wrote B's files
/// THROUGH the symlink (outside the workspace when X is absolute), because
/// `create_dir_all` follows links and `safe_join` is lexical.
pub const EXIT_FETCH_INPUT_CONFLICT: i32 = 5;
/// See [`EXIT_FETCH_TRANSIENT`]. The retry window ran out on errors talking
/// to the Depot (GH 298). A code of its own, not exit 1, so that only an
/// unavailable Depot waits without using attempts: a local fault keeps exit
/// 1. A server from before this code reads 6 in its default arm, as
/// never-started infra, and a fetcher from before it never exits 6.
pub const EXIT_FETCH_DEPOT_UNAVAILABLE: i32 = 6;

/// `scarab-wsfetch drain` exit code: the Data Depot refused a write because
/// its warm tier is out of space ([`DEPOT_WARM_FULL_STATUS`], git-bug
/// 6daae1d). The other drain codes (10 transient, 11 output contract, 12
/// record POST failed) are hints the executor reads only when the Depot holds
/// no record; this one too. A distinct code, so the Attempt's failure can
/// name the full Depot instead of a lost sidecar. An executor from before it
/// reads 13 as any other transient exit.
pub const EXIT_DRAIN_DEPOT_WARM_FULL: i32 = 13;

/// The status the Data Depot answers a write with when its warm tier is out
/// of space (`ENOSPC` or `EDQUOT` on the warm volume): 507 Insufficient
/// Storage. Still a 5xx, so a client waits it out like other server weather:
/// the warm sweep may free space within a minute.
pub const DEPOT_WARM_FULL_STATUS: u16 = 507;
