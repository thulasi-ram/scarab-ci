-- git-bug 0543d7c: whose packs the ones committed before 0153 are.
--
-- Its own migration, so that the lock 0153 takes on the table, which stops
-- readers too, is not held while the rows are written. Until this has run,
-- NULL costs an upload that could have been skipped.
--
-- One row per pack, not per stored object: 0046 updated every row of this
-- table too.

SET LOCAL lock_timeout = '5s';

UPDATE depot_packs p
   SET dedup_scope = COALESCE('org:' || r.tenant_org, 'run:' || d.run)
  FROM depot_drain_records d
  LEFT JOIN runs r ON r.id = d.run
 WHERE d.fence_key = p.fence_key
   AND p.committed
   AND p.dedup_scope IS NULL;
