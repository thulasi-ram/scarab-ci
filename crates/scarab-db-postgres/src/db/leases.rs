//! `impl LeaseStore for PostgresDb`: time-bounded leases on named resources and
//! their terms.

use scarab_engine::stores::LeaseStore;

use crate::*;

#[async_trait]
impl LeaseStore for PostgresDb {
    async fn claim_periodic(&self, name: &str, every_ms: i64, at: i64) -> Result<bool, DbError> {
        // One statement: the row is claimed by whoever's upsert finds it
        // due; a concurrent claimant waits on the row and then finds it not.
        let claimed = sqlx::query(
            "INSERT INTO periodic_claims (name, last_at) VALUES ($1, $3)
             ON CONFLICT (name) DO UPDATE SET last_at = $3
                 WHERE periodic_claims.last_at <= $3 - $2",
        )
        .bind(name)
        .bind(every_ms)
        .bind(at)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(claimed.rows_affected() == 1)
    }

    async fn release_lease(&self, resource: &str, owner: &str) -> Result<(), DbError> {
        // Expire it, keeping owner and term: the next lease() by anyone is
        // a takeover of an expired lease, which starts the next term. The
        // row is guarded on its owner, so a lease already taken over is not
        // touched. Bounded like a takeover, should this owner still be
        // inside one of its own fenced transactions.
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        sqlx::query(&format!("SET LOCAL lock_timeout = '{TAKEOVER_WAIT}'"))
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query(
            "UPDATE leases SET expires_at = (extract(epoch from now()) * 1000)::bigint - 1
             WHERE resource = $1 AND owner = $2",
        )
        .bind(resource)
        .bind(owner)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    async fn live_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError> {
        if resources.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query(
            "SELECT resource FROM leases
             WHERE resource = ANY($1)
               AND expires_at >= (extract(epoch from now()) * 1000)::bigint",
        )
        .bind(resources)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| r.get::<String, _>("resource"))
            .collect())
    }

    async fn claimed_leases(&self, resources: &[String]) -> Result<Vec<String>, DbError> {
        if resources.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query("SELECT resource FROM leases WHERE resource = ANY($1)")
            .bind(resources)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| r.get::<String, _>("resource"))
            .collect())
    }

    async fn lease(&self, resource: &str, owner: &str, ttl_ms: i64) -> Result<Lease, DbError> {
        // Read first, without a lock. Only the holder's renewal and the
        // takeover of an EXPIRED lease write the row, so a follower that finds
        // the lease live never waits on the holder's fenced transactions
        // (they hold the row FOR SHARE, git-bug aaf4e3e): its tick is not
        // slowed by the leader's writes. Every write below is guarded on the
        // row it read; a lost race re-reads and reports the winner.
        for _ in 0..3 {
            let current = sqlx::query(
                "SELECT owner, expires_at, term,
                        expires_at < (extract(epoch from now()) * 1000)::bigint AS expired
                 FROM leases WHERE resource = $1",
            )
            .bind(resource)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
            let Some(current) = current else {
                // Nobody has held it yet: the first insert wins term 1.
                let row = sqlx::query(
                    "INSERT INTO leases (resource, owner, expires_at, term)
                     VALUES ($1, $2, (extract(epoch from now()) * 1000)::bigint + $3, 1)
                     ON CONFLICT (resource) DO NOTHING
                     RETURNING owner, expires_at, term",
                )
                .bind(resource)
                .bind(owner)
                .bind(ttl_ms)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
                match row {
                    Some(r) => return Ok(lease_of(&r)),
                    None => continue,
                }
            };
            let holder: String = current.get("owner");
            let expired: bool = current.get("expired");
            if holder != owner && !expired {
                return Ok(lease_of(&current));
            }
            // The holder's renewal (the term stays: an expired lease nobody
            // took over is still this owner's term), or a takeover of an
            // expired lease (the next term). The renewal of a constantly
            // re-leasing leader must EXTEND `expires_at`, or it expires after
            // one TTL and a peer steals leadership at the boundary.
            //
            // The UPDATE waits for an in-flight fenced transaction of the
            // holder; that wait is the fence (a takeover lands after the
            // stale leader's commit, or after Postgres rolled it back). It is
            // bounded by TAKEOVER_WAIT: past it the holder is reported
            // unchanged and the caller tries again next tick, by when a
            // stopped holder's transaction has hit its own bound.
            let mut tx = self.pool().begin().await.map_err(db_err)?;
            sqlx::query(&format!("SET LOCAL lock_timeout = '{TAKEOVER_WAIT}'"))
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            let row = sqlx::query(
                "UPDATE leases
                 SET owner = $2,
                     expires_at = (extract(epoch from now()) * 1000)::bigint + $3,
                     term = CASE WHEN owner = $2 THEN term ELSE term + 1 END
                 WHERE resource = $1 AND owner = $4 AND term = $5
                   AND (owner = $2 OR expires_at < (extract(epoch from now()) * 1000)::bigint)
                 RETURNING owner, expires_at, term",
            )
            .bind(resource)
            .bind(owner)
            .bind(ttl_ms)
            .bind(&holder)
            .bind(current.get::<i64, _>("term"))
            .fetch_optional(&mut *tx)
            .await;
            match row {
                Ok(Some(r)) => {
                    tx.commit().await.map_err(db_err)?;
                    return Ok(lease_of(&r));
                }
                // The row moved since the read (a renewal or a takeover won).
                Ok(None) => continue,
                // lock_not_available: the holder is inside a fenced
                // transaction. Report it as it was read.
                Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("55P03") => {
                    return Ok(lease_of(&current));
                }
                Err(e) => return Err(db_err(e)),
            }
        }
        // Three lost races in a row: report whoever holds it now.
        let r = sqlx::query("SELECT owner, expires_at, term FROM leases WHERE resource = $1")
            .bind(resource)
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;
        Ok(lease_of(&r))
    }
}
