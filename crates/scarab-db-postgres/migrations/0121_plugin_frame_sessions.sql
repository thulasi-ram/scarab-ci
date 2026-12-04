-- Frame sessions: what lets a viewer's browser load a Plugin's UI page in a
-- sandboxed frame on the Run page. The web UI mints one per Run, place and
-- installation; the frame's requests carry its token in the URL path, the
-- only credential they carry.
--
-- `token_hash` is the SHA-256 of the token, never the token.
-- `browser_session` is the SHA-256 of the viewer's login session id (the
-- `sessions.id` it was minted from), so a logout ends every frame of it.
-- `point` is `step_panel` or `run_panel`; `step` is the gate step of a
-- `step_panel` frame. A session is refused once `expires_at` (8 hours after
-- `created_at`) passes, or 10 minutes after `last_used_at`; the retention
-- sweep deletes it then.
--
-- Expand step (ADR-0003): one new table; no existing row is read or
-- written. A server built before this migration ignores it.

SET LOCAL lock_timeout = '5s';

CREATE TABLE plugin_frame_sessions (
    token_hash      TEXT    PRIMARY KEY,
    installation_id TEXT    NOT NULL,
    org             TEXT    NOT NULL,
    run_id          TEXT    NOT NULL,
    step            TEXT,
    point           TEXT    NOT NULL CHECK (point IN ('step_panel', 'run_panel')),
    principal       TEXT    NOT NULL,
    browser_session TEXT    NOT NULL,
    created_at      BIGINT  NOT NULL,
    last_used_at    BIGINT  NOT NULL,
    expires_at      BIGINT  NOT NULL
);

-- The sweep deletes expired sessions; an uninstall finds an installation's.
CREATE INDEX plugin_frame_sessions_expires_idx ON plugin_frame_sessions (expires_at);
CREATE INDEX plugin_frame_sessions_last_used_idx ON plugin_frame_sessions (last_used_at);
CREATE INDEX plugin_frame_sessions_installation_idx
    ON plugin_frame_sessions (installation_id);
