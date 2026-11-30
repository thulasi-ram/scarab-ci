//! Transfer limits: how many blob transfers run at once, how many bytes they
//! hold in memory, the `have` batch size and the HTTP timeouts.

/// How many blob transfers are in flight at once.
///
/// Not a tuned number and not claimed to be one: it is "obviously more than 1",
/// which is the entire finding s0 produced. The right value is empirical and
/// wants a measurement on a real cluster, which nothing here has done.
pub(crate) const CONCURRENCY: usize = 16;

/// Default cap on ingest-upload bytes in memory at once: 256 MiB.
///
/// Without it the upload leg's peak was `CONCURRENCY × largest blob` —
/// unbounded by anything but the workspace's own content, inside a container
/// that (since ticket 16a7768) carries a memory limit. Whole-blob reads are
/// kept (see [`read_blob_source`] for why streaming was rejected); the budget
/// bounds their SUM instead: each transfer charges `min(len, budget)` against
/// a byte semaphore before reading, so aggregate in-flight bytes never exceed
/// the budget, and a single over-budget blob simply runs alone.
pub const DEFAULT_TRANSFER_BYTE_BUDGET: u64 = 256 * 1024 * 1024;

/// Hashes per `POST /v1/cas/have`. The service caps the batch; the client chunks
/// to stay under it.
pub(crate) const HAVE_CHUNK: usize = 5_000;

/// HTTP liveness bounds for a [`WorkspaceClient`] (ticket e140121).
///
/// `reqwest::Client::new()` carried NO timeouts, so a Depot that accepted the
/// TCP connection and then hung (a restart mid-handshake, a wedged replica)
/// stalled the caller until something *else* killed it — for a fetch init
/// container, `activeDeadlineSeconds`, i.e. the whole step budget.
///
/// - `connect` bounds dialing.
/// - `read_idle` bounds the gap between received bytes (`reqwest`'s
///   `read_timeout`). Deliberately an **idle** cap, not a total one: blob
///   GET/PUT bodies are unbounded in size, so progress = liveness — a hung
///   Depot surfaces in `read_idle` on a stalled GET, while a large transfer
///   that keeps moving is never cut off. Honest residual: a slow-TRICKLE
///   Depot (bytes still flowing) can still eat the step budget inside one
///   attempt — bounded by `activeDeadlineSeconds` and billed to the step,
///   consistent with "Init waiting bills the step budget" (ADR-0066).
///   Upload stalls are NOT covered by `read_idle` (nothing is being read);
///   PUT legs carry a size-derived per-request total timeout instead — see
///   [`put_timeout`].
///
/// The default is the **in-Pod** posture (patience is cheap inside a Pod; the
/// retry window bounds it). The control plane wants to fail FAST — its
/// `TieredCas` warm reads fall through to cold on `Backend`, so a snappy
/// failure IS the feature there — and passes tighter values via
/// [`WorkspaceClient::with_minted_token_tuned`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HttpTuning {
    /// TCP/TLS connect bound. Default 5s.
    pub connect: std::time::Duration,
    /// Max gap between received body bytes. Default 30s.
    pub read_idle: std::time::Duration,
}

impl Default for HttpTuning {
    fn default() -> Self {
        Self {
            connect: std::time::Duration::from_secs(5),
            read_idle: std::time::Duration::from_secs(30),
        }
    }
}

/// The per-request TOTAL timeout for a PUT of `size_bytes` (ticket e140121
/// F4): `max(60s, size / 1 MiB/s)`. `read_timeout` cannot bound a stalled
/// upload — while the body is being SENT nothing is read — so every PUT leg
/// gets a total bound generous enough that only a genuinely wedged transfer
/// (under ~1 MiB/s sustained, with a 60s floor for small blobs) trips it.
pub fn put_timeout(size_bytes: u64) -> std::time::Duration {
    std::time::Duration::from_secs((size_bytes / (1024 * 1024)).max(60))
}
