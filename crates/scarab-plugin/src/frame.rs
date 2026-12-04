//! Frame sessions: what lets a viewer's browser load one Plugin's UI page in
//! a sandboxed frame, and the port the server stores them through.
//!
//! The web UI mints a session for one Run, one place and one installation
//! when a viewer opens the Run page. The session's token is the only
//! credential the frame's data requests carry, in an `Authorization: Bearer`
//! header: a frame with an opaque origin sends no cookie, and no URL ever
//! holds the token. The frame's static files carry no credential. The store
//! keeps the token's SHA-256, never the token, and the session is bound to
//! the viewer's login session, so a logout ends it.

use async_trait::async_trait;

use crate::{PluginStoreError, UiExtensionPoint};

/// A frame session unused for this long is refused; each use slides it.
pub const FRAME_SESSION_IDLE_MS: i64 = 10 * 60 * 1000;

/// The longest a frame session lives, however often it is used.
pub const FRAME_SESSION_MAX_LIFETIME_MS: i64 = 8 * 60 * 60 * 1000;

/// The most frame sessions one login session may hold live at once for one
/// installation. A Run page mints one per frame it shows and again before
/// each expires, and a closed page's sessions stay live until they go idle,
/// so this leaves room for many open pages and reloads of one plugin's
/// pages. Counted per installation, so one plugin's pages cannot use up
/// another's; it bounds what one signed-in browser can store per plugin.
pub const MAX_LIVE_FRAME_SESSIONS_PER_LOGIN_INSTALLATION: u32 = 64;

/// One frame session as stored. The token is not here: the store keys the
/// row by its SHA-256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginFrameSession {
    /// The installation whose page the frame shows.
    pub installation_id: String,
    /// That installation's org, which is the Run's.
    pub org: String,
    pub run_id: String,
    /// The gate step, for a `step_panel` frame.
    pub step: Option<String>,
    pub point: UiExtensionPoint,
    /// The viewer's Principal subject.
    pub principal: String,
    /// The SHA-256 (hex) of the viewer's login session id: what binds the
    /// frame session to it.
    pub browser_session: String,
    /// Unix-ms.
    pub created_at: i64,
    /// Unix-ms of the last use; the mint counts as one.
    pub last_used_at: i64,
    /// Unix-ms; [`FRAME_SESSION_MAX_LIFETIME_MS`] after `created_at`.
    pub expires_at: i64,
}

impl PluginFrameSession {
    /// May it be used at `now_ms`: before its absolute expiry, and used
    /// within [`FRAME_SESSION_IDLE_MS`]?
    pub fn is_live(&self, now_ms: i64) -> bool {
        now_ms < self.expires_at && now_ms - self.last_used_at < FRAME_SESSION_IDLE_MS
    }
}

/// Where frame sessions are kept. A session is a row, so any server replica
/// can serve a frame's requests.
#[async_trait]
pub trait PluginFrameSessionStore: Send + Sync {
    /// Store a freshly minted session; `token_hash` is the SHA-256 (hex) of
    /// the token handed to the browser. `false`, and nothing stored, when
    /// its login session already holds `max_live` sessions of its
    /// installation live at `session.created_at`. The count and the insert
    /// are one step: two mints of one login session and installation at
    /// once cannot both pass the cap.
    async fn put_frame_session(
        &self,
        session: &PluginFrameSession,
        token_hash: &str,
        max_live: u32,
    ) -> Result<bool, PluginStoreError>;

    /// The session a presented token hashes to, live or not.
    async fn frame_session(
        &self,
        token_hash: &str,
    ) -> Result<Option<PluginFrameSession>, PluginStoreError>;

    /// Record a use at `now_ms`, sliding the idle expiry. `false` when the
    /// session is gone or no longer live.
    async fn touch_frame_session(
        &self,
        token_hash: &str,
        now_ms: i64,
    ) -> Result<bool, PluginStoreError>;

    /// Delete every session of `installation_id` (it was uninstalled);
    /// returns how many.
    async fn delete_installation_frame_sessions(
        &self,
        installation_id: &str,
    ) -> Result<u64, PluginStoreError>;

    /// Delete the sessions no longer live at `now_ms`: past their absolute
    /// expiry or idle for [`FRAME_SESSION_IDLE_MS`]. Returns how many.
    async fn delete_expired_frame_sessions(&self, now_ms: i64) -> Result<u64, PluginStoreError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_session_lives_while_used_and_never_past_its_lifetime() {
        let s = PluginFrameSession {
            installation_id: "0000000001".into(),
            org: "acme".into(),
            run_id: "r1".into(),
            step: Some("deploy".into()),
            point: UiExtensionPoint::StepPanel,
            principal: "amy".into(),
            browser_session: "h".into(),
            created_at: 0,
            last_used_at: 0,
            expires_at: FRAME_SESSION_MAX_LIFETIME_MS,
        };
        assert!(s.is_live(FRAME_SESSION_IDLE_MS - 1));
        assert!(!s.is_live(FRAME_SESSION_IDLE_MS));
        let used = PluginFrameSession {
            last_used_at: FRAME_SESSION_MAX_LIFETIME_MS - 1,
            ..s
        };
        assert!(used.is_live(FRAME_SESSION_MAX_LIFETIME_MS - 1));
        assert!(!used.is_live(FRAME_SESSION_MAX_LIFETIME_MS));
    }
}
