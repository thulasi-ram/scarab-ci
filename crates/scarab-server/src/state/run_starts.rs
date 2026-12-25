//! The tasks that start a Run on this replica for a request with an
//! Idempotency key. Such a start goes on when its client goes away: dropped
//! halfway, its Run would hold the key without ever being created, and every
//! resend would be told to wait until the leader's sweep ends that Run.

use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;
use tracing::Instrument;

use crate::base::error::ApiError;

/// The keyed starts running now. Each task holds a receiver of `running`
/// until it ends, so the receivers are the count.
pub(crate) struct RunStarts {
    running: watch::Sender<()>,
}

impl Default for RunStarts {
    fn default() -> Self {
        Self {
            running: watch::channel(()).0,
        }
    }
}

impl RunStarts {
    /// Run `start` in a task of its own, in the caller's tracing span, and
    /// wait for it. A caller that is dropped drops the wait only.
    ///
    /// The task has none of the request's task-locals: read what `start`
    /// needs of them (a Plugin's operations) before.
    ///
    /// # Errors
    /// [`ApiError::Internal`] when the task panicked or was cancelled.
    pub(crate) async fn finish<T: Send + 'static>(
        &self,
        start: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, ApiError> {
        let counted = self.running.subscribe();
        let task = async move {
            let answer = start.await;
            drop(counted);
            answer
        };
        tokio::spawn(task.instrument(tracing::Span::current()))
            .await
            .map_err(|e| {
                tracing::error!(error = %e, "the task that starts a Run stopped");
                ApiError::Internal("the task that starts the run stopped".into())
            })
    }

    /// Wait, at most `wait`, for every start to end, and return how many
    /// were still running when the wait ended.
    pub(crate) async fn drain(&self, wait: Duration) -> usize {
        match tokio::time::timeout(wait, self.running.closed()).await {
            Ok(()) => 0,
            Err(_) => self.running.receiver_count(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a panic passed on to the handler, whose client then gets no
    /// answer; a start that panicked counted for good, which holds up every
    /// shutdown.
    #[tokio::test]
    async fn a_start_that_panics_is_an_error_and_is_not_counted() {
        let starts = RunStarts::default();
        let answer: Result<(), ApiError> =
            starts.finish(async { panic!("the test's panic") }).await;
        assert!(matches!(answer, Err(ApiError::Internal(_))));
        assert_eq!(starts.drain(Duration::from_secs(10)).await, 0);
    }
}
