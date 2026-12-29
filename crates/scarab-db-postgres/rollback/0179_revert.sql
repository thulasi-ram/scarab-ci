-- Revert migration 0179 (the event relay's places), so a server built before
-- it starts on this database again: such a server refuses to start on a
-- database with a migration it does not know. Not a migration: the migrator
-- never runs this file. A second run changes nothing.
--
-- It deletes how far each receiver has been sent the logs. After an upgrade
-- that runs 0179 again, the relay starts where SCARAB_EVENTS_WEBHOOK_START_FROM
-- says, so what happened in between is sent only with `beginning`. It also
-- deletes the list of refused events; the events stay in their logs.
--
-- Before running it:
--   1. scale every Scarab server to zero;
--   2. back up the database.
-- Then run it, e.g. `psql "$DATABASE_URL" -v ON_ERROR_STOP=1 -f 0179_revert.sql`
-- (so psql exits non-zero when a statement fails).
--
-- To go back further, run 0178_revert.sql next, then the scripts it names.

BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE IF EXISTS event_relay_refused;
DROP TABLE IF EXISTS event_relay_cursors;

DELETE FROM _sqlx_migrations WHERE version = 179;

COMMIT;
