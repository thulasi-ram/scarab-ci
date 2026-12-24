-- git-bug 9ccf895: the forge's id of the repository a Run was created from, as
-- its Project's binding recorded it then (`forge_repos.forge_repo_id`, 0131).
-- A cloud identity token names the id only while the binding still records the
-- same one: a repository deleted and created again under the name becomes the
-- Project with a Repair, and a Rerun of an older Run is not that repository's.
--
-- NULL for a Run created before this migration or by a server built before it,
-- for one whose binding recorded no id, and for one with no repository. Such a
-- Run's tokens name no id.
--
-- Expand step (ADR-0003): a nullable column with no default, which Postgres
-- adds in the catalog without rewriting a row. The ALTER takes an ACCESS
-- EXCLUSIVE lock on `runs` for that moment and waits at most 5 s for it; on a
-- busy database the start then fails with `canceling statement due to lock
-- timeout` and the Pod's restart runs it again. `rollback/0167_revert.sql`
-- undoes it.

SET LOCAL lock_timeout = '5s';

ALTER TABLE runs ADD COLUMN forge_repo_id BIGINT;
