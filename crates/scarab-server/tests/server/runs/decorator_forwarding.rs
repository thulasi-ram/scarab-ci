//! Regression: the executor decorators must FORWARD the ADR-0058 shared-service
//! methods to their inner executor. Without an explicit forward they inherit the
//! trait's DEFAULT `launch_service`, which REJECTS shared services — so a
//! secrets-wired deployment would refuse every service even on the k8s backend
//! (fixed in 82f5840). The Slice-4 tests missed this by wrapping a bare
//! `FakeExecutor` and never exercising the decorator.
//!
//! Same hazard, evidence flavour (ADR-0061 s8): the decorators must forward
//! `output_identity`, or every real (secrets-wired) deployment silently
//! records NULL evidence. "The
//! decorators" is PLURAL and this file honours that: production nests
//! `clone(secret(k8s))` (main.rs), so `ForgeCredentialExecutor` — the
//! OUTERMOST layer, with its own forwards in clone_executor.rs — is driven
//! here in that exact nesting, not just the secret layer alone.

use std::sync::Arc;

use scarab_engine::ports::Executor;
use scarab_engine::RunId;
use scarab_server::forge_token::ForgeCredentialExecutor;
use scarab_server::{LogService, SecretInjectingExecutor};
use scarab_testkit::{FakeExecutor, FakeForge, FakeSecrets, InMemoryDb, InMemoryObjectStore};

#[tokio::test]
async fn secret_injecting_executor_forwards_launch_service_to_inner() {
    let inner = Arc::new(FakeExecutor::new());
    let db = Arc::new(InMemoryDb::new());
    let secrets = Arc::new(FakeSecrets::new());
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));

    let decorator = SecretInjectingExecutor::new(inner.clone(), db, secrets, logs);

    let run = RunId("run-1".into());
    let spec = scarab_pipeline::ServiceSpec {
        image: "postgres:16".into(),
        ..Default::default()
    };

    // Must NOT return the default-impl reject error — it must forward.
    let handle = decorator
        .launch_service(&run, 0, "db", &spec)
        .await
        .expect("launch_service must forward to inner, not hit the reject default");

    // And the inner FakeExecutor must have actually recorded the launch.
    assert_eq!(
        inner.launched_services(),
        vec![handle.0],
        "inner executor should have recorded exactly the launched service handle",
    );
}

/// The decorator must FORWARD `output_identity` to the executor it wraps. It
/// really was swallowed once: the defaulted trait method shadowed the inner
/// impl, so a secrets-wired deployment recorded no identity, restart compared
/// roots, and skip-if-unchanged could never fire (the 945b1f4 failure shape,
/// reintroduced by the wrapper). (`output_durability` was the trio's third
/// member until ADR-0067 part 4 made durability a property of the drain
/// itself and retired the stamp.)
/// Mutation killed: reverting the forward to an `Ok(None)` body — the
/// wrapper then answers `None` while the inner demonstrably answers `Some`.
#[tokio::test]
async fn secret_injecting_executor_forwards_output_identity() {
    let inner = Arc::new(FakeExecutor::new());
    let db = Arc::new(InMemoryDb::new());
    let secrets = Arc::new(FakeSecrets::new());
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));

    inner.set_output("s1", "root-hash");
    inner.set_output_identity("s1", "identity-hash");
    let decorator = SecretInjectingExecutor::new(inner.clone(), db, secrets, logs);

    // The FakeExecutor's fence-derived handle shape: fake://{run}/{step}/{attempt}.
    let handle = scarab_engine::ports::ExecHandle("fake://r1/s1/a1".into());
    assert_eq!(
        decorator.output_identity(&handle).await.unwrap().as_deref(),
        Some("identity-hash"),
        "the content identity (ADR-0061 s8) must pass through the decorator"
    );
    // And the address itself, completing the evidence pair.
    assert_eq!(
        decorator.output(&handle).await.unwrap().as_deref(),
        Some("root-hash")
    );
}

/// The FULL production nesting (main.rs:535/550 — `clone(secret(k8s))`):
/// `ForgeCredentialExecutor` is the OUTERMOST decorator, with its own
/// `output_identity` override (clone_executor.rs) that the defaulted trait
/// method would silently shadow if it were deleted. The secret-layer test
/// above proves nothing about the layer production calls FIRST, so this
/// drives the evidence through both layers.
/// Mutations killed: delete the override in clone_executor.rs (it falls to
/// the defaulted method) or hardcode it to `Ok(None)` — the stack then
/// answers `None` while the inner stub demonstrably answers `Some`.
#[tokio::test]
async fn the_production_decorator_stack_forwards_identity() {
    let inner = Arc::new(FakeExecutor::new());
    let db = Arc::new(InMemoryDb::new());
    let secrets = Arc::new(FakeSecrets::new());
    let store = Arc::new(InMemoryObjectStore::new());
    let logs = Arc::new(LogService::new(store, db.clone()));

    inner.set_output("s1", "root-hash");
    inner.set_output_identity("s1", "identity-hash");

    let secret_layer: Arc<dyn Executor> = Arc::new(SecretInjectingExecutor::new(
        inner.clone(),
        db,
        secrets,
        logs.clone(),
    ));
    let stack = ForgeCredentialExecutor::new(secret_layer, Arc::new(FakeForge::new()), logs);

    let handle = scarab_engine::ports::ExecHandle("fake://r1/s1/a1".into());
    assert_eq!(
        stack.output_identity(&handle).await.unwrap().as_deref(),
        Some("identity-hash"),
        "the content identity (ADR-0061 s8) must survive BOTH decorator layers"
    );
    // And the address itself, completing the evidence pair through the stack.
    assert_eq!(
        stack.output(&handle).await.unwrap().as_deref(),
        Some("root-hash")
    );
}

/// Every layer of the production stack forwards `log_source_state` (2.4 of
/// the log design): a layer that answered on its own would tell every tail
/// the container ended, or never did, and the log store would close or
/// re-read streams on a wrong answer. Kills: a decorator answering its own.
#[tokio::test]
async fn the_production_stack_forwards_log_source_state() {
    use scarab_engine::{LogSourceRef, LogSourceState, StepId, StepRun, StepStatus, Timestamp};
    let inner = Arc::new(FakeExecutor::new());
    let want = LogSourceState::Ended {
        finished_at: Timestamp(42),
        container_id: Some("c7".into()),
    };
    inner.set_log_source_state(want.clone());
    let db = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let secret_logs = logs.clone();
    let stack = scarab_server::build_executor_stack(
        inner,
        logs,
        Arc::new(scarab_testkit::FakeClock::new(0)),
        move |ledger| {
            SecretInjectingExecutor::new(ledger, db, Arc::new(FakeSecrets::new()), secret_logs)
        },
        |with_secrets, ledger_logs| {
            ForgeCredentialExecutor::new(with_secrets, Arc::new(FakeForge::new()), ledger_logs)
        },
    );
    let step = StepRun {
        key: None,
        run: RunId("r1".into()),
        step: StepId("s".into()),
        status: StepStatus::Running,
        attempts: vec![],
        needs: vec![],
        gate_kind: None,
        allowed_failure: false,
    };
    assert_eq!(
        stack
            .log_source_state(&LogSourceRef::Step(step))
            .await
            .unwrap(),
        want
    );
}

/// Every layer of the production stack forwards `service_unit_handle`: a
/// layer that answered with the trait's default (`None`) would leave the
/// unit of a launch whose handle write a crash cut short to the step Pod
/// sweep (git-bug 7f46a1a). Kills: a decorator without the forward.
#[tokio::test]
async fn the_production_stack_forwards_service_unit_handle() {
    let inner = Arc::new(FakeExecutor::new());
    let db = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let secret_logs = logs.clone();
    let stack = scarab_server::build_executor_stack(
        inner,
        logs,
        Arc::new(scarab_testkit::FakeClock::new(0)),
        move |ledger| {
            SecretInjectingExecutor::new(ledger, db, Arc::new(FakeSecrets::new()), secret_logs)
        },
        |with_secrets, ledger_logs| {
            ForgeCredentialExecutor::new(with_secrets, Arc::new(FakeForge::new()), ledger_logs)
        },
    );
    assert_eq!(
        stack.service_unit_handle(&RunId("r1".into()), 2, "db"),
        Some(FakeExecutor::service_handle("r1", 2, "db"))
    );
}
