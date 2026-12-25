-- Revert migration 0169 (`outbox_pending_kind_idx`), so a server built before
-- it starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- It builds `idx_outbox_pending` again, which the newer server dropped. The
-- build reads the whole `outbox` table.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0169_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0168_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

-- Dropped first: a drop the server did not finish leaves it invalid.
DROP INDEX IF EXISTS idx_outbox_pending;
CREATE INDEX idx_outbox_pending ON outbox (id) WHERE dispatched_at IS NULL;

DROP INDEX IF EXISTS outbox_pending_kind_idx;

DELETE FROM _sqlx_migrations WHERE version = 169;

COMMIT;
