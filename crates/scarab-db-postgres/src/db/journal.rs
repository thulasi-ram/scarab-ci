//! `impl JournalStore for PostgresDb`: the event log and the outbox.

use scarab_engine::stores::JournalStore;

use crate::*;

#[async_trait]
impl JournalStore for PostgresDb {
    async fn events(&self, run: &RunId) -> Result<Vec<EventKind>, DbError> {
        let rows =
            sqlx::query("SELECT version, at, payload FROM events WHERE run_id = $1 ORDER BY seq")
                .bind(&run.0)
                .fetch_all(self.pool())
                .await
                .map_err(db_err)?;
        rows.into_iter()
            .map(|r| {
                let payload: Value = r.get("payload");
                let kind: EventPayload =
                    serde_json::from_value(payload).map_err(|e| DbError::Other(e.to_string()))?;
                Ok(EventKind {
                    version: r.get::<i32, _>("version") as u32,
                    run: run.clone(),
                    kind,
                    at: Timestamp(r.get::<i64, _>("at")),
                })
            })
            .collect()
    }

    async fn run_trigger_record(&self, run: &RunId) -> Result<Option<Value>, DbError> {
        // The trigger is the second event Run creation writes; the
        // (run_id, seq) index walks the Run's events in order and stops at
        // the first match.
        let row = sqlx::query(
            "SELECT payload->'Raw' AS raw FROM events
             WHERE run_id = $1 AND jsonb_typeof(payload->'Raw'->'trigger'->'event') = 'object'
             ORDER BY seq LIMIT 1",
        )
        .bind(&run.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.map(|r| r.get::<Value, _>("raw")))
    }

    async fn append_event(&self, event: &EventKind) -> Result<(), DbError> {
        insert_event(self.pool(), event).await
    }

    async fn enqueue_outbox(&self, msg: &OutboxMessage) -> Result<(), DbError> {
        insert_outbox(self.pool(), msg).await
    }

    async fn claim_outbox(
        &self,
        owner: &str,
        kind: Option<&str>,
        limit: u32,
        visibility_ms: i64,
    ) -> Result<Vec<OutboxMessage>, DbError> {
        // Hand out undispatched rows whose claim (if any) has expired, hiding
        // them for `visibility_ms`. SKIP LOCKED keeps concurrent drainers on
        // disjoint sets; the visibility timeout makes a crashed drainer's rows
        // reclaimable rather than lost. `kind` (when set) scopes the claim so
        // distinct drainers don't contend over each other's messages.
        let claimable = "dispatched_at IS NULL
                   AND dead_lettered_at IS NULL
                   AND ($4::text IS NULL OR kind = $4)
                   AND (claimed_until IS NULL
                        OR claimed_until <= (extract(epoch from now()) * 1000)::bigint)";
        // Two classes share the batch: never-claimed messages and lapsed
        // re-claims (polls of running work). Each takes alternate slots, so
        // neither starves the other, and a class with fewer rows leaves its
        // slots to the other. The extra rows locked while picking are
        // released when the statement ends. Fresh messages go by id, re-claims
        // by the time their claim lapsed: the longest-unpolled work goes first.
        let sql = format!(
            "WITH fresh AS (
                 SELECT id FROM outbox
                 WHERE {claimable} AND claimed_by IS NULL
                 ORDER BY id FOR UPDATE SKIP LOCKED LIMIT $2),
             lapsed AS (
                 SELECT id, claimed_until FROM outbox
                 WHERE {claimable} AND claimed_by IS NOT NULL
                 ORDER BY claimed_until, id FOR UPDATE SKIP LOCKED LIMIT $2),
             picked AS (
                 SELECT id FROM (
                     SELECT id, row_number() OVER (ORDER BY id) AS rn, 0 AS class FROM fresh
                     UNION ALL
                     SELECT id, row_number() OVER (ORDER BY claimed_until, id) AS rn, 1 AS class FROM lapsed
                 ) u
                 ORDER BY rn, class LIMIT $2)
             UPDATE outbox
             SET claimed_by = $1,
                 claimed_until = (extract(epoch from now()) * 1000)::bigint + $3
             WHERE id IN (SELECT id FROM picked)
             RETURNING id, run_id, kind, payload, idempotency_key, created_at"
        );
        let rows = sqlx::query(&sql)
            .bind(owner)
            .bind(limit as i64)
            .bind(visibility_ms)
            .bind(kind)
            .fetch_all(self.pool())
            .await
            .map_err(db_err)?;

        let mut claimed: Vec<OutboxMessage> = rows
            .into_iter()
            .map(|r| OutboxMessage {
                id: OutboxId(r.get::<i64, _>("id")),
                run: RunId(r.get::<String, _>("run_id")),
                kind: r.get::<String, _>("kind"),
                payload: r.get::<Value, _>("payload"),
                idempotency_key: r.get::<String, _>("idempotency_key"),
                at: Timestamp(r.get::<i64, _>("created_at")),
            })
            .collect();
        // RETURNING has no order; hand the batch out oldest first.
        claimed.sort_by_key(|m| m.id.0);
        Ok(claimed)
    }

    async fn renew_outbox_claim(
        &self,
        id: OutboxId,
        owner: &str,
        visibility_ms: i64,
    ) -> Result<bool, DbError> {
        // Conditional on `claimed_by`: a claim that lapsed and was taken by
        // another drainer is theirs now, and this renewal must not steal it
        // back (git-bug 068cc0b). A lapsed claim nobody re-took is still ours,
        // and extending it is harmless — nobody else is driving the message.
        let renewed = sqlx::query(
            "UPDATE outbox
             SET claimed_until = (extract(epoch from now()) * 1000)::bigint + $3
             WHERE id = $1 AND claimed_by = $2
               AND dispatched_at IS NULL AND dead_lettered_at IS NULL",
        )
        .bind(id.0)
        .bind(owner)
        .bind(visibility_ms)
        .execute(self.pool())
        .await
        .map_err(db_err)?
        .rows_affected();
        Ok(renewed == 1)
    }

    async fn expedite_outbox_claims(
        &self,
        owner: &str,
        kind: &str,
        keys: &[String],
    ) -> Result<u64, DbError> {
        if keys.is_empty() {
            return Ok(0);
        }
        // Only `owner`'s own unexpired claims (GH 287): another drainer's
        // claim may be in the middle of a poll, and freeing it would let a
        // third drainer drive the same message (git-bug 068cc0b). A message
        // with a failed delivery is left alone: its claim is the pause before
        // its retry, and a wake must not turn that into a hot loop.
        let changed = sqlx::query(
            "UPDATE outbox
             SET claimed_until = (extract(epoch from now()) * 1000)::bigint
             WHERE claimed_by = $1 AND kind = $2 AND idempotency_key = ANY($3)
               AND dispatched_at IS NULL AND dead_lettered_at IS NULL
               AND delivery_attempts = 0
               AND claimed_until > (extract(epoch from now()) * 1000)::bigint",
        )
        .bind(owner)
        .bind(kind)
        .bind(keys)
        .execute(self.pool())
        .await
        .map_err(db_err)?
        .rows_affected();
        Ok(changed)
    }

    async fn mark_dispatched(&self, id: OutboxId) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE outbox SET dispatched_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(id.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn outbox_key_pending(&self, idempotency_key: &str) -> Result<bool, DbError> {
        let pending: bool = sqlx::query_scalar(
            "SELECT EXISTS (
                 SELECT 1 FROM outbox
                 WHERE idempotency_key = $1
                   AND dispatched_at IS NULL AND dead_lettered_at IS NULL)",
        )
        .bind(idempotency_key)
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(pending)
    }

    async fn record_outbox_failure(&self, id: OutboxId) -> Result<u32, DbError> {
        let row = sqlx::query(
            "UPDATE outbox SET delivery_attempts = delivery_attempts + 1
             WHERE id = $1
             RETURNING delivery_attempts",
        )
        .bind(id.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row
            .map(|r| r.get::<i64, _>("delivery_attempts") as u32)
            .unwrap_or(0))
    }

    async fn outbox_failures(&self, id: OutboxId) -> Result<u32, DbError> {
        let failures: Option<i64> =
            sqlx::query_scalar("SELECT delivery_attempts FROM outbox WHERE id = $1")
                .bind(id.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(failures.unwrap_or(0) as u32)
    }

    async fn clear_outbox_failures(&self, id: OutboxId) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE outbox SET delivery_attempts = 0 WHERE id = $1 AND delivery_attempts > 0",
        )
        .bind(id.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn dead_letter_outbox(&self, id: OutboxId) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE outbox SET dead_lettered_at = (extract(epoch from now()) * 1000)::bigint
             WHERE id = $1",
        )
        .bind(id.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn outbox_depth(&self) -> Result<u64, DbError> {
        let row = sqlx::query(
            "SELECT count(*) AS n FROM outbox
             WHERE dispatched_at IS NULL AND dead_lettered_at IS NULL",
        )
        .fetch_one(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.get::<i64, _>("n") as u64)
    }
}
