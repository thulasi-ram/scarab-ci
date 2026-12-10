-- Each org Environment gets an id (ADR-0090): `en` and 24 random characters
-- of lowercase base32 (`a`-`z`, `2`-`7`), given when it is created and never
-- changed.
--
-- An Environment is keyed by (org, name), so one deleted and created again
-- under its name was the same Environment to anything outside Scarab. A
-- cloud identity's credential names the Environment, and a cloud's trust
-- rule pins it: with the name, a new `prod` would inherit every trust the
-- old one had. The id is the Environment in those credentials, so a new
-- Environment of the name gets a new id and no trust. A Duplicate gets a
-- new id too.
--
-- The server gives a new Environment its id (from the OS CSPRNG, the
-- alphabet of a cloud identity id). The DEFAULT gives every Environment made
-- before this migration its own id while the column is added: adding a
-- column with a volatile default rewrites the table and computes the default
-- once per row. `scarab_environment_id()` takes 18 random bytes (the
-- first 6 of three version 4 UUIDs; `gen_random_uuid()`
-- is a CSPRNG built into Postgres 13 and later, and those bytes of a version
-- 4 UUID are all random), base64-encodes them to exactly 24 characters, and
-- maps each base64 character to the id alphabet character at its index mod
-- 32, as `scarab_step_key()` (0098) does: 120 random bits.
--
-- The default and the function stay. In a rolling upgrade a server of the
-- release before this one keeps running beside one that ran this migration,
-- and it creates an Environment with no id: the default gives that
-- Environment an id of the same shape and randomness, where with no default
-- the NOT NULL column would refuse the write. A server of this release
-- always names the id.
--
-- Expand step (ADR-0003): one column and one index added, nothing dropped
-- that a binary before this migration reads. Such a binary does not start
-- on a database that has it (the migrator finds a migration it does not
-- know), but one already running keeps running; see
-- rollback/0137_revert.sql.

SET LOCAL lock_timeout = '5s';

CREATE FUNCTION scarab_environment_id() RETURNS TEXT LANGUAGE sql VOLATILE AS $$
    SELECT 'en' || translate(
        encode(substring(uuid_send(gen_random_uuid()) FROM 1 FOR 6)
               || substring(uuid_send(gen_random_uuid()) FROM 1 FOR 6)
               || substring(uuid_send(gen_random_uuid()) FROM 1 FOR 6), 'base64'),
        'ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/',
        'abcdefghijklmnopqrstuvwxyz234567abcdefghijklmnopqrstuvwxyz234567')
$$;

ALTER TABLE org_environments
    ADD COLUMN id TEXT NOT NULL DEFAULT scarab_environment_id()
        CONSTRAINT org_environments_id_shape CHECK (id ~ '^en[a-z2-7]{24}$');


-- Two Environments drawing the same 120 bits is not expected; the index
-- refuses it, and the migration with it, rather than give two Environments
-- one id.
CREATE UNIQUE INDEX org_environments_id ON org_environments (id);
