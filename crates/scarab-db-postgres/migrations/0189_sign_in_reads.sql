-- Whether signing in gives Reader on every org (ADR-0111 §1): one row, which
-- says `everyone` or `roles`. This migration writes the first value, once:
-- `everyone` on a database that somebody has signed in to, as it was until
-- now, and `roles` on a new one. On an empty database every migration runs
-- before anything else is written, so a new install always gets `roles`.
--
-- `rollback/0189_revert.sql` keeps the table, and this file leaves a row it
-- finds alone: an install that says `roles` still does after a rollback and a
-- second upgrade, when people have signed in.

SET LOCAL lock_timeout = '5s';

CREATE TABLE IF NOT EXISTS sign_in_reads (
    only_row BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (only_row),
    value    TEXT NOT NULL CHECK (value IN ('everyone', 'roles'))
);

INSERT INTO sign_in_reads (value)
SELECT CASE
           WHEN EXISTS (SELECT 1 FROM principals WHERE claimed_at IS NOT NULL)
             OR EXISTS (SELECT 1 FROM sessions)
           THEN 'everyone'
           ELSE 'roles'
       END
ON CONFLICT (only_row) DO NOTHING;
