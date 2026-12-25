//! Multi-replica log tailing (ADR-0051), hermetic with two simulated
//! replicas: the claim-to-tail lease lets exactly ONE replica ingest a step's
//! log (no duplicate chunks with 2 tailers), and the live SSE path serves
//! from the durable index — so the replica that did NOT tail still streams
//! the log live.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::stores::*;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, ExecError, Executor, LogChunks, RunId, StepId, StepRun,
    StepStatus, Timestamp,
};
use scarab_server::log_tail::LogTailer;
use scarab_server::LogService;
use scarab_testkit::{InMemoryDb, InMemoryObjectStore};

/// An executor whose log stream yields two fixed chunks, counting how many
/// streams were ever opened (the duplicate-ingestion detector).
#[derive(Default)]
struct TwoChunkExec {
    opened: AtomicU32,
}

struct TwoChunks {
    left: Mutex<Vec<Vec<u8>>>,
}

#[async_trait]
impl LogChunks for TwoChunks {
    async fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, ExecError> {
        Ok(self.left.lock().unwrap().pop())
    }
}

#[async_trait]
impl Executor for TwoChunkExec {
    async fn results_delivery_failure(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        Ok(None)
    }

    async fn gate_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    async fn plugin_wait_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    async fn check_condition(
        &self,

        _gate: &scarab_engine::StepRun,

        _condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        Ok(Default::default())
    }

    async fn infra_condition(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        Ok(None)
    }

    async fn delete_unit_secrets(&self, _handle: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }

    async fn refresh_identity_tokens(
        &self,
        _step: &scarab_engine::StepRun,
        _spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        Ok(scarab_engine::IdentityRefresh::Gone)
    }

    async fn log_source_state(
        &self,
        _src: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, ExecError> {
        Ok(scarab_engine::LogSourceState::Gone)
    }

    async fn workspace_provisioning(
        &self,
        _handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        // No fan-in sensor here; the method is REQUIRED (not defaulted) so
        // this "none" is a visible decision, not a decorator-shaped evidence
        // drop (56220d7).
        Ok(None)
    }

    async fn launch(
        &self,
        _s: &StepRun,
        _spec: &scarab_engine::StepSpec,
    ) -> Result<ExecHandle, ExecError> {
        Ok(ExecHandle("h".into()))
    }
    async fn poll(&self, _h: &ExecHandle) -> Result<ExecState, ExecError> {
        Ok(ExecState::Running)
    }
    async fn cancel(&self, _h: &ExecHandle) -> Result<(), ExecError> {
        Ok(())
    }
    fn unit_handle(
        &self,
        _step: &scarab_engine::StepRun,
    ) -> Option<scarab_engine::ports::ExecHandle> {
        None // nothing is created behind this stub's launches
    }

    async fn torn_down(&self, _h: &ExecHandle) -> Result<bool, ExecError> {
        Ok(true) // nothing runs behind this stub's handles
    }
    // ADR-0064 s2: required (never defaulted) so the compiler makes every impl —
    // wrappers included — decide; this stub snapshots nothing, so no stamp.
    async fn log_stream(
        &self,
        _s: &StepRun,
        _from: scarab_engine::LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.opened.fetch_add(1, Ordering::SeqCst);
        Ok(Some(Box::new(TwoChunks {
            left: Mutex::new(vec![b"line-2\n".to_vec(), b"line-1\n".to_vec()]),
        })))
    }
}

fn running_step() -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId("r1".into()),
        step: StepId("s1".into()),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}

#[tokio::test]
async fn two_replicas_tail_a_step_exactly_once() {
    // ONE durable world (db + store), TWO replica-local tailers.
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let store = Arc::new(InMemoryObjectStore::new());
    let exec = Arc::new(TwoChunkExec::default());

    // Both replicas seal and open the ledger with the same keys.
    let sealer: Arc<dyn scarab_secrets::Sealer> =
        Arc::new(scarab_secrets_postgres::KeySealer::ephemeral());
    let logs_a = Arc::new(LogService::new(store.clone(), db.clone()).with_sealer(sealer.clone()));
    let logs_b = Arc::new(LogService::new(store.clone(), db.clone()).with_sealer(sealer));
    // The launch gave the unit a ledger (no values).
    logs_a
        .record_launch_values(
            &scarab_engine::LogStreamId::new(
                &RunId("r1".into()),
                &StepId("s1".into()),
                &AttemptId("a1".into()),
            ),
            None,
            Vec::new(),
            Timestamp(0),
        )
        .await
        .unwrap();
    let tailer_a = LogTailer::new(exec.clone(), logs_a, db.clone()).with_owner("replica-a");
    let tailer_b = LogTailer::new(exec.clone(), logs_b, db.clone()).with_owner("replica-b");

    // Both replicas' driver ticks see the same running step.
    let step = running_step();
    tailer_a.ensure(&step);
    tailer_b.ensure(&step);

    // Let both claim attempts + drains settle.
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    // Exactly one stream was opened, and the durable index holds the two
    // reads exactly once — no duplicate ingestion. The tail stores what it
    // read as one chunk.
    assert_eq!(
        exec.opened.load(Ordering::SeqCst),
        1,
        "one tailer won the lease"
    );
    let chunks = db
        .log_chunks(
            &RunId("r1".into()),
            &StepId("s1".into()),
            &AttemptId("a1".into()),
        )
        .await
        .unwrap();
    assert_eq!(chunks.len(), 1, "one batch, ingested once: {chunks:?}");
    assert_eq!(chunks[0].len, b"line-1\nline-2\n".len() as u64);
}

#[tokio::test]
async fn sse_live_tail_is_replica_agnostic() {
    use axum::body::Body;
    use axum::http::Request;
    use futures::StreamExt;
    use scarab_server::{router, AppState};
    use scarab_testkit::FakeClock;
    use tower::ServiceExt;

    // Replica A ingests; replica B serves the SSE. They share ONLY the
    // durable world (db + object store) — no in-process broadcast crosses.
    let db: Arc<InMemoryDb> = Arc::new(InMemoryDb::new());
    let store = Arc::new(InMemoryObjectStore::new());
    let logs_a = Arc::new(LogService::new(store.clone(), db.clone()));
    let logs_b = Arc::new(LogService::new(store.clone(), db.clone()));

    // A running run with one launched step.
    let run = RunId("r-sse".into());
    db.seed_run(&run, scarab_engine::RunStatus::Running);
    db.seed_ready(vec![running_step_with_run("r-sse")]);

    // Replica A commits a chunk BEFORE the SSE request (the replay part)…
    logs_a
        .append(
            &run,
            &StepId("s1".into()),
            &AttemptId("a1".into()),
            b"early\n",
        )
        .await
        .unwrap();

    let app = router(AppState::new(
        db.clone(),
        Arc::new(FakeClock::new(1_000)),
        logs_b, // replica B's OWN LogService — it never saw A's broadcast
    ));
    let resp = app
        .oneshot(
            Request::builder()
                .uri("/v1/runs/r-sse/logs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), axum::http::StatusCode::OK);
    let mut body = resp.into_body().into_data_stream();
    let body = &mut body;

    // …and another chunk AFTER the stream is up (the live part).
    logs_a
        .append(
            &run,
            &StepId("s1".into()),
            &AttemptId("a1".into()),
            b"late\n",
        )
        .await
        .unwrap();

    // Drain frames until both chunks were seen (bounded).
    let mut seen = String::new();
    for _ in 0..20 {
        let frame = tokio::time::timeout(std::time::Duration::from_secs(2), body.next()).await;
        let Ok(Some(Ok(bytes))) = frame else { break };
        seen.push_str(&String::from_utf8_lossy(bytes.as_ref()));
        if seen.contains("early") && seen.contains("late") {
            break;
        }
    }
    assert!(seen.contains("early"), "replayed chunk served: {seen}");
    assert!(
        seen.contains("late"),
        "LIVE chunk served by the non-tailing replica (durable index): {seen}"
    );
}

fn running_step_with_run(run: &str) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId(run.into()),
        step: StepId("s1".into()),
        status: StepStatus::Running,
        attempts: vec![Attempt {
            id: AttemptId("a1".into()),
            started_at: Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        needs: vec![],
        gate_kind: None,
    }
}
