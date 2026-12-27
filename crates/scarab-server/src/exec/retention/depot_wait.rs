//! Waiting out a Data Depot that does not answer during a CAS GC pass
//! (git-bug 557dbbc). An upgrade restarts the server and the Depot together,
//! and a walk can take hours: one refused connection must not end the pass.

use std::future::Future;
use std::time::{Duration, Instant};

use scarab_engine::Clock;
use scarab_storage::StorageError;
use scarab_workspace_client::depot_unavailable;

/// The pause between two tries.
const RETRY_MS: u64 = 1_000;

/// The answer of `ask`, asked again while the Depot is unavailable
/// ([`depot_unavailable`]) for up to `limit_ms`. After that, and for any other
/// error, the error itself: the caller decides what it means.
pub(super) async fn wait_for_depot<T, F>(
    clock: &dyn Clock,
    limit_ms: u64,
    mut ask: impl FnMut() -> F,
) -> Result<T, StorageError>
where
    F: Future<Output = Result<T, StorageError>>,
{
    let started = Instant::now();
    let limit = Duration::from_millis(limit_ms);
    let mut waiting = false;
    loop {
        match ask().await {
            Err(e) if depot_unavailable(&e) && started.elapsed() < limit => {
                if !waiting {
                    waiting = true;
                    tracing::info!(
                        error = %e,
                        limit_secs = limit.as_secs(),
                        "cas gc: the Data Depot does not answer — asking again"
                    );
                }
                clock.sleep(RETRY_MS).await;
            }
            answer => return answer,
        }
    }
}
