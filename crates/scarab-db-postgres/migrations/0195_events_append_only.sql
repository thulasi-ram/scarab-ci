-- Run events are append-only, as the security log is (0062): a trigger refuses
-- every UPDATE and DELETE, so that no bug, stray statement or clean-up script
-- rewrites what happened in a Run. (TRUNCATE is a DBA act, outside it, and the
-- table's owner can drop the trigger.)
--
-- One exception, for removing a whole Run: a DELETE passes for the rows of the
-- one Run that the transaction named with
-- `SET LOCAL scarab.removing_run = '<run id>'`. Nothing in Scarab sets it yet.
--
-- A server from before it only inserts, so it goes on beside a new one.
-- Creating the trigger waits at most 5 s for the writers of `events`; on a busy
-- database the start then fails with `canceling statement due to lock timeout`
-- and the Pod's restart runs it again.

SET LOCAL lock_timeout = '5s';

CREATE FUNCTION events_append_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF TG_OP = 'DELETE' AND current_setting('scarab.removing_run', true) = OLD.run_id THEN
        RETURN OLD;
    END IF;
    RAISE EXCEPTION 'events is append-only: % refused for Run %', TG_OP, OLD.run_id;
END $$;

CREATE TRIGGER events_append_only BEFORE UPDATE OR DELETE ON events
    FOR EACH ROW EXECUTE FUNCTION events_append_only();
