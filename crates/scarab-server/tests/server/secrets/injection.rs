//! `SecretInjectingExecutor` acceptance (ADR-0037): at launch, a step's declared
//! secrets are resolved against the run's deploy-context scope (with `env → repo
//! → org` inheritance) and handed to the executor as `resolved_secrets`, never
//! merged into the step's env (ADR-0014: the executor mounts them as files) —
//! unless the run is locked out (fork PR) or has no deploy context. Uses in-memory fakes; no Postgres, so this
//! always runs. Redaction of the injected values is covered by
//! `secrets/redaction.rs` (the decorator calls the same `resolve_step_secrets`).

use scarab_project::EnvironmentGovernanceChange;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState, Executor};
use scarab_engine::stores::*;
use scarab_engine::{Db, DeployContext, ExecError, RunId, StepId, StepRun, StepSpec, StepStatus};
use scarab_secrets::{SecretProvider, SecretScope};
use scarab_server::{LogService, SecretInjectingExecutor};
use scarab_testkit::{FakeSecrets, InMemoryDb, InMemoryObjectStore};

/// Secrets as a Step gets them, `(name, value)`.
type Secrets = Vec<(String, Vec<u8>)>;

/// An inner executor that records the env and the resolved secrets of the
/// last spec it was launched with.
#[derive(Default)]
struct CapturingExec {
    last_env: Mutex<Option<Vec<(String, String)>>>,
    last_secrets: Mutex<Option<Secrets>>,
}
#[async_trait]
impl Executor for CapturingExec {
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

    async fn launch(&self, _step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        *self.last_env.lock().unwrap() = Some(spec.env.clone());
        *self.last_secrets.lock().unwrap() = Some(spec.resolved_secrets.0.clone());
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
}

fn step(run: &str) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId(run.into()),
        step: StepId("s1".into()),
        status: StepStatus::Running,
        attempts: vec![],
        needs: vec![],
        gate_kind: None,
    }
}
/// [`step`] with its first attempt `a1`: the log stream a launch registers
/// the values it mounts for.
fn step_in_attempt(run: &str) -> StepRun {
    StepRun {
        attempts: vec![scarab_engine::Attempt {
            id: scarab_engine::AttemptId("a1".into()),
            started_at: scarab_engine::Timestamp(0),
            failure: None,
            failure_detail: None,
            outcome: scarab_engine::AttemptOutcome::Running,
            exit_code: None,
            allowed_failure: false,
        }],
        ..step(run)
    }
}

/// Give the unit behind handle `h` a ledger holding `value`, as its launch
/// would: a diagnostic about it is redacted with its values.
async fn ledger_for_h(logs: &LogService, value: &[u8]) {
    logs.record_launch_values(
        &scarab_engine::LogStreamId::new(
            &RunId("r1".into()),
            &StepId("s1".into()),
            &scarab_engine::AttemptId("a1".into()),
        ),
        Some("h"),
        vec![scarab_engine::MountedValue {
            kind: scarab_engine::MountedValueKind::Secret,
            value: value.to_vec(),
            repo: None,
            minted: None,
            identity: None,
        }],
        scarab_engine::Timestamp(0),
    )
    .await
    .unwrap();
}

fn spec_with_secret() -> StepSpec {
    StepSpec {
        image: "busybox".into(),
        command: vec!["true".into()],
        env: vec![("PLAIN".into(), "1".into())],
        secrets: vec!["TOKEN".into()],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}
fn logs(db: Arc<dyn Db>) -> Arc<LogService> {
    Arc::new(LogService::new(Arc::new(InMemoryObjectStore::new()), db))
}
async fn launched_env(exec: &CapturingExec) -> Vec<(String, String)> {
    exec.last_env
        .lock()
        .unwrap()
        .clone()
        .expect("inner executor was launched")
}
async fn launched_secrets(exec: &CapturingExec) -> Vec<(String, Vec<u8>)> {
    exec.last_secrets
        .lock()
        .unwrap()
        .clone()
        .expect("inner executor was launched")
}

#[tokio::test]
async fn injects_env_scoped_secret_with_repo_inheritance() {
    let db = Arc::new(InMemoryDb::new());
    // Deploy run targeting acme/web env prod, not locked out.
    db.set_run_deploy_context(
        &RunId("r1".into()),
        &DeployContext {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
            git_ref: "refs/heads/main".into(),
            locked_out: false,
            environment_id: None,
        },
    )
    .await
    .unwrap();
    // TOKEN defined at the *repo* scope — the env-scoped run inherits it.
    let secrets: Arc<dyn SecretProvider> = Arc::new(FakeSecrets::new().with_secret(
        &SecretScope::Repo {
            org: "acme".into(),
            repo: "web".into(),
        },
        "TOKEN",
        b"s3cr3t",
    ));
    let inner = Arc::new(CapturingExec::default());
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        db.clone() as Arc<dyn Db>,
        secrets,
        logs(db.clone()),
    );

    exec.launch(&step("r1"), &spec_with_secret()).await.unwrap();

    let env = launched_env(&inner).await;
    assert_eq!(
        env,
        vec![("PLAIN".to_string(), "1".to_string())],
        "plain env preserved, and no secret value in it (git-bug bcf2c11)"
    );
    assert_eq!(
        launched_secrets(&inner).await,
        vec![("TOKEN".to_string(), b"s3cr3t".to_vec())],
        "inherited repo secret resolved for the executor to mount"
    );
}

#[tokio::test]
async fn fork_pr_lockout_injects_no_secrets() {
    let db = Arc::new(InMemoryDb::new());
    db.set_run_deploy_context(
        &RunId("r1".into()),
        &DeployContext {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
            git_ref: "refs/heads/main".into(),
            locked_out: true, // fork PR
            environment_id: None,
        },
    )
    .await
    .unwrap();
    let secrets: Arc<dyn SecretProvider> = Arc::new(FakeSecrets::new().with_secret(
        &SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
        },
        "TOKEN",
        b"s3cr3t",
    ));
    let inner = Arc::new(CapturingExec::default());
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        db.clone() as Arc<dyn Db>,
        secrets,
        logs(db.clone()),
    );

    exec.launch(&step("r1"), &spec_with_secret()).await.unwrap();

    let env = launched_env(&inner).await;
    assert!(
        !env.iter().any(|(k, _)| k == "TOKEN"),
        "locked-out run gets no secrets: {env:?}"
    );
    assert!(launched_secrets(&inner).await.is_empty());
}

/// Flow audit S2: a Step that declares secrets in a Run that names no
/// Environment is refused when the Run is created. A Run stored before that
/// refusal (in flight across the upgrade, or retried or rerun after it) is
/// not stranded: its Step launches as it did, with none of the secrets, and
/// the Run page says so (`secrets`/`no_environment`).
#[tokio::test]
async fn a_step_stored_with_secrets_and_no_environment_launches_without_them() {
    let db = Arc::new(InMemoryDb::new()); // no deploy context set for r1
    let secrets: Arc<dyn SecretProvider> = Arc::new(FakeSecrets::new().with_secret(
        &SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
        },
        "TOKEN",
        b"s3cr3t",
    ));
    let inner = Arc::new(CapturingExec::default());
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        db.clone() as Arc<dyn Db>,
        secrets,
        logs(db.clone()),
    );

    exec.launch(&step("r1"), &spec_with_secret()).await.unwrap();

    let env = launched_env(&inner).await;
    assert!(
        !env.iter().any(|(k, _)| k == "TOKEN"),
        "a Run no Environment governs gets no secrets: {env:?}"
    );
    assert!(launched_secrets(&inner).await.is_empty());
}

// ---------------------------------------------------------------------------
// What a Step gets of its Environment at launch.
// ---------------------------------------------------------------------------

/// An inner executor that records the whole spec of the last launch.
#[derive(Default)]
struct SpecCapturingExec {
    last: Mutex<Option<StepSpec>>,
}
#[async_trait]
impl Executor for SpecCapturingExec {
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

    async fn launch(&self, _step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        *self.last.lock().unwrap() = Some(spec.clone());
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
}

fn plain_spec() -> StepSpec {
    StepSpec {
        image: "busybox".into(),
        command: vec!["true".into()],
        env: vec![],
        secrets: vec![],
        secret_inputs: vec![],
        run_as_root: false,
        run_as_user: None,
        add_capabilities: vec![],
        privileged: false,
        timeout_seconds: None,
        workspace_inputs: vec![],
        workspace_outputs: vec![],
        cache: None,
        forge_token: None,
        sandbox: None,
        registry_auth: None,
        build: None,
        artifacts: vec![],
        placement_profiles: vec![],
        resources: Default::default(),
        k8s_overlay: None,
        service_take: None,
        registry_auth_decided_off: false,
        run_file_roots: Vec::new(),
        org: None,
        project: None,
        identities: Vec::new(),
        identity_targets: Default::default(),
        admitted_identities: Vec::new(),
        library: Default::default(),
        credential_server_token: None,
        resolved_secrets: Default::default(),
        services: Vec::new(),
        uses: Vec::new(),
        matrix_values: Default::default(),
        scope: None,
        check_lane: None,
        allow_failure: None,
    }
}

async fn seed_deploy(db: &InMemoryDb, run: &str, locked_out: bool) {
    db.set_run_deploy_context(
        &RunId(run.into()),
        &DeployContext {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
            git_ref: "refs/heads/main".into(),
            locked_out,
            environment_id: None,
        },
    )
    .await
    .unwrap();
}

/// An inner executor that always has something to narrate — and puts a secret
/// in it, so one test can prove both forwarding and scrubbing.
struct ConditionExec;

#[async_trait]
impl Executor for ConditionExec {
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
        Ok(Some(scarab_engine::InfraCondition::new(
            "ErrImagePull",
            Some("pulling https://u:sup3r-s3cret@registry.test/acme:v1 failed".into()),
        )))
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
        Ok(None)
    }

    async fn launch(&self, _step: &StepRun, _spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        Ok(ExecHandle("h".into()))
    }
    async fn poll(&self, _handle: &ExecHandle) -> Result<ExecState, ExecError> {
        // A failed pod whose cause quotes the same credential.
        Ok(ExecState::Failed {
            exit_code: None,
            class: scarab_engine::ports::FailureClass::Infra {
                never_started: true,
            },
            cause: Some("ErrImagePull: https://u:sup3r-s3cret@registry.test/acme:v1".into()),
        })
    }
    async fn cancel(&self, _handle: &ExecHandle) -> Result<(), ExecError> {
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
}

/// The decorator FORWARDS the infra condition rather than answering the trait
/// default — the evidence-drop shape that has bitten this repo twice
/// (`artifacts`, 98ea804; `output_identity`, 56220d7). A decorator that
/// answered `None` here would silently blind the observer to every condition of
/// the executor it wraps, and nothing would fail.
///
/// It also SCRUBS on the way through: this decorator is the only layer holding
/// both the backend's diagnosis and the redactor, so it is the one place the
/// scrub can happen at all.
#[tokio::test]
async fn the_decorator_forwards_and_scrubs_the_infra_condition() {
    let db = Arc::new(InMemoryDb::new());
    let logs = logs(db.clone());
    ledger_for_h(&logs, b"sup3r-s3cret").await;
    let exec = SecretInjectingExecutor::new(
        Arc::new(ConditionExec),
        db.clone() as Arc<dyn Db>,
        Arc::new(FakeSecrets::new()) as Arc<dyn SecretProvider>,
        logs,
    );

    let condition = exec
        .infra_condition(&ExecHandle("h".into()))
        .await
        .unwrap()
        .expect("the decorator must forward the wrapped executor's condition");
    assert_eq!(condition.reason, "ErrImagePull");
    let message = condition.message.expect("message forwarded");
    assert!(
        !message.contains("sup3r-s3cret"),
        "the forwarded condition leaked the secret: {message}"
    );
    assert!(message.contains("registry.test/acme:v1"));
}

/// The same scrub on the failure cause `poll` reports — the value that reaches
/// `attempts.failure_detail` and the API.
#[tokio::test]
async fn the_decorator_scrubs_the_failure_cause() {
    let db = Arc::new(InMemoryDb::new());
    let logs = logs(db.clone());
    ledger_for_h(&logs, b"sup3r-s3cret").await;
    let exec = SecretInjectingExecutor::new(
        Arc::new(ConditionExec),
        db.clone() as Arc<dyn Db>,
        Arc::new(FakeSecrets::new()) as Arc<dyn SecretProvider>,
        logs,
    );

    let ExecState::Failed { cause, .. } = exec.poll(&ExecHandle("h".into())).await.unwrap() else {
        panic!("expected a failed state");
    };
    let cause = cause.expect("the cause must survive the decorator");
    assert!(
        !cause.contains("sup3r-s3cret"),
        "the failure cause leaked the secret: {cause}"
    );
    assert!(cause.starts_with("ErrImagePull:"));
}

/// ADR-0075 §3 / ADR-0078: in an Environment with approvers, a Step with no
/// released Environment approval gate upstream keeps its ref's cache scope
/// (and gets no cloud identity), as a fork pull request does; one behind a
/// released approval gate gets the Environment's. Without approvers there
/// is no such split.
#[tokio::test]
async fn a_step_before_the_approval_gate_does_not_get_the_environments_scope() {
    use scarab_project::{
        EnvironmentGovernanceStore, EnvironmentProjectEligibility, EnvironmentProtectionRules,
    };
    let mut ir = scarab_pipeline::compile_yaml(
        r#"
environment: prod
steps:
  - { id: build, image: busybox }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, needs: [approve] }
"#,
    )
    .unwrap();
    // As Run creation stores it: `approve` guards nothing of prod's here,
    // so mark it by hand as an approval gate.
    for s in ir.steps.iter_mut().filter(|s| s.id == "approve") {
        s.environment_approval_gate = Some(true);
    }
    // The spec as the scheduler hands it over: the ref's cache key, with the
    // Environment's riding along for the launch to choose.
    let cached_spec = || StepSpec {
        cache: Some(scarab_engine::CacheConfig {
            dirs: vec!["target".into()],
            key: Some("ref-key".into()),
            approved: Some(scarab_engine::CacheResolution {
                key: "env-key".into(),
                restore: Vec::new(),
            }),
            ..Default::default()
        }),
        ..plain_spec()
    };
    let launched_key = |inner: &SpecCapturingExec| {
        inner
            .last
            .lock()
            .unwrap()
            .clone()
            .unwrap()
            .cache
            .and_then(|c| c.key)
            .unwrap()
    };
    for approvers in [vec!["amy".to_string()], vec![]] {
        let db = Arc::new(InMemoryDb::new());
        seed_deploy(&db, "r1", false).await;
        db.store_run_ir(&RunId("r1".into()), &serde_json::to_value(&ir).unwrap())
            .await
            .unwrap();
        let governance = Arc::new(
            scarab_testkit::InMemoryEnvironmentGovernance::new().with_environment(
                "acme",
                "prod",
                EnvironmentProjectEligibility::AllProjects,
            ),
        );
        governance
            .change_environment_governance(
                EnvironmentGovernanceChange::Baseline {
                    org: "acme",
                    environment: "prod",
                    rules: &EnvironmentProtectionRules {
                        approvers: approvers.clone(),
                        ..Default::default()
                    },
                    expected: None,
                },
                "seed",
                0,
                None,
            )
            .await
            .unwrap();
        let inner = Arc::new(SpecCapturingExec::default());
        let exec = SecretInjectingExecutor::new(
            inner.clone(),
            db.clone() as Arc<dyn Db>,
            Arc::new(FakeSecrets::new()),
            logs(db.clone()),
        )
        .with_environment_governance(governance)
        // The release below is at 0: measure its age from 1 s later, well
        // within the maximum approval age.
        .with_clock(Arc::new(scarab_testkit::FakeClock::new(1_000)));

        let mut build = step("r1");
        build.step = StepId("build".into());
        exec.launch(&build, &cached_spec()).await.unwrap();
        let before = launched_key(&inner);

        db.append_event(&scarab_engine::EventKind {
            version: 1,
            run: RunId("r1".into()),
            kind: scarab_engine::EventPayload::GateResolved {
                step: StepId("approve".into()),
                attempt: scarab_engine::AttemptId("a1".into()),
                passed: true,
                reason: None,
                deployment: None,
                by: None,
                via: None,
                condition: None,
            },
            at: scarab_engine::Timestamp(0),
        })
        .await
        .unwrap();
        let mut ship = step("r1");
        ship.step = StepId("ship".into());
        exec.launch(&ship, &cached_spec()).await.unwrap();
        let after = launched_key(&inner);

        if approvers.is_empty() {
            assert_eq!((before.as_str(), after.as_str()), ("env-key", "env-key"));
        } else {
            assert_eq!((before.as_str(), after.as_str()), ("ref-key", "env-key"));
        }
    }
}

fn prod_context() -> DeployContext {
    DeployContext {
        org: "acme".into(),
        project: "web".into(),
        environment: "prod".into(),
        git_ref: "refs/heads/main".into(),
        locked_out: false,
        environment_id: None,
    }
}

/// A secret that is not UTF-8 (a keystore, a binary key) reaches the
/// executor byte for byte: the file the Step reads is what was stored
/// (git-bug c1f61c9).
#[tokio::test]
async fn a_binary_secret_reaches_the_executor_unchanged() {
    let db = Arc::new(InMemoryDb::new());
    db.set_run_deploy_context(&RunId("r1".into()), &prod_context())
        .await
        .unwrap();
    let value: &[u8] = &[0x00, 0xff, 0xfe, b'k', 0x80, b'\n'];
    let secrets: Arc<dyn SecretProvider> = Arc::new(FakeSecrets::new().with_secret(
        &SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
        },
        "TOKEN",
        value,
    ));
    let inner = Arc::new(CapturingExec::default());
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        db.clone() as Arc<dyn Db>,
        secrets,
        logs(db.clone()),
    );

    exec.launch(&step("r1"), &spec_with_secret()).await.unwrap();

    assert_eq!(
        launched_secrets(&inner).await,
        vec![("TOKEN".to_string(), value.to_vec())]
    );
}

/// An `env: true` secret must be text: an environment variable cannot carry
/// arbitrary bytes. The launch is refused with the reason, and the executor
/// never starts.
#[tokio::test]
async fn a_binary_secret_marked_env_true_is_refused() {
    let db = Arc::new(InMemoryDb::new());
    db.set_run_deploy_context(&RunId("r1".into()), &prod_context())
        .await
        .unwrap();
    let secrets: Arc<dyn SecretProvider> = Arc::new(FakeSecrets::new().with_secret(
        &SecretScope::EnvironmentProject {
            org: "acme".into(),
            project: "web".into(),
            environment: "prod".into(),
        },
        "TOKEN",
        &[0xff, 0xfe],
    ));
    let inner = Arc::new(CapturingExec::default());
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        db.clone() as Arc<dyn Db>,
        secrets,
        logs(db.clone()),
    );
    let mut spec = spec_with_secret();
    spec.secrets = vec![scarab_pipeline::SecretRef::file_and_env("TOKEN")];

    let err = exec.launch(&step("r1"), &spec).await.unwrap_err();

    assert!(
        matches!(&err, ExecError::Refused(m) if m.contains("TOKEN") && m.contains("UTF-8")),
        "{err:?}"
    );
    assert!(
        inner.last_secrets.lock().unwrap().is_none(),
        "the executor was not launched"
    );
}

/// Seed Run `run`: its tenant `acme/web` when `tenant`, and `trigger` as the
/// trigger context Run creation records.
async fn seed_trigger(
    db: &InMemoryDb,
    run: &str,
    tenant: bool,
    trigger: Option<serde_json::Value>,
) {
    let id = RunId(run.into());
    db.create_run(&id, 1, 1, scarab_engine::Timestamp(0))
        .await
        .unwrap();
    if tenant {
        db.set_run_tenant(&id, "acme", "web").await.unwrap();
    }
    if let Some(event) = trigger {
        db.append_event(&scarab_engine::EventKind {
            version: scarab_engine::EVENT_VERSION,
            run: id,
            kind: scarab_engine::EventPayload::Raw(
                serde_json::json!({ "trigger": { "event": event } }),
            ),
            at: scarab_engine::Timestamp(0),
        })
        .await
        .unwrap();
    }
}

/// A signer over keys `identity keygen` writes. The one test that runs the
/// keygen, which takes seconds in a debug build: the others share
/// [`crate::common::cloud_identity::signer`].
fn identity_signer() -> Arc<scarab_cloud_identity::signing::CloudIdentitySigner> {
    let dir = tempfile::tempdir().unwrap();
    let files = scarab_server::config::generate_cloud_identity_keys(dir.path(), "test").unwrap();
    let config = scarab_server::config::CloudIdentityConfig {
        issuer: "https://scarab.example".into(),
        token_key_file: files.token_key.display().to_string(),
        ca_file: files.ca.display().to_string(),
        ca_key_file: files.ca_key.display().to_string(),
    };
    Arc::new(config.load_signer().unwrap())
}

/// The `scarab` claims of compact JWT `jwt`, read without checking its
/// signature.
fn scarab_claims(jwt: &str) -> serde_json::Value {
    use base64::Engine;
    let body = jwt.split('.').nth(1).expect("a JWT has a body");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .expect("base64url");
    let claims: serde_json::Value = serde_json::from_slice(&bytes).expect("JSON claims");
    claims["scarab"].clone()
}

/// ADR-0086 §9, ADR-0090: which Steps of a Run bound to no Environment get
/// a cloud identity defined at the org. Only a Run that builds the
/// repository's own code does, and its credential names the Environment as
/// `none`; every other Run gets none, says why on the Step, and still
/// launches. Kills: fork code (a fork PR, a dispatch of fork code or one
/// recorded before the fork flag, a follow-up of either) trusted as the
/// repository; a comment-triggered Run, or one with no tenant or trigger,
/// given the repository's identity.
#[tokio::test]
async fn which_runs_get_a_cloud_identity() {
    use scarab_cloud_identity::{
        CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
        CloudIdentityStore,
    };
    use serde_json::json;
    let Some((_tdb, pg)) = crate::common::fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    assert!(pg
        .insert_cloud_identity(&CloudIdentity {
            usable_before_approval: false,
            only_library: None,
            id: CloudIdentityId::from_random_bytes([1; 24]),
            scope: SecretScope::Org { org: "acme".into() },
            name: CloudIdentityName::parse("sccache").unwrap(),
            service: CloudIdentityService::new(
                CloudIdentityForm::Token,
                Some("sts.example".into()),
                None,
                None,
            )
            .unwrap(),
            created_at: 1,
            updated_at: 1,
            created_by: "seed".into(),
        })
        .await
        .unwrap());
    const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
    let push = |r#ref: &str| json!({ "kind": "push", "ref": r#ref, "sha": SHA });
    let db = Arc::new(InMemoryDb::new());

    // The upstream Runs a follow-up's chain leads to.
    seed_trigger(&db, "up-push", true, Some(push("refs/heads/main"))).await;
    seed_trigger(
        &db,
        "up-fork",
        true,
        Some(json!({ "kind": "pull_request", "number": 9, "fork": true, "sha": SHA })),
    )
    .await;

    // (run, tenant, trigger, the withheld cause; `None` = admitted)
    let rows: Vec<(&str, bool, Option<serde_json::Value>, Option<&str>)> = vec![
        ("push", true, Some(push("refs/heads/main")), None),
        (
            "tag",
            true,
            Some(json!({ "kind": "tag", "tag": "v1", "ref": "refs/tags/v1" })),
            None,
        ),
        (
            "release",
            true,
            Some(json!({ "kind": "release", "tag": "v1" })),
            None,
        ),
        (
            "pr",
            true,
            Some(json!({ "kind": "pull_request", "number": 7, "fork": false, "sha": SHA })),
            None,
        ),
        (
            "manual",
            true,
            Some(json!({ "kind": "manual", "ref": "refs/heads/main", "sha": SHA, "fork": false })),
            None,
        ),
        (
            "upstream-push",
            true,
            Some(
                json!({ "kind": "upstream", "run": "up-push", "ref": "refs/heads/rel", "sha": SHA }),
            ),
            None,
        ),
        (
            "no-tenant",
            false,
            Some(push("refs/heads/main")),
            Some("not_repository_code"),
        ),
        ("no-trigger", true, None, Some("not_repository_code")),
        (
            "comment",
            true,
            Some(json!({ "kind": "comment", "issue": 3 })),
            Some("not_repository_code"),
        ),
        (
            "fork-pr",
            true,
            Some(json!({ "kind": "pull_request", "number": 8, "fork": true, "sha": SHA })),
            Some("fork_code"),
        ),
        (
            "fork-unknown",
            true,
            Some(json!({ "kind": "manual", "ref": "refs/heads/main", "sha": SHA })),
            Some("fork_code"),
        ),
        (
            "fork-manual",
            true,
            Some(json!({ "kind": "api", "ref": "refs/heads/main", "sha": SHA, "fork": true })),
            Some("fork_code"),
        ),
        (
            "upstream-fork",
            true,
            Some(
                json!({ "kind": "upstream", "run": "up-fork", "ref": "refs/heads/main", "sha": SHA }),
            ),
            Some("fork_code"),
        ),
        (
            "upstream-missing",
            true,
            Some(
                json!({ "kind": "upstream", "run": "gone", "ref": "refs/heads/main", "sha": SHA }),
            ),
            Some("fork_code"),
        ),
        ("head", true, Some(push("HEAD")), Some("no_ref")),
        (
            "dispatch-head",
            true,
            Some(json!({ "kind": "manual", "ref": "refs/heads/HEAD", "sha": SHA, "fork": false })),
            Some("no_ref"),
        ),
        ("empty-ref", true, Some(push("")), Some("no_ref")),
    ];
    for (run, tenant, trigger, _) in &rows {
        seed_trigger(&db, run, *tenant, trigger.clone()).await;
    }

    let inner = Arc::new(SpecCapturingExec::default());
    let exec = SecretInjectingExecutor::new(
        inner.clone(),
        db.clone() as Arc<dyn Db>,
        Arc::new(FakeSecrets::new()),
        logs(db.clone()),
    )
    .with_cloud_identities(pg.clone(), pg.clone(), Some(identity_signer()));
    let spec = StepSpec {
        identities: vec!["sccache".into()],
        ..plain_spec()
    };
    for (run, _, _, want) in rows {
        *inner.last.lock().unwrap() = None;
        exec.launch(&step_in_attempt(run), &spec)
            .await
            .unwrap_or_else(|e| panic!("{run}: the launch goes on without the identity: {e}"));
        let launched = inner.last.lock().unwrap().clone();
        let launched = launched.unwrap_or_else(|| panic!("{run}: launched"));
        let withheld =
            scarab_engine::WithheldLog::from_events(&db.events(&RunId(run.into())).await.unwrap());
        let causes: Vec<String> = withheld
            .of_attempt(&StepId("s1".into()), &scarab_engine::AttemptId("a1".into()))
            .iter()
            .filter(|w| w.kind == "cloud_identity")
            .map(|w| w.cause.clone())
            .collect();
        match want {
            None => {
                let [identity] = launched.admitted_identities.as_slice() else {
                    panic!(
                        "{run}: one identity, got {:?}",
                        launched.admitted_identities
                    );
                };
                assert_eq!(
                    scarab_claims(identity.token().unwrap())["environment"],
                    "none",
                    "{run}"
                );
                assert!(causes.is_empty(), "{run}: {causes:?}");
            }
            Some(cause) => {
                assert!(launched.admitted_identities.is_empty(), "{run}");
                assert_eq!(causes, vec![cause.to_string()], "{run}");
            }
        }
    }
}
