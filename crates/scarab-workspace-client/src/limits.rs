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

/// The longest one wait for a busy Depot sleeps, whatever its `Retry-After`
/// asks for: the ceiling the drain leg's own backoff uses.
const BUSY_SLEEP_CAP: std::time::Duration = std::time::Duration::from_secs(10);

/// The shortest one wait sleeps, so a `Retry-After: 0` cannot turn into a
/// tight loop. The Run file store's retry starts at the same pause.
const BUSY_SLEEP_FLOOR: std::time::Duration = std::time::Duration::from_millis(500);

/// How long to wait before sending a PUT again, or `None` to give up on it
/// (see [`WorkspaceClient::with_busy_wait`](crate::WorkspaceClient::with_busy_wait)).
///
/// Only a 503 with a `Retry-After` in seconds is a busy Depot: a replica whose
/// blob PUT budget stayed full answers that. A 503 without the header, or with
/// an HTTP date, is not waited out here. The wait is the header's value held
/// between [`BUSY_SLEEP_FLOOR`] and [`BUSY_SLEEP_CAP`], and none is started
/// once `waited` plus the wait reaches `deadline`.
pub(crate) fn busy_retry_delay(
    status: u16,
    retry_after: Option<&str>,
    waited: std::time::Duration,
    deadline: std::time::Duration,
) -> Option<std::time::Duration> {
    if status != 503 {
        return None;
    }
    let secs: u64 = retry_after?.trim().parse().ok()?;
    let sleep = std::time::Duration::from_secs(secs).clamp(BUSY_SLEEP_FLOOR, BUSY_SLEEP_CAP);
    (waited + sleep < deadline).then_some(sleep)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::busy_retry_delay;

    /// The rule the drain's PUTs follow when the Depot is busy, case by case.
    #[test]
    fn only_a_503_with_retry_after_seconds_is_waited_out_and_only_until_the_deadline() {
        let minute = Duration::from_secs(60);
        let zero = Duration::ZERO;
        let cases = [
            (503, Some("5"), zero, Some(Duration::from_secs(5))),
            (503, Some(" 2 "), zero, Some(Duration::from_secs(2))),
            (503, Some("0"), zero, Some(Duration::from_millis(500))),
            (503, Some("120"), zero, Some(Duration::from_secs(10))),
            (503, None, zero, None),
            (503, Some("Wed, 21 Oct 2026 07:28:00 GMT"), zero, None),
            (429, Some("5"), zero, None),
            (500, Some("5"), zero, None),
            (
                503,
                Some("5"),
                Duration::from_secs(54),
                Some(Duration::from_secs(5)),
            ),
            (503, Some("5"), Duration::from_secs(55), None),
        ];
        for (status, header, waited, want) in cases {
            assert_eq!(
                busy_retry_delay(status, header, waited, minute),
                want,
                "{status} Retry-After {header:?} after {waited:?}"
            );
        }
    }
}
