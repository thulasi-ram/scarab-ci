//! A Step given fewer credentials than its Pipeline declares says so
//! (git-bug 869e9e3): secrets, the forge token, the registry credential. (`injection.rs` tests the secrets decorator alone.)
//! The Run detail lists, on the Step and in the Run's roll-up, what was
//! withheld and why, and the launch logs a warning naming the Run and the
//! Step, once per Step.
//!
//! Each case goes through the real paths: a forge event creates the Run
//! (`trigger_run_from_event`), the scheduler launches its Steps through the
//! production executor stack (forge credentials over secrets over the value
//! ledger) on a fake backend, and the router serves `GET /v1/runs/{id}`.
//! The forge, the backend and the secret store are fakes. The ungoverned
//! case runs on Postgres as well (skipped without
//! `SCARAB_TEST_DATABASE_URL`), so a launch's record is read back from the
//! events table.

use std::io::Write;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{ExecState, Executor};
use scarab_engine::{Attempt, AttemptId, AttemptOutcome, Clock, Db, RunId, Scheduler, Timestamp};
use scarab_forge::{Event, RepoRef};
use scarab_identity::{ForkRunApproval, ForkRunApprovalStore};
use scarab_project::EnvironmentProtectionRules;
use scarab_server::forge_token::ForgeCredentialExecutor;
use scarab_server::{
    router, trigger_run_from_event, AdmissionPorts, AppState, LogService, SecretInjectingExecutor,
};
use scarab_testkit::{
    FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb, InMemoryEnvironmentGovernance,
    InMemoryLibraries, InMemoryObjectStore,
};

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";

/// An ordinary CI Pipeline: no Environment. `fetch` asks for a forge read
/// token. (A
/// Step that declares secrets, or the repository's own `registry_auth`
/// Step, is refused when the Run is created: flow audit S2, R2.)
const CI_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: fetch, image: busybox, command: ["true"], forge_token: read }
"#;

/// A deploy into `prod` that runs on pull requests too, and builds with the
/// build library, whose push Step asks for the registry credential.
const FORK_DEPLOY_YAML: &str = r#"
on:
  pull_request: {}
environment: prod
steps:
  - { id: ship, image: busybox, command: ["true"], secrets: [DEPLOY_TOKEN], forge_token: write }
  - id: image
    invoke: lib:scarab-ci::image::build
    with:
      image: "ghcr.io/acme/web:1"
      push: "true"
"#;

/// CI on pull requests, naming no Environment, whose Step asks for forge
/// write access: a fork's pull request gets `read`.
const FORK_CI_YAML: &str = r#"
on:
  pull_request: {}
steps:
  - { id: test, image: busybox, command: ["true"], forge_token: write }
"#;

/// A deploy into `prod` whose Step declares a secret no scope sets.
const MISSING_SECRET_YAML: &str = r#"
on:
  push: {}
environment: prod
steps:
  - { id: ship, image: busybox, command: ["true"], secrets: [DEPLOY_TOKEN] }
"#;

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    }
}

fn push() -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: repo(),
        r#ref: "refs/heads/main".into(),
        after: SHA.into(),
        message: "ship it".into(),
        before: String::new(),
        changed_paths: Default::default(),
    }
}

fn fork_pr() -> Event {
    Event::PullRequest {
        actor: "mallory".into(),
        actor_id: String::new(),
        repo: repo(),
        number: 7,
        head: SHA.into(),
        title: "fix".into(),
        base: "main".into(),
        head_branch: "feature".into(),
        fork: true,
    }
}

/// The store a case runs on.
enum Store {
    InMemory,
    Postgres,
}

struct Stack {
    db: Arc<dyn Db>,
    clock: Arc<FakeClock>,
    forge: Arc<FakeForge>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    libraries: Arc<InMemoryLibraries>,
    secrets: Arc<FakeSecrets>,
    backend: Arc<FakeExecutor>,
    /// The operator's placement config the credential layer reads.
    placement: Option<Arc<scarab_executor_k8s::PlacementConfig>>,
    app: axum::Router,
    /// Keeps the Postgres test database alive.
    _pg: Option<crate::common::TestDb>,
}

impl Stack {
    /// The stack on `store`, its forge serving `yaml` as `.scarab/ci.yaml`
    /// and minting short-lived tokens, `prod` admitting `acme/web` with
    /// `rules`. `None` when Postgres is asked for and not configured.
    async fn new(store: Store, yaml: &str, rules: EnvironmentProtectionRules) -> Option<Self> {
        let (db, pg): (Arc<dyn Db>, _) = match store {
            Store::InMemory => (Arc::new(InMemoryDb::new()), None),
            Store::Postgres => {
                let tdb = crate::common::migrated_db().await?;
                let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
                pg.migrate().await.unwrap();
                (pg, Some(tdb))
            }
        };
        let clock = Arc::new(FakeClock::new(1_000));
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            db.clone(),
        ));
        let app = router(AppState::new(db.clone(), clock.clone(), logs));
        let forge = FakeForge::new()
            .with_minted_tokens()
            .with_file(".scarab/ci.yaml", yaml)
            .with_commit("refs/heads/main", SHA);
        Some(Self {
            db,
            clock,
            forge: Arc::new(forge),
            governance: Arc::new(
                InMemoryEnvironmentGovernance::new()
                    .with_project_overlay("acme", "web", "prod", rules),
            ),
            libraries: Arc::new(InMemoryLibraries::new()),
            secrets: Arc::new(FakeSecrets::new()),
            backend: Arc::new(FakeExecutor::new()),
            placement: None,
            app,
            _pg: pg,
        })
    }

    /// The Run `event` creates.
    async fn trigger(&self, event: &Event) -> RunId {
        let runs = trigger_run_from_event(
            self.forge.as_ref(),
            self.db.as_ref(),
            self.clock.as_ref(),
            AdmissionPorts::governance(Some(self.governance.as_ref()))
                .with_libraries(self.libraries.as_ref()),
            event,
        )
        .await
        .expect("the Run is created");
        let refused = self
            .db
            .refused_runs_for_tenant("acme", "web", 1)
            .await
            .unwrap();
        let why: Vec<_> = refused.iter().map(|r| &r.message).collect();
        assert_eq!(runs.len(), 1, "refused: {why:?}");
        runs[0].clone()
    }

    /// The production executor stack over the fake backend.
    fn executor(&self) -> Arc<dyn Executor> {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        let placement = self.placement.clone();
        let (db, clock, secrets, governance, forge, libraries) = (
            self.db.clone(),
            self.clock.clone(),
            self.secrets.clone(),
            self.governance.clone(),
            self.forge.clone(),
            self.libraries.clone(),
        );
        let (db2, clock2, secrets2, governance2) = (
            db.clone(),
            clock.clone(),
            secrets.clone(),
            governance.clone(),
        );
        scarab_server::build_executor_stack(
            self.backend.clone(),
            logs.clone(),
            self.clock.clone(),
            move |ledger| {
                SecretInjectingExecutor::new(ledger, db, secrets, logs)
                    .with_environment_governance(governance)
                    .with_clock(clock)
            },
            move |with_secrets, ledger_logs| {
                let exec = ForgeCredentialExecutor::new(with_secrets, forge, ledger_logs)
                    .with_secrets(secrets2)
                    .with_libraries(db2.clone(), libraries)
                    .with_environment_governance(db2, governance2)
                    .with_clock(clock2);
                match placement {
                    Some(placement) => exec.with_placement(placement),
                    None => exec,
                }
            },
        )
    }

    /// Tick `run` once per entry of `outcomes`, the backend reporting that
    /// entry at the tick's poll, on a scheduler that says whether the server
    /// `collects` results.
    async fn tick_with(&self, run: &RunId, outcomes: &[ExecState], collects: bool) {
        let exec = self.executor();
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            exec.as_ref(),
            "sched",
        )
        .with_results_collected(collects);
        for outcome in outcomes {
            self.backend.script_outcome(outcome.clone());
            sched.tick(run).await.unwrap();
        }
    }

    /// Tick `run` `n` times, every launched Step succeeding.
    async fn tick(&self, run: &RunId, n: usize) -> Result<(), String> {
        let exec = self.executor();
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            exec.as_ref(),
            "sched",
        );
        for _ in 0..n {
            self.backend.script_outcome(ExecState::Succeeded);
            sched.tick(run).await.map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    async fn detail(&self, run: &RunId) -> Value {
        serde_json::from_str(&self.get(&format!("/v1/runs/{}", run.0)).await).unwrap()
    }

    /// What the server answers a GET of `uri`.
    async fn get(&self, uri: &str) -> String {
        let resp = self
            .app
            .clone()
            .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(bytes.to_vec()).unwrap()
    }
}

/// The `withheld` list of Step `id` in `detail`, as `(kind, cause, reason)`.
fn step_withheld(detail: &Value, id: &str) -> Vec<(String, String, String)> {
    let step = detail["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == id)
        .unwrap_or_else(|| panic!("no step `{id}` in {detail}"));
    step["withheld"]
        .as_array()
        .map(|list| {
            list.iter()
                .map(|w| {
                    (
                        w["kind"].as_str().unwrap().to_string(),
                        w["cause"].as_str().unwrap().to_string(),
                        w["reason"].as_str().unwrap().to_string(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The reason Step `id` gives for `kind` withheld for `cause`; panics,
/// naming what the Step does list, when it gives none.
fn reason(detail: &Value, id: &str, kind: &str, cause: &str) -> String {
    let list = step_withheld(detail, id);
    list.iter()
        .find(|(k, c, _)| k == kind && c == cause)
        .map(|(_, _, r)| r.clone())
        .unwrap_or_else(|| panic!("step `{id}` lists no {kind}/{cause}: {list:?}"))
}

/// The Steps the Run's roll-up names for `kind` and `cause`.
fn rolled_up(detail: &Value, kind: &str, cause: &str) -> Vec<String> {
    detail["withheld"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|w| w["kind"] == kind && w["cause"] == cause)
        .map(|w| {
            w["steps"]
                .as_array()
                .unwrap()
                .iter()
                .map(|s| s.as_str().unwrap().to_string())
                .collect()
        })
        .unwrap_or_default()
}

/// A Run that names no Environment: `fetch`'s read token cannot be minted
/// (F2). On both
/// stores, so a launch's record is read back from the events table.
async fn an_ungoverned_run_says_what_its_steps_are_withheld(store: Store) {
    let Some(s) = Stack::new(store, CI_YAML, Default::default()).await else {
        return;
    };
    s.forge.fail_checkout_credentials(true);
    let run = s.trigger(&push()).await;
    s.tick(&run, 4).await.unwrap();
    let detail = s.detail(&run).await;

    let forge = reason(&detail, "fetch", "forge_token", "unavailable");
    assert!(forge.contains("no read token"), "{forge}");
    assert!(
        !forge.contains("credential material"),
        "the forge's error stays in the log: {forge}"
    );
    // Not fork code: no fork notice.
    assert!(detail.get("secrets_withheld").is_none(), "{detail}");
    assert_eq!(rolled_up(&detail, "forge_token", "unavailable"), ["fetch"]);
}

#[tokio::test]
async fn an_ungoverned_run_says_what_its_steps_are_withheld_in_memory() {
    an_ungoverned_run_says_what_its_steps_are_withheld(Store::InMemory).await;
}

#[tokio::test]
async fn an_ungoverned_run_says_what_its_steps_are_withheld_on_postgres() {
    an_ungoverned_run_says_what_its_steps_are_withheld(Store::Postgres).await;
}

/// A fork's pull request into a deploy Pipeline: `ship` gets none of its
/// secrets (S1) and `read` for the
/// `write` it asks (F1); the build library's push Step gets no registry
/// credential (R1). The Run's roll-up names each, all for the cause
/// `fork_code`.
#[tokio::test]
async fn a_governed_fork_run_lists_everything_withheld_as_fork_code() {
    let s = Stack::new(Store::InMemory, FORK_DEPLOY_YAML, Default::default())
        .await
        .unwrap();
    s.install_build_library().await;
    let run = s.trigger(&fork_pr()).await;
    s.tick(&run, 4).await.unwrap();
    let detail = s.detail(&run).await;

    assert_eq!(detail["secrets_withheld"], true, "{detail}");
    let secrets = reason(&detail, "ship", "secrets", "fork_code");
    assert!(secrets.contains("`DEPLOY_TOKEN`"), "{secrets}");
    let write = reason(&detail, "ship", "forge_token", "fork_code");
    assert!(write.contains("`forge_token: write`"), "{write}");
    reason(&detail, PUSH_STEP, "registry_credential", "fork_code");
    assert_eq!(rolled_up(&detail, "secrets", "fork_code"), ["ship"]);
    assert_eq!(rolled_up(&detail, "forge_token", "fork_code"), ["ship"]);
    assert_eq!(
        rolled_up(&detail, "registry_credential", "fork_code"),
        [PUSH_STEP]
    );
}

/// A declared secret set in no scope: the scheduler tries the launch again at
/// each tick, then fails the Step, and the Step names the secret (S3), once
/// however often the launch is tried: as withheld, as what holds the Attempt
/// back while it is tried, and as why the Step failed.
#[tokio::test]
async fn a_missing_secret_is_named_on_its_step() {
    let s = Stack::new(Store::InMemory, MISSING_SECRET_YAML, Default::default())
        .await
        .unwrap();
    let run = s.trigger(&push()).await;
    // The scheduler isolates the failed launch from the tick and, holding no
    // claim, tries it again at each one.
    let exec = s.executor();
    let sched = Scheduler::new(
        s.db.as_ref(),
        s.clock.as_ref() as &dyn Clock,
        exec.as_ref(),
        "sched",
    )
    .with_outbox_visibility_ms(0);
    for _ in 1..scarab_engine::REFUSED_LAUNCH_TRIES {
        sched.tick(&run).await.unwrap();
    }
    let ship =
        s.db.steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .find(|st| st.step.0 == "ship")
            .unwrap();
    assert_eq!(
        s.backend.launch_count(&FakeExecutor::handle_for(&ship)),
        0,
        "the step is not started"
    );
    let detail = s.detail(&run).await;
    let list = step_withheld(&detail, "ship");
    assert_eq!(list.len(), 1, "{list:?}");
    let (kind, cause, why) = &list[0];
    assert_eq!((kind.as_str(), cause.as_str()), ("secrets", "not_set"));
    assert!(
        why.contains("`DEPLOY_TOKEN`") && why.contains("Environment `prod`"),
        "{why}"
    );
    let attempt = |detail: &Value| {
        let steps = detail["steps"].as_array().unwrap();
        let ship = steps.iter().find(|st| st["id"] == "ship").unwrap();
        ship["attempt_list"][0].clone()
    };
    let waiting = attempt(&detail);
    assert_eq!(waiting["held_by"]["reason"], "SecretNotSet", "{waiting}");
    assert_eq!(waiting["held_by"]["message"], why.as_str(), "{waiting}");

    for _ in 0..2 {
        sched.tick(&run).await.unwrap();
    }
    let ended = attempt(&s.detail(&run).await);
    assert_eq!(ended["failure"], "config", "{ended}");
    assert!(ended["held_by"].is_null(), "{ended}");
    let detail = ended["failure_detail"].as_str().unwrap();
    assert!(detail.starts_with(why.as_str()), "{detail}");
}

/// Two Steps, no Environment: what a Run an earlier release stored is
/// written over `publish`'s stored spec.
const OLD_RUN_YAML: &str = r#"
on:
  push: {}
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: publish, image: busybox, command: ["true"], needs: [build] }
"#;

/// `publish`'s latest Attempt of `run` succeeded, launched with no secret
/// and no registry credential.
async fn launched_as_before(s: &Stack, run: &RunId, take: &str) {
    let publish = scarab_engine::StepId("publish".into());
    let attempts = s.db.attempts_of_step(run, &publish).await.unwrap();
    let last = attempts
        .last()
        .unwrap_or_else(|| panic!("{take}: never tried"));
    assert_eq!(last.failure, None, "{take}: {:?}", last.failure_detail);
    let handle =
        scarab_engine::ports::ExecHandle(format!("fake://{}/publish/{}", run.0, last.id.0));
    let launched = s
        .backend
        .launched_spec(&handle)
        .unwrap_or_else(|| panic!("{take}: not launched"));
    assert!(launched.resolved_secrets.is_empty(), "{take}");
    assert!(
        !launched.env.iter().any(|(k, _)| k == "NPM_TOKEN"),
        "{take}: {:?}",
        launched.env
    );
    let auth = launched.registry_auth.unwrap();
    assert_eq!(
        (auth.registry_auth_json, auth.derived_auth),
        (None, None),
        "{take}"
    );
}

/// Flow audit S2 and R2 refuse, at Run creation, a Step that declares
/// secrets in a Run no Environment governs, and the repository's own
/// `registry_auth` Step. A Run created before the upgrade is not stranded:
/// its next Step launches as it did (no secrets, no registry credential)
/// and the Run page says why, and so does a rerun of that Step after the
/// Run finished. On Postgres, where the stored spec is written over as an
/// earlier release stored it.
#[tokio::test]
async fn a_run_stored_before_the_s2_and_r2_refusals_launches_as_it_did() {
    use scarab_secrets::{Secret, SecretProvider, SecretScope};
    let Some(s) = Stack::new(Store::Postgres, OLD_RUN_YAML, Default::default()).await else {
        return;
    };
    for (scope, key, value) in [
        (
            SecretScope::Org { org: "acme".into() },
            "NPM_TOKEN",
            b"npm-s3cr3t".to_vec(),
        ),
        (
            SecretScope::Repo {
                org: "acme".into(),
                repo: "web".into(),
            },
            "REGISTRY_AUTH",
            br#"{"auths":{"registry.corp":{"auth":"eDp5"}}}"#.to_vec(),
        ),
    ] {
        s.secrets
            .put(
                &scope,
                Secret {
                    key: key.into(),
                    value,
                },
            )
            .await
            .unwrap();
    }
    let run = s.trigger(&push()).await;
    // In flight: `build` runs, then the servers roll.
    s.tick(&run, 1).await.unwrap();
    let publish = scarab_engine::StepId("publish".into());
    let mut spec = s.db.step_spec(&run, &publish).await.unwrap().unwrap();
    spec.secrets = vec![scarab_pipeline::SecretRef::file_and_env("NPM_TOKEN")];
    spec.registry_auth = Some(scarab_engine::RegistryAuthConfig {
        owner: "acme".into(),
        name: "web".into(),
        ..Default::default()
    });
    let pool = &s._pg.as_ref().unwrap().pool;
    sqlx::query("UPDATE step_runs SET spec = $1 WHERE run_id = $2 AND step_id = 'publish'")
        .bind(serde_json::to_value(&spec).unwrap())
        .bind(&run.0)
        .execute(pool)
        .await
        .unwrap();

    s.tick(&run, 4).await.unwrap();
    assert_eq!(
        s.db.run_status(&run).await.unwrap(),
        Some(scarab_engine::RunStatus::Succeeded)
    );
    launched_as_before(&s, &run, "in flight").await;
    let detail = s.detail(&run).await;
    let secrets = reason(&detail, "publish", "secrets", "no_environment");
    assert!(
        secrets.contains("names no Environment") && secrets.contains("`NPM_TOKEN`"),
        "{secrets}"
    );
    // The repository wrote `publish`: the notice blames no library.
    let registry = reason(&detail, "publish", "registry_credential", "not_trusted");
    assert!(
        registry.contains("written in the repository") && !registry.contains("library is not"),
        "{registry}"
    );

    // A rerun of the old Run's Step launches its stored spec the same way.
    scarab_engine::rerun_step(s.db.as_ref(), s.clock.as_ref(), &run, &publish, None)
        .await
        .unwrap();
    s.tick(&run, 4).await.unwrap();
    assert_eq!(
        s.db.run_status(&run).await.unwrap(),
        Some(scarab_engine::RunStatus::Succeeded)
    );
    assert_eq!(
        s.db.attempts_of_step(&run, &publish).await.unwrap().len(),
        2
    );
    launched_as_before(&s, &run, "rerun").await;
}

// ---------------------------------------------------------------------------
// The registry credential of the build library's push Step
// ---------------------------------------------------------------------------

const BUILD: &str = include_str!("../../../../scarab-testkit/fixtures/libraries/build.yaml");
const BUILD_SOURCE: &str =
    "github.com/scarab-ci/image//build.yaml@1111111111111111111111111111111111111111";
const BUILD_NAME: &str = "scarab-ci::image::build";

/// The build library, pushing, in a Pipeline that names `environment`.
fn build_yaml(environment: Option<&str>) -> String {
    build_yaml_pushing(environment, true)
}

/// The build library with `push`, in a Pipeline that names `environment`.
fn build_yaml_pushing(environment: Option<&str>, push: bool) -> String {
    let environment = environment
        .map(|e| format!("environment: {e}\n"))
        .unwrap_or_default();
    format!(
        r#"
on:
  push: {{}}
{environment}steps:
  - id: image
    invoke: lib:{BUILD_NAME}
    with:
      image: "ghcr.io/acme/web:${{{{ event.sha }}}}"
      push: {push}
"#
    )
}

/// The push Step the build library inlines.
const PUSH_STEP: &str = "image/push";

/// The build Step the build library inlines, for the node's own platform.
const BUILD_STEP: &str = "image/build[arch=native]";

impl Stack {
    /// Install the build library in `acme` and trust its source for the
    /// build sandbox and with the registry credential.
    async fn install_build_library(&self) {
        self.install_build_library_trusted(&[
            TrustGrant::BuildSandbox,
            TrustGrant::RegistryCredential,
        ])
        .await;
    }

    /// Install the build library in `acme` and trust its source with
    /// `grants`.
    async fn install_build_library_trusted(&self, grants: &[TrustGrant]) {
        use scarab_policy::library::{
            content_hash, LibraryStore, LibraryVersion, NewInstallation, Replaces,
        };
        self.libraries
            .put_version(&LibraryVersion {
                repository_id: None,
                org: "acme".into(),
                content_hash: content_hash(BUILD),
                content: BUILD.into(),
                source: BUILD_SOURCE.into(),
                name: BUILD_NAME.into(),
                fetched_by: "amy".into(),
                fetched_at: 1,
                requested_ref: None,
                resolved_commit: String::new(),
            })
            .await
            .unwrap();
        self.libraries
            .install(
                &NewInstallation {
                    org: "acme".into(),
                    name: BUILD_NAME.into(),
                    content_hash: content_hash(BUILD),
                    installed_by: "amy".into(),
                    installed_at: 1,
                    step_up_ref: None,
                    requested_ref: None,
                    resolved_commit: String::new(),
                },
                &Replaces::Nothing,
            )
            .await
            .unwrap();
        for &grant in grants {
            self.libraries
                .trust_source(&scarab_policy::library::TrustedSource {
                    repository_id: None,
                    org: "acme".into(),
                    source: trust_key(BUILD_SOURCE).into(),
                    grant,
                    trusted_by: "amy".into(),
                    trusted_at: 2,
                    step_up_ref: Some("su-1".into()),
                })
                .await
                .unwrap();
        }
    }
}

use scarab_policy::library::{trust_key, LibraryStore, TrustGrant};

/// A trusted push Step with no `REGISTRY_AUTH` set gets no credential
/// (R5). In a Run created before the org revoked the library's trust and
/// launched after, the push Step launches with no credential, succeeds
/// (the Run pushes nothing it could not), and says why (flow audit R3).
#[tokio::test]
async fn a_push_step_says_why_it_gets_no_registry_credential() {
    let s = Stack::new(Store::InMemory, &build_yaml(None), Default::default())
        .await
        .unwrap();
    s.install_build_library().await;
    let run = s.trigger(&push()).await;
    s.tick(&run, 4).await.unwrap();
    let detail = s.detail(&run).await;
    let none = reason(&detail, PUSH_STEP, "registry_credential", "not_set");
    assert!(
        none.contains("no `REGISTRY_AUTH` is set for this repository or its org")
            && none.ends_with("; a push from it fails at the registry"),
        "{none}"
    );

    // A Run created while the library was trusted, launched after the org
    // revoked the trust.
    let run = s.trigger(&push()).await;
    s.libraries
        .untrust_source(
            "acme",
            trust_key(BUILD_SOURCE),
            &[TrustGrant::RegistryCredential],
            None,
        )
        .await
        .unwrap();
    s.tick(&run, 4).await.unwrap();
    let attempts =
        s.db.attempts_of_step(&run, &scarab_engine::StepId(PUSH_STEP.into()))
            .await
            .unwrap();
    let last = attempts.last().expect("the push Step was tried");
    assert_eq!(last.failure, None, "{:?}", last.failure_detail);
    let detail = s.detail(&run).await;
    let why = reason(&detail, PUSH_STEP, "registry_credential", "not_trusted");
    assert!(
        why.contains("no longer trusts")
            && why.ends_with(
                "registry credential, so it gets none; a push from it fails at the registry"
            ),
        "{why}"
    );
    assert_eq!(
        rolled_up(&detail, "registry_credential", "not_trusted"),
        [PUSH_STEP]
    );
}

/// A push Step routed to a placement profile that carries its registry
/// login (`registry_auth_only`, the documented route to Amazon ECR, which
/// needs no `REGISTRY_AUTH` at any scope) is not told it has no credential
/// (GH 320). Without such a profile the notice stays.
#[tokio::test]
async fn a_push_step_whose_profile_carries_its_login_is_not_told_it_has_none() {
    let yaml = format!(
        r#"
on:
  push: {{}}
steps:
  - id: image
    invoke: lib:{BUILD_NAME}
    placement_profiles:
      push: [ecr-push]
    with:
      image: "ghcr.io/acme/web:${{{{ event.sha }}}}"
      push: true
"#
    );
    let mut s = Stack::new(Store::InMemory, &yaml, Default::default())
        .await
        .unwrap();
    s.placement = Some(Arc::new(scarab_executor_k8s::PlacementConfig {
        profiles: vec![scarab_pipeline::PlacementProfile {
            name: "ecr-push".into(),
            default: false,
            k8s: Some(serde_json::json!({"spec": {"serviceAccountName": "ecr-pusher"}})),
            registry_auth_only: true,
            privileged_only: false,
            allow_fork_code: None,
            only_for: None,
        }],
        ..Default::default()
    }));
    s.install_build_library().await;
    let run = s.trigger(&push()).await;
    s.tick(&run, 4).await.unwrap();
    let detail = s.detail(&run).await;
    let registry: Vec<_> = step_withheld(&detail, PUSH_STEP)
        .into_iter()
        .filter(|(kind, _, _)| kind == "registry_credential")
        .collect();
    assert_eq!(registry, [], "{detail}");

    // A server whose placement config has no such profile.
    s.placement = Some(Arc::new(scarab_executor_k8s::PlacementConfig::default()));
    let run = s.trigger(&push()).await;
    s.tick(&run, 4).await.unwrap();
    let detail = s.detail(&run).await;
    reason(&detail, PUSH_STEP, "registry_credential", "not_set");
}

/// The build library from a source the org trusts for the build sandbox
/// only (owner decision 2026-12-06). With `push: false` the push Step
/// asks for no registry credential: it launches, and neither it nor the
/// Run lists a registry credential withheld. With `push: true` it asks,
/// and the Run page still says the library is not trusted with one.
#[tokio::test]
async fn a_build_with_push_false_asks_for_no_registry_credential() {
    for pushing in [false, true] {
        let s = Stack::new(
            Store::InMemory,
            &build_yaml_pushing(None, pushing),
            Default::default(),
        )
        .await
        .unwrap();
        s.install_build_library_trusted(&[TrustGrant::BuildSandbox])
            .await;
        let run = s.trigger(&push()).await;
        s.tick(&run, 4).await.unwrap();
        let attempts =
            s.db.attempts_of_step(&run, &scarab_engine::StepId(PUSH_STEP.into()))
                .await
                .unwrap();
        let last = attempts.last().expect("the push Step launched");
        assert_eq!(
            last.failure, None,
            "push={pushing}: {:?}",
            last.failure_detail
        );
        let handle =
            scarab_engine::ports::ExecHandle(format!("fake://{}/{PUSH_STEP}/{}", run.0, last.id.0));
        let launched = s.backend.launched_spec(&handle).expect("launched");
        assert_eq!(launched.registry_auth.is_some(), pushing, "push={pushing}");
        let detail = s.detail(&run).await;
        let registry: Vec<_> = step_withheld(&detail, PUSH_STEP)
            .into_iter()
            .filter(|(kind, _, _)| kind == "registry_credential")
            .collect();
        if pushing {
            let why = reason(&detail, PUSH_STEP, "registry_credential", "not_trusted");
            assert!(why.contains("not one the org trusts"), "{why}");
            assert_eq!(
                rolled_up(&detail, "registry_credential", "not_trusted"),
                [PUSH_STEP]
            );
        } else {
            assert!(registry.is_empty(), "{registry:?}");
            assert!(
                rolled_up(&detail, "registry_credential", "not_trusted").is_empty(),
                "{detail}"
            );
        }
    }
}

/// A library from a source the org has not trusted with the registry
/// credential: its `registry_auth` Step is admitted, launches with no
/// credential, and the Run page says why (flow audit R2: only the
/// repository's own Step is refused). The same Step skipped by its `when:`
/// never launches and lists nothing withheld.
#[tokio::test]
async fn an_untrusted_librarys_registry_step_runs_without_a_credential_and_a_skipped_one_says_nothing(
) {
    use scarab_policy::library::{content_hash, LibraryVersion, NewInstallation, Replaces};
    const LIB: &str = "kind: library\ninterface:\n  inputs:\n    - { name: push, type: boolean, required: false, default: false }\nsteps:\n  - { id: p, image: busybox, command: [\"true\"], registry_auth: true, when: inputs.push }\n";
    const SOURCE: &str = "github.com/acme/libs//push.yaml@1111111111111111111111111111111111111111";
    const YAML: &str = "on: { push: {} }\nsteps:\n  - { id: on, invoke: \"lib:acme::push\", with: { push: true } }\n  - { id: off, invoke: \"lib:acme::push\" }\n";
    let s = Stack::new(Store::InMemory, YAML, Default::default())
        .await
        .unwrap();
    s.libraries
        .put_version(&LibraryVersion {
            repository_id: None,
            org: "acme".into(),
            content_hash: content_hash(LIB),
            content: LIB.into(),
            source: SOURCE.into(),
            name: "acme::push".into(),
            fetched_by: "amy".into(),
            fetched_at: 1,
            requested_ref: None,
            resolved_commit: String::new(),
        })
        .await
        .unwrap();
    s.libraries
        .install(
            &NewInstallation {
                org: "acme".into(),
                name: "acme::push".into(),
                content_hash: content_hash(LIB),
                installed_by: "amy".into(),
                installed_at: 1,
                step_up_ref: None,
                requested_ref: None,
                resolved_commit: String::new(),
            },
            &Replaces::Nothing,
        )
        .await
        .unwrap();
    let run = s.trigger(&push()).await;
    s.tick(&run, 4).await.unwrap();
    assert_eq!(
        s.db.run_status(&run).await.unwrap(),
        Some(scarab_engine::RunStatus::Succeeded)
    );
    let detail = s.detail(&run).await;
    let why = reason(&detail, "on/p", "registry_credential", "not_trusted");
    assert!(why.contains("not one the org trusts"), "{why}");
    let off = detail["steps"]
        .as_array()
        .unwrap()
        .iter()
        .find(|st| st["id"] == "off/p")
        .unwrap();
    assert_eq!(off["status"], "skipped", "{off}");
    assert!(step_withheld(&detail, "off/p").is_empty(), "{detail}");
    assert_eq!(
        rolled_up(&detail, "registry_credential", "not_trusted"),
        ["on/p"]
    );
}

/// In a Run of an Environment with approvers, a push Step no approval
/// admits yet resolves the repository's `REGISTRY_AUTH`, not the
/// Environment's (R4).
#[tokio::test]
async fn a_push_step_before_approval_says_it_gets_the_repository_credential() {
    use scarab_secrets::{Secret, SecretProvider, SecretScope};
    let rules = EnvironmentProtectionRules {
        approvers: vec!["amy".into()],
        ..Default::default()
    };
    let s = Stack::new(Store::InMemory, &build_yaml(Some("prod")), rules)
        .await
        .unwrap();
    s.install_build_library().await;
    s.secrets
        .put(
            &SecretScope::Repo {
                org: "acme".into(),
                repo: "web".into(),
            },
            Secret {
                key: "REGISTRY_AUTH".into(),
                value: br#"{"auths":{}}"#.to_vec(),
            },
        )
        .await
        .unwrap();
    let run = s.trigger(&push()).await;
    s.tick(&run, 4).await.unwrap();
    let detail = s.detail(&run).await;
    let before = reason(&detail, PUSH_STEP, "registry_credential", "before_approval");
    assert!(
        before.contains("Environment `prod`") && before.contains("the repository's"),
        "{before}"
    );
    assert!(
        !step_withheld(&detail, PUSH_STEP)
            .iter()
            .any(|(_, c, _)| c == "not_set"),
        "the repository's value resolved: {detail}"
    );
}

// ---------------------------------------------------------------------------
// What a Step was given
// ---------------------------------------------------------------------------

/// A Step's latest Attempt says which credentials it was launched with, by
/// name: a secret, a forge token and where the registry credential is from. A
/// Step given none says nothing and leaves no event. No value is on the Run
/// page or in the Run's events.
/// Kills: a record of what the Pipeline asks for, made before each credential
/// is decided; a value beside its name.
#[tokio::test]
async fn a_step_says_which_credentials_it_was_given_and_no_value() {
    let yaml = format!(
        r#"
on:
  push: {{}}
environment: prod
steps:
  - {{ id: plain, image: busybox, command: ["true"] }}
  - {{ id: ship, image: busybox, command: ["true"], secrets: [DEPLOY_TOKEN], forge_token: write }}
  - id: image
    invoke: lib:{BUILD_NAME}
    with: {{ image: "ghcr.io/acme/web:1", push: true }}
"#
    );
    // `forge_token: write` needs an Environment that limits its refs.
    let rules = EnvironmentProtectionRules {
        allowed_refs: vec!["refs/heads/main".into()],
        ..Default::default()
    };
    let mut s = Stack::new(Store::InMemory, &yaml, rules).await.unwrap();
    s.install_build_library().await;
    let org = scarab_secrets::SecretScope::Org { org: "acme".into() };
    s.secrets = Arc::new(
        FakeSecrets::new()
            .with_secret(&org, "DEPLOY_TOKEN", b"deploy-token-value")
            .with_secret(
                &org,
                "REGISTRY_AUTH",
                br#"{"auths":{"registry.corp":{"auth":"cmVnaXN0cnktdmFsdWU="}}}"#,
            ),
    );
    let run = s.trigger(&push()).await;
    s.tick(&run, 8).await.unwrap();

    let detail = s.detail(&run).await;
    let given = |id: &str| -> Value {
        let steps = detail["steps"].as_array().unwrap();
        let step = steps.iter().find(|st| st["id"] == id);
        step.unwrap_or_else(|| panic!("no step `{id}` in {detail}"))["credentials"].clone()
    };
    assert_eq!(
        given("ship"),
        serde_json::json!({
            "secrets": ["DEPLOY_TOKEN"],
            "forge_token": { "repository": "acme/web", "access": "write", "minted": true }
        })
    );
    assert_eq!(
        given(PUSH_STEP),
        serde_json::json!({ "registry_credential": "secret" })
    );
    assert_eq!(given("plain"), Value::Null);

    let events = s.get(&format!("/v1/runs/{}/events", run.0)).await;
    assert_eq!(events.matches("StepCredentials").count(), 2, "{events}");
    for value in [
        "deploy-token-value",
        "cmVnaXN0cnktdmFsdWU",
        "fake-token-",
        "fake-write-token-",
    ] {
        assert!(!events.contains(value), "{value}: {events}");
        assert!(!detail.to_string().contains(value), "{value}: {detail}");
    }
}

/// The record is written before the backend starts the Step. While the event
/// log refuses it, the Step does not start; and a launch the backend fails
/// and the scheduler tries again leaves one record, not one for each try.
/// Kills: a Step that runs with credentials nobody recorded; an entry for
/// each try.
#[tokio::test]
async fn a_step_does_not_start_until_what_it_is_given_is_recorded() {
    let Some(mut s) = Stack::new(Store::Postgres, MISSING_SECRET_YAML, Default::default()).await
    else {
        return;
    };
    let org = scarab_secrets::SecretScope::Org { org: "acme".into() };
    s.secrets = Arc::new(FakeSecrets::new().with_secret(&org, "DEPLOY_TOKEN", b"deploy-token"));
    let pool = s._pg.as_ref().unwrap().pool.clone();
    // The sequence counts the refused writes: it is not rolled back.
    for sql in [
        "CREATE SEQUENCE refused",
        "CREATE FUNCTION refuse_record() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN PERFORM nextval('refused'); RAISE EXCEPTION 'refused by the test'; END $$",
        "CREATE TRIGGER refuse_record BEFORE INSERT ON events FOR EACH ROW
         WHEN (NEW.payload->'Raw'->>'event' = 'StepCredentials')
         EXECUTE FUNCTION refuse_record()",
    ] {
        sqlx::query(sql).execute(&pool).await.unwrap();
    }
    let run = s.trigger(&push()).await;
    let exec = s.executor();
    let sched = Scheduler::new(
        s.db.as_ref(),
        s.clock.as_ref() as &dyn Clock,
        exec.as_ref(),
        "sched",
    )
    .with_outbox_visibility_ms(0);
    s.backend.script_outcome(ExecState::Running);
    sched.tick(&run).await.unwrap();
    let refused: bool = sqlx::query_scalar("SELECT is_called FROM refused")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(refused, "the launch was tried");
    let steps = s.db.steps_of_run(&run).await.unwrap();
    let ship = FakeExecutor::handle_for(&steps[0]);
    assert_eq!(s.backend.launch_count(&ship), 0, "nothing is started");

    sqlx::query("DROP TRIGGER refuse_record ON events")
        .execute(&pool)
        .await
        .unwrap();
    let recorded = || async {
        let count: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM events
             WHERE run_id = $1 AND payload->'Raw'->>'event' = 'StepCredentials'",
        )
        .bind(&run.0)
        .fetch_one(&pool)
        .await
        .unwrap();
        count
    };
    s.backend
        .fail_launches([scarab_engine::ExecError::Other("no node".into())]);
    sched.tick(&run).await.unwrap();
    assert_eq!((recorded().await, s.backend.launch_count(&ship)), (1, 0));
    sched.tick(&run).await.unwrap();
    assert_eq!((recorded().await, s.backend.launch_count(&ship)), (1, 1));
}

// ---------------------------------------------------------------------------
// The warning
// ---------------------------------------------------------------------------

/// A writer the test reads back.
#[derive(Clone, Default)]
pub(super) struct Captured(Arc<Mutex<Vec<u8>>>);

impl Write for Captured {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Captured {
    /// Everything logged since the last call.
    pub(super) fn take(&self) -> String {
        let bytes = std::mem::take(&mut *self.0.lock().unwrap());
        String::from_utf8_lossy(&bytes).into_owned()
    }

    fn lines(&self) -> Vec<String> {
        String::from_utf8_lossy(&self.0.lock().unwrap())
            .lines()
            .filter(|l| l.contains("less than its pipeline declares"))
            .map(str::to_string)
            .collect()
    }
}

/// The one test of the log line, shared by every path: it is a WARN naming
/// the Run, the Step and the reason, logged at the Step's first Attempt and
/// not again at its second (the model's defect 1: it repeated at every
/// retry).
#[tokio::test]
async fn the_warning_names_run_and_step_once_per_step() {
    let out = Captured::default();
    let writer = out.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let s = Stack::new(Store::InMemory, FORK_CI_YAML, Default::default())
        .await
        .unwrap();
    let run = s.trigger(&fork_pr()).await;
    s.tick(&run, 2).await.unwrap();
    let first = out.lines();
    assert_eq!(first.len(), 1, "forge write access: {first:#?}");
    for line in &first {
        assert!(
            line.contains(" WARN ")
                && line.contains(&format!("run={}", run.0))
                && line.contains("step=test")
                && line.contains("attempt=1")
                && line.contains("reason="),
            "{line}"
        );
    }

    // The second Attempt of the same Step: no new warning.
    let mut step =
        s.db.steps_of_run(&run)
            .await
            .unwrap()
            .into_iter()
            .find(|st| st.step.0 == "test")
            .unwrap();
    step.attempts = vec![Attempt {
        id: AttemptId("a2".into()),
        started_at: Timestamp(2_000),
        failure: None,
        failure_detail: None,
        outcome: AttemptOutcome::Running,
        exit_code: None,
        allowed_failure: false,
    }];
    let spec = s.db.step_spec(&run, &step.step).await.unwrap().unwrap();
    s.executor().launch(&step, &spec).await.unwrap();
    assert_eq!(out.lines(), first, "no warning at the second Attempt");
}

// Attack: a fork's Run stored before the operator's config gave `deployer` a
// ServiceAccount (or before Run creation checked it) is rerun. Safe outcome:
// the launch asks again, and the Step fails with no Pod, also once somebody
// released the Run's Fork Run approval. The repository's own Run launches
// with the same profile (git-bug 952b9d8).
#[tokio::test]
async fn a_stored_fork_run_does_not_launch_with_a_profile_forks_may_not_have() {
    let yaml = "on: { push: {}, pull_request: {} }\nsteps:\n  \
                - { id: ship, image: busybox, placement_profiles: [deployer] }\n";
    let mut s = Stack::new(Store::InMemory, yaml, Default::default())
        .await
        .unwrap();
    let fork = s.trigger(&fork_pr()).await;
    let own = s.trigger(&push()).await;
    let approval = scarab_testkit::InMemoryForkRunApproval::new();
    approval
        .put_fork_run_approval(
            "acme",
            ForkRunApproval::default(),
            ForkRunApproval::All,
            "seed",
            0,
            None,
        )
        .await
        .unwrap();
    // Another pull request, so neither Run replaces the other.
    let mut second = fork_pr();
    if let Event::PullRequest { number, .. } = &mut second {
        *number = 8;
    }
    let released = trigger_run_from_event(
        s.forge.as_ref(),
        s.db.as_ref(),
        s.clock.as_ref(),
        AdmissionPorts {
            fork_run_approval: Some(&approval),
            ..AdmissionPorts::default()
        },
        &second,
    )
    .await
    .unwrap()
    .remove(0);
    s.tick(&released, 2).await.unwrap();
    let steps = s.db.steps_of_run(&released).await.unwrap();
    let gate = steps.iter().find(|s| s.is_gate()).expect("the gate");
    scarab_engine::release_gate(s.db.as_ref(), s.clock.as_ref(), &released, &gate.step, None)
        .await
        .unwrap();
    s.placement = Some(Arc::new(
        serde_json::from_value(serde_json::json!({ "profiles": [
            { "name": "deployer", "k8s": { "spec": { "serviceAccountName": "prod-sa" } } }
        ] }))
        .unwrap(),
    ));
    s.tick(&fork, 4).await.unwrap();
    s.tick(&released, 4).await.unwrap();
    s.tick(&own, 4).await.unwrap();

    for (run, case) in [(&fork, "no gate"), (&released, "released")] {
        let steps = s.db.steps_of_run(run).await.unwrap();
        let step = steps.iter().find(|s| s.step.0 == "ship").unwrap();
        let attempt = step.attempts.last().expect(case);
        assert_eq!(
            attempt.failure,
            Some(scarab_engine::FailureKind::Config),
            "{case}"
        );
        let why = attempt.failure_detail.as_deref().unwrap_or_default();
        assert!(
            why.contains("`deployer`") && why.contains("from a fork") && !why.contains("prod-sa"),
            "{case}: {why}"
        );
    }
    assert_eq!(
        s.db.run_status(&own).await.unwrap(),
        Some(scarab_engine::RunStatus::Succeeded)
    );
}

/// git-bug dfa1b5f: with the backend making build Pods for BuildKit's
/// process sandbox (`scarab.build.processSandbox` on), a build Step that
/// succeeds without the build library's `process_sandbox` result says its
/// library did not confirm the sandbox, on the Step and in the Run's
/// roll-up. One that wrote `{"confirmed": true}` says nothing, and with the
/// sandbox off no Step does. The push Step, not a `rootless-buildkit` Step,
/// never does. Through the production executor stack, so a decorator that
/// does not forward the setting fails it.
#[tokio::test]
async fn a_build_library_that_did_not_confirm_the_process_sandbox_is_named() {
    // (the backend makes Pods for the sandbox, the build wrote the result,
    // the notice).
    for (on, confirmed, notice) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let s = Stack::new(
            Store::InMemory,
            &build_yaml_pushing(None, false),
            Default::default(),
        )
        .await
        .unwrap();
        s.install_build_library_trusted(&[TrustGrant::BuildSandbox])
            .await;
        s.backend.set_buildkit_process_sandbox(on);
        if confirmed {
            s.backend.set_results(
                BUILD_STEP,
                [(
                    scarab_pipeline::PROCESS_SANDBOX_RESULT.to_string(),
                    serde_json::json!({ "confirmed": true }),
                )]
                .into(),
            );
        }
        let run = s.trigger(&push()).await;
        s.tick(&run, 4).await.unwrap();
        assert_eq!(
            s.db.run_status(&run).await.unwrap(),
            Some(scarab_engine::RunStatus::Succeeded),
            "on={on} confirmed={confirmed}"
        );
        let detail = s.detail(&run).await;
        let case = format!("on={on} confirmed={confirmed}: {detail:#}");
        let named = step_withheld(&detail, BUILD_STEP)
            .into_iter()
            .find(|(k, c, _)| k == "process_sandbox" && c == "not_confirmed");
        assert_eq!(named.is_some(), notice, "{case}");
        if let Some((_, _, why)) = named {
            assert!(
                why.contains("did not confirm BuildKit's process sandbox"),
                "{why}"
            );
            assert_eq!(
                rolled_up(&detail, "process_sandbox", "not_confirmed"),
                [BUILD_STEP]
            );
        }
        assert!(
            step_withheld(&detail, PUSH_STEP)
                .iter()
                .all(|(k, _, _)| k != "process_sandbox"),
            "{case}"
        );
    }
}

/// The process sandbox notice of build Step `BUILD_STEP` in `detail`: its
/// cause, if any.
fn sandbox_notice(detail: &Value) -> Option<(String, String)> {
    step_withheld(detail, BUILD_STEP)
        .into_iter()
        .find(|(k, _, _)| k == "process_sandbox")
        .map(|(_, c, r)| (c, r))
}

/// Fable S2: the build library is not blamed when Scarab could not read its
/// confirmation. A server that collects no results says so instead; an
/// Attempt whose results were not delivered says nothing more than its
/// results notice. Fable S5: a build that failed is not checked, as the
/// confirming library writes the result only after a build that succeeded.
#[tokio::test]
async fn the_process_sandbox_notice_blames_no_library_for_what_scarab_did_not_read() {
    let new_stack = || async {
        let s = Stack::new(
            Store::InMemory,
            &build_yaml_pushing(None, false),
            Default::default(),
        )
        .await
        .unwrap();
        s.install_build_library_trusted(&[TrustGrant::BuildSandbox])
            .await;
        s.backend.set_buildkit_process_sandbox(true);
        s
    };
    let ok = vec![ExecState::Succeeded; 4];

    // No results collected: named, as not read, not as unconfirmed.
    let s = new_stack().await;
    let run = s.trigger(&push()).await;
    s.tick_with(&run, &ok, false).await;
    let (cause, why) = sandbox_notice(&s.detail(&run).await).expect("a notice");
    assert_eq!(cause, "not_collected", "{why}");
    assert!(
        why.contains("collects no results") && !why.contains("older Scarab build library"),
        "{why}"
    );

    // Results not delivered: the results notice says so; no sandbox notice.
    let s = new_stack().await;
    s.backend.set_results_delivery_failure(
        BUILD_STEP,
        "the results sidecar `scarab-results-egress` exited 1 (Error)",
    );
    let run = s.trigger(&push()).await;
    s.tick_with(&run, &ok, true).await;
    let detail = s.detail(&run).await;
    assert!(
        step_withheld(&detail, BUILD_STEP)
            .iter()
            .any(|(k, c, _)| k == "results" && c == "unavailable"),
        "{detail:#}"
    );
    assert_eq!(sandbox_notice(&detail), None, "{detail:#}");

    // A build that failed: not checked.
    let s = new_stack().await;
    let run = s.trigger(&push()).await;
    let failed = ExecState::Failed {
        class: scarab_engine::ports::FailureClass::Step,
        cause: None,
        exit_code: Some(1),
    };
    s.tick_with(&run, &vec![failed; 4], true).await;
    let attempts =
        s.db.attempts_of_step(&run, &scarab_engine::StepId(BUILD_STEP.into()))
            .await
            .unwrap();
    assert!(
        attempts.iter().any(|a| a.failure.is_some()),
        "the build failed: {attempts:?}"
    );
    assert_eq!(sandbox_notice(&s.detail(&run).await), None);
}
