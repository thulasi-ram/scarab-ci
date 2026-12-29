//! A Step's cloud identities (ADR-0090) at Run creation, at launch and at
//! each refresh. Run creation refuses a Run whose Steps ask for an identity
//! it can never have; each launch resolves and admits each identity again
//! and signs its token, or withholds it and says why on the Step; a refresh
//! does the same for the identities the unit holds a token for.
//!
//! Each case goes through the real paths: a forge event creates the Run
//! (`trigger_run_from_event`), the scheduler launches its Steps through
//! the secret decorator and the value-ledger layer on a fake backend, and
//! the router serves `GET /v1/runs/{id}`. The identities are in Postgres
//! (skipped without `SCARAB_TEST_DATABASE_URL`); the forge and the backend
//! are fakes.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_cloud_identity::signing::CloudIdentitySigner;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore,
};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{ExecHandle, ExecState, FailureClass, IdentityRefresh};
use scarab_engine::{
    AdmittedCloudIdentity, AttemptId, AttemptOutcome, Clock, Db, EventPayload, Executor, RunId,
    Scheduler, StepId, StepRun, StepStatus,
};
use scarab_forge::{Event, ForgeConnection, ForgeConnectionStore, ForgeIdRead, ForgeKind, RepoRef};
use scarab_project::EnvironmentGovernanceStore;
use scarab_secrets::SecretScope;
use scarab_server::{
    dispatch_run, router, trigger_run_from_event, AdmissionPorts, AppState, DispatchKind,
    LogService, RedactionLedgerExecutor, SecretInjectingExecutor,
};
use scarab_testkit::{
    environment_id_for, FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb,
    InMemoryEnvironmentGovernance, InMemoryMemberGroups, InMemoryObjectStore,
    InMemorySecurityEvents,
};

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
/// A commit in the history of `main`, which no branch or tag points at.
const OLDER: &str = "3333333333333333333333333333333333333333";
/// Whom an approval is recorded as with authentication off.
const ANYONE: &str = "anonymous";

fn repo() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    }
}

fn push() -> Event {
    push_to("web")
}

/// A push to the branch `main` of `acme/<name>`.
fn push_to(name: &str) -> Event {
    Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            name: name.into(),
            ..repo()
        },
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
        usable_before_approval: false,
        only_library: None,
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

/// A certificate identity named `name` at `scope`, served by plugin `aws`.
fn certificate_identity(seed: u8, name: &str, scope: SecretScope) -> CloudIdentity {
    CloudIdentity {
        service: CloudIdentityService::new(
            CloudIdentityForm::Certificate,
            None,
            Some("aws".into()),
            Some(serde_json::json!({})),
        )
        .unwrap(),
        ..token_identity(seed, name, scope)
    }
}

/// The claims of compact JWT `jwt`, read without checking its signature.
fn claims(jwt: &str) -> Value {
    use base64::Engine;
    let body = jwt.split('.').nth(1).expect("a JWT has a body");
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(body)
        .expect("base64url");
    serde_json::from_slice(&bytes).expect("JSON claims")
}

struct Stack {
    db: Arc<dyn Db>,
    /// The same store as `db`, for what only the fake answers.
    mem: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    pg: Arc<PostgresDb>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    /// The member groups an approver list may name, and the log their
    /// events go to.
    groups: Arc<InMemoryMemberGroups>,
    log: Arc<InMemorySecurityEvents>,
    signer: Option<Arc<CloudIdentitySigner>>,
    backend: Arc<FakeExecutor>,
    logs: Arc<LogService>,
    /// The operator's placement config Run creation and the Run page read.
    placement: Option<scarab_executor_k8s::PlacementConfig>,
    _tdb: crate::common::TestDb,
}

impl Stack {
    /// The stack, `prod` admitting `acme/web` and `acme/infra` with no
    /// approvers, `sccache`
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
        let mem = Arc::new(InMemoryDb::new());
        let db: Arc<dyn Db> = mem.clone();
        let clock = Arc::new(FakeClock::new(1_000));
        let governance = InMemoryEnvironmentGovernance::new()
            .with_project_overlay("acme", "web", "prod", Default::default())
            .with_project_overlay("acme", "infra", "prod", Default::default());
        let governance = Arc::new(governance);
        let log = Arc::new(InMemorySecurityEvents::new());
        Some(Self {
            mem,
            groups: Arc::new(InMemoryMemberGroups::new(governance.clone(), log.clone())),
            log,
            // The clock that signs the tokens judges their expiry.
            logs: Arc::new(
                LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone())
                    .with_clock(clock.clone()),
            ),
            db,
            clock,
            pg,
            governance,
            signer: signed.then(crate::common::cloud_identity::signer),
            backend: Arc::new(FakeExecutor::new()),
            placement: None,
            _tdb: tdb,
        })
    }

    /// The Runs `event` creates from `yaml`.
    async fn trigger(&self, yaml: &str, event: &Event) -> Vec<RunId> {
        self.try_trigger(yaml, event)
            .await
            .expect("admission answers")
    }

    /// [`trigger`](Self::trigger), or why Run creation failed.
    async fn try_trigger(&self, yaml: &str, event: &Event) -> Result<Vec<RunId>, String> {
        let forge = FakeForge::new()
            .with_minted_tokens()
            .with_file(".scarab/ci.yaml", yaml)
            .with_commit("refs/heads/main", SHA)
            .with_commit("refs/heads/feature", SHA);
        let (db, clock) = (self.db.as_ref(), self.clock.as_ref());
        trigger_run_from_event(&forge, db, clock, self.ports(), event)
            .await
            .map_err(|e| e.to_string())
    }

    /// The Run dispatching `yaml` at `git_ref` creates: the branch `main`, or
    /// [`OLDER`], a commit in its history.
    async fn dispatch(&self, yaml: &str, git_ref: &str) -> RunId {
        let forge = FakeForge::new()
            .with_file(".scarab/ci.yaml", yaml)
            .with_commit("refs/heads/main", SHA)
            .with_commit(OLDER, OLDER)
            .with_branch("main", SHA)
            .with_branch_history("main", &[OLDER]);
        dispatch_run(
            &forge,
            self.db.as_ref(),
            self.clock.as_ref(),
            self.ports(),
            "amy".into(),
            repo(),
            git_ref.into(),
            "ci".into(),
            Default::default(),
            DispatchKind::Manual,
            None,
        )
        .await
        .expect("dispatched")
    }

    fn ports(&self) -> AdmissionPorts<'_> {
        let mut ports = AdmissionPorts::governance(Some(self.governance.as_ref()));
        ports.cloud_identities = Some(self.pg.as_ref());
        ports.cloud_identity_signer = self.signer.as_deref();
        ports.placement = self.placement.as_ref();
        ports
    }

    /// Give `prod` the approver `who`, a subject or a member group.
    async fn approver(&self, who: &str) {
        self.governance
            .change_environment_governance(
                scarab_project::EnvironmentGovernanceChange::Baseline {
                    org: "acme",
                    environment: "prod",
                    rules: &scarab_project::EnvironmentProtectionRules {
                        approvers: vec![who.into()],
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
    }

    /// Release `run`'s gate `approve`, as [`ANYONE`].
    async fn approve(&self, run: &RunId) {
        let app = router(
            AppState::new(self.db.clone(), self.clock.clone(), self.logs.clone())
                .with_environment_governance(self.governance.clone())
                .with_member_groups(self.groups.clone()),
        );
        let body = crate::common::approve_body(self.db.as_ref(), run, "approve").await;
        let resp = app
            .oneshot(
                Request::post(format!("/v1/runs/{}/gates/approve/approve", run.0))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
    }

    /// Define the token identity `name` at `scope`, usable before approval
    /// or not.
    async fn define(&self, seed: u8, name: &str, scope: SecretScope, before_approval: bool) {
        let identity = CloudIdentity {
            usable_before_approval: before_approval,
            ..token_identity(seed, name, scope)
        };
        assert!(self.pg.insert_cloud_identity(&identity).await.unwrap());
    }

    /// The identities `run`'s Step `step` launched with; `None` when it was
    /// not launched.
    async fn given(&self, run: &RunId, step: &str) -> Option<Vec<AdmittedCloudIdentity>> {
        let steps = self.db.steps_of_run(run).await.unwrap();
        let mut step = steps.into_iter().find(|s| s.step.0 == step).unwrap();
        step.attempts = vec![step.attempts.pop()?];
        let launched = self.backend.launched_spec(&FakeExecutor::handle_for(&step));
        launched.map(|spec| spec.admitted_identities)
    }

    /// The version of the pipeline stored for `run`.
    async fn ir_version(&self, run: &RunId) -> u64 {
        let ir = self.db.run_ir(run).await.unwrap().expect("a stored IR");
        ir["ir_version"].as_u64().unwrap()
    }

    /// Whether `prod` put its approval gate in `run`.
    async fn waits(&self, run: &RunId) -> bool {
        let steps = self.db.steps_of_run(run).await.unwrap();
        steps.iter().any(|s| s.step.0 == "environment-approval")
    }

    /// The message of the latest refused Run, which must be refused for a
    /// cloud identity.
    async fn refusal(&self) -> String {
        self.refusal_of_kind("cloud_identity").await
    }

    /// The message of the latest refused Run, which must be of `kind`.
    async fn refusal_of_kind(&self, kind: &str) -> String {
        let refused = self
            .db
            .refused_runs_for_tenant("acme", "web", 10)
            .await
            .unwrap();
        let latest = refused.first().expect("a refused Run");
        assert_eq!(latest.reason_kind, kind, "{}", latest.message);
        latest.message.clone()
    }

    /// The launch stack: the secret decorator over the value-ledger layer
    /// over the fake backend, as `build_executor_stack` orders them.
    fn executor(&self) -> Arc<dyn Executor> {
        let ledger = Arc::new(RedactionLedgerExecutor::new(
            self.backend.clone(),
            self.logs.clone(),
            self.clock.clone(),
        ));
        Arc::new(
            SecretInjectingExecutor::new(
                ledger,
                self.db.clone(),
                Arc::new(FakeSecrets::new()),
                self.logs.clone(),
            )
            .with_clock(self.clock.clone())
            .with_environment_governance(self.governance.clone())
            .with_member_groups(self.groups.clone(), self.log.clone())
            .with_cloud_identities(
                self.pg.clone(),
                self.mem.clone(),
                self.signer.clone(),
            ),
        )
    }

    /// Tick `run` once through the launch stack, `build` ending in `state`.
    async fn tick(&self, run: &RunId, state: ExecState) {
        let exec = self.executor();
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            exec.as_ref(),
            "sched",
        );
        self.backend.script_outcome(state);
        sched.tick(run).await.unwrap();
    }

    /// Enable `acme/web`, disabled first if it is enabled, as the repository
    /// the forge knows by `id`.
    async fn enable(&self, id: u64) {
        let (forge, web) = (&self.mem, repo());
        forge
            .put_connection(&ForgeConnection {
                id: "gh".into(),
                kind: ForgeKind::GitHub,
                base_url: "https://api.github.com".into(),
                credential_ref: "gh-token".into(),
                // It serves no one Org, so a repository may be bound to a
                // Project of another name.
                org: None,
                installation_id: None,
                account_id: None,
                account_login: None,
            })
            .await
            .unwrap();
        forge.unbind_repo("gh", &web).await.unwrap();
        forge.bind_repo("gh", &web, "acme", "web").await.unwrap();
        forge
            .record_repo_forge_id("gh", &web, id, ForgeIdRead::ByAdmin)
            .await
            .unwrap();
    }

    /// Leave the identity `name`, at the org or its `prod`, with `targets`,
    /// each with the audience `<target>.sts.example`; `None` with the one
    /// audience [`token_identity`] gives.
    async fn targets(&self, name: &str, targets: Option<&[&str]>) {
        let name = CloudIdentityName::parse(name).unwrap();
        let found = self
            .pg
            .resolve_cloud_identity("acme", "web", Some("prod"), &name)
            .await
            .unwrap();
        let was = found.expect("defined");
        let form = CloudIdentityForm::Token;
        let service = match targets {
            None => CloudIdentityService::new(form, Some("sts.example".into()), None, None),
            Some(names) => {
                let targets: serde_json::Map<String, Value> = names
                    .iter()
                    .map(|t| {
                        let audience = format!("{t}.sts.example");
                        (t.to_string(), serde_json::json!({ "audience": audience }))
                    })
                    .collect();
                CloudIdentityService::with_targets(form, None, targets.into())
            }
        };
        let now = CloudIdentity {
            service: service.unwrap(),
            ..was.clone()
        };
        assert!(self.pg.update_cloud_identity(&now, &was).await.unwrap());
    }

    async fn build_attempts(&self, run: &RunId) -> Vec<scarab_engine::Attempt> {
        self.db
            .attempts_of_step(run, &StepId("build".into()))
            .await
            .unwrap()
    }

    /// `build`'s Step, fenced to its newest Attempt, and its handle.
    async fn build(&self, run: &RunId) -> (StepRun, ExecHandle) {
        let mut step = self
            .db
            .steps_of_run(run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step.0 == "build")
            .expect("`build`");
        let last = step.attempts.pop().expect("`build` was tried");
        step.attempts = vec![last];
        let handle = FakeExecutor::handle_for(&step);
        (step, handle)
    }

    /// Tick `run` once through the launch stack, `build` succeeding, and
    /// return the identities its launch admitted.
    async fn launch(&self, run: &RunId) -> Vec<AdmittedCloudIdentity> {
        self.tick(run, ExecState::Succeeded).await;
        let (_, handle) = self.build(run).await;
        self.backend
            .launched_spec(&handle)
            .expect("`build` was launched")
            .admitted_identities
    }

    /// Refresh `build`'s tokens through the launch stack, as the refresher
    /// does: its stored spec, fenced to its newest Attempt.
    async fn refresh(&self, run: &RunId) -> IdentityRefresh {
        let (step, _) = self.build(run).await;
        let spec = self
            .db
            .step_spec(run, &step.step)
            .await
            .unwrap()
            .expect("a stored spec");
        self.executor()
            .refresh_identity_tokens(&step, &spec)
            .await
            .unwrap()
    }

    /// What `build`'s log stores of `text`, printed by the Step.
    async fn printed(&self, run: &RunId, text: &str) -> String {
        let (step, _) = self.build(run).await;
        let attempt: AttemptId = step.attempts[0].id.clone();
        self.logs
            .append(run, &step.step, &attempt, text.as_bytes())
            .await
            .unwrap();
        let stored = self.logs.read_all(run, &step.step, &attempt).await.unwrap();
        String::from_utf8_lossy(&stored).into_owned()
    }

    /// `build`'s withheld list in the Run detail, as `(kind, cause, reason)`.
    async fn withheld(&self, run: &RunId) -> Vec<(String, String, String)> {
        let logs = Arc::new(LogService::new(
            Arc::new(InMemoryObjectStore::new()),
            self.db.clone(),
        ));
        let mut state = AppState::new(self.db.clone(), self.clock.clone(), logs);
        if let Some(placement) = &self.placement {
            state = state.with_placement(placement.clone());
        }
        let app = router(state);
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

/// ADR 0105: a Step names a target of an identity that has them, and none of
/// one that has none; Run creation refuses any other, with the names it can
/// use. A fork's pull request runs all the same, and its Run page does not
/// tell the names.
/// Kills: a default target, which gives a Step the wrong account; a refusal
/// of a fork's Run, whose message tells the org's accounts to its author.
#[tokio::test]
async fn run_creation_refuses_a_target_the_identity_does_not_have() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.targets("deploy-aws", Some(&["data", "web"])).await;
    for (identities, why) in [
        ("[deploy-aws]", "needs a target; it has `data`, `web`"),
        (
            "[{ name: deploy-aws, target: prod }]",
            "has no target `prod`; it has `data`, `web`",
        ),
        ("[{ name: sccache, target: data }]", "has no targets"),
    ] {
        let yaml = pipeline("prod", identities);
        assert!(s.trigger(&yaml, &push()).await.is_empty(), "{identities}");
        let refused = s.refusal().await;
        assert!(
            refused.contains("step `build`") && refused.contains(why),
            "{identities}: {refused}"
        );
        let runs = s.trigger(&yaml, &fork_pr()).await;
        assert_eq!(runs.len(), 1, "{identities}");
        assert!(s.launch(&runs[0]).await.is_empty(), "{identities}");
        for (_, _, reason) in s.withheld(&runs[0]).await {
            assert!(
                !reason.contains("`web`") && !reason.contains("it has"),
                "{identities}: {reason}"
            );
        }
    }
    let yaml = pipeline("prod", "[sccache, { name: deploy-aws, target: web }]");
    let run = s.trigger(&yaml, &push()).await[0].clone();
    let named: Vec<(String, Value, Value)> = s
        .launch(&run)
        .await
        .iter()
        .map(|given| {
            let c = claims(given.token().unwrap());
            let target = c["scarab"]["target"].clone();
            (given.name.clone(), c["aud"].clone(), target)
        })
        .collect();
    let of = |name: &str, aud: &str, target: Value| (name.to_string(), Value::from(aud), target);
    assert_eq!(
        named,
        [
            of("sccache", "sts.example", Value::Null),
            of("deploy-aws", "web.sts.example", "web".into()),
        ]
    );
}

/// What an identity's targets become after a Run was created decides at its
/// launch, and at each refresh of a Step that runs: the target the Step names
/// is gone, or a plain identity has targets now. The Step gets no credential,
/// or keeps the one it has until it expires, and the Run page says which.
/// Kills: a launch or a refresh that takes another target, or the identity as
/// it was; "gets no credential" said of a Step that was given one.
#[tokio::test]
async fn a_target_removed_after_the_run_was_created_withholds_the_identity() {
    for (identities, before, after, why) in [
        (
            "[{ name: deploy-aws, target: web }]",
            Some(&["data", "web"][..]),
            Some(&["data"][..]),
            "cloud identity `deploy-aws` has no target `web`; it has `data`",
        ),
        (
            "[deploy-aws]",
            None,
            Some(&["data"][..]),
            "cloud identity `deploy-aws` needs a target; it has `data`",
        ),
    ] {
        let Some(s) = Stack::new(true).await else {
            return;
        };
        s.targets("deploy-aws", before).await;
        let yaml = pipeline("prod", identities);
        let waiting = s.trigger(&yaml, &push()).await[0].clone();
        let running = s.trigger(&yaml, &push()).await[0].clone();
        s.tick(&running, ExecState::Running).await;
        let (_, handle) = s.build(&running).await;
        let renewed = s.refresh(&running).await;
        assert!(
            matches!(renewed, IdentityRefresh::Replaced { .. }),
            "{identities}: {renewed:?}"
        );

        s.targets("deploy-aws", after).await;
        assert!(s.launch(&waiting).await.is_empty(), "{identities}");
        assert_eq!(s.refresh(&running).await, IdentityRefresh::Stopped);
        assert_eq!(s.backend.identity_refreshes(&handle).len(), 1);
        for (run, then) in [
            (&waiting, "this step gets no credential for it"),
            (&running, "its credential is not renewed"),
        ] {
            let withheld = s.withheld(run).await;
            let told = format!("{why}, so {then}");
            assert!(
                withheld
                    .iter()
                    .any(|(k, c, r)| k == "cloud_identity" && c == "not_set" && r.contains(&told)),
                "{told}: {withheld:?}"
            );
        }
    }
}

/// git-bug 5eeceea: a Step with `identities:` runs without the ServiceAccount
/// the operator's placement gives every Step, and the Run page says so from
/// the Run's creation, before anything is launched, naming it and the layer.
/// With no ServiceAccount in the placement it says nothing. A profile the
/// Step names that sets one refuses the Run.
#[tokio::test]
async fn the_run_page_names_the_service_account_an_identity_step_does_not_get() {
    let Some(mut s) = Stack::new(true).await else {
        return;
    };
    let config = |spec: Value| -> scarab_executor_k8s::PlacementConfig {
        serde_json::from_value(serde_json::json!({
            "baseline": { "spec": spec },
            "profiles": [
                { "name": "tofu", "k8s": { "spec": { "serviceAccountName": "tofu-admin" } } }
            ]
        }))
        .unwrap()
    };
    let yaml = pipeline("", "[sccache]");
    s.placement = Some(config(
        serde_json::json!({ "serviceAccountName": "ci-base" }),
    ));
    let run = s.trigger(&yaml, &push()).await.remove(0);
    assert!(s.build_attempts(&run).await.is_empty(), "nothing launched");
    let withheld = s.withheld(&run).await;
    let [(kind, cause, why)] = withheld.as_slice() else {
        panic!("one notice: {withheld:?}");
    };
    assert_eq!(
        (kind.as_str(), cause.as_str()),
        ("service_account", "cloud_identity")
    );
    assert!(
        why.contains("`ci-base`") && why.contains("the placement baseline"),
        "{why}"
    );

    s.placement = Some(config(
        serde_json::json!({ "nodeSelector": { "pool": "ci" } }),
    ));
    assert_eq!(s.withheld(&run).await, []);

    let named = yaml.replace(" }\n", ", placement_profiles: [tofu] }\n");
    assert_eq!(s.try_trigger(&named, &push()).await, Ok(vec![]));
    let refused = s.refusal_of_kind("step_privileges").await;
    assert!(
        refused.contains("step `build`")
            && refused.contains("`tofu`")
            && !refused.contains("tofu-admin"),
        "{refused}"
    );
}

/// Kills: Run creation refusing a Run for the identities of a Step its
/// `when:` leaves out of the Run (flow audit 0.18.0 L5): a main-only deploy
/// Step that names an identity defined nowhere refuses a main push, not a
/// feature-branch push.
#[tokio::test]
async fn run_creation_checks_identities_only_for_steps_that_will_run() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let yaml =
        "on:\n  push: {}\nsteps:\n  - { id: build, image: busybox, command: [\"true\"] }\n  \
                - { id: deploy, image: busybox, command: [\"true\"], identities: [nope], \
                when: \"event.branch == 'main'\" }\n";
    let feature = match push() {
        Event::Push {
            actor,
            actor_id,
            repo,
            after,
            message,
            before,
            changed_paths,
            ..
        } => Event::Push {
            actor,
            actor_id,
            repo,
            r#ref: "refs/heads/feature".into(),
            after,
            message,
            before,
            changed_paths,
        },
        _ => unreachable!("push() is a push"),
    };
    assert_eq!(s.trigger(yaml, &feature).await.len(), 1);
    assert!(s.trigger(yaml, &push()).await.is_empty());
    let why = s.refusal().await;
    assert!(
        why.contains("step `deploy`") && why.contains("`nope` is not defined"),
        "{why}"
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
    let admitted = s.launch(&run).await;
    assert_eq!(admitted.len(), 1, "{admitted:?}");
    assert_eq!(admitted[0].name, "sccache");
    assert_eq!(admitted[0].id, sccache.id.to_string());
    assert_eq!(admitted[0].environment, None);
    assert!(!admitted[0].token().unwrap().is_empty());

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

/// Kills: a launch that stamps the Environment it finds by name now, so a
/// Run created under an Environment that was deleted and created again
/// gets credentials naming the new one, which never admitted it.
#[tokio::test]
async fn an_environment_created_again_under_the_name_withholds_its_identities() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("prod", "[deploy-aws]"), &push()).await[0].clone();
    let recorded = s.db.run_deploy_context(&run).await.unwrap().unwrap();
    assert_eq!(
        recorded.environment_id.as_deref(),
        Some(environment_id_for("acme", "prod").as_str()),
        "Run creation records the Environment's id"
    );
    let again = scarab_project::EnvironmentId::parse(&format!("en{}", "b".repeat(24))).unwrap();
    s.governance
        .recreate_environment("acme", "prod", again.clone());

    assert!(s.launch(&run).await.is_empty());
    let withheld = s.withheld(&run).await;
    assert!(
        withheld.iter().any(|(k, c, r)| k == "cloud_identity"
            && c == "environment_replaced"
            && r.contains("`deploy-aws`")),
        "{withheld:?}"
    );

    // A Run created before the id was recorded keeps the Environment it
    // finds by name, as it did.
    let run = s.trigger(&pipeline("prod", "[deploy-aws]"), &push()).await[0].clone();
    s.db.set_run_deploy_context(
        &run,
        &scarab_engine::DeployContext {
            environment_id: None,
            ..s.db.run_deploy_context(&run).await.unwrap().unwrap()
        },
    )
    .await
    .unwrap();
    let admitted = s.launch(&run).await;
    assert_eq!(admitted.len(), 1, "{admitted:?}");
    assert_eq!(admitted[0].environment.as_deref(), Some(again.as_str()));
}

/// Kills: a token whose subject is not the identity id; one that names an
/// Environment in a Run with none, or names it by name; one the ledger has
/// not recorded before the backend writes it, so a Step that prints it
/// stores it in clear.
#[tokio::test]
async fn a_launch_signs_each_token_and_records_it_before_the_backend() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    let admitted = s.launch(&run).await;
    let token = &admitted[0];
    let c = claims(token.token().unwrap());
    assert_eq!(c["sub"], token.id.as_str());
    assert_eq!(c["aud"], "sts.example");
    assert_eq!(c["iss"], "https://scarab.example");
    assert_eq!(c["exp"], token.expires_at);
    assert_eq!(c["exp"].as_i64().unwrap() - c["iat"].as_i64().unwrap(), 600);
    assert_eq!(c["scarab"]["environment"], "none");
    assert!(c["scarab"].get("environment_name").is_none());
    assert_eq!(c["scarab"]["org"], "acme");
    assert_eq!(c["scarab"]["project"], "web");
    assert_eq!(c["scarab"]["run_id"], run.0.as_str());
    assert_eq!(c["scarab"]["step_id"], "build");
    let stored = s
        .printed(&run, &format!("TOKEN={}\n", token.token().unwrap()))
        .await;
    assert_eq!(stored, "TOKEN=***\n");

    // An Environment-governed Run: the Environment's id, and its name
    // beside it.
    let run = s.trigger(&pipeline("prod", "[deploy-aws]"), &push()).await[0].clone();
    let admitted = s.launch(&run).await;
    let c = claims(admitted[0].token().unwrap());
    assert_eq!(
        c["scarab"]["environment"],
        environment_id_for("acme", "prod").as_str()
    );
    assert_eq!(c["scarab"]["environment_name"], "prod");
}

/// The `scarab.repository_id` of `token`.
fn repository_id(token: &AdmittedCloudIdentity) -> Option<String> {
    let claims = claims(token.token().unwrap());
    let id = claims["scarab"].get("repository_id")?;
    Some(id.as_str().expect("a string").to_string())
}

/// A token names the repository its Run was created from, by the forge's id,
/// and only while the Project is that repository.
///
/// Kills: a Rerun of the old repository's Run, or one that waited, signed the
/// id of the repository created again under the name; a placeholder for a Run
/// created before the id was recorded.
#[tokio::test]
async fn a_token_names_the_repository_its_run_was_created_from() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let pushed = || async { s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone() };
    let before_the_id = pushed().await;
    s.enable(100).await;
    let ran = pushed().await;
    let waiting = pushed().await;
    assert_eq!(
        repository_id(&s.launch(&ran).await[0]).as_deref(),
        Some("100")
    );
    s.tick(&ran, ExecState::Succeeded).await;

    // The repository created again, made the Project: as a Repair leaves it.
    s.enable(200).await;
    s.clock.advance(3_000);
    let build = StepId("build".into());
    scarab_engine::rerun_step(s.db.as_ref(), s.clock.as_ref(), &ran, &build, None)
        .await
        .unwrap();
    for run in [&ran, &waiting, &before_the_id] {
        s.tick(run, ExecState::Succeeded).await;
        assert_eq!(repository_id(&s.launch(run).await[0]), None);
    }
    assert_eq!(s.build_attempts(&ran).await.len(), 2, "rerun");
    let new = pushed().await;
    assert_eq!(
        repository_id(&s.launch(&new).await[0]).as_deref(),
        Some("200")
    );
}

/// Kills: a renewal that repeats the launch's id after the connection stopped
/// reaching the repository, or once it is bound to another Project; an id
/// lost because the repository was disabled and enabled.
#[tokio::test]
async fn a_renewal_names_the_repository_only_while_the_project_is_it() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.enable(100).await;
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let (_, handle) = s.build(&run).await;

    s.enable(100).await;
    s.refresh(&run).await;
    s.mem.mark_repo_unreachable("gh", &repo(), 5).await.unwrap();
    s.refresh(&run).await;
    s.mem.clear_repo_unreachable("gh", &repo()).await.unwrap();
    s.refresh(&run).await;
    s.mem
        .bind_repo("gh", &repo(), "acme", "other")
        .await
        .unwrap();
    s.refresh(&run).await;
    let renewed: Vec<Option<String>> = s
        .backend
        .identity_refreshes(&handle)
        .iter()
        .map(|written| repository_id(&written[0]))
        .collect();
    let id = Some("100".to_string());
    assert_eq!(renewed, [id.clone(), None, id, None]);
}

/// Kills: a `certificate` identity given half-working before a plugin
/// serves it, or failing the launch.
#[tokio::test]
async fn a_certificate_identity_is_withheld_until_a_plugin_serves_it() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    // Replaced by a certificate identity of the same name after Run
    // creation (Run creation refuses one whose plugin is not installed).
    let org = SecretScope::Org { org: "acme".into() };
    let token =
        s.pg.cloud_identity_at(&org, &CloudIdentityName::parse("sccache").unwrap())
            .await
            .unwrap()
            .unwrap();
    assert!(s.pg.delete_cloud_identity("acme", &token.id).await.unwrap());
    assert!(s
        .pg
        .insert_cloud_identity(&certificate_identity(3, "sccache", org))
        .await
        .unwrap());
    assert!(s.launch(&run).await.is_empty());
    let withheld = s.withheld(&run).await;
    assert!(
        withheld.iter().any(|(k, c, r)| k == "cloud_identity"
            && c == "form_not_served"
            && r.contains("`sccache`")),
        "{withheld:?}"
    );
}

/// Kills: a refresh that writes a token the ledger has not recorded; one
/// that renews an identity deleted since the launch; one that writes to a
/// unit whose Secrets are gone.
#[tokio::test]
async fn a_refresh_renews_each_token_until_it_is_withheld() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let (_, handle) = s.build(&run).await;
    let launched = s
        .backend
        .launched_spec(&handle)
        .unwrap()
        .admitted_identities;
    assert_eq!(launched.len(), 1);

    s.clock.advance(300_000);
    let refreshed = s.refresh(&run).await;
    let written = s.backend.identity_refreshes(&handle);
    assert_eq!(written.len(), 1, "{written:?}");
    let renewed = &written[0][0];
    assert_eq!(renewed.name, "sccache");
    assert_ne!(renewed.token().unwrap(), launched[0].token().unwrap());
    assert_eq!(renewed.expires_at, launched[0].expires_at + 300);
    assert_eq!(
        refreshed,
        IdentityRefresh::Replaced {
            expires_at: renewed.expires_at
        }
    );
    let stored = s
        .printed(&run, &format!("NEW={}\n", renewed.token().unwrap()))
        .await;
    assert_eq!(stored, "NEW=***\n");

    // Deleted since: not renewed, and the Step says why.
    let sccache =
        s.pg.cloud_identity_at(
            &SecretScope::Org { org: "acme".into() },
            &CloudIdentityName::parse("sccache").unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(s
        .pg
        .delete_cloud_identity("acme", &sccache.id)
        .await
        .unwrap());
    assert_eq!(s.refresh(&run).await, IdentityRefresh::Stopped);
    assert_eq!(s.backend.identity_refreshes(&handle).len(), 1);
    let withheld = s.withheld(&run).await;
    assert!(
        withheld
            .iter()
            .any(|(k, c, _)| k == "cloud_identity" && c == "not_set"),
        "{withheld:?}"
    );

    // A unit whose Secrets are gone is not written to. (A new Run: the
    // identity this one launched with is gone for good, even when one of
    // the name is created again.)
    assert!(s
        .pg
        .insert_cloud_identity(&token_identity(
            4,
            "sccache",
            SecretScope::Org { org: "acme".into() }
        ))
        .await
        .unwrap());
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let (_, handle) = s.build(&run).await;
    s.backend.delete_unit_secrets(&handle).await.unwrap();
    assert_eq!(s.refresh(&run).await, IdentityRefresh::Gone);
}

/// Kills: a refresh of a Step its launch checks no longer admit that
/// tells the Step fixed causes and a 10-minute token, instead of why it was
/// refused and when its credential expires.
#[tokio::test]
async fn a_refresh_of_a_step_no_longer_admitted_says_why_and_when() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("prod", "[deploy-aws]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let (_, handle) = s.build(&run).await;
    let launched = s
        .backend
        .launched_spec(&handle)
        .unwrap()
        .admitted_identities;
    assert_eq!(launched.len(), 1);

    s.governance.remove_environment("acme", "prod");
    s.clock.advance(300_000);
    assert_eq!(s.refresh(&run).await, IdentityRefresh::Stopped);
    let withheld = s.withheld(&run).await;
    let (_, _, reason) = withheld
        .iter()
        .find(|(k, c, _)| k == "cloud_identity" && c == "no_longer_admitted")
        .unwrap_or_else(|| panic!("{withheld:?}"));
    let expires = scarab_policy::schema::Timestamp::from_unix_millis(launched[0].expires_at * 1000)
        .unwrap()
        .0
        .format("%Y-%m-%d %H:%M:%S");
    assert!(
        reason.contains("environment `prod` no longer exists in org `acme`")
            && reason.contains("the token of cloud identity `deploy-aws` is not renewed")
            && reason.ends_with(&format!("it expires at {expires} UTC")),
        "{reason}"
    );
}

/// `prod` is approved by a member group. Whoever approved is taken out of
/// the group while the deploy runs: its token is still renewed, since the
/// Step was admitted when it launched and is told nothing new.
/// Kills: a refresh that asks again whether the approver is in the group,
/// which would end a deploy half way.
#[tokio::test]
async fn a_refresh_goes_on_after_the_approver_left_the_group() {
    use scarab_identity::MemberGroupStore;
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let deployers = "~g_00000000000000000000000000000001";
    s.groups.seed("acme", deployers, "deployers", &[ANYONE]);
    s.approver(deployers).await;
    let yaml = "on:\n  push: {}\nenvironment: prod\nsteps:\n  - { id: approve, gate: manual }\n  \
                - { id: build, image: busybox, command: [\"true\"], deploy: true, needs: \
                [approve], identities: [deploy-aws] }\n";
    let run = s.trigger(yaml, &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    s.approve(&run).await;
    for _ in 0..3 {
        s.tick(&run, ExecState::Running).await;
    }
    let (_, handle) = s.build(&run).await;
    assert_eq!(
        s.backend
            .launched_spec(&handle)
            .expect("`build` was launched")
            .admitted_identities
            .len(),
        1
    );

    let left = scarab_identity::SecurityEvent {
        seq: 0,
        id: "removed".into(),
        org: Some("acme".into()),
        at: 2_000,
        kind: scarab_identity::security_event_kind::MEMBER_GROUP_MEMBER_REMOVED.into(),
        subject: ANYONE.into(),
        caller: "test".into(),
        op: None,
        target: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: Value::Null,
    };
    assert!(s
        .groups
        .remove_group_member("acme", deployers, ANYONE, &left)
        .await
        .unwrap());
    s.clock.advance(300_000);
    let refreshed = s.refresh(&run).await;
    assert!(
        matches!(refreshed, IdentityRefresh::Replaced { .. }),
        "{refreshed:?}"
    );
}

/// The org's `prod`.
fn prod() -> SecretScope {
    SecretScope::OrgEnvironment {
        org: "acme".into(),
        environment: "prod".into(),
    }
}

/// `project`'s own in the org's `prod`.
fn in_prod(project: &str) -> SecretScope {
    SecretScope::EnvironmentProject {
        org: "acme".into(),
        project: project.into(),
        environment: "prod".into(),
    }
}

/// Plan, approve, apply (ADR 0107): the plan runs with its identity before
/// anyone approved, and its token says so. The apply waits; once approved it
/// holds two identities, and each token says what its identity is: the one
/// that needs an approval names the Environment, the other still does not.
/// Kills: a plan's token that a cloud's rule for the apply role trusts; the
/// form of a token decided for the Step, so that an approved Step's marked
/// identity names the Environment; a mark that lets the apply run too.
#[tokio::test]
async fn a_plan_has_its_identity_before_the_approval_and_the_apply_after_it() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.approver(ANYONE).await;
    s.define(3, "aws-plan", prod(), true).await;
    let yaml = "on:\n  push: {}\nenvironment: prod\nsteps:\n  - { id: plan, image: busybox, \
                command: [\"true\"], identities: [aws-plan] }\n  - { id: approve, gate: manual, \
                needs: [plan] }\n  - { id: build, image: busybox, command: [\"true\"], deploy: \
                true, needs: [approve], identities: [deploy-aws, aws-plan] }\n";
    let run = s.trigger(yaml, &push()).await[0].clone();
    assert!(!s.waits(&run).await, "no gate is added in front of `plan`");
    // Only a Run with a list is kept from a server that cannot read it.
    let unmarked = s.trigger(&pipeline("prod", "[deploy-aws]"), &push()).await;
    let before_approval = scarab_pipeline::IR_VERSION_BEFORE_APPROVAL;
    assert_eq!(s.ir_version(&run).await, u64::from(before_approval));
    assert!(s.ir_version(&unmarked[0]).await < u64::from(before_approval));
    let id = environment_id_for("acme", "prod").to_string();
    let named = |given: &[AdmittedCloudIdentity]| -> Vec<(String, Value, Value)> {
        given
            .iter()
            .map(|identity| {
                let environment = claims(identity.token().unwrap())["scarab"].clone();
                assert_eq!(environment["environment"], json!(identity.environment));
                (
                    identity.name.clone(),
                    environment["environment"].clone(),
                    environment["environment_name"].clone(),
                )
            })
            .collect()
    };
    let before = (
        "aws-plan".to_string(),
        json!(format!("before-approval-{id}")),
        Value::Null,
    );

    for _ in 0..4 {
        s.tick(&run, ExecState::Succeeded).await;
    }
    let plan = s.given(&run, "plan").await.expect("`plan` was launched");
    assert_eq!(named(&plan), std::slice::from_ref(&before));
    assert!(s.given(&run, "build").await.is_none(), "not approved yet");

    s.approve(&run).await;
    for _ in 0..4 {
        s.tick(&run, ExecState::Succeeded).await;
    }
    let apply = s.given(&run, "build").await.expect("`build` was launched");
    let approved = ("deploy-aws".to_string(), json!(id), json!("prod"));
    assert_eq!(named(&apply), [approved, before]);
}

/// The mark is the one of the identity a repository gets, so a repository's
/// own identity in the Environment decides for that repository, whichever way
/// the Environment's own is marked.
/// Kills: a mark read from any identity of the name, or from the
/// Environment's, at Run creation; a launch that signs for the wrong one.
#[tokio::test]
async fn a_repositorys_own_identity_decides_for_it_whether_approval_is_needed() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.approver(ANYONE).await;
    s.define(3, "loosened", prod(), false).await;
    s.define(4, "loosened", in_prod("infra"), true).await;
    s.define(5, "tightened", prod(), true).await;
    s.define(6, "tightened", in_prod("infra"), false).await;
    for (name, project, before_approval) in [
        ("loosened", "infra", Some(4)),
        ("loosened", "web", None),
        ("tightened", "infra", None),
        ("tightened", "web", Some(5)),
    ] {
        let case = format!("{name} in {project}");
        let yaml = pipeline("prod", &format!("[{name}]"));
        let run = s.trigger(&yaml, &push_to(project)).await[0].clone();
        assert_eq!(s.waits(&run).await, before_approval.is_none(), "{case}");
        s.tick(&run, ExecState::Succeeded).await;
        let given = s.given(&run, "build").await;
        let ids = given.map(|given| given.into_iter().map(|i| i.id).collect::<Vec<_>>());
        let expected = before_approval
            .map(|seed| vec![CloudIdentityId::from_random_bytes([seed; 24]).to_string()]);
        assert_eq!(ids, expected, "{case}");
    }
}

/// What the name means is asked again at each launch and refresh. Here a
/// repository's marked identity is deleted, and the name falls back to the
/// Environment's own, which needs an approval nobody gave.
/// Kills: a launch that goes by the names Run creation listed; a refresh that
/// goes on; a Run made while the name needed an approval that loses its gate
/// when a marked identity takes the name.
#[tokio::test]
async fn a_run_listed_before_the_mark_went_away_gets_no_identity() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.approver(ANYONE).await;
    s.define(3, "aws-plan", prod(), false).await;
    let yaml = pipeline("prod", "[aws-plan]");
    let gated = s.trigger(&yaml, &push()).await[0].clone();
    s.define(4, "aws-plan", in_prod("web"), true).await;
    s.tick(&gated, ExecState::Succeeded).await;
    assert!(s.waits(&gated).await);
    assert!(s.given(&gated, "build").await.is_none(), "it still waits");

    let running = s.trigger(&yaml, &push()).await[0].clone();
    let queued = s.trigger(&yaml, &push()).await[0].clone();
    s.tick(&running, ExecState::Running).await;
    let (_, handle) = s.build(&running).await;
    assert_eq!(s.given(&running, "build").await.unwrap().len(), 1);
    let marked = CloudIdentityId::from_random_bytes([4; 24]);
    assert!(s.pg.delete_cloud_identity("acme", &marked).await.unwrap());

    for _ in 0..3 {
        s.tick(&queued, ExecState::Succeeded).await;
    }
    assert!(s.given(&queued, "build").await.is_none(), "refused");
    let (step, _) = s.build(&queued).await;
    assert_eq!(step.status, StepStatus::Failed);

    s.clock.advance(300_000);
    assert_eq!(s.refresh(&running).await, IdentityRefresh::Stopped);
    assert!(s.backend.identity_refreshes(&handle).is_empty());
}

/// A Rerun asks the same questions as the first launch: it gets the marked
/// identity with nobody asked, and is refused once the name means one that
/// needs an approval.
/// Kills: a Rerun that wants an approval the first launch did not; one that
/// goes by the names Run creation listed.
#[tokio::test]
async fn a_rerun_of_a_plan_asks_again_whether_it_needs_an_approval() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.approver(ANYONE).await;
    s.define(3, "aws-plan", prod(), false).await;
    s.define(4, "aws-plan", in_prod("web"), true).await;
    let yaml = pipeline("prod", "[aws-plan]");
    let run = s.trigger(&yaml, &push()).await[0].clone();
    for _ in 0..3 {
        s.tick(&run, ExecState::Succeeded).await;
    }
    let rerun = || async {
        s.clock.advance(3_000);
        let (db, clock, step) = (s.db.as_ref(), s.clock.as_ref(), StepId("build".into()));
        scarab_engine::rerun_step(db, clock, &run, &step, None)
            .await
            .unwrap();
        for _ in 0..3 {
            s.tick(&run, ExecState::Succeeded).await;
        }
        (
            s.build_attempts(&run).await.len(),
            s.given(&run, "build").await.map(|given| given.len()),
        )
    };
    assert_eq!(rerun().await, (2, Some(1)));

    let marked = CloudIdentityId::from_random_bytes([4; 24]);
    assert!(s.pg.delete_cloud_identity("acme", &marked).await.unwrap());
    assert_eq!(rerun().await, (3, None), "refused");
    assert_eq!(s.build(&run).await.0.status, StepStatus::Failed);
}

/// Kills: a plan its `when:` leaves out of the Run counted as one that needs
/// the approval. The gate before it would be the Environment's, and with an
/// `approve_when` every Run of another branch would be refused.
#[tokio::test]
async fn a_plan_left_out_of_the_run_needs_no_approval_either() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.approver(ANYONE).await;
    s.define(3, "aws-plan", prod(), true).await;
    for branch in ["main", "other"] {
        let yaml = format!(
            "on:\n  push: {{}}\nenvironment: prod\nsteps:\n  - {{ id: look, gate: {{ kind: \
             manual, approve_when: \"true\" }} }}\n  - {{ id: plan, image: busybox, command: \
             [\"true\"], needs: [look], identities: [aws-plan], when: \"event.branch == \
             '{branch}'\" }}\n"
        );
        let runs = s.trigger(&yaml, &push()).await;
        assert_eq!(runs.len(), 1, "`plan` runs on {branch}");
    }
}

/// Only a Run of a branch, a tag or a pull request of the repository itself
/// may go before the approval.
/// Kills: a fork's code with a role in the cloud and nobody asked; a comment,
/// which anyone may write, or a bare commit, which no branch need hold any
/// more, that starts such a Run.
#[tokio::test]
async fn a_run_that_may_not_be_the_repositorys_own_code_waits_for_the_approval() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    s.approver(ANYONE).await;
    s.define(3, "aws-plan", prod(), true).await;
    let yaml = pipeline("prod", "[aws-plan]")
        .replace("  push: {}\n", "  push: {}\n  comment: {}\n  manual: {}\n");
    let mut own_pr = fork_pr();
    if let Event::PullRequest { fork, .. } = &mut own_pr {
        *fork = false;
    }
    let comment = Event::Comment {
        actor: "mallory".into(),
        actor_id: String::new(),
        repo: repo(),
        issue: 7,
        body: "/plan".into(),
        pull_request: true,
    };
    let mut runs = Vec::new();
    for (case, event, waits) in [
        ("push", push(), false),
        ("own pull request", own_pr, false),
        ("fork", fork_pr(), true),
        ("comment", comment, true),
    ] {
        runs.push((case, s.trigger(&yaml, &event).await[0].clone(), waits));
    }
    for (git_ref, waits) in [("refs/heads/main", false), (OLDER, true)] {
        runs.push((git_ref, s.dispatch(&yaml, git_ref).await, waits));
    }
    for (case, run, waits) in runs {
        assert_eq!(s.waits(&run).await, waits, "{case}");
        s.tick(&run, ExecState::Succeeded).await;
        assert_eq!(s.given(&run, "build").await.is_none(), waits, "{case}");
    }
}

/// Kills: a stop that lives in one replica's memory: a peer, or a
/// restarted server, decides the identity again and renews what the Step
/// was told stops, and records the withheld entry again.
#[tokio::test]
async fn a_stopped_identity_stays_stopped_on_every_replica() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let (_, handle) = s.build(&run).await;
    let org = SecretScope::Org { org: "acme".into() };
    let sccache =
        s.pg.cloud_identity_at(&org, &CloudIdentityName::parse("sccache").unwrap())
            .await
            .unwrap()
            .unwrap();
    assert!(s
        .pg
        .delete_cloud_identity("acme", &sccache.id)
        .await
        .unwrap());
    s.clock.advance(300_000);
    assert_eq!(s.refresh(&run).await, IdentityRefresh::Stopped);

    // Back with the same id: a refresh from a fresh executor (another
    // replica, or this one restarted) still renews nothing.
    assert!(s.pg.insert_cloud_identity(&sccache).await.unwrap());
    s.clock.advance(300_000);
    assert_eq!(s.refresh(&run).await, IdentityRefresh::Stopped);
    assert!(s.backend.identity_refreshes(&handle).is_empty());
    let withheld = s.withheld(&run).await;
    assert_eq!(
        withheld
            .iter()
            .filter(|(k, _, _)| k == "cloud_identity")
            .count(),
        1,
        "{withheld:?}"
    );
}

/// Kills: a refresh that signs for whatever the name resolves to now: a
/// more specific identity of the name defined since the launch is another
/// subject, and the Pod mounts no key for it.
#[tokio::test]
async fn a_refresh_stops_an_identity_whose_name_now_names_another() {
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let (_, handle) = s.build(&run).await;
    assert!(s
        .pg
        .insert_cloud_identity(&token_identity(
            5,
            "sccache",
            SecretScope::Repo {
                org: "acme".into(),
                repo: "web".into(),
            },
        ))
        .await
        .unwrap());

    s.clock.advance(300_000);
    assert_eq!(s.refresh(&run).await, IdentityRefresh::Stopped);
    assert!(s.backend.identity_refreshes(&handle).is_empty());
    let withheld = s.withheld(&run).await;
    assert!(
        withheld
            .iter()
            .any(|(k, c, r)| k == "cloud_identity" && c == "changed" && r.contains("`sccache`")),
        "{withheld:?}"
    );
}

/// Kills: a refresher that renews before half a token's life, renews twice
/// in one interval, or lets two replicas renew the same Attempt.
#[tokio::test]
async fn the_refresher_renews_a_running_attempt_once_per_half_life_on_one_replica() {
    use scarab_server::identity_refresh::{IdentityRefresher, REFRESH_EVERY_MS};
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let (_, handle) = s.build(&run).await;
    let one = Arc::new(IdentityRefresher::new(
        s.executor(),
        s.db.clone(),
        s.logs.clone(),
        s.clock.clone(),
        "one".into(),
    ));
    let two = Arc::new(IdentityRefresher::new(
        s.executor(),
        s.db.clone(),
        s.logs.clone(),
        s.clock.clone(),
        "two".into(),
    ));

    one.pass().await.unwrap();
    assert!(s.backend.identity_refreshes(&handle).is_empty());
    s.clock.advance(REFRESH_EVERY_MS);
    one.pass().await.unwrap();
    two.pass().await.unwrap();
    one.pass().await.unwrap();
    assert_eq!(s.backend.identity_refreshes(&handle).len(), 1);
    s.clock.advance(REFRESH_EVERY_MS);
    two.pass().await.unwrap();
    one.pass().await.unwrap();
    assert_eq!(s.backend.identity_refreshes(&handle).len(), 2);
}

/// An Attempt whose spec asks for no identity costs one read of its spec, not
/// one per pass. Its retry is another Attempt and is read once too. One that no
/// longer runs is forgotten, which shows when the same Attempt is seen running
/// again: it is read again. The identity of the Step beside it is renewed at
/// its half life, so the passes did their work.
///
/// Kills: a read per Step per pass (every pass reads the spec of every running
/// Step of the installation); an Attempt remembered by its Step, so that its
/// retry is never read; a set of Attempts that only grows.
#[tokio::test]
async fn the_refresher_reads_the_spec_of_a_step_without_identities_once() {
    use scarab_server::identity_refresh::{IdentityRefresher, REFRESH_EVERY_MS};
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let with = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&with, ExecState::Running).await;
    let plain = s.trigger(&pipeline("", "[]"), &push()).await[0].clone();
    // Each tick polls the Step again, not only after a claim's 30 s.
    let tick_plain = async |state| {
        let exec = s.executor();
        s.backend.script_outcome(state);
        Scheduler::new(s.db.as_ref(), s.clock.as_ref(), exec.as_ref(), "sched")
            .with_outbox_visibility_ms(0)
            .tick(&plain)
            .await
            .unwrap();
    };
    tick_plain(ExecState::Running).await;
    let build = StepId("build".into());
    let refresher = Arc::new(IdentityRefresher::new(
        s.executor(),
        s.db.clone(),
        s.logs.clone(),
        s.clock.clone(),
        "one".into(),
    ));
    // The scheduler reads specs too: count those of the passes only.
    let reads_of_two_passes = async || {
        let before = s.mem.step_spec_reads(&plain, &build);
        refresher.pass().await.unwrap();
        refresher.pass().await.unwrap();
        s.mem.step_spec_reads(&plain, &build) - before
    };

    assert_eq!(reads_of_two_passes().await, 1, "the first Attempt");
    s.clock.advance(REFRESH_EVERY_MS);
    assert_eq!(reads_of_two_passes().await, 0, "it is known");
    let (_, handle) = s.build(&with).await;
    assert_eq!(s.backend.identity_refreshes(&handle).len(), 1);

    let (first, _) = s.build(&plain).await;
    let lost = ExecState::Failed {
        exit_code: None,
        class: FailureClass::Infra {
            never_started: true,
        },
        cause: None,
    };
    tick_plain(lost).await;
    tick_plain(ExecState::Running).await;
    let (second, _) = s.build(&plain).await;
    assert_ne!(first.attempts[0].id, second.attempts[0].id, "retried");
    assert_eq!(second.attempts[0].outcome, AttemptOutcome::Running);
    assert_eq!(second.status, StepStatus::Running);
    assert_eq!(reads_of_two_passes().await, 1, "the retry");

    let now_is = async |from, to| {
        let moved = s.db.record_step_transition(&plain, &build, from, to).await;
        moved.unwrap();
    };
    now_is(StepStatus::Running, StepStatus::Succeeded).await;
    assert_eq!(reads_of_two_passes().await, 0, "it does not run");
    now_is(StepStatus::Succeeded, StepStatus::Running).await;
    assert_eq!(reads_of_two_passes().await, 1, "it was forgotten");
}

/// The launch stack, with `refresh_identity_tokens` going through `during`
/// first: what a slow or hung plugin exchange looks like to the refresher.
struct DuringRefresh {
    inner: Arc<dyn Executor>,
    during:
        Box<dyn Fn() -> futures::future::BoxFuture<'static, Option<IdentityRefresh>> + Send + Sync>,
    calls: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl Executor for DuringRefresh {
    async fn launch(
        &self,
        step: &StepRun,
        spec: &scarab_engine::StepSpec,
    ) -> Result<ExecHandle, scarab_engine::ExecError> {
        self.inner.launch(step, spec).await
    }
    async fn poll(&self, h: &ExecHandle) -> Result<ExecState, scarab_engine::ExecError> {
        self.inner.poll(h).await
    }
    async fn cancel(&self, h: &ExecHandle) -> Result<(), scarab_engine::ExecError> {
        self.inner.cancel(h).await
    }
    fn unit_handle(&self, s: &StepRun) -> Option<ExecHandle> {
        self.inner.unit_handle(s)
    }
    async fn torn_down(&self, h: &ExecHandle) -> Result<bool, scarab_engine::ExecError> {
        self.inner.torn_down(h).await
    }
    async fn results_delivery_failure(
        &self,
        h: &ExecHandle,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        self.inner.results_delivery_failure(h).await
    }
    async fn workspace_provisioning(
        &self,
        h: &ExecHandle,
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
        h: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, scarab_engine::ExecError> {
        self.inner.infra_condition(h).await
    }
    async fn delete_unit_secrets(&self, h: &ExecHandle) -> Result<(), scarab_engine::ExecError> {
        self.inner.delete_unit_secrets(h).await
    }
    async fn refresh_identity_tokens(
        &self,
        step: &StepRun,
        spec: &scarab_engine::StepSpec,
    ) -> Result<IdentityRefresh, scarab_engine::ExecError> {
        self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        match (self.during)().await {
            Some(answer) => Ok(answer),
            None => self.inner.refresh_identity_tokens(step, spec).await,
        }
    }
    async fn log_source_state(
        &self,
        s: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, scarab_engine::ExecError> {
        self.inner.log_source_state(s).await
    }
}

/// Kills: a refresher that refreshes one Attempt after another, so one
/// whose plugin does not answer holds back every other Attempt's renewal.
/// Each refresh here waits until two are in flight at once: one at a time,
/// the pass never ends.
#[tokio::test]
async fn the_refresher_renews_attempts_side_by_side() {
    use scarab_server::identity_refresh::{IdentityRefresher, REFRESH_EVERY_MS};
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let mut handles = Vec::new();
    for _ in 0..2 {
        let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
        s.tick(&run, ExecState::Running).await;
        handles.push(s.build(&run).await.1);
    }
    let both = Arc::new(tokio::sync::Barrier::new(2));
    let exec = Arc::new(DuringRefresh {
        inner: s.executor(),
        during: Box::new(move || {
            let both = both.clone();
            Box::pin(async move {
                both.wait().await;
                None
            })
        }),
        calls: Default::default(),
    });
    let refresher = Arc::new(IdentityRefresher::new(
        exec,
        s.db.clone(),
        s.logs.clone(),
        s.clock.clone(),
        "one".into(),
    ));
    s.clock.advance(REFRESH_EVERY_MS);
    tokio::time::timeout(std::time::Duration::from_secs(10), refresher.pass())
        .await
        .expect("both refreshes were in flight at once")
        .unwrap();
    for handle in &handles {
        assert_eq!(s.backend.identity_refreshes(handle).len(), 1);
    }
}

/// Kills: a retry counted from before a refresh that took long, so an
/// Attempt whose plugin hangs is due again the moment its refresh fails,
/// and takes a slot every pass; an activity log that shows the error meant
/// for the server's log, or leaves out why.
#[tokio::test]
async fn a_failed_refresh_is_retried_a_minute_after_it_ended() {
    use scarab_server::identity_refresh::{IdentityRefresher, REFRESH_EVERY_MS, RETRY_AFTER_MS};
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    let clock = s.clock.clone();
    let exec = Arc::new(DuringRefresh {
        inner: s.executor(),
        // Two minutes pass in the call, which then fails.
        during: Box::new(move || {
            clock.advance(2 * RETRY_AFTER_MS);
            Box::pin(async {
                Some(IdentityRefresh::Failed {
                    error: "the plugin at http://plugin.internal did not answer".into(),
                    reason: Some("cloud identity `sccache`: the cloud answered 403".into()),
                    expires_at: None,
                })
            })
        }),
        calls: Default::default(),
    });
    let refresher = Arc::new(IdentityRefresher::new(
        exec.clone(),
        s.db.clone(),
        s.logs.clone(),
        s.clock.clone(),
        "one".into(),
    ));
    let calls = || exec.calls.load(std::sync::atomic::Ordering::SeqCst);
    s.clock.advance(REFRESH_EVERY_MS);
    refresher.pass().await.unwrap();
    assert_eq!(calls(), 1);
    refresher.pass().await.unwrap();
    assert_eq!(calls(), 1, "not due again until a minute after it ended");
    s.clock.advance(RETRY_AFTER_MS);
    refresher.pass().await.unwrap();
    assert_eq!(calls(), 2);

    let notes: Vec<String> =
        s.db.events(&run)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|e| match e.kind {
                EventPayload::Raw(v) if v["event"] == "CloudIdentityRefreshFailed" => {
                    Some(v.to_string())
                }
                _ => None,
            })
            .collect();
    let [note] = notes.as_slice() else {
        panic!("one entry for a run of failures: {notes:?}");
    };
    assert!(
        note.contains(". Reason: cloud identity `sccache`: the cloud answered 403\""),
        "{note}"
    );
    assert!(!note.contains("plugin.internal"), "{note}");
}

/// Kills: the next refresh after a slow success counted from when the call
/// ended, so it falls due after the lease taken before the call has passed
/// its TTL and a peer may take the Attempt over (review, flow audit 0.18.0).
#[tokio::test]
async fn a_slow_refresh_schedules_the_next_one_within_its_lease() {
    use scarab_server::identity_refresh::{
        IdentityRefresher, MAX_REFRESH_EVERY_MS, REFRESH_EVERY_MS,
    };
    let Some(s) = Stack::new(true).await else {
        return;
    };
    let run = s.trigger(&pipeline("", "[sccache]"), &push()).await[0].clone();
    s.tick(&run, ExecState::Running).await;
    const SLOW_MS: i64 = 4 * 60_000;
    let clock = s.clock.clone();
    let first = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let exec = Arc::new(DuringRefresh {
        inner: s.executor(),
        // The first call takes four minutes; each succeeds, with
        // credentials that outlive any refresh interval.
        during: Box::new(move || {
            if first.swap(false, std::sync::atomic::Ordering::SeqCst) {
                clock.advance(SLOW_MS);
            }
            Box::pin(async {
                Some(IdentityRefresh::Replaced {
                    expires_at: i64::MAX / 1000,
                })
            })
        }),
        calls: Default::default(),
    });
    let refresher = Arc::new(IdentityRefresher::new(
        exec.clone(),
        s.db.clone(),
        s.logs.clone(),
        s.clock.clone(),
        "one".into(),
    ));
    let calls = || exec.calls.load(std::sync::atomic::Ordering::SeqCst);
    s.clock.advance(REFRESH_EVERY_MS);
    refresher.pass().await.unwrap();
    assert_eq!(calls(), 1);
    // The bound counted from the refresh's start, not its end.
    s.clock.advance(MAX_REFRESH_EVERY_MS - SLOW_MS);
    refresher.pass().await.unwrap();
    assert_eq!(calls(), 2, "due within the bound of the lease's start");
}
