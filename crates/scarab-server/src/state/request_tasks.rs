//! The tasks on this replica that finish what a request began when its client
//! goes away. Three kinds of request need it:
//!
//! - a start of a Run with an Idempotency key: dropped halfway, its Run would
//!   hold the key without ever being created, and every resend would be told
//!   to wait until the leader's sweep ends that Run;
//! - a move of several Projects: dropped halfway, it could stop between a
//!   repository's webhook and its binding;
//! - a change the step-up guard records after its handler: dropped halfway,
//!   the change could stand with no event of it.

use std::future::Future;
use std::time::Duration;

use tokio::sync::watch;
use tracing::Instrument;

use crate::base::error::ApiError;

/// The tasks running now. Each holds a receiver of `running` until it ends,
/// so the receivers are the count.
pub(crate) struct RequestTasks {
    running: watch::Sender<()>,
}

impl Default for RequestTasks {
    fn default() -> Self {
        Self {
            running: watch::channel(()).0,
        }
    }
}

impl RequestTasks {
    /// Run `work` in a task of its own, in the caller's tracing span, and
    /// wait for it. A caller that is dropped drops the wait only. `what`
    /// names the work in the error.
    ///
    /// The task has none of the request's task-locals: read what `work`
    /// needs of them (a Plugin's operations, the step-up request a replay is
    /// for) before.
    ///
    /// # Errors
    /// [`ApiError::Internal`] when the task panicked or was cancelled.
    pub(crate) async fn finish<T: Send + 'static>(
        &self,
        what: &'static str,
        work: impl Future<Output = T> + Send + 'static,
    ) -> Result<T, ApiError> {
        let counted = self.running.subscribe();
        let task = async move {
            let answer = work.await;
            drop(counted);
            answer
        };
        tokio::spawn(task.instrument(tracing::Span::current()))
            .await
            .map_err(|e| {
                tracing::error!(error = %e, what, "a request's task stopped before the end");
                ApiError::Internal(format!("{what} stopped before the end"))
            })
    }

    /// Wait, at most `wait`, for every task to end, and return how many were
    /// still running when the wait ended.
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
    /// answer; a task that panicked counted for good, which holds up every
    /// shutdown.
    #[tokio::test]
    async fn a_task_that_panics_is_an_error_and_is_not_counted() {
        let tasks = RequestTasks::default();
        let answer: Result<(), ApiError> = tasks
            .finish("the test", async { panic!("the test's panic") })
            .await;
        assert!(matches!(answer, Err(ApiError::Internal(_))));
        assert_eq!(tasks.drain(Duration::from_secs(10)).await, 0);
    }
}
