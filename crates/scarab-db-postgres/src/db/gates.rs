//! `impl GateStore for PostgresDb`: gate steps, their releasers and their
//! waits.

use scarab_engine::stores::GateStore;

use crate::*;

#[async_trait]
impl GateStore for PostgresDb {
    async fn set_step_gate(
        &self,
        run: &RunId,
        step: &StepId,
        kind: &str,
        timer_seconds: Option<i64>,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE step_runs SET gate_kind = $3, gate_timer_seconds = $4,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(kind)
        .bind(timer_seconds)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn gate_timer_seconds(&self, run: &RunId, step: &StepId) -> Result<Option<i64>, DbError> {
        let row = sqlx::query(
            "SELECT gate_timer_seconds FROM step_runs WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<i64>, _>("gate_timer_seconds")))
    }

    async fn set_gate_releaser(
        &self,
        run: &RunId,
        step: &StepId,
        releaser: &str,
    ) -> Result<(), DbError> {
        sqlx::query(
            "UPDATE step_runs SET gate_releaser = $3,
                 updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(releaser)
        .execute(self.pool())
        .await
        .map_err(db_err)?;
        Ok(())
    }

    async fn gate_releaser(&self, run: &RunId, step: &StepId) -> Result<Option<String>, DbError> {
        let row =
            sqlx::query("SELECT gate_releaser FROM step_runs WHERE run_id = $1 AND step_id = $2")
                .bind(&run.0)
                .bind(&step.0)
                .fetch_optional(self.pool())
                .await
                .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<String>, _>("gate_releaser")))
    }

    async fn set_gate_wait_inputs(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        inputs: &Value,
    ) -> Result<bool, DbError> {
        let mut tx = self.begin_fenced(leader).await?;
        let stored = sqlx::query(&format!(
            "UPDATE attempts SET gate_inputs = $4
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3
               AND gate_inputs IS NULL AND {ATTEMPT_IS_RUNNING}"
        ))
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(inputs)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        tx.commit().await.map_err(db_err)?;
        Ok(stored == 1)
    }

    async fn gate_wait_inputs(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<Value>, DbError> {
        let row = sqlx::query(
            "SELECT gate_inputs FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| r.get::<Option<Value>, _>("gate_inputs")))
    }

    async fn set_gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        note: &str,
        at: Timestamp,
    ) -> Result<bool, DbError> {
        let stored = sqlx::query(&format!(
            "UPDATE attempts SET gate_note = $4, gate_note_at = $5
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3
               AND {ATTEMPT_IS_RUNNING}"
        ))
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .bind(note)
        .bind(at.0)
        .execute(self.pool())
        .await
        .map_err(db_err)?
        .rows_affected();
        Ok(stored == 1)
    }

    async fn gate_wait_note(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
    ) -> Result<Option<(String, Timestamp)>, DbError> {
        let row = sqlx::query(
            "SELECT gate_note, gate_note_at FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(self.pool())
        .await
        .map_err(db_err)?;
        Ok(row.and_then(|r| {
            let note = r.get::<Option<String>, _>("gate_note")?;
            let at = r.get::<Option<i64>, _>("gate_note_at")?;
            Some((note, Timestamp(at)))
        }))
    }

    async fn append_on_open_wait(
        &self,
        run: &RunId,
        step: &StepId,
        attempt: &AttemptId,
        event: &EventKind,
    ) -> Result<bool, DbError> {
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        // The step row first, as every gate-wait write takes it, then the
        // wait's own row: a re-arm that closes the wait waits for this
        // transaction, so its boundary lands after the event.
        if !lock_pending_step(&mut tx, run, step).await? {
            return Ok(false);
        }
        let open = sqlx::query(&format!(
            "SELECT 1 FROM attempts
             WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3 AND {ATTEMPT_IS_RUNNING}
             FOR UPDATE"
        ))
        .bind(&run.0)
        .bind(&step.0)
        .bind(&attempt.0)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?
        .is_some();
        if !open {
            return Ok(false);
        }
        insert_event(&mut *tx, event).await?;
        tx.commit().await.map_err(db_err)?;
        Ok(true)
    }

    async fn pending_plugin_gates(
        &self,
        org: &str,
        releaser: &str,
        after: Option<&scarab_engine::PendingGateKey>,
        limit: u32,
    ) -> Result<Vec<scarab_engine::PendingGateWait>, DbError> {
        // The open wait is the step's last Attempt while it is running; a
        // gate keeps one open wait at a time, so `running` + inputs stored
        // is that wait.
        let (a_run, a_step, a_attempt) = match after {
            Some(k) => (k.run.as_str(), k.step.as_str(), k.attempt.as_str()),
            None => ("", "", ""),
        };
        let rows = sqlx::query(&format!(
            "SELECT a.run_id, a.step_id, a.attempt_id, a.started_at, a.gate_inputs
             FROM step_runs s
             JOIN runs r ON r.id = s.run_id
             JOIN attempts a ON a.run_id = s.run_id AND a.step_id = s.step_id
             WHERE r.tenant_org = $1
               AND s.gate_releaser = $2
               AND s.gate_kind = 'plugin'
               AND s.status = 'pending'
               AND a.gate_inputs IS NOT NULL
               AND {running}
               AND (a.run_id, a.step_id, a.attempt_id) > ($3, $4, $5)
             ORDER BY a.run_id, a.step_id, a.attempt_id
             LIMIT $6",
            running = ATTEMPT_IS_RUNNING
                .replace("outcome", "a.outcome")
                .replace("failure", "a.failure"),
        ))
        .bind(org)
        .bind(releaser)
        .bind(a_run)
        .bind(a_step)
        .bind(a_attempt)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| scarab_engine::PendingGateWait {
                run: RunId(r.get("run_id")),
                step: StepId(r.get("step_id")),
                attempt: AttemptId(r.get("attempt_id")),
                started_at: Timestamp(r.get::<i64, _>("started_at")),
                inputs: r.get::<Value, _>("gate_inputs"),
            })
            .collect())
    }

    async fn open_gate_waits(
        &self,
        tenants: &scarab_engine::TenantScope,
        after: Option<&scarab_engine::GateWaitCursor>,
        limit: u32,
    ) -> Result<Vec<scarab_engine::GateWait>, DbError> {
        // `step_runs_pending_gate_idx` holds exactly the pending `manual`
        // gate steps (its predicate is the first two conditions, written as
        // it is so the planner uses it), so the scan is of those, never of
        // every step row.
        let (every, orgs, p_orgs, p_names) = tenants.as_arrays();
        let (a_at, a_run, a_step, a_attempt) = match after {
            Some(c) => (
                Some(c.started_at.0),
                c.run.as_str(),
                c.step.as_str(),
                c.attempt.as_str(),
            ),
            None => (None, "", "", ""),
        };
        let rows = sqlx::query(&format!(
            "SELECT s.run_id, s.step_id, s.step_key, s.gate_kind, s.gate_releaser,
                    a.attempt_id, a.started_at, {label}
             FROM step_runs s
             JOIN runs r ON r.id = s.run_id
             JOIN attempts a ON a.run_id = s.run_id AND a.step_id = s.step_id
             WHERE s.status = 'pending'
               AND s.gate_kind = 'manual'
               AND r.status IN ('running', 'suspended')
               AND r.tenant_org IS NOT NULL AND r.tenant_project IS NOT NULL
               AND {tenants}
               AND {running}
               AND ($5::bigint IS NULL OR a.started_at < $5
                    OR (a.started_at = $5 AND (s.run_id, s.step_id, a.attempt_id) > ($6, $7, $8)))
             ORDER BY a.started_at DESC, s.run_id, s.step_id, a.attempt_id
             LIMIT $9",
            label = GATE_RUN_LABEL_COLUMNS,
            tenants = TENANT_SCOPE_CONDITION,
            running = ATTEMPT_IS_RUNNING
                .replace("outcome", "a.outcome")
                .replace("failure", "a.failure"),
        ))
        .bind(every)
        .bind(orgs)
        .bind(p_orgs)
        .bind(p_names)
        .bind(a_at)
        .bind(a_run)
        .bind(a_step)
        .bind(a_attempt)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(|r| scarab_engine::GateWait {
                run: RunId(r.get("run_id")),
                step: StepId(r.get("step_id")),
                key: r.get("step_key"),
                gate_kind: r.get("gate_kind"),
                releaser: r.get("gate_releaser"),
                attempt: AttemptId(r.get("attempt_id")),
                started_at: Timestamp(r.get::<i64, _>("started_at")),
                label: gate_run_label(&r),
            })
            .collect())
    }

    async fn gate_wait_approvers(
        &self,
        run: &RunId,
        step: &StepId,
    ) -> Result<Vec<String>, DbError> {
        // The events `gate_approvers` reads: the step's approvals and the
        // events that may re-arm it. The (run_id, seq) index walks the
        // Run's journal; only these rows leave the database.
        let rows = sqlx::query(
            "SELECT version, at, payload FROM events
             WHERE run_id = $1
               AND (payload->'GateApproved'->>'step' = $2
                    OR payload->'StepTransitioned'->>'step' = $2
                    OR payload->'AttemptSuperseded'->>'step' = $2
                    OR payload->'RunRerunRequested'->'invalidated' ? $2)
             ORDER BY seq",
        )
        .bind(&run.0)
        .bind(&step.0)
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        let events = rows
            .into_iter()
            .map(|r| {
                let kind: EventPayload = serde_json::from_value(r.get::<Value, _>("payload"))
                    .map_err(|e| DbError::Other(e.to_string()))?;
                Ok(EventKind {
                    version: r.get::<i32, _>("version") as u32,
                    run: run.clone(),
                    kind,
                    at: Timestamp(r.get::<i64, _>("at")),
                })
            })
            .collect::<Result<Vec<_>, DbError>>()?;
        Ok(scarab_engine::gate_approvers(&events, step))
    }

    async fn gate_failures_since(
        &self,
        tenants: &scarab_engine::TenantScope,
        since: Timestamp,
        limit: u32,
    ) -> Result<Vec<scarab_engine::GateFailure>, DbError> {
        let (every, orgs, p_orgs, p_names) = tenants.as_arrays();
        // The first two conditions are the predicate of
        // `events_gate_failed_idx`, written as it is so the planner uses it.
        // An expiry's verdict is journalled with a `GateExpired` for its step
        // at the same `at`, earlier in the Run's log (`gate_resolution_events`).
        let rows = sqlx::query(&format!(
            "SELECT e.run_id, e.at, e.payload, s.step_key, s.gate_kind, {label},
                    EXISTS (
                      SELECT 1 FROM events x
                      WHERE x.run_id = e.run_id AND x.seq < e.seq AND x.at = e.at
                        AND x.payload->'GateExpired'->>'step'
                            = e.payload->'GateResolved'->>'step'
                    ) AS expired
             FROM events e
             JOIN runs r ON r.id = e.run_id
             LEFT JOIN step_runs s
               ON s.run_id = e.run_id AND s.step_id = e.payload->'GateResolved'->>'step'
             WHERE e.payload ? 'GateResolved'
               AND e.payload->'GateResolved'->>'passed' = 'false'
               AND r.tenant_org IS NOT NULL AND r.tenant_project IS NOT NULL
               AND {tenants}
               AND e.at >= $5
             ORDER BY e.at DESC, e.run_id,
                      e.payload->'GateResolved'->>'step',
                      e.payload->'GateResolved'->>'attempt'
             LIMIT $6",
            label = GATE_RUN_LABEL_COLUMNS,
            tenants = TENANT_SCOPE_CONDITION,
        ))
        .bind(every)
        .bind(orgs)
        .bind(p_orgs)
        .bind(p_names)
        .bind(since.0)
        .bind(i64::from(limit))
        .fetch_all(self.pool())
        .await
        .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for r in rows {
            let payload: EventPayload = serde_json::from_value(r.get::<Value, _>("payload"))
                .map_err(|e| DbError::Other(e.to_string()))?;
            let EventPayload::GateResolved {
                step,
                attempt,
                reason,
                by,
                via,
                ..
            } = payload
            else {
                continue;
            };
            out.push(scarab_engine::GateFailure {
                run: RunId(r.get("run_id")),
                step,
                key: r.get("step_key"),
                gate_kind: r.get("gate_kind"),
                attempt,
                at: Timestamp(r.get::<i64, _>("at")),
                reason,
                by,
                via,
                expired: r.get("expired"),
                label: gate_run_label(&r),
            });
        }
        Ok(out)
    }

    async fn open_gate_wait(
        &self,
        leader: &LeaderTerm,
        run: &RunId,
        step: &StepId,
        started_at: Timestamp,
        at: Timestamp,
    ) -> Result<Option<Attempt>, DbError> {
        // One transaction with the step row locked: a concurrent resolve or
        // cancel of this gate waits for the mint, or the mint sees its result.
        // An early return drops `tx`, which rolls it back.
        let mut tx = self.begin_fenced(leader).await?;
        if !lock_pending_step(&mut tx, run, step).await? {
            return Ok(None);
        }
        let attempts = attempts_on(&mut *tx, run, step).await?;
        if let Some(open) = attempts
            .last()
            .filter(|a| a.outcome == AttemptOutcome::Running)
            .cloned()
        {
            tx.commit().await.map_err(db_err)?;
            return Ok(Some(open));
        }
        let attempt = Attempt {
            id: AttemptId(format!("a{}", next_attempt_number(&attempts))),
            started_at: Timestamp(started_at.0.min(at.0)),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        };
        insert_attempt(&mut tx, run, step, &attempt).await?;
        insert_event(
            &mut *tx,
            &EventKind {
                version: scarab_engine::EVENT_VERSION,
                run: run.clone(),
                kind: EventPayload::AttemptStarted {
                    step: step.clone(),
                    attempt: attempt.id.clone(),
                },
                at,
            },
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(attempt))
    }

    async fn resolve_gate_wait(
        &self,
        run: &RunId,
        step: &StepId,
        res: &scarab_engine::GateResolution,
    ) -> Result<Option<AttemptId>, DbError> {
        // All of it or none of it: the Attempt closed, the step CAS and the
        // journal commit together. Every early return rolls back.
        let mut tx = self.pool().begin().await.map_err(db_err)?;
        if !lock_pending_step(&mut tx, run, step).await? {
            return Ok(None);
        }
        let (failure, outcome, to) = if res.passed {
            (None, AttemptOutcome::Succeeded, StepStatus::Succeeded)
        } else {
            (
                Some(FailureKind::Gate),
                AttemptOutcome::Failed,
                StepStatus::Failed,
            )
        };
        let detail = res.attempt_detail();
        let open = match &res.fence {
            Some(f) => Some(f.clone()),
            None => attempts_on(&mut *tx, run, step)
                .await?
                .last()
                .filter(|a| a.outcome == AttemptOutcome::Running)
                .map(|a| a.id.clone()),
        };
        let (attempt, minted) = match open {
            // The fenced (or open) wait closes only while it is still running:
            // a wait superseded or cancelled since the caller's snapshot takes
            // no verdict.
            Some(a) => {
                let closed =
                    close_attempt_on(&mut tx, run, step, &a, outcome, failure, detail.as_deref())
                        .await?;
                if !closed {
                    return Ok(None);
                }
                (a, false)
            }
            // Unfenced, no open wait (a pre-upgrade suspended run): mint the
            // Attempt already closed.
            None => {
                let attempts = attempts_on(&mut *tx, run, step).await?;
                let minted = Attempt {
                    id: AttemptId(format!("a{}", next_attempt_number(&attempts))),
                    started_at: Timestamp(res.legacy_started_at.0.min(res.at.0)),
                    failure,
                    failure_detail: detail.clone(),
                    outcome,
                    exit_code: None,
                    allowed_failure: false,
                };
                insert_attempt(&mut tx, run, step, &minted).await?;
                (minted.id, true)
            }
        };
        let moved = sqlx::query(
            "UPDATE step_runs
             SET status = $4, updated_at = (extract(epoch from now()) * 1000)::bigint
             WHERE run_id = $1 AND step_id = $2 AND status = $3",
        )
        .bind(&run.0)
        .bind(&step.0)
        .bind(step_status_str(StepStatus::Pending))
        .bind(step_status_str(to))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?
        .rows_affected();
        if moved == 0 {
            return Ok(None);
        }
        // A release's outputs (ADR-0076 §7) are the gate's results, written
        // with the verdict so a dependent never runs without them.
        if let (true, Some(outputs)) = (res.passed, &res.outputs) {
            let json = serde_json::to_value(outputs).map_err(|e| DbError::Other(e.to_string()))?;
            sqlx::query(
                "UPDATE step_runs SET results = $3, evidence_attempt = $4
                 WHERE run_id = $1 AND step_id = $2",
            )
            .bind(&run.0)
            .bind(&step.0)
            .bind(&json)
            .bind(&attempt.0)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            sqlx::query(
                "UPDATE attempts SET results = $4
                 WHERE run_id = $1 AND step_id = $2 AND attempt_id = $3",
            )
            .bind(&run.0)
            .bind(&step.0)
            .bind(&attempt.0)
            .bind(&json)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }
        for kind in scarab_engine::gate_resolution_events(step, &attempt, minted, res) {
            insert_event(
                &mut *tx,
                &EventKind {
                    version: scarab_engine::EVENT_VERSION,
                    run: run.clone(),
                    kind,
                    at: res.at,
                },
            )
            .await?;
        }
        tx.commit().await.map_err(db_err)?;
        Ok(Some(attempt))
    }
}

/// The `runs r` columns a [`scarab_engine::GateRunLabel`] is read from.
const GATE_RUN_LABEL_COLUMNS: &str = "r.tenant_org, r.tenant_project, r.run_number, r.pipeline, \
     r.trigger_title, r.origin_actor, r.deploy_environment";

/// The [`GATE_RUN_LABEL_COLUMNS`] of a row of a tenanted Run.
fn gate_run_label(r: &sqlx::postgres::PgRow) -> scarab_engine::GateRunLabel {
    scarab_engine::GateRunLabel {
        org: r.get("tenant_org"),
        project: r.get("tenant_project"),
        run_number: r.get("run_number"),
        pipeline: r.get("pipeline"),
        title: r.get("trigger_title"),
        actor: r.get("origin_actor"),
        environment: r.get("deploy_environment"),
    }
}
