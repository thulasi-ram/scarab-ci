-- no-transaction
--
-- Who changed a secret or a cloud identity last, for the page that lists what
-- repositories set differently from their org
-- (`GET /v1/orgs/{org}/repository-differences`). Neither store keeps it, and the
-- security log is only indexed by org. The query takes the newest event of each
-- target from this index, so its cost follows how many targets it asks for and
-- not how long the log is. Only targets of up to 2000 bytes: an index entry with
-- the org has a limit of about 2700, and an append must never fail on it. The query repeats the
-- expression and the predicate word for word. `environment.delete` is here
-- because an event written before the scope was kept apart can only be read
-- where no Environment ever had the repository's name.
-- `rollback/0192_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS org_security_events_last_change_idx
    ON org_security_events (org, lower(target COLLATE "C"), seq DESC)
    WHERE kind = 'op.completed' AND octet_length(target) <= 2000
      AND op IN ('secret.put', 'cloud_identity.update', 'environment.delete');
