-- A Repair that moves a Project to another connection of its Org on the
-- same forge and account (git-bug ea2fa30): Diagnoses of kind
-- `connection_move`, opened when an org admin asks for the move and the
-- forge answers, through the other connection, the id the Project records.
--
-- `diagnoses.cleared_because` gains `expired`: a move asked for and not
-- applied within a day is closed by the hourly repository check.
--
-- `forge_repos.reach_unproven_from` names the connection a binding moved
-- off when an operator moved it without reading the forge
-- (`scarab-server admin repair apply --forge-unchecked`): nobody proved the
-- connection it is bound through now reaches the repository. Only a proof
-- of reach through that connection clears it (a token GitHub mints for the
-- repository's id, or the connection's webhook put on a Forgejo
-- repository), which the hourly repository check makes. Any later move to
-- another connection clears it with the rest the 0131 trigger clears.
--
-- Expand step (ADR-0003): a nullable column, a wider CHECK, the trigger
-- clearing one more column. A 0.16 server ignores the column. It cannot
-- read a `connection_move` Diagnosis or an `expired` one, though: with one
-- such row its Repairs page fails to list and its hourly check stops
-- closing every Diagnosis. Do not ask for a move until every replica runs
-- a server with this migration. Rollback: `rollback/0135_revert.sql`.

SET LOCAL lock_timeout = '5s';

ALTER TABLE diagnoses DROP CONSTRAINT diagnoses_cleared_because_check;
ALTER TABLE diagnoses ADD CONSTRAINT diagnoses_cleared_because_check CHECK (cleared_because IN
    ('condition_gone', 'superseded', 'project_disabled', 'project_moved', 'repository_gone',
     'expired'));

ALTER TABLE forge_repos ADD COLUMN reach_unproven_from TEXT;

CREATE OR REPLACE FUNCTION forge_repos_moved() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.connection_id IS DISTINCT FROM OLD.connection_id THEN
        NEW.hook := NULL;
        NEW.hook_moved_at := NULL;
        NEW.forge_repo_id := NULL;
        NEW.forge_repo_id_by_admin := false;
        NEW.forge_repo_id_unproven := false;
        NEW.reach_unproven_from := NULL;
    END IF;
    RETURN NEW;
END $$;
