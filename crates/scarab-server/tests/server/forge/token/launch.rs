//! A Step's forge credential at launch (ADR-0076 §9): the decorator mints
//! it for each launch — in memory only — hands it to the executor, and
//! revokes a minted token when the Attempt ends. Hermetic: FakeForge +
//! FakeExecutor (whose launched_spec captures the enriched copy).

use std::sync::Arc;

use scarab_engine::ports::ExecState;
use scarab_engine::stores::*;
use scarab_engine::{
    Attempt, AttemptId, AttemptOutcome, Db, ExecError, Executor, ForgeTokenConfig, RunId, StepId,
    StepRun, StepSpec, StepStatus, Timestamp,
};
use scarab_forge::{ForgeKind, RepoRef};
use scarab_pipeline::ForgeToken;
use scarab_policy::library::{content_hash, LibraryStore, LibraryVersion, TrustedSource};
use scarab_server::forge_token::{clone_url, ForgeCredentialExecutor};
use scarab_server::LogService;
use scarab_testkit::{FakeExecutor, FakeForge, InMemoryDb, InMemoryLibraries, InMemoryObjectStore};

fn step_run(id: &str) -> StepRun {
    StepRun {
        check_lane: None,
        key: None,
        run: RunId("r1".into()),
        step: StepId(id.into()),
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

/// The production stack `Forge(SecretInjecting(Ledger(inner)))` over
/// `inner`, with its value ledger in `ledger`: revocation reads the tokens
/// from the ledger.
fn stack(inner: Arc<FakeExecutor>, forge: Arc<FakeForge>, ledger: &Ledger) -> Arc<dyn Executor> {
    stack_with(inner, forge, ledger, |f| f)
}

/// [`stack`], with `configure` applied to the forge layer.
fn stack_with(
    inner: Arc<dyn Executor>,
    forge: Arc<dyn scarab_forge::ForgePort>,
    ledger: &Ledger,
    configure: impl FnOnce(ForgeCredentialExecutor) -> ForgeCredentialExecutor,
) -> Arc<dyn Executor> {
    let db = ledger.db.clone();
    let secret_logs = ledger.logs.clone();
    scarab_server::build_executor_stack(
        inner,
        ledger.logs.clone(),
        Arc::new(scarab_testkit::FakeClock::new(1_000)),
        move |ledger| {
            scarab_server::SecretInjectingExecutor::new(
                ledger,
                db,
                Arc::new(scarab_testkit::FakeSecrets::new()),
                secret_logs,
            )
        },
        move |with_secrets, ledger_logs| {
            configure(ForgeCredentialExecutor::new(
                with_secrets,
                forge,
                ledger_logs,
            ))
        },
    )
}

/// A value ledger: the log service and the Run store it writes to.
struct Ledger {
    db: Arc<dyn Db>,
    logs: Arc<LogService>,
}

fn ledger_logs() -> Ledger {
    let db: Arc<dyn Db> = Arc::new(InMemoryDb::new());
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    Ledger { db, logs }
}

fn token_spec(access: ForgeToken) -> StepSpec {
    StepSpec {
        image: "ghcr.io/scarab-ci/clone@sha256:abc".into(),
        command: vec![],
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
        forge_token: Some(ForgeTokenConfig {
            access,
            owner: "acme".into(),
            name: "web".into(),
            read_only: false,
            trusted_library: None,
            credential: None,
        }),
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

#[test]
fn clone_urls_are_credential_free_per_forge() {
    let repo = RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    };
    assert_eq!(
        clone_url(ForgeKind::GitHub, "https://api.github.com", &repo),
        "https://github.com/acme/web.git"
    );
    assert_eq!(
        clone_url(ForgeKind::GitHub, "https://ghe.example.com/api/v3", &repo),
        "https://ghe.example.com/acme/web.git"
    );
    assert_eq!(
        clone_url(ForgeKind::Forgejo, "https://codeberg.org/", &repo),
        "https://codeberg.org/acme/web.git"
    );
}

#[tokio::test]
async fn each_launch_mints_a_credential_that_is_never_stored() {
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new().with_minted_tokens());
    let exec = stack(inner.clone(), forge.clone(), &ledger_logs());
    let spec = token_spec(ForgeToken::Read);
    let handle = exec.launch(&step_run("checkout/git"), &spec).await.unwrap();
    let launched = inner.launched_spec(&handle).unwrap().forge_token.unwrap();
    let first = launched.credential.expect("minted at launch");
    assert_eq!(first.username, "x-access-token");
    // The stored spec never carries it, and a serialized spec drops it.
    assert_eq!(spec.forge_token.as_ref().unwrap().credential, None);
    let wire = serde_json::to_string(&inner.launched_spec(&handle).unwrap()).unwrap();
    assert!(!wire.contains(&first.token), "{wire}");
    // A re-drive of the same Attempt mints again.
    let handle = exec.launch(&step_run("checkout/git"), &spec).await.unwrap();
    let second = inner
        .launched_spec(&handle)
        .unwrap()
        .forge_token
        .unwrap()
        .credential
        .unwrap();
    assert_ne!(first.token, second.token);
    assert_eq!(forge.credential_calls(), 2);
}

/// A Step whose placement profile is not open to its Run's Project gets no
/// Pod, so no credential is minted for it: neither when it names the profile
/// nor when Scarab adds it for a privileged grant.
#[tokio::test]
async fn a_step_closed_out_of_its_profile_asks_for_no_credential() {
    let acme = serde_json::json!({ "orgs": ["acme"] });
    let placement: Arc<scarab_executor_k8s::PlacementConfig> = Arc::new(
        serde_json::from_value(serde_json::json!({ "profiles": [
            { "name": "gpu", "only_for": acme },
            { "name": "shed", "only_for": acme, "privileged_only": true },
        ] }))
        .unwrap(),
    );
    let of = |org: &str| StepSpec {
        org: Some(org.into()),
        project: Some("web".into()),
        ..token_spec(ForgeToken::Read)
    };
    let names_it = |org: &str| StepSpec {
        placement_profiles: vec!["gpu".into()],
        ..of(org)
    };
    let has_it_added = |org: &str| StepSpec {
        privileged: true,
        ..of(org)
    };
    for (spec, refused) in [
        (
            names_it("globex"),
            Some("placement profile `gpu`, which is not open to this Project"),
        ),
        (names_it("acme"), None),
        (
            has_it_added("globex"),
            Some("this install has none open to this Project"),
        ),
        (has_it_added("acme"), None),
    ] {
        let inner = Arc::new(FakeExecutor::new());
        let forge = Arc::new(FakeForge::new().with_minted_tokens());
        let exec = stack_with(inner, forge.clone(), &ledger_logs(), |f| {
            f.with_placement(placement.clone())
        });
        let launched = exec.launch(&step_run("checkout/git"), &spec).await;
        match refused {
            Some(says) => {
                assert!(
                    matches!(&launched, Err(ExecError::Refused(why)) if why.contains(says)),
                    "{launched:?}"
                );
                assert_eq!(forge.credential_calls(), 0, "{says}");
            }
            None => {
                launched.expect("the profile is open to the Project");
                assert_eq!(forge.credential_calls(), 1);
            }
        }
    }
}

/// The forge token is mounted into the step container: a step that prints
/// it stores `***`. A re-drive mints a new token, which is redacted too.
#[tokio::test]
async fn a_printed_forge_token_is_stored_redacted() {
    let ledger = ledger_logs();
    let logs = &ledger.logs;
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new().with_minted_tokens());
    let exec = stack(inner.clone(), forge, &ledger);
    let spec = token_spec(ForgeToken::Read);
    let (run, step, attempt) = (
        RunId("r1".into()),
        StepId("checkout/git".into()),
        AttemptId("a1".into()),
    );
    let mut tokens = Vec::new();
    for _ in 0..2 {
        let handle = exec.launch(&step_run("checkout/git"), &spec).await.unwrap();
        let token = inner
            .launched_spec(&handle)
            .unwrap()
            .forge_token
            .unwrap()
            .credential
            .unwrap()
            .token;
        logs.append(&run, &step, &attempt, format!("token={token}\n").as_bytes())
            .await
            .unwrap();
        tokens.push(token);
    }
    assert_ne!(tokens[0], tokens[1]);
    let stored = logs.read_all(&run, &step, &attempt).await.unwrap();
    let stored = String::from_utf8_lossy(&stored);
    for token in &tokens {
        assert!(
            !stored.contains(token.as_str()),
            "stored in clear: {stored}"
        );
    }
    assert_eq!(stored, "token=***\ntoken=***\n");
}

#[tokio::test]
async fn a_minted_token_is_revoked_when_the_attempt_ends() {
    for end in [
        ExecState::Succeeded,
        // The process exited, and its workspace waits to be saved.
        ExecState::Settling { soon: true },
        ExecState::Failed {
            exit_code: Some(1),
            class: scarab_engine::ports::FailureClass::Step,
            cause: None,
        },
    ] {
        let inner = Arc::new(FakeExecutor::new());
        let forge = Arc::new(FakeForge::new().with_minted_tokens());
        let exec = stack(inner.clone(), forge.clone(), &ledger_logs());
        let handle = exec
            .launch(&step_run("push"), &token_spec(ForgeToken::Write))
            .await
            .unwrap();
        let token = inner
            .launched_spec(&handle)
            .unwrap()
            .forge_token
            .unwrap()
            .credential
            .unwrap()
            .token;
        assert!(token.starts_with("fake-write-token"), "{token}");
        // Still running: nothing revoked.
        assert_eq!(exec.poll(&handle).await.unwrap(), ExecState::Running);
        assert!(forge.revoked().is_empty());
        inner.script_outcome(end.clone());
        assert_eq!(exec.poll(&handle).await.unwrap(), end);
        assert_eq!(
            forge.revoked(),
            vec![token.clone()],
            "revoked once at the end"
        );
        // A later poll revokes nothing more.
        let _ = exec.poll(&handle).await;
        assert_eq!(forge.revoked().len(), 1);
    }
}

#[tokio::test]
async fn a_cancelled_attempt_revokes_its_tokens_including_a_re_drives() {
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new().with_minted_tokens());
    let exec = stack(inner.clone(), forge.clone(), &ledger_logs());
    let spec = token_spec(ForgeToken::Read);
    let handle = exec.launch(&step_run("checkout/git"), &spec).await.unwrap();
    let first = inner
        .launched_spec(&handle)
        .unwrap()
        .forge_token
        .unwrap()
        .credential
        .unwrap()
        .token;
    exec.launch(&step_run("checkout/git"), &spec).await.unwrap();
    let second = inner
        .launched_spec(&handle)
        .unwrap()
        .forge_token
        .unwrap()
        .credential
        .unwrap()
        .token;
    // The re-drive ends the token it replaced at once.
    assert_eq!(forge.revoked(), vec![first.clone()]);
    exec.cancel(&handle).await.unwrap();
    let revoked = forge.revoked();
    assert!(
        revoked.contains(&first) && revoked.contains(&second),
        "both launches' tokens end: {revoked:?}"
    );
}

/// J-1: a forge layer built over a backend with no ledger layer under it
/// (no value ledger records the token it mints) revokes the token it
/// minted and fails the launch: the unit's log could not be redacted for
/// it. Kills: a launch that succeeds without its token in the ledger; a
/// fail without the revoke.
#[tokio::test]
async fn a_forge_executor_over_a_backend_with_no_ledger_layer_revokes_what_it_minted_and_fails_the_launch(
) {
    let Ledger { db, logs } = ledger_logs();
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new().with_minted_tokens());
    // SecretInjecting directly over the backend: no RedactionLedgerExecutor.
    let secret: Arc<dyn Executor> = Arc::new(scarab_server::SecretInjectingExecutor::new(
        inner.clone(),
        db,
        Arc::new(scarab_testkit::FakeSecrets::new()),
        logs.clone(),
    ));
    let exec = ForgeCredentialExecutor::new(secret, forge.clone(), logs);
    let err = exec
        .launch(&step_run("checkout/git"), &token_spec(ForgeToken::Read))
        .await
        .expect_err("a launch whose token is in no ledger fails");
    assert!(err.to_string().contains("ledger"), "{err}");
    assert_eq!(forge.credential_calls(), 1);
    assert_eq!(forge.revoked().len(), 1, "the minted token was revoked");
    let handle = scarab_engine::ports::ExecHandle("fake://r1/checkout/git/a1".into());
    let mounted = inner
        .launched_spec(&handle)
        .and_then(|s| s.forge_token)
        .and_then(|f| f.credential)
        .map(|c| c.token);
    assert_eq!(mounted.as_ref(), forge.revoked().first());
}

/// A backend whose first launch returns only once `release` is notified: a
/// launcher deposed while its backend call is in flight.
struct LateFirstLaunch {
    inner: Arc<FakeExecutor>,
    calls: std::sync::atomic::AtomicUsize,
    release: tokio::sync::Notify,
}

#[async_trait::async_trait]
impl Executor for LateFirstLaunch {
    async fn launch(
        &self,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<scarab_engine::ports::ExecHandle, scarab_engine::ExecError> {
        let first = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0;
        let handle = self.inner.launch(step, spec).await;
        if first {
            self.release.notified().await;
        }
        handle
    }
    async fn poll(
        &self,
        h: &scarab_engine::ports::ExecHandle,
    ) -> Result<ExecState, scarab_engine::ExecError> {
        self.inner.poll(h).await
    }
    async fn cancel(
        &self,
        h: &scarab_engine::ports::ExecHandle,
    ) -> Result<(), scarab_engine::ExecError> {
        self.inner.cancel(h).await
    }
    fn unit_handle(&self, s: &StepRun) -> Option<scarab_engine::ports::ExecHandle> {
        self.inner.unit_handle(s)
    }
    async fn torn_down(
        &self,
        h: &scarab_engine::ports::ExecHandle,
    ) -> Result<bool, scarab_engine::ExecError> {
        self.inner.torn_down(h).await
    }
    async fn results_delivery_failure(
        &self,
        h: &scarab_engine::ports::ExecHandle,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        self.inner.results_delivery_failure(h).await
    }
    async fn workspace_provisioning(
        &self,
        h: &scarab_engine::ports::ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, scarab_engine::ExecError> {
        self.inner.workspace_provisioning(h).await
    }
    async fn gate_refusal(&self, g: &StepRun) -> Result<Option<String>, scarab_engine::ExecError> {
        self.inner.gate_refusal(g).await
    }

    async fn plugin_wait_refusal(
        &self,
        g: &StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        self.inner.plugin_wait_refusal(g).await
    }
    async fn check_condition(
        &self,
        gate: &scarab_engine::StepRun,
        condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        self.inner.check_condition(gate, condition).await
    }
    async fn infra_condition(
        &self,
        h: &scarab_engine::ports::ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, scarab_engine::ExecError> {
        self.inner.infra_condition(h).await
    }
    async fn delete_unit_secrets(
        &self,
        h: &scarab_engine::ports::ExecHandle,
    ) -> Result<(), scarab_engine::ExecError> {
        self.inner.delete_unit_secrets(h).await
    }

    async fn refresh_identity_tokens(
        &self,
        step: &scarab_engine::StepRun,
        spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, scarab_engine::ExecError> {
        self.inner.refresh_identity_tokens(step, spec).await
    }
    async fn log_source_state(
        &self,
        s: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, scarab_engine::ExecError> {
        self.inner.log_source_state(s).await
    }
}

/// RT-m6: a launch whose backend call returns after a re-drive of the same
/// Attempt minted and mounted a newer token revokes only the generations
/// older than its own: the newer launch's token stays live. Kills: a launch
/// that revokes every token in the ledger but its own.
#[tokio::test]
async fn a_launch_that_returns_late_does_not_revoke_a_newer_launchs_token() {
    let ledger = ledger_logs();
    let logs = &ledger.logs;
    let fake = Arc::new(FakeExecutor::new());
    let backend = Arc::new(LateFirstLaunch {
        inner: fake.clone(),
        calls: Default::default(),
        release: tokio::sync::Notify::new(),
    });
    let forge = Arc::new(FakeForge::new().with_minted_tokens());
    let exec = stack_with(backend.clone(), forge.clone(), &ledger, |f| f);
    let spec = token_spec(ForgeToken::Read);
    let late = tokio::spawn({
        let (exec, spec) = (exec.clone(), spec.clone());
        async move { exec.launch(&step_run("tag"), &spec).await }
    });
    // The first launch's token is in the ledger and its backend call hangs.
    let unit = scarab_engine::LogStreamId::new(
        &RunId("r1".into()),
        &StepId("tag".into()),
        &AttemptId("a1".into()),
    );
    for _ in 0..200 {
        if backend.calls.load(std::sync::atomic::Ordering::SeqCst) == 1 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    let first = logs
        .reload_values(&unit)
        .await
        .unwrap()
        .minted_forge_tokens()[0]
        .value
        .clone();
    // The re-drive mints T2, mounts it, and ends T1.
    let handle = exec.launch(&step_run("tag"), &spec).await.unwrap();
    let second = fake
        .launched_spec(&handle)
        .unwrap()
        .forge_token
        .unwrap()
        .credential
        .unwrap()
        .token;
    assert_eq!(forge.revoked(), vec![String::from_utf8(first).unwrap()]);
    // The deposed launch returns now.
    backend.release.notify_one();
    late.await.unwrap().unwrap();
    assert!(
        !forge.revoked().contains(&second),
        "the late launch revoked the newer launch's token: {:?}",
        forge.revoked()
    );
    assert_eq!(forge.revoked().len(), 1);
}

/// A library from a source `acme` trusts, stored in `acme`; its hash.
async fn trusted_library(libs: &InMemoryLibraries) -> String {
    let content = "kind: library\nsteps: [{ id: git, image: alpine/git, forge_token: read }]\n";
    libs.put_version(&LibraryVersion {
        repository_id: None,
        org: "acme".into(),
        content_hash: content_hash(content),
        content: content.into(),
        source: format!("{TRUSTED}@{}", "1".repeat(40)),
        name: "acme/git".into(),
        fetched_by: "amy".into(),
        fetched_at: 1,
        requested_ref: None,
        resolved_commit: String::new(),
    })
    .await
    .unwrap();
    libs.trust_source(&TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: TRUSTED.into(),
        grant: scarab_policy::library::TrustGrant::ForgeCredentials,
        trusted_by: "amy".into(),
        trusted_at: 2,
        step_up_ref: Some("su-1".into()),
    })
    .await
    .unwrap();
    content_hash(content)
}

const TRUSTED: &str = "github.com/acme/libs//git.yaml";

#[tokio::test]
async fn a_long_lived_token_is_handed_over_and_never_revoked() {
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new()); // Forgejo / PAT: one long-lived token
    let libs = Arc::new(InMemoryLibraries::new());
    let mut spec = token_spec(ForgeToken::Read);
    spec.forge_token.as_mut().unwrap().trusted_library = Some(trusted_library(&libs).await);
    let exec = stack_with(inner.clone(), forge.clone(), &ledger_logs(), |f| {
        f.with_libraries(Arc::new(InMemoryDb::new()), libs.clone())
    });
    let handle = exec.launch(&step_run("checkout/git"), &spec).await.unwrap();
    assert!(inner
        .launched_spec(&handle)
        .unwrap()
        .forge_token
        .unwrap()
        .credential
        .is_some());
    assert!(inner.holds_forge_credential(&handle));
    inner.script_outcome(ExecState::Succeeded);
    exec.poll(&handle).await.unwrap();
    assert!(
        forge.revoked().is_empty(),
        "the connection's own token is not revoked"
    );
    // The unit no longer holds it once the Attempt ends (on k8s: the token
    // Secret is deleted, though the Pod is kept).
    assert!(
        !inner.holds_forge_credential(&handle),
        "a kept unit still holds the token"
    );
}

/// A Run stored with an `http://` clone URL (before Run creation refused
/// one): the launch mints nothing, so the token never goes over plain HTTP.
#[tokio::test]
async fn a_launch_for_a_run_with_an_http_clone_url_mints_nothing() {
    let db = Arc::new(InMemoryDb::new());
    let facts =
        serde_json::json!({ "repo": { "clone_url": "http://git.example.com/acme/web.git" } });
    db.set_run_event_facts(&RunId("r1".into()), facts.as_object().unwrap())
        .await
        .unwrap();
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new().with_minted_tokens());
    let ledger = Ledger {
        db: db.clone(),
        logs: Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        )),
    };
    let exec = stack_with(inner.clone(), forge.clone(), &ledger, |f| {
        f.with_libraries(db.clone(), Arc::new(InMemoryLibraries::new()))
    });
    let err = exec
        .launch(&step_run("checkout/git"), &token_spec(ForgeToken::Read))
        .await
        .expect_err("refused");
    assert!(err.to_string().contains("not `https://`"), "{err}");
    assert_eq!(forge.credential_calls(), 0);
}

/// Each launch on a long-lived connection checks the org trusts the Step's
/// library now: once the admin removes the trust, a rerun or re-drive of
/// the stored spec fails before anything is minted.
#[tokio::test]
async fn a_launch_after_the_trust_is_removed_mints_nothing() {
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new());
    let libs = Arc::new(InMemoryLibraries::new());
    let mut spec = token_spec(ForgeToken::Read);
    spec.forge_token.as_mut().unwrap().trusted_library = Some(trusted_library(&libs).await);
    libs.untrust_source(
        "acme",
        TRUSTED,
        &[scarab_policy::library::TrustGrant::ForgeCredentials],
        None,
    )
    .await
    .unwrap();
    let exec = stack_with(inner.clone(), forge.clone(), &ledger_logs(), |f| {
        f.with_libraries(Arc::new(InMemoryDb::new()), libs.clone())
    });
    let err = exec
        .launch(&step_run("checkout/git"), &spec)
        .await
        .expect_err("no longer trusted");
    assert!(err.to_string().contains("no longer trusts"), "{err}");
    assert_eq!(forge.credential_calls(), 0);
    // A Run stored as fork-locked stays `read` even where its stored
    // access says `write`.
    let minting = Arc::new(FakeForge::new().with_minted_tokens());
    let exec = stack(inner.clone(), minting.clone(), &ledger_logs());
    let mut write = token_spec(ForgeToken::Write);
    write.forge_token.as_mut().unwrap().read_only = true;
    let handle = exec.launch(&step_run("push"), &write).await.unwrap();
    let launched = inner.launched_spec(&handle).unwrap().forge_token.unwrap();
    assert_eq!(launched.access, ForgeToken::Read);
    assert!(!launched
        .credential
        .unwrap()
        .token
        .starts_with("fake-write-token"));
}

/// A stored spec for the clone library's Step on a long-lived connection
/// (a Run from before migration 0090, when the clone library was trusted
/// by its name): the launch hands over nothing until the org trusts the
/// source the clone version was fetched from, and then hands the token over.
#[tokio::test]
async fn a_clone_library_launch_gets_the_long_lived_token_only_once_its_source_is_trusted() {
    use scarab_server::test_support::{CLONE_LIBRARY, CLONE_LIBRARY_SOURCE};
    let inner = Arc::new(FakeExecutor::new());
    let forge = Arc::new(FakeForge::new());
    let libs = Arc::new(InMemoryLibraries::new());
    libs.put_version(&LibraryVersion {
        repository_id: None,
        org: "acme".into(),
        content_hash: content_hash(CLONE_LIBRARY),
        content: CLONE_LIBRARY.into(),
        source: CLONE_LIBRARY_SOURCE.into(),
        name: "scarab-ci::source::clone".into(),
        fetched_by: "amy".into(),
        fetched_at: 1,
        requested_ref: None,
        resolved_commit: String::new(),
    })
    .await
    .unwrap();
    let mut spec = token_spec(ForgeToken::Read);
    spec.forge_token.as_mut().unwrap().trusted_library = Some(content_hash(CLONE_LIBRARY));
    let exec = stack_with(inner.clone(), forge.clone(), &ledger_logs(), |f| {
        f.with_libraries(Arc::new(InMemoryDb::new()), libs.clone())
    });
    let err = exec
        .launch(&step_run("checkout/git"), &spec)
        .await
        .expect_err("the clone library is not trusted by its name");
    assert!(err.to_string().contains("no longer trusts"), "{err}");

    libs.trust_source(&TrustedSource {
        repository_id: None,
        org: "acme".into(),
        source: scarab_policy::library::trust_key(CLONE_LIBRARY_SOURCE).into(),
        grant: scarab_policy::library::TrustGrant::ForgeCredentials,
        trusted_by: "amy".into(),
        trusted_at: 2,
        step_up_ref: Some("su-1".into()),
    })
    .await
    .unwrap();
    let handle = exec.launch(&step_run("checkout/git"), &spec).await.unwrap();
    assert!(inner
        .launched_spec(&handle)
        .unwrap()
        .forge_token
        .unwrap()
        .credential
        .is_some());
}

#[tokio::test]
async fn a_write_token_the_forge_cannot_mint_fails_the_launch() {
    let inner = Arc::new(FakeExecutor::new());
    let exec = stack(inner.clone(), Arc::new(FakeForge::new()), &ledger_logs());
    let err = exec
        .launch(&step_run("push"), &token_spec(ForgeToken::Write))
        .await
        .expect_err("no silent downgrade to read");
    assert!(err.to_string().contains("write"), "{err}");
}

#[tokio::test]
async fn steps_without_forge_token_pass_through_untouched() {
    let inner = Arc::new(FakeExecutor::new());
    let exec = stack(inner.clone(), Arc::new(FakeForge::new()), &ledger_logs());
    let mut spec = token_spec(ForgeToken::Read);
    spec.forge_token = None;
    spec.image = "busybox".into();
    let handle = exec.launch(&step_run("build"), &spec).await.unwrap();
    assert_eq!(inner.launched_spec(&handle).unwrap(), spec);
}

// ---------------------------------------------------------------------------
// A `registry_auth` Step (ADR-0018, amendment of 2026-11-12). Its credential
// resolution is tested in `libraries/build_library.rs`.
// ---------------------------------------------------------------------------

use scarab_testkit::FakeSecrets;

fn registry_spec() -> StepSpec {
    let mut spec = token_spec(ForgeToken::Read);
    spec.forge_token = None;
    spec.image = "moby/buildkit:rootless@sha256:abc".into();
    spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
        owner: "acme".into(),
        name: "web".into(),
        ..Default::default()
    });
    spec
}

// ---------------------------------------------------------------------------
// Environment re-admission before any credential (git-bug 66c0368).
// ---------------------------------------------------------------------------

/// A forge-token Step and a `registry_auth` Step of a deploy Run whose Project the
/// Environment no longer admits: in the production decorator order
/// (ForgeCredential outermost, SecretInjecting inside), re-admission refuses
/// the launch before a checkout token is minted or registry auth is fetched.
#[tokio::test]
async fn a_refused_readmission_mints_no_credential() {
    use scarab_project::EnvironmentProjectEligibility;
    use scarab_server::{LogService, SecretInjectingExecutor};
    use scarab_testkit::{InMemoryEnvironmentGovernance, InMemoryObjectStore};

    for spec in [token_spec(ForgeToken::Read), registry_spec()] {
        let db = Arc::new(InMemoryDb::new());
        let run = RunId("r1".into());
        db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
        db.set_run_deploy_context(
            &run,
            &scarab_engine::DeployContext {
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
        // `prod` admits only `checkout`, never `web`.
        let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_environment(
            "acme",
            "prod",
            EnvironmentProjectEligibility::Projects(vec!["checkout".into()]),
        ));
        let forge = Arc::new(FakeForge::new().with_minted_tokens());
        let inner = Arc::new(FakeExecutor::new());
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        let secret_logs = logs.clone();
        let exec = scarab_server::build_executor_stack(
            inner.clone(),
            logs,
            Arc::new(scarab_testkit::FakeClock::new(1_000)),
            {
                let (db, governance) = (db.clone(), governance.clone());
                move |ledger| {
                    SecretInjectingExecutor::new(
                        ledger,
                        db as Arc<dyn Db>,
                        Arc::new(FakeSecrets::new()),
                        secret_logs,
                    )
                    .with_environment_governance(governance)
                }
            },
            {
                let (db, forge) = (db.clone(), forge.clone());
                move |with_secrets, ledger_logs| {
                    ForgeCredentialExecutor::new(with_secrets, forge, ledger_logs)
                        .with_environment_governance(db, governance)
                }
            },
        );

        let launched = exec.launch(&step_run("checkout/git"), &spec).await;
        assert!(
            matches!(&launched, Err(scarab_engine::ExecError::Refused(r)) if r.contains("no longer eligible")),
            "{launched:?}"
        );
        assert_eq!(forge.credential_calls(), 0, "a credential was asked for");
        assert_eq!(forge.checkout_credentials_minted(), 0);
    }
}
