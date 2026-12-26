//! `impl StepStore for PostgresDb`: steps, their Attempts and their
//! transitions.

use scarab_engine::stores::StepStore;

use crate::*;

#[async_trait]
impl StepStore for PostgresDb {
    async fn claim_ready_steps(
        &self,
        leader: &LeaderTerm,
        limit: u32,
        mint: MintLaunch<'_>,
    ) -> Result<Vec<StepRun>, DbError> {
        // Atomic dequeue: the inner SELECT locks up to `limit` ready rows with
        // FOR UPDATE SKIP LOCKED (concurrent claimers skip each other's locked
        // rows), and the outer UPDATE flips them to `running` in the same
        // statement. After commit the rows are no longer `ready`, so a later
        // claim cannot hand out the same step — no double-dispatch.
        //
        // Leader-only (git-bug aaf4e3e): the fence, the claim and every
        // claimed step's Attempt, events and launch intent commit together
        // (git-bug 0f29112), so no step is ever `running` without them.
        let mut tx = self.begin_fenced(leader).await?;
        let rows = sqlx::query(
            "UPDATE step_runs
             SET status = 'running',
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE (run_id, step_id) IN (
                 SELECT run_id, step_id FROM step_runs
                 WHERE status = 'ready'
                 ORDER BY created_at, step_id
                 FOR UPDATE SKIP LOCKED
                 LIMIT $1
             )
             RETURNING run_id, step_id, status, needs, gate_kind, step_key,
                       check_lane",
        )
        .bind(limit as i64)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut claimed = Vec::with_capacity(rows.len());
        for r in rows {
            let run = RunId(r.get::<String, _>("run_id"));
            let step = StepId(r.get::<String, _>("step_id"));
            let status = step_status_from_str(r.get::<String, _>("status"))?;
            let needs = needs_from_value(r.get::<Value, _>("needs"))?;
            let gate_kind = r.get::<Option<String>, _>("gate_kind");
            let check_lane = r.get::<Option<String>, _>("check_lane");
            let key = r.get::<String, _>("step_key");
            let attempts = attempts_on(&mut *tx, &run, &step).await?;
            let step_run = StepRun {
                run,
                step,
                status,
                attempts,
                needs,
                gate_kind,
                check_lane,
                key: Some(key),
            };
            let launch = mint(&step_run)?;
            insert_attempt(&mut tx, &step_run.run, &step_run.step, &launch.attempt).await?;
            for event in &launch.events {
                insert_event(&mut *tx, event).await?;
            }
            for msg in &launch.outbox {
                insert_outbox(&mut *tx, msg).await?;
            }
            claimed.push(step_run);
        }
        tx.commit().await.map_err(db_err)?;
        Ok(claimed)
    }

    async fn create_step_run(
        &self,
        run: &RunId,
        step: &StepId,
        spec: Option<&StepSpec>,
        needs: &[StepId],
        at: Timestamp,
    ) -> Result<(), DbError> {
        let spec_json = spec
            .map(|s| serde_json::to_value(s).map_err(|e| DbError::Other(e.to_string())))
            .transpose()?;
        let needs_json = needs_to_value(needs);
        // Beside the spec, so the frequent reads of a Step do not unpack it.
        let check_lane = spec.and_then(|s| s.check_lane.as_deref());
        // The column's DEFAULT (`scarab_step_key()`, migration 0098) mints
        // the step's key. Two steps of one run drawing the same 60 bits fails
        // the unique index; the insert then runs again with a fresh draw.
        let mut tries = 0;
        loop {
            let inserted = sqlx::query(
                "INSERT INTO step_runs
                     (run_id, step_id, status, spec, needs, created_at, updated_at, check_lane)
                 VALUES ($1, $2, $3, $4, $5, $6, $6, $7)",
            )
            .bind(&run.0)
            .bind(&step.0)
            .bind(step_status_str(StepStatus::Pending))
            .bind(&spec_json)
            .bind(&needs_json)
            .bind(at.0)
            .bind(check_lane)
            .execute(self.pool())
            .await;
            match inserted {
                Ok(_) => return Ok(()),
                Err(sqlx::Error::Database(d))
                    if tries < STEP_KEY_TRIES && d.constraint() == Some(STEP_KEY_INDEX) =>
                {
                    tries += 1;
                }
                Err(e) => return Err(db_err(e)),
            }
        }
    }

    async fn step_key(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        let row = sqlx::query("SELECT step_key FROM step_runs WHERE run_id = $1 AND step_id = $2")
            .bind(&run.0)
            .bind(&step.0)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.map(|r| r.get::<String, _>("step_key")))
    }

    async fn step_by_key(&self, run: &RunId, key: &str) -> Result<Option<StepId>, DbError> {
        let row = sqlx::query("SELECT step_id FROM step_runs WHERE run_id = $1 AND step_key = $2")
            .bind(&run.0)
            .bind(key)
            .fetch_optional(self.pool())
            .await
            .map_err(db_err)?;
        Ok(row.map(|r| StepId(r.get::<String, _>("step_id"))))
    }

    async fn promote_step(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError> {
        // One fenced transaction: the CAS takes the step row's lock, the
        // signature lands only with the promotion, an early return rolls back.
        let mut tx = self.begin_fenced(leader).await?;
        if !holds_rearm_seq(&mut tx, run, rearm_seq).await? {
            return Err(DbError::Conflict);
        }
        let promoted = sqlx::query(
            "UPDATE step_runs
             SET status = 'ready', input_signature = $3,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2 AND status = 'pending'",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(signature)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if promoted == 0 {
            return Err(DbError::Conflict);
        }
        for event in events {
            insert_event(&mut *tx, event).await?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn skip_unchanged_step(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        signature: &str,
        events: &[EventKind],
    ) -> Result<(), DbError> {
        let mut tx = self.begin_fenced(leader).await?;
        if !holds_rearm_seq(&mut tx, run, rearm_seq).await? {
            return Err(DbError::Conflict);
        }
        let skipped = sqlx::query(
            "UPDATE step_runs
             SET status = 'succeeded',
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2 AND status = 'pending'
               AND input_signature = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(signature)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if skipped == 0 {
            return Err(DbError::Conflict);
        }
        for event in events {
            insert_event(&mut *tx, event).await?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn steps_of_run(&self, run: &RunId) -> Result<Vec<StepRun>, DbError> {
        Ok(self.steps_with_rearm_seq(run).await?.1)
    }

    async fn steps_with_rearm_seq(&self, run: &RunId) -> Result<(u64, Vec<StepRun>), DbError> {
        Ok(steps_with_attempts(self.pool(), std::slice::from_ref(run))
            .await?
            .remove(run)
            .unwrap_or_default())
    }

    async fn steps_of_runs(
        &self,
        runs: &[RunId],
    ) -> Result<std::collections::HashMap<RunId, Vec<StepRun>>, DbError> {
        if runs.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        Ok(steps_with_attempts(self.pool(), runs)
            .await?
            .into_iter()
            .map(|(run, (_, steps))| (run, steps))
            .collect())
    }

    async fn step_spec(&self, run: &RunId, step: &StepId) -> Result<Option<StepSpec>, DbError> {
        let row = sqlx::query(
            "SELECT s.spec, r.tenant_org, r.tenant_project
             FROM step_runs s JOIN runs r ON r.id = s.run_id
             WHERE s.run_id = $1 AND s.step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let Some(spec) = row.get::<Option<Value>, _>("spec") else {
            return Ok(None);
        };
        let mut spec: StepSpec =
            serde_json::from_value(spec).map_err(|e| DbError::Other(e.to_string()))?;
        spec.org = row.get("tenant_org");
        spec.project = row.get("tenant_project");
        Ok(Some(spec))
    }

    async fn record_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
    ) -> Result<(), DbError> {
        // Optimistic guard, like record_transition: the UPDATE fires only if the
        // step is still in `from`, so a stale/duplicate finalize is a Conflict.
        if !cas_step_status(self.pool(), run, step, from, to).await? {
            return Err(DbError::Conflict);
        }
        Ok(())
    }

    async fn commit_step_transition(
        &self,
        run: &RunId,
        step: &StepId,
        from: StepStatus,
        to: StepStatus,
        frontier: scarab_engine::AttemptFrontier<'_>,
        rearm_seq: Option<u64>,
        stamp: Option<(&AttemptId, &scarab_engine::AttemptStamp)>,
        events: &[EventKind],
        outbox: &[OutboxMessage],
    ) -> Result<(), DbError> {
        // ONE transaction (git-bug 586187a): the CAS takes the step row's
        // lock before any write, so a peer's competing CAS waits and then
        // sees the committed status (Conflict) — or, if we roll back, the
        // old one. An early return drops `tx`, which rolls everything back.
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        if let Some(seq) = rearm_seq {
            if !holds_rearm_seq(&mut tx, run, seq).await? {
                tx.rollback().await.map_err(db_err)?;
                return Err(DbError::Conflict);
            }
        }
        if !cas_step_status(&mut *tx, run, step, from, to).await? {
            tx.rollback().await.map_err(db_err)?;
            return Err(DbError::Conflict);
        }
        // The frontier (red team R2-E3), read only now that the CAS holds
        // the step row: `record_attempt` holds it `FOR SHARE` while it mints,
        // so an attempt minted concurrently is either visible to this
        // statement (READ COMMITTED: a fresh snapshot) or minted after this
        // commit, under the status it writes.
        if let scarab_engine::AttemptFrontier::Is(expected) = frontier {
            let latest = latest_attempt_on(&mut tx, run, step).await?;
            if latest.as_deref() != expected.map(|a| a.0.as_str()) {
                tx.rollback().await.map_err(db_err)?;
                return Err(DbError::Conflict);
            }
        }
        if let Some((attempt, stamp)) = stamp {
            apply_attempt_stamp(&mut tx, run, step, attempt, stamp).await?;
        }
        for event in events {
            insert_event(&mut *tx, event).await?;
        }
        for msg in outbox {
            insert_outbox(&mut *tx, msg).await?;
        }
        tx.commit().await.map_err(db_err)
    }

    async fn decide_skip_when(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        rearm_seq: u64,
        frontier: Option<&AttemptId>,
        to: StepStatus,
        events: &[EventKind],
    ) -> Result<bool, DbError> {
        let mut tx = self.begin_fenced(leader).await?;
        if !holds_rearm_seq(&mut tx, run, rearm_seq).await?
            || !lock_pending_step(&mut tx, run, step).await?
        {
            return Ok(false);
        }
        let latest = latest_attempt_on(&mut tx, run, step).await?;
        if latest.as_deref() != frontier.map(|a| a.0.as_str()) {
            return Ok(false);
        }
        if to != StepStatus::Pending
            && !cas_step_status(&mut *tx, run, step, StepStatus::Pending, to).await?
        {
            return Ok(false);
        }
        for event in events {
            insert_event(&mut *tx, event).await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    async fn record_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &Attempt,
    ) -> Result<(), DbError> {
        // Idempotent AND non-downgrading on the monotonic attempt id (the
        // fencing unit). `record_attempt` always mints a FRESH row
        // (failure=NULL, outcome='running') at launch/adoption; a re-drive
        // (crash re-adoption, idempotent re-launch) must therefore NEVER
        // overwrite evidence a later `set_attempt_failure`/`set_attempt_outcome`
        // already recorded on this id — a `DO UPDATE` would reset a real
        // Failed/Superseded/Cancelled verdict (and its failure classification)
        // back to running/NULL: silent evidence loss. The row already holds the
        // authoritative evidence and nothing in this INSERT legitimately
        // refreshes (the launch handle is a separate column, written by
        // `set_attempt_handle`), so keep the existing row untouched.
        //
        // The mint holds the step row `FOR SHARE` (see the port): a step
        // transition's frontier check either sees this attempt or commits
        // first, so the attempt is minted under the status it wrote.
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        sqlx::query("SELECT 1 FROM step_runs WHERE run_id = $1 AND step_id = $2 FOR SHARE")
            .bind(&run.0)
            .bind(&step.0)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        sqlx::query(
            "INSERT INTO attempts
                 (run_id, step_id, attempt_id, started_at, failure, failure_detail, outcome,
                  exit_code, allowed_failure)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             ON CONFLICT (run_id, step_id, attempt_id) DO NOTHING",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.id.0)
        .bind(attempt.started_at.0)
        .bind(attempt.failure.map(failure_str))
        .bind(attempt.failure_detail.as_deref())
        .bind(attempt.outcome.as_str())
        .bind(attempt.exit_code)
        .bind(attempt.allowed_failure)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)
    }

    async fn attempts_of_step(&self, run: &RunId, step: &StepId) -> Result<Vec<Attempt>, DbError> {
        self.attempts(run, step).await
    }

    async fn set_attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        handle: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE attempts SET handle = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(handle)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn attempt_handle(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<String>, DbError> {
        let row = sqlx::query(
            "SELECT handle FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("handle")))
    }

    async fn mark_attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        at: Timestamp,
    ) -> Result<Timestamp, DbError> {
        // Writes only while the column is NULL, so the poll of a Running
        // attempt that is already stamped writes no new row version.
        let row = sqlx::query(
            "WITH stamped AS (
                 UPDATE attempts SET execution_started_at = $4
                 WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3
                   AND execution_started_at IS NULL
                 RETURNING execution_started_at
             )
             SELECT execution_started_at FROM stamped
             UNION ALL
             SELECT execution_started_at FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3
               AND NOT EXISTS (SELECT 1 FROM stamped)",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(at.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row
            .and_then(|r| r.get::<Option<i64>, _>("execution_started_at"))
            .map(Timestamp)
            .unwrap_or(at))
    }

    async fn attempt_execution_started(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Timestamp>, DbError> {
        let row = sqlx::query(
            "SELECT execution_started_at FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row
            .and_then(|r| r.get::<Option<i64>, _>("execution_started_at"))
            .map(Timestamp))
    }

    async fn set_attempt_failure(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        failure: FailureKind,
        detail: Option<&str>,
        exit_code: Option<i32>,
    ) -> Result<(), DbError> {
        // Record the classification, the human-readable cause (4cf03d7) and the
        // `Failed` outcome together so the columns never diverge (ADR-0056
        // amendment). Defense in depth: never
        // downgrade a terminal-by-intent outcome — a rerun (`superseded`) or a
        // run cancel (`cancelled`) tore this attempt down on purpose, and the
        // self-inflicted `Lost` its dying Pod reports must not clobber that
        // verdict. Two `IS DISTINCT FROM` clauses (not `NOT IN`) keep NULL/other
        // outcomes writable — `outcome` is nullable and `NULL NOT IN (…)` is NULL,
        // which would wrongly refuse the legitimate write to a pre-outcome row.
        update_attempt_failure(
            self.pool(),
            run,
            step,
            attempt,
            AttemptFailure {
                kind: failure,
                detail,
                exit_code,
                allowed: false,
            },
        )
        .await
    }

    async fn set_attempt_outcome(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
    ) -> Result<(), DbError> {
        // Defense in depth (mirrors `set_attempt_failure`): a terminal-by-intent
        // outcome (`superseded` from a rerun, `cancelled` from a run cancel) is
        // never overwritten — the intentional teardown verdict wins over any later
        // observation. Setting `Superseded`/`Cancelled` itself is still fine (the
        // row is `running` at that point). `IS DISTINCT FROM` (not `NOT IN`) keeps
        // the nullable pre-outcome rows writable.
        update_attempt_outcome(self.pool(), run, step, attempt, outcome).await
    }

    async fn close_running_attempt(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        outcome: AttemptOutcome,
        event: Option<&EventKind>,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        let closed = sqlx::query(&format!(
            "UPDATE attempts SET outcome = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND {ATTEMPT_IS_RUNNING}"
        ))
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(outcome.as_str())
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if closed == 0 {
            return Ok(false);
        }
        if let Some(e) = event {
            insert_event(&mut *tx, e).await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }
}

/// The steps of `runs`, each run's by id, each step's Attempts oldest first,
/// and each run's intervention count. One statement, so a step's status, its
/// latest Attempt's allowed-failure mark and the count come from the same
/// snapshot: two reads could pair a `failed` status with an Attempt minted
/// after it, or a status with a Rerun that came after it.
async fn steps_with_attempts(
    pool: &PgPool,
    runs: &[RunId],
) -> Result<std::collections::HashMap<RunId, (u64, Vec<StepRun>)>, DbError> {
    let ids: Vec<&str> = runs.iter().map(|r| r.0.as_str()).collect();
    let rows = sqlx::query(concat!(
        "SELECT s.run_id, s.step_id, s.status, s.needs, s.gate_kind, s.step_key,
                s.check_lane, r.rearm_seq,
                l.attempt_id, l.started_at, l.failure, l.failure_detail, l.outcome,
                l.exit_code, l.allowed_failure
         FROM step_runs s
         JOIN runs r ON r.id = s.run_id
         LEFT JOIN attempts l ON l.run_id = s.run_id AND l.step_id = s.step_id
         WHERE s.run_id = ANY($1)
         ORDER BY s.run_id, s.step_id, ",
        attempts_latest_first!()
    ))
    .bind(&ids)
    .fetch_all(pool)
    .await
    .map_err(db_err)?;
    let mut out: std::collections::HashMap<RunId, (u64, Vec<StepRun>)> =
        std::collections::HashMap::new();
    for r in &rows {
        let run = RunId(r.get::<String, _>("run_id"));
        let step = StepId(r.get::<String, _>("step_id"));
        let (_, steps) = out
            .entry(run.clone())
            .or_insert_with(|| (r.get::<i64, _>("rearm_seq") as u64, Vec::new()));
        // A step's rows are adjacent: the first one starts it.
        if steps.last().is_none_or(|s| s.step != step) {
            steps.push(StepRun {
                run,
                step,
                status: step_status_from_str(r.get::<String, _>("status"))?,
                attempts: Vec::new(),
                needs: needs_from_value(r.get::<Value, _>("needs"))?,
                gate_kind: r.get::<Option<String>, _>("gate_kind"),
                check_lane: r.get::<Option<String>, _>("check_lane"),
                key: Some(r.get::<String, _>("step_key")),
            });
        }
        // A step with no Attempt has one row, with no attempt columns.
        if r.get::<Option<String>, _>("attempt_id").is_some() {
            if let Some(s) = steps.last_mut() {
                s.attempts.push(attempt_from_row(r)?);
            }
        }
    }
    for s in out.values_mut().flat_map(|(_, steps)| steps) {
        s.attempts.reverse();
    }
    Ok(out)
}
