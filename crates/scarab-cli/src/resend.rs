//! What the commands that send one request again share (`scarab run`,
//! `rerun` and `retry`): which answers leave open whether the server accepted
//! it, how often it is sent, and the exit code when the CLI cannot tell. What
//! makes a further try safe differs: `start` has a key, `step_action` a tag.

use std::time::Duration;

use clap::Args;

/// How many times one request is sent.
pub const MAX_SENDS: u32 = 3;

/// The exit code when the server may have accepted the request and the CLI
/// cannot tell. A refusal is 1.
pub const EXIT_UNKNOWN: i32 = 3;

/// The longest wait a server's `Retry-After` is followed for.
const MAX_ASKED: Duration = Duration::from_secs(30);

/// Whether an answer with this status leaves open whether the server accepted
/// the request. A 500 also answers a commit whose own answer the server lost;
/// the others are a proxy's, for a server that did not answer it.
pub fn status_leaves_open(status: u16) -> bool {
    matches!(status, 500 | 502..=504)
}

/// Whether the request may have reached the server although it failed with `e`.
pub fn error_leaves_open(e: &reqwest::Error) -> bool {
    !e.is_connect() && !e.is_builder()
}

/// The pause before a request is sent again.
#[derive(Debug, Args)]
pub struct Pause {
    /// The pause before the request is sent again, twice as long before the
    /// third try. For the tests.
    #[arg(long, hide = true, default_value_t = 1_000)]
    retry_pause_ms: u64,
}

impl Pause {
    /// Wait after the request was sent `sent` times: for as long as the
    /// answer's `Retry-After` (`asked`) says, when it had one.
    pub async fn after(&self, sent: u32, asked: Option<&str>) {
        tokio::time::sleep(self.length(sent, asked)).await;
    }

    fn length(&self, sent: u32, asked: Option<&str>) -> Duration {
        asked
            .and_then(|a| a.trim().parse().ok())
            .map(|secs| Duration::from_secs(secs).min(MAX_ASKED))
            .unwrap_or(Duration::from_millis(self.retry_pause_ms) * sent)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a `Retry-After` that is ignored, or that holds the command for
    /// as long as the answer likes.
    #[test]
    fn the_pause_is_the_servers_when_it_names_one() {
        let pause = Pause {
            retry_pause_ms: 1_000,
        };
        let secs = Duration::from_secs;
        assert_eq!(pause.length(1, None), secs(1));
        assert_eq!(pause.length(2, None), secs(2));
        assert_eq!(pause.length(1, Some(" 5 ")), secs(5));
        assert_eq!(pause.length(1, Some("86400")), secs(30));
        // An HTTP date is not a number of seconds.
        assert_eq!(
            pause.length(1, Some("Wed, 21 Oct 2026 07:28:00 GMT")),
            secs(1)
        );
    }
}
