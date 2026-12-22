-- git-bug 0543d7c: whose drains may skip an upload because this pack holds
-- the bytes. Stored content is shared within an Org only: a drain that is
-- told "already durable" about another Org's blob learns that the Org has
-- it, and can publish it by hash without ever having held it.
--
-- 'org:<org>' for a Run that belongs to an Org, 'run:<run>' for one that
-- does not (yet). The transaction that commits a fence's packs stamps it;
-- packs that are not committed count for their own fence only and need none.
--
-- NULL counts for no other fence. It is what a Depot from before this
-- migration writes while an upgrade rolls, and what a pack whose drain
-- record is gone keeps. The cost is an upload that could have been skipped.
-- A server from before this migration neither reads nor writes the column.
--
-- One row per pack, not per stored object: 0046 updated every row of this
-- table too.

SET LOCAL lock_timeout = '5s';

ALTER TABLE depot_packs ADD COLUMN dedup_scope TEXT;

UPDATE depot_packs p
   SET dedup_scope = COALESCE('org:' || r.tenant_org, 'run:' || d.run)
  FROM depot_drain_records d
  LEFT JOIN runs r ON r.id = d.run
 WHERE d.fence_key = p.fence_key
   AND p.committed;
