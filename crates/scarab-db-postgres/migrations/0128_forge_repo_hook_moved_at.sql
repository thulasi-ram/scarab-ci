-- When a bound repo's webhook moved off the shared endpoint (flow audit
-- A1): unix ms by the database clock, set when `forge_repos.hook` goes
-- from 'shared' to 'own', kept while it stays 'own', and cleared when it is
-- set to anything else or the repo is bound through another connection.
--
-- For an hour after the move, a Forgejo delivery on the connection's
-- endpoint is recorded under an id made from its payload, as one on the
-- shared endpoint is while the repo is marked shared. A copy of an event
-- sent to both hooks during the move that reaches the connection's
-- endpoint after the mark, and one the shared endpoint read before it,
-- then meet on one id whatever order they are processed in, and the event
-- starts one Run.
--
-- NULL on a repo marked 'own' (moved before this migration, or by a server
-- built before it) means the move is more than an hour old: a delivery
-- takes the payload's id only when a copy is recorded under it.
--
-- Expand step (ADR-0003): a nullable column. A server built before this
-- migration (a rolling upgrade) leaves it alone; a hook it moves meanwhile
-- is read as moved more than an hour ago.

SET LOCAL lock_timeout = '5s';

ALTER TABLE forge_repos ADD COLUMN hook_moved_at BIGINT;
