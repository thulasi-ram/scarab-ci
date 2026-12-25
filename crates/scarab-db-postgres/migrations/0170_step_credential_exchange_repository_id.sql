-- git-bug 9ccf895: the forge's id of the repository an exchange's Step is of,
-- as the launch or renewal decided it (`runs.forge_repo_id`, 0167). The
-- certificate signed for the exchange names it; NULL names none.
--
-- A row lives about a minute, so there is nothing to fill in. A server from
-- before this migration neither reads nor writes the column: a row it writes
-- names no id. `rollback/0170_revert.sql` undoes it.

SET LOCAL lock_timeout = '5s';

ALTER TABLE step_credential_exchanges
    ADD COLUMN repository_id BIGINT;
