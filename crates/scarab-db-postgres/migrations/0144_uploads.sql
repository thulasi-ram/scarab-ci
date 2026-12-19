-- `uploads`: a file a person sent for a later Run's `type: file` input
-- (ADR-0096 §3), one row per `POST /v1/repos/{org}/{repo}/uploads`. The
-- bytes are in object storage under `object_key` (`uploads/<id>`); the row
-- says who sent them, how they were signed in, and whether a Run has
-- claimed them.
--
-- - `id`: a random UUID, the Upload's only handle.
-- - `org`, `project`: the Project, spelled as the forge registry stores it.
-- - `uploader`: the sender's Principal id. No foreign key: a server started
--   with `SCARAB_DEV_INSECURE` and no login has no `principals` row for its
--   synthetic Owner.
-- - `signed_in_via`: `session` (a browser cookie), `cli_session` (a login
--   session presented as Bearer), `api_token` (an issued token, whose id is
--   in `api_token_id`), `dev_insecure` (no login). `oauth` and `plugin` are
--   allowed but not written yet: the endpoint refuses apps.
-- - `created_at`, `expires_at`: milliseconds. An unclaimed row is deleted by
--   the retention sweep 15 minutes after it expires; a claimed row is kept.
-- - `claimed_by_run`: the Run that took the file, or NULL.
--
-- Locks: a new table takes no lock on another table. The timeout bounds
-- the wait anyway, as for every migration since 0110.

SET LOCAL lock_timeout = '5s';

CREATE TABLE uploads (
    id             TEXT   PRIMARY KEY,
    org            TEXT   NOT NULL,
    project        TEXT   NOT NULL,
    object_key     TEXT   NOT NULL,
    sha256         TEXT   NOT NULL,
    size           BIGINT NOT NULL CHECK (size >= 0),
    filename       TEXT   NOT NULL,
    uploader       TEXT   NOT NULL,
    signed_in_via  TEXT   NOT NULL CHECK (signed_in_via IN
                       ('session', 'cli_session', 'api_token', 'oauth', 'plugin', 'dev_insecure')),
    api_token_id   TEXT,
    created_at     BIGINT NOT NULL,
    expires_at     BIGINT NOT NULL,
    claimed_by_run TEXT
);

-- The sweep's work list: unclaimed rows by expiry.
CREATE INDEX uploads_unclaimed_expiry ON uploads (expires_at) WHERE claimed_by_run IS NULL;

-- The per-person cap counts one person's unclaimed rows.
CREATE INDEX uploads_unclaimed_uploader ON uploads (uploader) WHERE claimed_by_run IS NULL;
