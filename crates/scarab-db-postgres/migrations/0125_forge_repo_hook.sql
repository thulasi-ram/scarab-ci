-- Where a bound repo's webhook posts (flow audit A1). Each Forgejo
-- connection now has its own webhook secret, and its hooks post to
-- `/webhooks/forgejo/{connection id}`. Before, one server-wide secret
-- verified every Forgejo delivery at `/webhooks/forgejo`, and the admin of
-- any Forgejo host connected to the server held it.
--
--   'shared' the hook may still post to `/webhooks/forgejo` with the
--            server-wide secret. Set here on every repo enabled through a
--            Forgejo connection; only such a repo's deliveries are taken
--            there, and the server's startup pass moves each one's hook to
--            its connection's endpoint and sets 'own'.
--   'own'    the hook posts to its connection's endpoint, signed with the
--            connection's secret.
--   NULL     Scarab has not registered the hook since the repo was bound
--            through its connection. A bind through another connection
--            sets it back to NULL.
--
-- Expand step (ADR-0003): a nullable column, filled for the existing
-- Forgejo bindings. A server built before this migration (a rolling
-- upgrade) reads and writes `forge_repos` as before and leaves the column
-- alone: a repo it enables meanwhile is NULL, and its hook, which the older
-- server makes on `/webhooks/forgejo`, is refused there by the newer
-- servers. Register that repo's webhook again once the rollout is done
-- (the repository's Settings tab, or
-- `POST /v1/connections/{id}/repos/{owner}/{name}/webhook`). The first
-- newer server moves the hooks to `/webhooks/forgejo/{id}` at its start,
-- while older servers still serve; an older server answers that path 404,
-- and Forgejo does not deliver again on its own, so a push one of them
-- receives then starts nothing until it is replayed from Forgejo.

SET LOCAL lock_timeout = '5s';

ALTER TABLE forge_repos
    ADD COLUMN hook TEXT CHECK (hook IN ('shared', 'own'));

UPDATE forge_repos r SET hook = 'shared'
  FROM forge_connections c
 WHERE c.id = r.connection_id AND c.kind = 'forgejo';
