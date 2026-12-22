//! The forge port's errors.

/// Errors returned by the forge port.
#[derive(Debug, thiserror::Error)]
pub enum ForgeError {
    #[error("forge api error: {0}")]
    Api(String),
    #[error("webhook signature verification failed")]
    BadSignature,
    #[error("unsupported event: {0}")]
    UnsupportedEvent(String),
    /// A delivery of a supported event that starts nothing, such as a closed
    /// pull request (see [`pull_request_action_starts_runs`]). The caller
    /// acknowledges it and answers with the reason.
    #[error("ignored delivery: {0}")]
    Ignored(String),
    #[error("malformed webhook payload: {0}")]
    Malformed(String),
    /// This adapter cannot offer the capability at all — distinct from
    /// [`Api`](ForgeError::Api), which is a call that *could* have worked. A
    /// caller can degrade gracefully on this (hide an action) instead of
    /// reporting a forge outage.
    #[error("unsupported by this forge adapter: {0}")]
    Unsupported(String),
    /// The forge answered that the file is not there (`404`). The only error
    /// a caller may read as "absent": [`Api`](ForgeError::Api) also carries
    /// timeouts, resets and `5xx`, and reading one of those as absent would
    /// drop a schedule from the index (git-bug 5d5fc8a). Returned by
    /// [`read_file_at_ref`](ForgePort::read_file_at_ref).
    #[error("not found: {0}")]
    NotFound(String),
    /// The forge refused the call for a permission this connection's
    /// credential lacks. The text says which, in fixed words. Returned by
    /// [`list_teams`](ForgePort::list_teams) and
    /// [`team_members`](ForgePort::team_members); other calls report a `403`
    /// as [`Api`](ForgeError::Api).
    #[error("the forge refused the connection: {0}")]
    Forbidden(String),
    /// The forge refused the call for its rate limit, after the adapter's own
    /// retries. Distinct from [`Api`](ForgeError::Api), which several callers
    /// read as "that file is not there": a rate-limited read says nothing
    /// about the file. `retry_after_secs` is the wait the forge asked for,
    /// when it said.
    #[error("forge rate limit reached: {detail}")]
    RateLimited {
        retry_after_secs: Option<u64>,
        detail: String,
    },
}
