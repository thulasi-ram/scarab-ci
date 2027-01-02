//! `impl JournalStore for PostgresDb`: the event log and the outbox.

use scarab_engine::stores::JournalStore;
use scarab_engine::ProjectCommit;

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

    async fn asks_of_gates(
        &self,
        gates: &[(RunId, StepId)],
    ) -> Result<std::collections::HashMap<RunId, Vec<EventKind>>, DbError> {
        let mut out = std::collections::HashMap::<RunId, Vec<EventKind>>::new();
        if gates.is_empty() {
            return Ok(out);
        }
        let (runs, steps): (Vec<&str>, Vec<&str>) = gates
            .iter()
            .map(|(r, s)| (r.0.as_str(), s.0.as_str()))
            .unzip();
        // As `EventPayload::tells_who_asked`.
        let rows = sqlx::query(
            "SELECT run_id, version, at, payload FROM events
             WHERE run_id = ANY($1)
               AND (payload ?| ARRAY['RunRerunRequested', 'RunRestartRequested',
                                     'StepRetryRequested']
                    OR jsonb_typeof(payload->'Raw'->'trigger'->'event') = 'object'
                    OR payload->'AttemptStarted'->>'step' = ANY($2))
             ORDER BY run_id, seq",
        )
        .bind(runs)
        .bind(steps)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        for r in rows {
            let run = RunId(r.get("run_id"));
            let kind = serde_json::from_value(r.get::<Value, _>("payload"))
                .map_err(|e| DbError::Other(e.to_string()))?;
            out.entry(run.clone()).or_default().push(EventKind {
                version: r.get::<i32, _>("version") as u32,
                run,
                kind,
                at: Timestamp(r.get::<i64, _>("at")),
            });
        }
        Ok(out)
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
        // Two classes share the batch: never-claimed messages and lapsed
        // re-claims (polls of running work). Each takes alternate slots, so
        // neither starves the other, and a class with fewer rows leaves its
        // slots to the other. The extra rows locked while picking are
        // released when the statement ends. Fresh messages go by id, re-claims
        // by the time their claim lapsed: the longest-unpolled work goes first.
        let sql = match kind {
            Some(_) => sql::outbox::CLAIM_OF_KIND,
            None => sql::outbox::CLAIM_OF_ANY_KIND,
        };
        let mut claim = sqlx::query(sql)
            .bind(owner)
            .bind(limit as i64)
            .bind(visibility_ms);
        if let Some(kind) = kind {
            claim = claim.bind(kind);
        }
        let rows = claim.fetch_all(self.pool()).await.map_err(db_err)?;

        let mut claimed: Vec<OutboxMessage> = rows.iter().map(outbox_message).collect();
        // RETURNING has no order; hand the batch out oldest first.
        claimed.sort_by_key(|m| m.id.0);
        Ok(claimed)
    }

    async fn newest_refusal_statuses(
        &self,
        commit: ProjectCommit<'_>,
        context: &str,
    ) -> Result<Vec<OutboxMessage>, DbError> {
        // Through `outbox_refusal_sha_idx` (0175): the kind is spelled out as
        // in its predicate, and is `REFUSAL_STATUS`.
        let rows = sqlx::query(
            "SELECT DISTINCT ON (fork) id, run_id, kind, payload, idempotency_key, created_at
             FROM (
                 SELECT *, COALESCE(payload->>'fork', 'false') = 'true' AS fork
                 FROM outbox
                 WHERE kind = 'refusal_status' AND payload->>'sha' = $1
                   AND payload->'repo'->>'owner' = $2
                   AND (payload->'repo'->>'name' = $3
                        OR payload->'repo'->>'name' IN (
                            SELECT other.name FROM forge_repos me
                            JOIN forge_repos other USING (owner, forge_repo_id)
                            WHERE me.owner = $2 AND me.name = $3))
                   AND payload->>'context' = $4
             ) refusals
             ORDER BY fork, created_at DESC, id DESC",
        )
        .bind(commit.sha)
        .bind(commit.org)
        .bind(commit.project)
        .bind(context)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows.iter().map(outbox_message).collect())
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
        let row = sqlx::query(sql::outbox::COUNT_PENDING)
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.get::<i64, _>("n") as u64)
    }

    async fn oldest_pending_outbox(&self, kinds: &[&str]) -> Result<Option<Timestamp>, DbError> {
        let at: Option<i64> = sqlx::query_scalar(sql::outbox::OLDEST_PENDING)
            .bind(kinds)
            .fetch_one(self.pool())
            .await
            .map_err(db_err)?;
        Ok(at.map(Timestamp))
    }
}
