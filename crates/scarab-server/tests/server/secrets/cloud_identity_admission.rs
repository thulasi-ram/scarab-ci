//! A Step's cloud identities (ADR-0090) at Run creation and at launch.
//! Run creation refuses a Run whose Steps ask for an identity it can never
//! have; each launch resolves and admits each identity again, or withholds
//! it and says why on the Step.
//!
//! Each case goes through the real paths: a forge event creates the Run
//! (`trigger_run_from_event`), the scheduler launches its Steps through
//! the secret decorator on a fake backend, and the router serves
//! `GET /v1/runs/{id}`. The identities are in Postgres (skipped without
//! `SCARAB_TEST_DATABASE_URL`); the forge and the backend are fakes.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::Value;
use tower::ServiceExt;

use scarab_cloud_identity::signing::CloudIdentitySigner;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore,
};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{ExecHandle, ExecState};
use scarab_engine::{AdmittedCloudIdentity, Clock, Db, RunId, Scheduler, StepId};
use scarab_forge::{Event, RepoRef};
use scarab_secrets::SecretScope;
use scarab_server::{
    router, trigger_run_from_event, AdmissionPorts, AppState, LogService, SecretInjectingExecutor,
};
use scarab_testkit::{
    environment_id_for, FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb,
    InMemoryEnvironmentGovernance, InMemoryObjectStore,
};

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";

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

/// A Pipeline whose one Step `build` asks for `identities` (a YAML list),
/// on push and pull request, in `environment` when it is not empty.
fn pipeline(environment: &str, identities: &str) -> String {
    let env = if environment.is_empty() {
        String::new()
    } else {
        format!("environment: {environment}\n")
    };
    format!(
        "on:\n  push: {{}}\n  pull_request: {{}}\n{env}steps:\n  - {{ id: build, image: busybox, \
         command: [\"true\"], identities: {identities} }}\n"
    )
}

/// A token identity named `name` at `scope`.
fn token_identity(seed: u8, name: &str, scope: SecretScope) -> CloudIdentity {
    CloudIdentity {
        id: CloudIdentityId::from_random_bytes([seed; 24]),
        scope,
        name: CloudIdentityName::parse(name).unwrap(),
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
    }
}

/// A signer over keys `identity keygen` writes.
fn signer() -> Arc<CloudIdentitySigner> {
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

struct Stack {
    db: Arc<dyn Db>,
    clock: Arc<FakeClock>,
    pg: Arc<PostgresDb>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    signer: Option<Arc<CloudIdentitySigner>>,
    backend: Arc<FakeExecutor>,
    _tdb: crate::common::TestDb,
}

impl Stack {
    /// The stack, `prod` admitting `acme/web` with no approvers, `sccache`
    /// defined at the org and `deploy-aws` at the org's `prod`. `None`
    /// without Postgres.
    async fn new(signed: bool) -> Option<Self> {
        let (tdb, pg) = crate::common::fresh_pg().await?;
        let org = SecretScope::Org { org: "acme".into() };
        let prod = SecretScope::OrgEnvironment {
            org: "acme".into(),
            environment: "prod".into(),
        };
        for identity in [
            token_identity(1, "sccache", org),
            token_identity(2, "deploy-aws", prod),
        ] {
            assert!(pg.insert_cloud_identity(&identity).await.unwrap());
        }
        Some(Self {
            db: Arc::new(InMemoryDb::new()),
            clock: Arc::new(FakeClock::new(1_000)),
            pg,
            governance: Arc::new(InMemoryEnvironmentGovernance::new().with_project_overlay(
                "acme",
                "web",
                "prod",
                Default::default(),
            )),
            signer: signed.then(signer),
            backend: Arc::new(FakeExecutor::new()),
            _tdb: tdb,
        })
    }

    /// The Runs `event` creates from `yaml`.
    async fn trigger(&self, yaml: &str, event: &Event) -> Vec<RunId> {
        let forge = FakeForge::new()
            .with_minted_tokens()
            .with_file(".scarab/ci.yaml", yaml)
            .with_commit("refs/heads/main", SHA);
        let mut ports = AdmissionPorts::governance(Some(self.governance.as_ref()));
        ports.cloud_identities = Some(self.pg.as_ref());
        ports.cloud_identity_signer = self.signer.as_deref();
        trigger_run_from_event(&forge, self.db.as_ref(), self.clock.as_ref(), ports, event)
            .await
            .expect("admission answers")
    }

    /// The message of the latest refused Run, which must be refused for a
    /// cloud identity.
    async fn refusal(&self) -> String {
        let refused = self
            .db
            .refused_runs_for_tenant("acme", "web", 10)
            .await
            .unwrap();
        let latest = refused.first().expect("a refused Run");
        assert_eq!(latest.reason_kind, "cloud_identity", "{}", latest.message);
        latest.message.clone()
    }

    /// Tick `run` once through the secret decorator, `build` succeeding,
    /// and return the identities its launch admitted.
    async fn launch(&self, run: &RunId) -> Vec<AdmittedCloudIdentity> {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        let exec = SecretInjectingExecutor::new(
            self.backend.clone(),
            self.db.clone(),
            Arc::new(FakeSecrets::new()),
            logs,
        )
        .with_environment_governance(self.governance.clone())
        .with_cloud_identities(self.pg.clone(), self.signer.clone());
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            &exec,
            "sched",
        );
        self.backend.script_outcome(ExecState::Succeeded);
        sched.tick(run).await.unwrap();
        let attempts = self
            .db
            .attempts_of_step(run, &StepId("build".into()))
            .await
            .unwrap();
        let last = attempts.last().expect("`build` was tried");
        let handle = ExecHandle(format!("fake://{}/build/{}", run.0, last.id.0));
        self.backend
            .launched_spec(&handle)
            .expect("`build` was launched")
            .admitted_identities
    }

    /// `build`'s withheld list in the Run detail, as `(kind, cause, reason)`.
    async fn withheld(&self, run: &RunId) -> Vec<(String, String, String)> {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        let app = router(AppState::new(self.db.clone(), self.clock.clone(), logs));
        let resp = app
            .oneshot(
                Request::builder()
                    .uri(format!("/v1/runs/{}", run.0))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let detail: Value = serde_json::from_slice(&bytes).unwrap();
        let build = detail["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == "build")
            .unwrap();
        build["withheld"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|w| {
                let text = |k: &str| w[k].as_str().unwrap().to_string();
                (text("kind"), text("cause"), text("reason"))
            })
            .collect()
    }
}

/// Kills: a Run created on a server that cannot sign; an Environment
/// identity reaching a Run that names no Environment; a name that resolves
/// to nothing reaching launch.
#[tokio::test]
async fn run_creation_refuses_an_identity_the_run_cannot_have() {
    let Some(unsigned) = Stack::new(false).await else {
        return;
    };
    let runs = unsigned.trigger(&pipeline("", "[sccache]"), &push()).await;
    assert!(runs.is_empty());
    let why = unsigned.refusal().await;
    assert!(
        why.contains("step `build`") && why.contains("not set up on this server"),
        "{why}"
    );

    let Some(s) = Stack::new(true).await else {
        return;
    };
    assert!(s
        .trigger(&pipeline("", "[deploy-aws]"), &push())
        .await
        .is_empty());
    let why = s.refusal().await;
    assert!(
        why.contains("`deploy-aws`") && why.contains("needs the Pipeline to name that Environment"),
        "{why}"
    );
    assert!(s.trigger(&pipeline("", "[nope]"), &push()).await.is_empty());
    let why = s.refusal().await;
    assert!(why.contains("`nope` is not defined"), "{why}");

    // An Org identity in a Run with no Environment, and an Environment
    // identity in a Run that names it, are admitted.
    assert_eq!(
        s.trigger(&pipeline("", "[sccache]"), &push()).await.len(),
        1
    );
    assert_eq!(
        s.trigger(&pipeline("prod", "[deploy-aws]"), &push())
            .await
            .len(),
        1
    );
}

/// Kills: an identity given to fork code; one given with no Environment's
/// id in an Environment-governed Run; one deleted after Run creation still
/// given at launch.
#[tokio::test]
async fn each_launch_admits_or_withholds_each_identity() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let sccache =
        s.pg.resolve_cloud_identity(
            "acme",
            "web",
            None,
            &CloudIdentityName::parse("sccache").unwrap(),
        )
        .await
        .unwrap()
        .unwrap();

    // The repository's own code, no Environment: admitted, naming none.
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    assert_eq!(
        s.launch(&run).await,
        vec![AdmittedCloudIdentity {
            name: "sccache".into(),
            id: sccache.id.to_string(),
            environment: None,
        }]
    );

    // An Environment-governed Run: admitted, naming the Environment's id.
    let run = s.trigger(&pipeline("prod", "[deploy-aws]"), &push()).await[0].clone();
    let admitted = s.launch(&run).await;
    assert_eq!(admitted.len(), 1, "{admitted:?}");
    assert_eq!(
        admitted[0].environment.as_deref(),
        Some(environment_id_for("acme", "prod").as_str())
    );

    // A fork's pull request: withheld, and the Step says why.
    let run = s.trigger(&pipeline("", "[sccache]"), &fork_pr()).await[0].clone();
    assert!(s.launch(&run).await.is_empty());
    let withheld = s.withheld(&run).await;
    assert!(
        withheld
            .iter()
            .any(|(k, c, r)| k == "cloud_identity" && c == "fork_code" && r.contains("`sccache`")),
        "{withheld:?}"
    );

    // Deleted after the Run was created: withheld as not set.
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    assert!(s
        .pg
        .delete_cloud_identity("acme", &sccache.id)
        .await
        .unwrap());
    assert!(s.launch(&run).await.is_empty());
    let withheld = s.withheld(&run).await;
    assert!(
        withheld
            .iter()
            .any(|(k, c, _)| k == "cloud_identity" && c == "not_set"),
        "{withheld:?}"
    );
}
