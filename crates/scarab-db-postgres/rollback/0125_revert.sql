-- Revert migration 0125 (`forge_repos.hook`, where each bound repo's webhook
-- posts), so a server built before it starts on this database again. Not a
-- migration: the migrator never runs this file. A second run changes
-- nothing.
--
-- Before running it:
--   1. scale every Scarab server to zero (no server that ran 0125 may run
--      against the database while this runs, or after it);
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0125_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- What changes: the hooks a newer server moved stay on
-- `/webhooks/forgejo/{connection id}`, which an older server does not
-- serve, so their deliveries are answered 404 and start nothing. After
-- starting the older server (with `SCARAB_FORGEJO_WEBHOOK_SECRET` set),
-- register each Forgejo repository's webhook again from its Settings tab,
-- and delete the hooks that post to `/webhooks/forgejo/...` in Forgejo (the
-- older server does not delete them). An older server refuses Register
-- webhook for a connection declared in `scarab.connections` and registers
-- no hook at start, and the newer server deleted any hook made by hand at
-- `{SCARAB_PUBLIC_URL}/webhooks/forgejo` when it moved it: for each of that
-- connection's repositories, add the hook in Forgejo itself (the
-- repository's Settings > Webhooks) with that URL, content type
-- `application/json`, and `SCARAB_FORGEJO_WEBHOOK_SECRET` as its secret.
-- The connections' own webhook secrets stay in the secret store, unused.
-- If 0125 runs again later, every Forgejo repository's hook is taken as on `/webhooks/forgejo` again and moved at
-- the next start.
--
-- To go back further, run 0124_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE forge_repos DROP COLUMN IF EXISTS hook;

DELETE FROM _sqlx_migrations WHERE version = 125;

COMMIT;
