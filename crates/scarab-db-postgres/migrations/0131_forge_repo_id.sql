-- The forge's own id of each bound repository (flow audit B11), and what a
-- move to another connection clears (pre-release review 0.14.0 C-9).
--
-- A Project is a binding of `owner/name`. A repository deleted on the forge
-- and created again under the same name has the same `owner/name` and
-- another id, and inherited the Project: its secrets, grants, overlays and
-- role bindings. `forge_repo_id` is the id the forge answered for the name
-- when the repository was enabled, re-synced or its hook registered, read
-- with the connection's own credential and never taken from a delivery. A
-- delivery whose `repository.id` is another id is refused; NULL (bound
-- before this migration, or the forge could not be read yet) takes every
-- delivery, as before. It is written only while NULL: a different answer
-- later is a repository created again, and an admin disables and enables
-- it to make it the Project.
--
-- `forge_repo_id_by_admin` says the id was read while an admin acted
-- (enabled the repository, registered its webhook, re-synced the
-- connection), not at a start with nobody acting (pre-release verification
-- 0.14.0 F2). A Forgejo connection's account is recorded from a sign-in or
-- a re-sync only when it owns a repository whose id an admin's act read.
--
-- Ids are the forge host's: a repository that moves to another connection
-- loses its id, and its hook (`hook`, `hook_moved_at`), which post to the
-- connection it left. The trigger does that for every writer, so a server
-- built before this migration (a rolling upgrade) that moves a repository
-- does not leave it marked `own` on the connection it moved to.
--
-- Expand step (ADR-0003): a nullable column, a column with a default, an
-- index and a trigger. A
-- server built before this migration does not read the column; the
-- trigger only clears columns it does not know when it moves a repository.

SET LOCAL lock_timeout = '5s';

ALTER TABLE forge_repos ADD COLUMN forge_repo_id BIGINT,
    ADD COLUMN forge_repo_id_by_admin BOOLEAN NOT NULL DEFAULT false;

CREATE INDEX forge_repos_forge_repo_id_idx ON forge_repos (forge_repo_id)
    WHERE forge_repo_id IS NOT NULL;

CREATE FUNCTION forge_repos_moved() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.connection_id IS DISTINCT FROM OLD.connection_id THEN
        NEW.hook := NULL;
        NEW.hook_moved_at := NULL;
        NEW.forge_repo_id := NULL;
        NEW.forge_repo_id_by_admin := false;
    END IF;
    RETURN NEW;
END $$;

CREATE TRIGGER forge_repos_moved BEFORE UPDATE ON forge_repos
    FOR EACH ROW EXECUTE FUNCTION forge_repos_moved();
