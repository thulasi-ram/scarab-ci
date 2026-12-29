//! ADR 0099: what a Run's Steps get of the permissions their library lists,
//! when the Run is created, when its Step launches and when its identity is
//! refreshed, and that the policy test answers as Run creation does.
//!
//! Real admission, router, launch decorator and scheduler; libraries and
//! cloud identities in a real Postgres (`fresh_pg`; skipped without
//! `SCARAB_TEST_DATABASE_URL`), the rest in memory.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore, LibraryLimit,
};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::{ExecState, FailureClass, IdentityRefresh};
use scarab_engine::stores::*;
use scarab_engine::{Clock, Executor, FailureKind, RunId, Scheduler, StepId, StepRun, StepSpec};
use scarab_forge::{Event, RepoRef};
use scarab_policy::library::{
    content_hash, LibraryIdentityChoice, LibraryStore, LibraryVersion, NewInstallation, Replaces,
    RepositoryRead, TrustGrant, TrustedSource,
};
use scarab_policy::policy::Policy;
use scarab_policy::store::{NewPolicy, PolicyScope, PolicyStore};
use scarab_project::EnvironmentGovernanceStore;
use scarab_secrets::{Secret, SecretProvider, SecretScope};
use scarab_secrets_postgres::PostgresSecrets;
use scarab_server::forge_token::ForgeCredentialExecutor;
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::{
    build_executor_stack, router, trigger_runs_from_event, AdmissionPorts, AppState, LogService,
    SecretInjectingExecutor, TriggerOutcome,
};
use scarab_testkit::{
    FakeClock, FakeExecutor, FakeForge, InMemoryDb, InMemoryEnvironmentGovernance,
    InMemoryLibraries, InMemoryObjectStore, InMemoryPolicies,
};

use crate::secrets::exchange_stack::{
    identity, installation, manifest, passthrough, settings, token_identity, PLUGIN_ID,
};

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
const FILE: &str = "github.com/acme/libs//image.yaml";
const VARIABLE: &str = "SCARAB_LIBRARY_IDENTITY_REGISTRY";
/// How the notice of no registry credential ends for a Step that holds the
/// cloud identity, and for one that holds none.
const ASKS_INSTEAD: &str = "; it asks with its cloud identity `ecr-push` instead";
const PUSH_FAILS: &str = "; a push from it fails at the registry";

/// A library whose `push` Step asks for a cloud identity `registry` and the
/// registry credential, and whose `clone` Step asks for the forge
/// credentials. Each of `required` is not optional.
fn library(required: &[&str]) -> String {
    let optional = |entry: &str| !required.contains(&entry);
    format!(
        r#"
kind: library
requires: {{ scarab: ">=0.26.0" }}
permissions:
  cloud_identities:
    - {{ name: registry, reason: Pushes the image, optional: {} }}
  registry_credential: {{ reason: Pushes the image, optional: {} }}
  forge_credentials: {{ reason: Reads the repository, optional: {} }}
interface:
  inputs:
    - {{ name: push, type: boolean, required: false, default: true }}
steps:
  - {{ id: clone, image: git:1, forge_token: read }}
  - id: push
    image: crane:1
    needs: [clone]
    registry_auth: ${{{{ inputs.push }}}}
    identities: [{{ name: registry, if: "${{{{ inputs.push }}}}" }}]
"#,
        optional("registry"),
        optional("registry_credential"),
        optional("forge_credentials"),
    )
}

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
        title: "bump".into(),
        base: "main".into(),
        head_branch: "feature".into(),
        fork: true,
    }
}

/// A Pipeline that invokes the library as `image`, with `extra` keys on the
/// Step, and `top` above the Steps.
fn pipeline(top: &str, extra: &str) -> String {
    format!(
        "on:\n  push: {{}}\n  pull_request: {{}}\n{top}steps:\n  - {{ id: image, invoke: \
         \"lib:image\"{extra} }}\n"
    )
}

struct World {
    db: Arc<InMemoryDb>,
    pg: Arc<PostgresDb>,
    libs: Arc<PostgresDb>,
    secrets: Arc<PostgresSecrets>,
    clock: Arc<FakeClock>,
    backend: Arc<FakeExecutor>,
    logs: Arc<LogService>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    /// The Policies Run creation and the policy test read. None by default.
    policies: Option<Arc<InMemoryPolicies>>,
    _tdb: crate::common::TestDb,
}

impl World {
    /// `content` installed in `acme` as `image`, its source trusted with all
    /// it lists, and `ecr-push` defined at the org. The org has an identity
    /// named `registry` too, which no choice names. `None` without Postgres.
    async fn new(content: &str) -> Option<Self> {
        let (tdb, pg) = crate::common::fresh_pg().await?;
        for (seed, name) in [(1, "ecr-push"), (2, "registry"), (3, "other")] {
            let identity = CloudIdentity {
                usable_before_approval: false,
                only_library: None,
                id: CloudIdentityId::from_random_bytes([seed; 24]),
                scope: SecretScope::Org { org: "acme".into() },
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
            };
            assert!(pg.insert_cloud_identity(&identity).await.unwrap());
        }
        let libs = pg.clone();
        libs.put_version(&LibraryVersion {
            repository_id: None,
            org: "acme".into(),
            content_hash: content_hash(content),
            content: content.into(),
            source: format!("{FILE}@{}", "1".repeat(40)),
            name: "image".into(),
            fetched_by: "amy".into(),
            fetched_at: 1,
            requested_ref: None,
            resolved_commit: String::new(),
        })
        .await
        .unwrap();
        libs.install(
            &NewInstallation {
                org: "acme".into(),
                name: "image".into(),
                content_hash: content_hash(content),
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
        for grant in [TrustGrant::RegistryCredential, TrustGrant::ForgeCredentials] {
            libs.trust_source(&TrustedSource {
                repository_id: None,
                org: "acme".into(),
                source: FILE.into(),
                grant,
                trusted_by: "amy".into(),
                trusted_at: 1,
                step_up_ref: None,
            })
            .await
            .unwrap();
        }
        let secrets = Arc::new(PostgresSecrets::with_master(tdb.pool.clone(), [7; 32]));
        secrets.migrate().await.unwrap();
        let db = Arc::new(InMemoryDb::new());
        let clock = Arc::new(FakeClock::new(1_000));
        Some(Self {
            logs: Arc::new(
                LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone())
                    .with_clock(clock.clone()),
            ),
            db,
            pg,
            libs,
            secrets,
            clock,
            backend: Arc::new(FakeExecutor::new()),
            governance: Arc::new(InMemoryEnvironmentGovernance::new().with_project_overlay(
                "acme",
                "web",
                "prod",
                Default::default(),
            )),
            policies: None,
            _tdb: tdb,
        })
    }

    async fn choose(&self, identity: &str) {
        self.choose_for("registry", identity).await;
    }

    /// Choose `identity` for the library's entry `request`.
    async fn choose_for(&self, request: &str, identity: &str) {
        self.libs
            .choose_identity(&LibraryIdentityChoice {
                repository_id: None,
                org: "acme".into(),
                source: FILE.into(),
                request: request.into(),
                identity: identity.into(),
                chosen_by: "amy".into(),
                chosen_at: 1,
                step_up_ref: None,
            })
            .await
            .unwrap();
    }

    async fn clear(&self) {
        self.libs
            .clear_identity("acme", FILE, "registry")
            .await
            .unwrap();
    }

    /// Set the org's secret `name`.
    async fn set(&self, name: &str) {
        let secret = Secret {
            key: name.into(),
            value: format!("{name}-value").into_bytes(),
        };
        let org = SecretScope::Org { org: "acme".into() };
        self.secrets.put(&org, secret).await.unwrap();
    }

    async fn unset(&self, name: &str) {
        let org = SecretScope::Org { org: "acme".into() };
        self.secrets.delete(&org, name).await.unwrap();
    }

    /// Require an approver for `prod`.
    async fn approvers_of_prod(&self) {
        self.governance
            .change_environment_governance(
                scarab_project::EnvironmentGovernanceChange::Baseline {
                    org: "acme",
                    environment: "prod",
                    rules: &scarab_project::EnvironmentProtectionRules {
                        approvers: vec!["amy".into()],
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

    /// Limit the org's `ecr-push` to the library `source` in the repository
    /// `id`; `None` takes the limit off.
    async fn limit(&self, to: Option<(&str, u64)>) {
        let name = CloudIdentityName::parse("ecr-push").unwrap();
        let org = SecretScope::Org { org: "acme".into() };
        let found = self.pg.cloud_identity_at(&org, &name).await.unwrap();
        let was = found.expect("defined");
        let mut identity = was.clone();
        identity.only_library = to.map(|(source, repository_id)| LibraryLimit {
            source: source.into(),
            repository_id,
        });
        let updated = self.pg.update_cloud_identity(&identity, &was).await;
        assert!(updated.unwrap());
    }

    /// Give the org's token identity `name` the targets `targets`, each with
    /// the audience `<target>.sts.example`.
    async fn targets(&self, name: &str, targets: &[&str]) {
        let name = CloudIdentityName::parse(name).unwrap();
        let org = SecretScope::Org { org: "acme".into() };
        let found = self.pg.cloud_identity_at(&org, &name).await.unwrap();
        let was = found.expect("defined");
        let targets: serde_json::Map<String, Value> = targets
            .iter()
            .map(|t| {
                let audience = format!("{t}.sts.example");
                (t.to_string(), json!({ "audience": audience }))
            })
            .collect();
        let form = CloudIdentityForm::Token;
        let now = CloudIdentity {
            service: CloudIdentityService::with_targets(form, None, targets.into()).unwrap(),
            ..was.clone()
        };
        assert!(self.pg.update_cloud_identity(&now, &was).await.unwrap());
    }

    fn forge(&self, yaml: &str) -> FakeForge {
        FakeForge::new()
            .with_file(".scarab/ci.yaml", yaml)
            .with_commit("refs/heads/main", SHA)
            .with_commit("refs/heads/feature", SHA)
    }

    async fn trigger(&self, yaml: &str, event: &Event) -> TriggerOutcome {
        self.trigger_on(&self.forge(yaml), event).await
    }

    async fn trigger_on(&self, forge: &FakeForge, event: &Event) -> TriggerOutcome {
        let placement: scarab_executor_k8s::PlacementConfig = serde_json::from_value(json!({
            "profiles": [
                { "name": "ecr-push", "registry_auth_only": true,
                  "k8s": { "spec": { "tolerations": [
                      { "key": "push", "operator": "Exists" }
                  ] } } }
            ]
        }))
        .unwrap();
        let signer = crate::common::cloud_identity::signer();
        let mut ports = AdmissionPorts::governance(Some(self.governance.as_ref()))
            .with_libraries(self.libs.as_ref());
        ports.cloud_identities = Some(self.pg.as_ref());
        ports.cloud_identity_signer = Some(signer.as_ref());
        ports.plugins = Some(self.pg.as_ref());
        ports.placement = Some(&placement);
        ports.secrets = Some(self.secrets.as_ref());
        if let Some(policies) = &self.policies {
            ports = ports.with_policies(policies.as_ref());
        }
        trigger_runs_from_event(forge, self.db.as_ref(), self.clock.as_ref(), ports, event)
            .await
            .unwrap()
    }

    /// The one Run `event` creates from `yaml`.
    async fn run(&self, yaml: &str, event: &Event) -> RunId {
        let out = self.trigger(yaml, event).await;
        assert_eq!(out.runs.len(), 1, "{:?}", out.refused);
        out.runs[0].clone()
    }

    async fn spec(&self, run: &RunId, step: &str) -> StepSpec {
        self.db
            .step_spec(run, &StepId(step.into()))
            .await
            .unwrap()
            .unwrap_or_else(|| panic!("no stored `{step}`"))
    }

    fn app(&self, yaml: &str) -> axum::Router {
        router(
            AppState::new(self.db.clone(), self.clock.clone(), self.logs.clone())
                .with_forge(Arc::new(self.forge(yaml)))
                .with_libraries(self.libs.clone())
                .with_secrets(self.secrets.clone())
                .with_cloud_identities(self.pg.clone())
                .with_cloud_identity_signer(crate::common::cloud_identity::signer())
                .with_plugins(self.pg.clone(), PluginPolicy::off())
                .with_environment_governance(self.governance.clone())
                .with_policies(self.policies.clone().unwrap_or_default()),
        )
    }

    async fn call(&self, yaml: &str, req: Request<Body>) -> Value {
        let resp = self.app(yaml).oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes).into_owned();
        assert_eq!(status, StatusCode::OK, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    /// The policy test's answer for `yaml` on a push.
    async fn policy_test(&self, yaml: &str) -> Value {
        let body = json!({ "pipeline": {
            "yaml": yaml,
            "path": ".scarab/ci.yaml",
            "project": "web",
            "trigger": { "kind": "push", "ref": "refs/heads/main", "sha": SHA }
        } });
        let req = Request::post("/v1/orgs/acme/policy-test")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.call(yaml, req).await
    }

    /// The `(kind, cause)` pairs the Run page lists on `step`.
    async fn withheld(&self, run: &RunId, step: &str) -> Vec<(String, String)> {
        let told = self.told(run, step).await;
        told.into_iter().map(|(k, c, _)| (k, c)).collect()
    }

    /// The sentence the Run page gives `image/push` for the registry
    /// credential it has not got.
    async fn no_registry(&self, run: &RunId) -> String {
        let told = self.told(run, "image/push").await;
        let found = told.iter().find(|(k, _, _)| k == "registry_credential");
        found.unwrap_or_else(|| panic!("{told:?}")).2.clone()
    }

    /// Each `(kind, cause, reason)` the Run page lists on `step`.
    async fn told(&self, run: &RunId, step: &str) -> Vec<(String, String, String)> {
        let req = Request::get(format!("/v1/runs/{}", run.0))
            .body(Body::empty())
            .unwrap();
        let detail = self.call("", req).await;
        let step = detail["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["id"] == step)
            .unwrap()
            .clone();
        step["withheld"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|w| {
                let text = |k: &str| w[k].as_str().unwrap().to_string();
                (text("kind"), text("cause"), text("reason"))
            })
            .collect()
    }

    /// The production executor stack over the fake backend. No scope sets
    /// `REGISTRY_AUTH`.
    fn executor(&self) -> Arc<dyn Executor> {
        let secrets = self.secrets.clone();
        build_executor_stack(
            self.backend.clone(),
            self.logs.clone(),
            self.clock.clone(),
            |ledger| {
                SecretInjectingExecutor::new(
                    ledger,
                    self.db.clone(),
                    secrets.clone(),
                    self.logs.clone(),
                )
                .with_clock(self.clock.clone())
                .with_libraries(self.libs.clone())
                .with_cloud_identities(
                    self.pg.clone(),
                    self.pg.clone(),
                    Some(crate::common::cloud_identity::signer()),
                )
            },
            |with_secrets, logs| {
                ForgeCredentialExecutor::new(with_secrets, Arc::new(FakeForge::new()), logs)
                    .with_secrets(secrets.clone())
                    .with_libraries(self.db.clone(), self.libs.clone())
                    .with_clock(self.clock.clone())
            },
        )
    }

    async fn ticks(&self, run: &RunId, outcome: ExecState) {
        let exec = self.executor();
        let sched = Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            exec.as_ref(),
            "sched",
        );
        self.backend.script_outcome(outcome);
        for _ in 0..4 {
            sched.tick(run).await.unwrap();
        }
    }

    /// The spec the newest Attempt of `image/push` launched with.
    async fn launched(&self, run: &RunId) -> Option<StepSpec> {
        let step = self.fenced(run).await;
        self.backend.launched_spec(&FakeExecutor::handle_for(&step))
    }

    /// `image/push`, fenced to its newest Attempt.
    async fn fenced(&self, run: &RunId) -> StepRun {
        self.fenced_step(run, "image/push").await
    }

    async fn fenced_step(&self, run: &RunId, id: &str) -> StepRun {
        let mut step = self
            .db
            .steps_of_run(run)
            .await
            .unwrap()
            .into_iter()
            .find(|s| s.step.0 == id)
            .unwrap();
        let last = step.attempts.pop().expect("the Step was tried");
        step.attempts = vec![last];
        step
    }
}

fn variable(spec: &StepSpec) -> Option<&str> {
    spec.env
        .iter()
        .find(|(n, _)| n == VARIABLE)
        .map(|(_, v)| v.as_str())
}

/// The library with no forge credentials entry and no `clone` Step, which a
/// launch needs a forge for.
fn push_only(required: &[&str]) -> String {
    library(required)
        .lines()
        .filter(|l| !l.contains("forge_credentials") && !l.contains("id: clone"))
        .filter(|l| !l.contains("needs: [clone]"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Run creation, one library per case: what is missing refuses the Run when
/// it is required, naming the Step, the library, the entry and its reason,
/// and leaves the Step without it when it is optional.
/// Kills: an entry with no choice looked up by its own name (the org has an
/// identity `registry`); `registry_auth` taken off a Step whose optional
/// grant is missing, which would refuse its push profile; a refusal that
/// reads `optional` for one kind only.
#[tokio::test]
async fn run_creation_refuses_a_missing_required_entry_and_runs_without_an_optional_one() {
    let yaml = pipeline("", ", placement_profiles: { push: [ecr-push] }");
    let entries = ["registry", "registry_credential", "forge_credentials"];
    for missing in ["nothing", "choice", "definition", "registry", "forge"] {
        for required in [true, false] {
            let case = format!("{missing} required={required}");
            let content = library(if required { &entries } else { &[] });
            let Some(w) = World::new(&content).await else {
                return;
            };
            if missing != "choice" {
                w.choose(if missing == "definition" {
                    "nope"
                } else {
                    "ecr-push"
                })
                .await;
            }
            let grant = match missing {
                "registry" => Some(TrustGrant::RegistryCredential),
                "forge" => Some(TrustGrant::ForgeCredentials),
                _ => None,
            };
            if let Some(grant) = grant {
                w.libs
                    .untrust_source("acme", FILE, &[grant], None)
                    .await
                    .unwrap();
            }
            let out = w.trigger(&yaml, &push()).await;
            if required && missing != "nothing" {
                assert!(out.runs.is_empty(), "{case}");
                let why = &out.refused[0].reason;
                let (step, words, reason) = match missing {
                    "choice" => ("push", "has not chosen one", "Pushes the image"),
                    "definition" => ("push", "`nope` is not defined", "Pushes the image"),
                    "registry" => ("push", "the registry credential", "Pushes the image"),
                    _ => ("clone", "the forge credentials", "Reads the repository"),
                };
                for expected in [
                    &format!("step `image/{step}`"),
                    "`lib:image`",
                    words,
                    reason,
                ] {
                    assert!(why.contains(expected), "{case}: `{expected}` in {why}");
                }
                let refused =
                    w.db.refused_runs_for_tenant("acme", "web", 10)
                        .await
                        .unwrap();
                assert_eq!(refused[0].reason_kind, "library_permission", "{case}");
                continue;
            }
            assert_eq!(out.runs.len(), 1, "{case}: {:?}", out.refused);
            let run = &out.runs[0];
            let spec = w.spec(run, "image/push").await;
            let has_identity = !matches!(missing, "choice" | "definition");
            assert_eq!(
                spec.identities,
                if has_identity {
                    vec!["ecr-push"]
                } else {
                    vec![]
                },
                "{case}"
            );
            assert_eq!(
                variable(&spec),
                has_identity.then_some("ecr-push"),
                "{case}"
            );
            let auth = spec.registry_auth.as_ref().expect("still asks for it");
            assert_eq!(auth.library.is_some(), missing != "registry", "{case}");
            assert_eq!(spec.placement_profiles, ["ecr-push"], "{case}");
            let clone = w.spec(run, "image/clone").await;
            assert_eq!(clone.forge_token.is_some(), missing != "forge", "{case}");
            let told: Vec<(String, String)> = [
                w.withheld(run, "image/clone").await,
                w.withheld(run, "image/push").await,
            ]
            .concat();
            let expected = match missing {
                "choice" => vec![("cloud_identity", "not_chosen")],
                "definition" => vec![("cloud_identity", "not_set")],
                "registry" => vec![("registry_credential", "not_trusted")],
                "forge" => vec![("forge_token", "not_trusted")],
                _ => vec![],
            };
            let expected: Vec<(String, String)> = expected
                .into_iter()
                .map(|(k, c)| (k.to_string(), c.to_string()))
                .collect();
            assert_eq!(told, expected, "{case}");
            if missing == "registry" {
                let why = w.no_registry(run).await;
                assert!(why.contains("not one the org trusts"), "{case}: {why}");
                assert!(why.ends_with(ASKS_INSTEAD), "{case}: {why}");
            }
        }
    }
}

/// A library that is a file of the repository has no page, and no org admin
/// can give it anything: its refusals say so, for a grant and for an
/// identity.
#[tokio::test]
async fn a_refusal_of_a_repository_file_names_no_library_page() {
    let Some(w) = World::new(&library(&[])).await else {
        return;
    };
    let file = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: registry, reason: Pushes the image }
  forge_credentials: { reason: Reads the repository }
steps:
  - { id: clone, image: git:1, forge_token: read }
  - { id: push, image: crane:1, identities: [registry] }
"#;
    let yaml = "on: { push: {} }\nsteps:\n  - { id: image, invoke: file:.scarab/lib/image.yaml }\n";
    let forge = w.forge(yaml).with_file(".scarab/lib/image.yaml", file);
    let out = w.trigger_on(&forge, &push()).await;
    assert!(out.runs.is_empty());
    let why = &out.refused[0].reason;
    assert_eq!(why.matches("a file of the repository").count(), 2, "{why}");
    assert!(!why.contains("library's page"), "{why}");
}

/// Steps that need nothing refuse nothing. `push: false` asks for no
/// identity, so an Environment with approvers adds no gate for it; a Step a
/// `when:` leaves out refuses nothing; a fork's Run is created, and its Step
/// has neither the identity nor the variable.
/// Kills: `if` decided after the Environment's gate; a required entry that
/// refuses a fork pull request.
#[tokio::test]
async fn a_step_that_does_not_push_brings_no_gate_and_a_forks_run_is_created() {
    let Some(w) = World::new(&library(&["registry", "registry_credential"])).await else {
        return;
    };
    // Left out: nothing chosen yet, and the Run is created. It needs a Step
    // that runs, for an event that leaves out every Step creates none.
    let left_out = pipeline("", ", when: \"event.branch == 'release'\"");
    let run = w
        .run(
            &format!("{left_out}  - {{ id: test, image: busybox }}\n"),
            &push(),
        )
        .await;
    assert!(w.spec(&run, "image/push").await.identities.is_empty());

    // Nothing is chosen for a fork either.
    let run = w.run(&pipeline("", ""), &fork_pr()).await;
    let spec = w.spec(&run, "image/push").await;
    assert_eq!((spec.identities.len(), variable(&spec)), (0, None));
    w.choose("ecr-push").await;
    let run = w.run(&pipeline("", ""), &fork_pr()).await;
    let spec = w.spec(&run, "image/push").await;
    assert_eq!((spec.identities.len(), variable(&spec)), (0, None));
    let told = w.withheld(&run, "image/push").await;
    assert!(
        told.contains(&("cloud_identity".into(), "fork_code".into())),
        "{told:?}"
    );

    w.approvers_of_prod().await;
    for (pushes, gates) in [(false, 0), (true, 1)] {
        let yaml = pipeline(
            "environment: prod\n",
            &format!(", with: {{ push: {pushes} }}"),
        );
        let run = w.run(&yaml, &push()).await;
        let steps = w.db.steps_of_run(&run).await.unwrap();
        assert_eq!(steps.len() - 2, gates, "push: {pushes}: {steps:?}");
        assert_eq!(
            variable(&w.spec(&run, "image/push").await).is_some(),
            pushes
        );
    }
}

/// The policy test answers what Run creation does, with the same words.
#[tokio::test]
async fn the_policy_test_refuses_what_run_creation_refuses() {
    let Some(w) = World::new(&library(&["registry"])).await else {
        return;
    };
    let yaml = pipeline("", "");
    let created = w.trigger(&yaml, &push()).await;
    let why = created.refused[0].reason.clone();
    let b = w.policy_test(&yaml).await;
    assert_eq!(b["decision"]["outcome"]["kind"], "deny", "{b}");
    assert!(
        b["decision"]["outcome"]
            .to_string()
            .contains("has not chosen one"),
        "{b}"
    );
    assert!(why.contains("has not chosen one"), "{why}");

    w.choose("ecr-push").await;
    let b = w.policy_test(&yaml).await;
    assert_eq!(b["decision"]["outcome"]["kind"], "allow", "{b}");
}

/// Two entries whose chosen identities set one variable: Run creation and
/// the policy test refuse the Run, though both entries are optional. So they
/// do when the library's Step sets a variable of its one identity itself. The
/// Run is created once the org chooses identities that do not clash.
///
/// Kills: a check that sees the Pipeline's own Steps only; one that takes an
/// optional entry's identity away and runs the Step with the other's role.
#[tokio::test]
async fn an_org_that_chose_two_identities_for_one_variable_gets_no_run() {
    const CONTENT: &str = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: cluster, reason: Reaches the cluster, optional: true }
    - { name: charts, reason: Reads the charts, optional: true }
steps:
  - { id: deploy, image: helm:3, identities: [cluster, charts] }
  - { id: lint, image: helm:3, identities: [charts], env: [[CLOUD_ROLE, mine]] }
"#;
    let Some(w) = World::new(CONTENT).await else {
        return;
    };
    let plugin = installation(PLUGIN_ID, "cloud", manifest());
    let plugins: &dyn scarab_plugin::PluginStore = w.pg.as_ref();
    plugins.install(&plugin).await.unwrap();
    let bound = passthrough(PLUGIN_ID, "https://sessions.example");
    plugins.put_connection(&bound).await.unwrap();
    for (seed, name) in [(11, "aws-a"), (12, "aws-b")] {
        let identity = CloudIdentity {
            scope: SecretScope::Org { org: "acme".into() },
            ..identity(seed, name, "cloud", settings())
        };
        assert!(w.pg.insert_cloud_identity(&identity).await.unwrap());
    }
    let yaml = pipeline("", "");
    let twice = "step `image/deploy`: library `lib:image` has cloud identities `aws-a` (for \
                 `cluster`) and `aws-b` (for `charts`), and both set `CLOUD_CREDENTIALS_URI`";
    let in_the_file = "step `image/lint`: library `lib:image` has cloud identity `aws-b` (for \
                       `charts`), which sets `CLOUD_ROLE`, and the library's step sets it too";
    // `other` is a `token` identity, which sets no variable of a plugin's.
    for (cluster, charts, refusals) in [
        ("aws-a", "aws-b", vec![twice, in_the_file]),
        ("other", "aws-b", vec![in_the_file]),
        ("aws-a", "other", vec![]),
    ] {
        w.choose_for("cluster", cluster).await;
        w.choose_for("charts", charts).await;
        let case = format!("cluster={cluster} charts={charts}");
        let created = w.trigger(&yaml, &push()).await;
        let tested = w.policy_test(&yaml).await;
        let outcome = &tested["decision"]["outcome"];
        if refusals.is_empty() {
            assert_eq!(created.runs.len(), 1, "{case}: {:?}", created.refused);
            assert_eq!(outcome["kind"], "allow", "{case}: {tested}");
            continue;
        }
        assert!(created.runs.is_empty(), "{case}");
        assert_eq!(outcome["kind"], "deny", "{case}: {tested}");
        let why = &created.refused[0].reason;
        assert_eq!(why.matches("step `").count(), refusals.len(), "{why}");
        for refusal in refusals {
            assert!(why.contains(refusal), "{case}: {why}");
            assert!(outcome.to_string().contains(refusal), "{case}: {tested}");
        }
    }
}

/// ADR 0105: the org chose an identity with targets for the entry, and the
/// invoke Step names one of them. A target that is missing, or that the
/// identity does not have, is a mistake in the Pipeline file, so it refuses
/// the Run for an optional entry too, and says what to write.
/// Kills: an optional entry with a wrong target that is only left out, so
/// that a build goes green and pushes nothing.
#[tokio::test]
async fn a_wrong_target_refuses_the_run_for_an_optional_entry_too() {
    let lists: [&[&str]; 2] = [&["registry"], &[]];
    for required in lists {
        let Some(w) = World::new(&push_only(required)).await else {
            return;
        };
        w.targets("ecr-push", &["data", "web"]).await;
        for (chosen, targets, says) in [
            (
                "ecr-push",
                "",
                &[
                    "needs a target; it has `data`, `web`",
                    "Write `targets: { registry: <target> }` on the invoke step",
                ][..],
            ),
            (
                "ecr-push",
                ", targets: { registry: prod }",
                &["has no target `prod`; it has `data`, `web`"][..],
            ),
            (
                "other",
                ", targets: { registry: data }",
                &["has no targets", "Remove `registry` from `targets`"][..],
            ),
        ] {
            let case = format!("required={required:?} chosen={chosen}{targets}");
            w.choose(chosen).await;
            let out = w.trigger(&pipeline("", targets), &push()).await;
            assert!(out.runs.is_empty(), "{case}");
            let why = &out.refused[0].reason;
            assert!(why.contains("step `image/push`"), "{case}: {why}");
            for part in says {
                assert!(why.contains(part), "{case}: {why}");
            }
        }
        w.choose("ecr-push").await;
        let yaml = pipeline("", ", targets: { registry: data }");
        let spec = w.spec(&w.run(&yaml, &push()).await, "image/push").await;
        assert_eq!(spec.identities, ["ecr-push"], "{required:?}");
        let target = spec.identity_targets.get("ecr-push");
        assert_eq!(target.map(String::as_str), Some("data"), "{required:?}");
    }
}

/// The org chose one identity for two entries of a Step, and the Pipeline
/// names a target for each. A Step gets an identity once, so two different
/// targets refuse the Run, naming both entries; one target for both does not.
/// Kills: the first of the two targets given, silently, to a Step that uses
/// the second account's name too.
#[tokio::test]
async fn one_identity_for_two_targets_in_a_step_gets_no_run() {
    const CONTENT: &str = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: cluster, reason: Reaches the cluster, optional: true }
    - { name: charts, reason: Reads the charts, optional: true }
steps:
  - { id: deploy, image: helm:3, identities: [cluster, charts] }
"#;
    let Some(w) = World::new(CONTENT).await else {
        return;
    };
    w.targets("ecr-push", &["data", "web"]).await;
    w.choose_for("cluster", "ecr-push").await;
    w.choose_for("charts", "ecr-push").await;
    let yaml = |charts: &str| {
        let targets = format!(", targets: {{ cluster: data, charts: {charts} }}");
        pipeline("", &targets)
    };
    let out = w.trigger(&yaml("web"), &push()).await;
    assert!(out.runs.is_empty());
    let why = &out.refused[0].reason;
    assert!(
        why.contains(
            "gets cloud identity `ecr-push` with target `data` for `cluster` and with target \
             `web` for `charts`"
        ),
        "{why}"
    );
    let run = w.run(&yaml("data"), &push()).await;
    let spec = w.spec(&run, "image/deploy").await;
    assert_eq!(spec.identities, ["ecr-push"]);
}

/// The docs page with the rule over cloud identity targets.
const POLICIES_PAGE: &str =
    include_str!("../../../../../ui/scarab-docs-ui/src/content/docs/usage/policies.mdx");

/// The rule of usage/policies.mdx, "Rules over cloud identity targets", word
/// for word: it keeps every Project but `data-platform` out of one target,
/// whether a Step of the Pipeline or of a library names it. The policy test
/// answers the same.
/// Kills: a documented rule that reads a field Run creation does not fill,
/// and so refuses nobody, or everybody.
#[tokio::test]
async fn the_documented_rule_keeps_other_projects_out_of_a_target() {
    let section = POLICIES_PAGE
        .split_once("### Rules over cloud identity targets\n")
        .expect("the section")
        .1;
    let (_, block) = section.split_once("```yaml\n").expect("the rule");
    let (rules, _) = block.split_once("```").expect("a closed block");
    let rules: Value = scarab_yaml::from_str(rules).unwrap();
    let policies = Arc::new(InMemoryPolicies::new());
    let body = json!({
        "name": "data-account",
        "checkpoint": "run.create",
        "mode": "enforce",
        "rules": rules
    });
    policies
        .create(&NewPolicy {
            id: "data-account".into(),
            scope: PolicyScope::Org { org: "acme".into() },
            body: Policy::from_json(body).expect("a valid Policy"),
            source: None,
            author: "admin".into(),
            reason: "test".into(),
            step_up_ref: None,
            at: 1,
        })
        .await
        .expect("saved");

    let Some(mut w) = World::new(&push_only(&[])).await else {
        return;
    };
    w.policies = Some(policies);
    let name = "aws-app-secrets-read";
    let org = SecretScope::Org { org: "acme".into() };
    let secrets_read = CloudIdentity {
        scope: org,
        ..token_identity(9, name)
    };
    assert!(w.pg.insert_cloud_identity(&secrets_read).await.unwrap());
    w.targets(name, &["data", "web"]).await;
    w.choose(name).await;
    let step = |target: &str| {
        format!(
            "on: {{ push: {{}} }}\nsteps:\n  - {{ id: read, image: busybox, identities: [{{ \
             name: {name}, target: {target} }}] }}\n"
        )
    };
    let library = |target: &str| pipeline("", &format!(", targets: {{ registry: {target} }}"));
    for (project, yaml, allowed) in [
        ("web", step("data"), false),
        ("web", library("data"), false),
        ("web", step("web"), true),
        ("web", library("web"), true),
        ("data-platform", step("data"), true),
        ("data-platform", library("data"), true),
    ] {
        let mut event = push();
        if let Event::Push { repo, .. } = &mut event {
            repo.name = project.into();
        }
        let out = w.trigger(&yaml, &event).await;
        assert_eq!(out.runs.len(), usize::from(allowed), "{project}: {yaml}");
        if !allowed {
            let messages = out.refused[0].messages.join("\n");
            assert!(
                messages.contains("Only data-platform may use the data account."),
                "{project}: {messages}"
            );
        }
        if project == "web" {
            let tested = w.policy_test(&yaml).await;
            let kind = if allowed { "allow" } else { "deny" };
            assert_eq!(tested["decision"]["outcome"]["kind"], kind, "{tested}");
        }
    }
}

/// The choice taken back, or changed, after the Run was created. A required
/// entry refuses the Step's next launch, an optional one launches it with
/// neither credential nor variable, and neither takes the new identity, on a
/// Retry and on a Rerun.
/// No `REGISTRY_AUTH` is set either, and the Step is told what follows: it
/// asks with the identity while it holds it, and its push fails without.
/// Kills: a launch that reads only the stored name; one that looks up the
/// new choice, which the Run's Policies never saw; a Rerun that takes the
/// choice afresh; a notice that goes by the stored names.
#[tokio::test]
async fn a_launch_after_the_choice_moved_never_takes_the_new_one() {
    for (required, now, rerun) in [
        (true, None, false),
        (true, Some("other"), false),
        (false, None, false),
        (false, Some("other"), false),
        (true, Some("other"), true),
        (false, Some("other"), true),
    ] {
        let case = format!("required={required} now={now:?} rerun={rerun}");
        let content = push_only(if required { &["registry"] } else { &[] });
        let Some(w) = World::new(&content).await else {
            return;
        };
        w.choose("ecr-push").await;
        let run = w.run(&pipeline("", ""), &push()).await;
        let ends = if rerun {
            ExecState::Succeeded
        } else {
            ExecState::Failed {
                exit_code: Some(1),
                class: FailureClass::Step,
                cause: None,
            }
        };
        w.ticks(&run, ends).await;
        let first = w.launched(&run).await.expect("launched");
        assert_eq!(first.admitted_identities.len(), 1, "{case}");
        assert_eq!(variable(&first), Some("ecr-push"), "{case}");
        let why = w.no_registry(&run).await;
        assert!(why.contains("no `REGISTRY_AUTH` is set"), "{case}: {why}");
        assert!(why.ends_with(ASKS_INSTEAD), "{case}: {why}");

        match now {
            Some(identity) => w.choose(identity).await,
            None => w.clear().await,
        }
        w.clock.advance(3_000);
        let (db, clock) = (w.db.as_ref(), w.clock.as_ref());
        let (step, by) = (StepId("image/push".into()), Some("amy".to_string()));
        let again = if rerun {
            scarab_engine::rerun_step(db, clock, &run, &step, by).await
        } else {
            scarab_engine::retry_step(db, clock, &run, &step, by).await
        };
        again.unwrap();
        w.ticks(&run, ExecState::Succeeded).await;
        let second = w.launched(&run).await;
        if required {
            assert!(second.is_none(), "{case}: launched");
            let attempts =
                w.db.attempts_of_step(&run, &StepId("image/push".into()))
                    .await
                    .unwrap();
            let last = attempts.last().unwrap();
            assert_eq!(last.failure, Some(FailureKind::Config), "{case}");
            let why = last.failure_detail.clone().unwrap_or_default();
            assert!(
                why.contains("`ecr-push`") && why.contains("`registry`"),
                "{case}: {why}"
            );
        } else {
            let second = second.expect("launched");
            assert!(second.admitted_identities.is_empty(), "{case}");
            assert_eq!(variable(&second), None, "{case}");
            let told = w.withheld(&run, "image/push").await;
            assert!(
                told.contains(&("cloud_identity".into(), "permission_removed".into())),
                "{case}: {told:?}"
            );
            let why = w.no_registry(&run).await;
            assert!(why.ends_with(PUSH_FAILS), "{case}: {why}");
        }
    }
}

/// A running Step's identity is not renewed once the choice is taken back,
/// required or not: the credential it holds ends with its own time.
/// Kills: a refresh that signs again from the stored spec.
#[tokio::test]
async fn a_refresh_after_the_choice_was_taken_back_renews_nothing() {
    let Some(w) = World::new(&push_only(&["registry"])).await else {
        return;
    };
    w.choose("ecr-push").await;
    let run = w.run(&pipeline("", ""), &push()).await;
    w.ticks(&run, ExecState::Running).await;
    let step = w.fenced(&run).await;
    let spec = w.spec(&run, "image/push").await;
    let refreshed = w
        .executor()
        .refresh_identity_tokens(&step, &spec)
        .await
        .unwrap();
    assert!(
        matches!(refreshed, IdentityRefresh::Replaced { .. }),
        "{refreshed:?}"
    );
    w.clear().await;
    let refreshed = w
        .executor()
        .refresh_identity_tokens(&step, &spec)
        .await
        .unwrap();
    assert!(
        matches!(refreshed, IdentityRefresh::Stopped),
        "{refreshed:?}"
    );
}

/// The library's name passes to another repository, whose version is
/// installed: a new Run gets none of what the first one was given, and the
/// Run created before keeps its identity until the choice is given to the
/// second repository.
/// Kills: a Run creation or a launch that finds the choice by the source's
/// name alone.
#[tokio::test]
async fn a_version_from_another_repository_gets_none_of_the_choices() {
    let content = push_only(&["registry"]);
    let Some(w) = World::new(&content).await else {
        return;
    };
    w.choose("ecr-push").await;
    let run = w.run(&pipeline("", ""), &push()).await;
    w.ticks(&run, ExecState::Running).await;
    let step = w.fenced(&run).await;
    let spec = w.spec(&run, "image/push").await;

    let taken = format!("{content}\n# from another repository\n");
    w.libs
        .put_version(&LibraryVersion {
            repository_id: Some(200),
            org: "acme".into(),
            content_hash: content_hash(&taken),
            content: taken.clone(),
            source: format!("{FILE}@{}", "2".repeat(40)),
            name: "image".into(),
            fetched_by: "amy".into(),
            fetched_at: 2,
            requested_ref: None,
            resolved_commit: String::new(),
        })
        .await
        .unwrap();
    let new = NewInstallation {
        org: "acme".into(),
        name: "image".into(),
        content_hash: content_hash(&taken),
        installed_by: "amy".into(),
        installed_at: 2,
        step_up_ref: None,
        requested_ref: None,
        resolved_commit: String::new(),
    };
    let replaces = Replaces::Version(content_hash(&content));
    w.libs.install(&new, &replaces).await.unwrap();
    let out = w.trigger(&pipeline("", ""), &push()).await;
    assert!(
        out.refused[0].reason.contains("has not chosen one"),
        "{:?}",
        out.refused
    );

    let executor = w.executor();
    let refresh = || executor.refresh_identity_tokens(&step, &spec);
    assert!(matches!(
        refresh().await.unwrap(),
        IdentityRefresh::Replaced { .. }
    ));
    w.libs
        .choose_identity(&LibraryIdentityChoice {
            repository_id: Some(200),
            org: "acme".into(),
            source: FILE.into(),
            request: "registry".into(),
            identity: "ecr-push".into(),
            chosen_by: "amy".into(),
            chosen_at: 3,
            step_up_ref: None,
        })
        .await
        .unwrap();
    assert!(matches!(refresh().await.unwrap(), IdentityRefresh::Stopped));
    let out = w.trigger(&pipeline("", ""), &push()).await;
    assert_eq!(out.runs.len(), 1, "{:?}", out.refused);
}

/// The library invoked, and a Step of the Pipeline's own that asks for the
/// same identity.
const BESIDE: &str =
    "  - { id: mine, image: busybox, command: [\"true\"], identities: [ecr-push] }\n";

/// An identity limited to a library, at Run creation: the library's Step in
/// that repository has it. The Pipeline's own Step, another library's, and
/// the same name in another repository are refused, and so is a version whose
/// repository Scarab does not know.
/// Kills: a limit matched by the name; a missing id that matches; one answer
/// for a name, whichever Step asks; a limited identity passed over for a
/// wider one of its name.
#[tokio::test]
async fn an_identity_limited_to_a_library_is_refused_to_every_other_step() {
    let Some(w) = World::new(&push_only(&["registry"])).await else {
        return;
    };
    w.choose("ecr-push").await;
    let library = pipeline("", "");
    let refused = |out: TriggerOutcome| {
        assert!(out.runs.is_empty());
        out.refused[0].reason.clone()
    };
    const ONLY: &str = "is only for steps of the installed library";

    w.limit(Some((FILE, 100))).await;
    let why = refused(w.trigger(&library, &push()).await);
    assert!(why.contains(ONLY), "a version with no id: {why}");
    let read = RepositoryRead::new(100, Some("1970-01-01T00:00:00Z"));
    assert!(w.libs.adopt_repository("acme", FILE, &read).await.unwrap() > 0);
    let run = w.run(&library, &push()).await;
    assert_eq!(w.spec(&run, "image/push").await.identities, ["ecr-push"]);

    let both = format!("{library}{BESIDE}");
    let why = refused(w.trigger(&both, &push()).await);
    assert!(why.contains("`mine`") && why.contains(ONLY), "{why}");

    for other in [(FILE, 200), ("github.com/acme/libs//other.yaml", 100)] {
        w.limit(Some(other)).await;
        let why = refused(w.trigger(&library, &push()).await);
        assert!(why.contains(ONLY), "{other:?}: {why}");
    }

    // The Project's own, limited, stands before the org's, which is not.
    w.limit(None).await;
    w.run(&both, &push()).await;
    let name = CloudIdentityName::parse("ecr-push").unwrap();
    let org = SecretScope::Org { org: "acme".into() };
    let wide = w.pg.cloud_identity_at(&org, &name).await.unwrap().unwrap();
    let narrow = CloudIdentity {
        id: CloudIdentityId::from_random_bytes([9; 24]),
        scope: SecretScope::Repo {
            org: "acme".into(),
            repo: "web".into(),
        },
        only_library: Some(LibraryLimit {
            source: FILE.into(),
            repository_id: 100,
        }),
        ..wide
    };
    assert!(w.pg.insert_cloud_identity(&narrow).await.unwrap());
    let why = refused(w.trigger(&both, &push()).await);
    assert!(why.contains("`mine`") && why.contains(ONLY), "{why}");
}

/// The org chose, for a library's entry, an identity usable before approval
/// (ADR 0107) that is limited to that library. The library's Step needs no
/// approval, and the limit is what it was: the Pipeline's own Step is refused.
/// The policy test has the gates Run creation has.
/// Kills: the mark looked up by the library's name for the entry, which the
/// org may not have; a marked identity that skips the limit; a policy test
/// that puts a gate in front of the marked Step.
#[tokio::test]
async fn a_library_step_may_have_a_marked_identity_before_approval_and_no_other_step() {
    const CONTENT: &str = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: cluster, reason: Reads the cluster }
steps:
  - { id: plan, image: helm:3, identities: [cluster] }
"#;
    let Some(w) = World::new(CONTENT).await else {
        return;
    };
    let read = RepositoryRead::new(100, Some("1970-01-01T00:00:00Z"));
    assert!(w.libs.adopt_repository("acme", FILE, &read).await.unwrap() > 0);
    w.approvers_of_prod().await;
    let marked = CloudIdentity {
        usable_before_approval: true,
        only_library: Some(LibraryLimit {
            source: FILE.into(),
            repository_id: 100,
        }),
        ..token_identity(9, "aws-plan")
    };
    assert!(w.pg.insert_cloud_identity(&marked).await.unwrap());
    w.libs
        .choose_identity(&LibraryIdentityChoice {
            repository_id: Some(100),
            org: "acme".into(),
            source: FILE.into(),
            request: "cluster".into(),
            identity: "aws-plan".into(),
            chosen_by: "amy".into(),
            chosen_at: 1,
            step_up_ref: None,
        })
        .await
        .unwrap();

    let yaml = pipeline("environment: prod\n", "");
    let run = w.run(&yaml, &push()).await;
    let steps = w.db.steps_of_run(&run).await.unwrap();
    let ids: Vec<&str> = steps.iter().map(|s| s.step.0.as_str()).collect();
    assert_eq!(ids, ["image/plan"], "no gate is added");
    let gates = |tested: &Value| tested["decision"]["input"]["gates"].clone();
    assert_eq!(gates(&w.policy_test(&yaml).await), json!([]));
    let ship = format!("{yaml}  - {{ id: ship, image: busybox, deploy: true }}\n");
    let run_with_gate = w.run(&ship, &push()).await;
    let steps = w.db.steps_of_run(&run_with_gate).await.unwrap();
    assert!(steps.iter().any(|s| s.step.0 == "environment-approval"));
    let tested = gates(&w.policy_test(&ship).await);
    assert_eq!(tested[0]["id"], "environment-approval", "{tested}");
    assert_eq!(tested[0]["dependents"], json!(["ship"]), "{tested}");
    assert_eq!(tested.as_array().unwrap().len(), 1, "{tested}");
    assert_eq!(w.spec(&run, "image/plan").await.identities, ["aws-plan"]);

    let mine = "  - { id: mine, image: busybox, identities: [aws-plan] }\n";
    let out = w.trigger(&format!("{yaml}{mine}"), &push()).await;
    assert!(out.runs.is_empty());
    let why = &out.refused[0].reason;
    assert!(
        why.contains("`mine`") && why.contains("is only for steps of the installed library"),
        "{why}"
    );
}

/// The limit is read again at each launch and each refresh, for a Run
/// created before it was set.
/// Kills: a limit checked at Run creation only; a refresh that renews what a
/// launch would refuse.
#[tokio::test]
async fn a_limit_set_after_the_run_was_created_holds_at_launch_and_refresh() {
    let Some(w) = World::new(&push_only(&["registry"])).await else {
        return;
    };
    let read = RepositoryRead::new(100, Some("1970-01-01T00:00:00Z"));
    w.libs.adopt_repository("acme", FILE, &read).await.unwrap();
    // After the ids, so the choice is made for the repository.
    w.libs
        .choose_identity(&LibraryIdentityChoice {
            repository_id: Some(100),
            org: "acme".into(),
            source: FILE.into(),
            request: "registry".into(),
            identity: "ecr-push".into(),
            chosen_by: "amy".into(),
            chosen_at: 1,
            step_up_ref: None,
        })
        .await
        .unwrap();
    let both = format!("{}{BESIDE}", pipeline("", ""));
    let before = w.run(&both, &push()).await;
    w.ticks(&before, ExecState::Running).await;
    let queued = w.run(&both, &push()).await;
    w.limit(Some((FILE, 100))).await;

    w.ticks(&queued, ExecState::Running).await;
    for (step, given) in [("image/push", 1), ("mine", 0)] {
        let fenced = w.fenced_step(&queued, step).await;
        let spec = w.backend.launched_spec(&FakeExecutor::handle_for(&fenced));
        let spec = spec.unwrap_or_else(|| panic!("`{step}` launches"));
        assert_eq!(spec.admitted_identities.len(), given, "{step}");
    }
    let told = w.withheld(&queued, "mine").await;
    assert_eq!(told, [("cloud_identity".into(), "other_library".into())]);

    let refresh = |step: &'static str| {
        let w = &w;
        let run = &before;
        async move {
            let fenced = w.fenced_step(run, step).await;
            let spec = w.spec(run, step).await;
            w.executor()
                .refresh_identity_tokens(&fenced, &spec)
                .await
                .unwrap()
        }
    };
    assert!(matches!(refresh("mine").await, IdentityRefresh::Stopped));
    assert!(matches!(
        refresh("image/push").await,
        IdentityRefresh::Replaced { .. }
    ));
    w.limit(Some((FILE, 200))).await;
    assert!(matches!(
        refresh("image/push").await,
        IdentityRefresh::Stopped
    ));
}

/// A Run a 0.26 server created does not say which version wrote its Step. Its
/// choice stands for the version in its stored Pipeline, and not once the
/// name's new repository has it; an identity that is limited is not given.
/// Kills: the choice of such a Run found by the source's name; one that
/// stands when nothing says what wrote the Step; a reason that says the Step
/// is from another library.
#[tokio::test]
async fn a_run_from_before_versions_were_stored_is_checked_by_its_stored_pipeline() {
    let Some(w) = World::new(&push_only(&["registry"])).await else {
        return;
    };
    w.choose("ecr-push").await;
    // One Run per case: a renewal that stops is not tried again.
    let mut runs = Vec::new();
    for _ in 0..3 {
        let run = w.run(&pipeline("", ""), &push()).await;
        w.ticks(&run, ExecState::Running).await;
        runs.push(run);
    }
    let [moved, unknown, limited] = &runs[..] else {
        unreachable!()
    };
    let refresh = |run: &RunId| {
        let (w, run) = (&w, run.clone());
        async move {
            let step = w.fenced(&run).await;
            let mut spec = w.spec(&run, "image/push").await;
            for entry in &mut spec.library.identities {
                entry.version.clear();
            }
            w.executor()
                .refresh_identity_tokens(&step, &spec)
                .await
                .unwrap()
        }
    };
    let renewed = refresh(moved).await;
    assert!(matches!(renewed, IdentityRefresh::Replaced { .. }));

    let mut stored = w.db.run_ir(unknown).await.unwrap().expect("a stored IR");
    stored["steps"] = json!([]);
    w.db.store_run_ir(unknown, &stored).await.unwrap();
    assert!(matches!(refresh(unknown).await, IdentityRefresh::Stopped));

    // The version has the id the limit names, and the Run still does not
    // say that it wrote the Step.
    let read = RepositoryRead::new(100, Some("1970-01-01T00:00:00Z"));
    w.libs.adopt_repository("acme", FILE, &read).await.unwrap();
    w.limit(Some((FILE, 100))).await;
    assert!(matches!(refresh(limited).await, IdentityRefresh::Stopped));
    let told = w.told(limited, "image/push").await;
    let why = &told.iter().find(|t| t.1 == "other_library").unwrap().2;
    assert!(why.contains("created before 0.27.0"), "{why}");
    w.limit(None).await;
    let renewed = refresh(moved).await;
    assert!(matches!(renewed, IdentityRefresh::Replaced { .. }));

    // The same entry and identity, chosen for the name's next repository.
    let theirs = format!("{}\n# theirs\n", push_only(&["registry"]));
    w.libs
        .put_version(&LibraryVersion {
            repository_id: Some(200),
            org: "acme".into(),
            content_hash: content_hash(&theirs),
            content: theirs,
            source: format!("{FILE}@{}", "2".repeat(40)),
            name: "image".into(),
            fetched_by: "amy".into(),
            fetched_at: 2,
            requested_ref: None,
            resolved_commit: String::new(),
        })
        .await
        .unwrap();
    w.libs
        .choose_identity(&LibraryIdentityChoice {
            repository_id: Some(200),
            org: "acme".into(),
            source: FILE.into(),
            request: "registry".into(),
            identity: "ecr-push".into(),
            chosen_by: "amy".into(),
            chosen_at: 3,
            step_up_ref: None,
        })
        .await
        .unwrap();
    assert!(matches!(refresh(moved).await, IdentityRefresh::Stopped));
}

/// A server renews nothing for a Run whose IR version it does not know, and
/// leaves the Attempt's lease free for a replica that does.
/// Kills: the version checked at launch only, which lets a server renew past
/// a condition it cannot read.
#[tokio::test]
async fn a_run_of_an_unknown_ir_version_is_not_renewed() {
    use scarab_server::identity_refresh::{IdentityRefresher, REFRESH_EVERY_MS};
    let Some(w) = World::new(&push_only(&["registry"])).await else {
        return;
    };
    w.choose("ecr-push").await;
    let run = w.run(&pipeline("", ""), &push()).await;
    w.ticks(&run, ExecState::Running).await;
    let handle = FakeExecutor::handle_for(&w.fenced(&run).await);
    let refresher = |owner: &str| {
        Arc::new(IdentityRefresher::new(
            w.executor(),
            w.db.clone(),
            w.logs.clone(),
            w.clock.clone(),
            owner.into(),
        ))
    };
    let known = w.db.run_ir(&run).await.unwrap().expect("a stored IR");
    let mut newer = known.clone();
    newer["ir_version"] = json!(scarab_pipeline::IR_VERSION_MAX + 1);
    w.db.store_run_ir(&run, &newer).await.unwrap();
    w.clock.advance(REFRESH_EVERY_MS);
    refresher("old").pass().await.unwrap();
    assert!(w.backend.identity_refreshes(&handle).is_empty());

    // The replica that knows the version, at the same moment.
    w.db.store_run_ir(&run, &known).await.unwrap();
    refresher("new").pass().await.unwrap();
    assert_eq!(w.backend.identity_refreshes(&handle).len(), 1);
}

/// A library whose Step reads `sentry`, which it lists as optional, and
/// `npm_token`, which is optional only when asked.
fn reads_secrets(npm_token_optional: bool) -> String {
    format!(
        "kind: library\nrequires: {{ scarab: \">=0.27.0\" }}\npermissions:\n  secrets:\n    - {{ \
         name: npm_token, reason: Reads the packages, optional: {npm_token_optional} }}\n    - {{ \
         name: sentry, reason: Uploads the maps, optional: true }}\nsteps:\n  - {{ id: push, \
         image: \"node:22\", secrets: [npm_token, sentry] }}\n"
    )
}

fn secret_names(spec: &StepSpec) -> Vec<&str> {
    spec.secrets.iter().map(|s| s.name.as_str()).collect()
}

/// A secret an installed library lists, looked for when the Run is created: a
/// required one that is not set refuses the Run, and an optional one leaves
/// the Step, for good. One deleted after that is left out at the launch when
/// it is optional, and stops the launch when it is required.
/// Kills: a Run that fails only at its Step's launch; a notice with the secret
/// still declared, which a value set later reaches with no approval; an
/// optional secret that fails the launch.
#[tokio::test]
async fn an_unset_secret_refuses_the_run_or_is_left_out() {
    let Some(w) = World::new(&reads_secrets(false)).await else {
        return;
    };
    let yaml = pipeline("environment: prod\n", "");
    let out = w.trigger(&yaml, &push()).await;
    assert!(out.runs.is_empty());
    let why = &out.refused[0].reason;
    for expected in [
        "step `image/push`",
        "`lib:image`",
        "`npm_token` (Reads the packages)",
        "Environment `prod`",
    ] {
        assert!(why.contains(expected), "`{expected}` in {why}");
    }
    assert!(!why.contains("sentry"), "{why}");

    w.set("npm_token").await;
    let without = w.run(&yaml, &push()).await;
    let spec = w.spec(&without, "image/push").await;
    assert_eq!(secret_names(&spec), ["npm_token"]);
    let told = w.told(&without, "image/push").await;
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(
        (told[0].0.as_str(), told[0].1.as_str()),
        ("secrets", "not_set")
    );
    assert!(
        told[0].2.contains("`sentry` (Uploads the maps)"),
        "{told:?}"
    );

    w.set("sentry").await;
    w.ticks(&without, ExecState::Succeeded).await;
    let launched = w.launched(&without).await.expect("launched");
    assert_eq!(launched.resolved_secrets.0.len(), 1, "set too late for it");

    let both = w.run(&yaml, &push()).await;
    let stopped = w.run(&yaml, &push()).await;
    assert_eq!(
        secret_names(&w.spec(&both, "image/push").await),
        ["npm_token", "sentry"]
    );
    w.unset("sentry").await;
    w.ticks(&both, ExecState::Succeeded).await;
    let launched = w.launched(&both).await.expect("launched");
    assert_eq!(secret_names(&launched), ["npm_token"]);
    assert_eq!(launched.resolved_secrets.0[0].0, "npm_token");
    assert_eq!(
        w.withheld(&both, "image/push").await,
        [("secrets".into(), "not_set".into())]
    );
    w.unset("npm_token").await;
    w.ticks(&stopped, ExecState::Succeeded).await;
    assert!(w.launched(&stopped).await.is_none());
}

/// What is said of a secret is the same whether it is set or not, to anyone
/// who could ask without an admin or an approver: the author of a library file
/// in the repository, a fork's pull request, and the policy test, which needs
/// Read. With no Environment there is nothing to look for.
/// Kills: a lookup made for each of them, whose answer lists the names set in
/// an Environment.
#[tokio::test]
async fn nobody_learns_which_secrets_are_set_by_asking() {
    let Some(w) = World::new(&reads_secrets(true)).await else {
        return;
    };
    let prod = pipeline("environment: prod\n", "");
    let file = "on: { push: {} }\nenvironment: prod\nsteps:\n  - { id: image, invoke: \
                file:.scarab/lib/npm.yaml }\n";
    let from_file = w
        .forge(file)
        .with_file(".scarab/lib/npm.yaml", reads_secrets(false));
    let ask = || {
        Request::post("/v1/orgs/acme/policy-test")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({ "pipeline": {
                    "yaml": prod,
                    "path": ".scarab/ci.yaml",
                    "project": "web",
                    "trigger": { "kind": "push", "ref": "refs/heads/main", "sha": SHA }
                } })
                .to_string(),
            ))
            .unwrap()
    };
    let mut answers = Vec::new();
    for set in [false, true] {
        if set {
            w.set("npm_token").await;
            w.set("sentry").await;
        }
        let mut told = Vec::new();
        let out = w.trigger_on(&from_file, &push()).await;
        assert_eq!(out.runs.len(), 1, "set={set}: {:?}", out.refused);
        let fork = w.run(&prod, &fork_pr()).await;
        let bare = w.run(&pipeline("", ""), &push()).await;
        for run in [&out.runs[0], &fork, &bare] {
            let spec = w.spec(run, "image/push").await;
            let names = secret_names(&spec).join(",");
            told.push((names, w.told(run, "image/push").await));
        }
        assert_eq!(told[0], ("npm_token,sentry".into(), vec![]), "set={set}");
        assert_eq!(told[1].1[0].1, "fork_code", "set={set}: {told:?}");
        assert_eq!(told[2].0, "", "set={set}");
        assert!(told[2].1.iter().all(|t| t.1 == "no_environment"));
        assert_eq!(told[2].1.len(), 2, "set={set}: {told:?}");
        let tested = w.call(&prod, ask()).await;
        assert_eq!(tested["decision"]["outcome"]["kind"], "allow", "{tested}");
        assert!(!tested.to_string().contains("not set"), "{tested}");
        answers.push((told, tested["decision"]["outcome"].clone()));
    }
    assert_eq!(answers[0], answers[1]);
}

/// A Step left without its optional secret holds no authority of the
/// Environment, so it waits for no approval; one that has it does.
/// Kills: the secrets decided after the approval gate is added.
#[tokio::test]
async fn a_step_without_its_optional_secrets_waits_for_no_approval() {
    let Some(w) = World::new(&reads_secrets(true)).await else {
        return;
    };
    w.approvers_of_prod().await;
    let yaml = pipeline("environment: prod\n", "");
    let run = w.run(&yaml, &push()).await;
    assert_eq!(w.db.steps_of_run(&run).await.unwrap().len(), 1);
    w.set("sentry").await;
    let run = w.run(&yaml, &push()).await;
    assert_eq!(w.db.steps_of_run(&run).await.unwrap().len(), 2);
}

const REVIEWED: &str = r#"
kind: library
requires: { scarab: ">=0.26.0" }
permissions:
  cloud_identities:
    - { name: registry, reason: Pushes the image }
  registry_credential: { reason: Pushes the image, optional: true }
steps:
  - { id: push, image: crane:1, registry_auth: true, identities: [registry] }
"#;

/// The install route: what a file asks for has to be named before anyone is
/// asked for a passkey, and a file that dropped its list is a change too.
/// Choosing another identity on the library's page asks for a passkey, and
/// taking it back does not.
/// An install whose review showed another choice is refused.
/// Kills: a comparison made only between two files with a list, which a file
/// with none passes; a check after the passkey; a second write path that
/// gives an identity to an entry no installed file has.
#[tokio::test]
async fn an_install_names_what_the_file_asks_for_and_the_page_changes_it() {
    use scarab_identity::{Role, Scope};
    const URI: &str = "/v1/orgs/acme/library-installations";
    const CHOICES: &str = "/v1/orgs/acme/library-cloud-identities";
    // The list dropped, and a new secret in its place.
    let dropped = "kind: library\nsteps:\n  - { id: packages, image: node:22, secrets: \
                   [npm_token] }\n  - { id: push, image: crane:1, registry_auth: true }\n";
    let store = Arc::new(InMemoryLibraries::new());
    for (content, commit) in [(REVIEWED, "1"), (dropped, "2")] {
        store
            .put_version(&LibraryVersion {
                repository_id: None,
                org: "acme".into(),
                content_hash: content_hash(content),
                content: content.into(),
                source: format!("{FILE}@{}", commit.repeat(40)),
                name: "image".into(),
                fetched_by: "amy".into(),
                fetched_at: 1,
                requested_ref: None,
                resolved_commit: commit.repeat(40),
            })
            .await
            .unwrap();
    }
    let libs = store.clone();
    let h = crate::step_up_harness::harness_with(move |st| st.with_libraries(libs));
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h
        .browser_session(crate::step_up_harness::owner("amy"))
        .await;
    let mut soft = crate::step_up_harness::passkey();
    h.enroll(&s, &mut soft, "Laptop").await;

    let install = |accept: Value, allow: Value, identities: Value| {
        json!({
            "name": "image",
            "content_hash": content_hash(REVIEWED),
            "accept": accept,
            "allow": allow,
            "cloud_identities": identities,
        })
    };
    let both = json!(["cloud_identity:registry", "registry_credential"]);
    for (body, expected) in [
        (
            install(
                json!(["registry_credential"]),
                json!([]),
                json!({ "registry": "ecr-push" }),
            ),
            "`cloud_identity:registry` is new",
        ),
        (
            install(both.clone(), json!([]), json!({})),
            "`cloud_identities` leaves out `registry`",
        ),
        (
            install(
                both.clone(),
                json!(["build_sandbox"]),
                json!({ "registry": "ecr-push" }),
            ),
            "`allow` names `build_sandbox`",
        ),
        (
            install(both.clone(), json!([]), json!({ "registry": "Not A Name" })),
            "is not a cloud identity name",
        ),
    ] {
        let (st, b) = h.cookie("POST", URI, Some(body), &s).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        assert!(b.to_string().contains(expected), "{expected}: {b}");
    }

    // Asks for the passkey, then writes the install with what it gives.
    let body = install(
        both,
        json!(["registry_credential"]),
        json!({ "registry": "ecr-push" }),
    );
    let (st, b) = h.cookie("POST", URI, Some(body.clone()), &s).await;
    crate::step_up_harness::assert_step_up(st, &b, "action");
    assert!(store.trusted_sources("acme").await.unwrap().is_empty());
    let (st, conf) = h.answer(&s, &mut soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = h.cookie("POST", URI, Some(body), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let chosen = |store: Arc<InMemoryLibraries>| async move {
        store
            .identity_choices("acme", FILE)
            .await
            .unwrap()
            .remove("registry")
            .map(|c| c.identity)
    };
    assert_eq!(chosen(store.clone()).await.as_deref(), Some("ecr-push"));
    assert_eq!(store.trusted_sources("acme").await.unwrap().len(), 1);

    // The file that dropped its list still says what it asks for.
    let upgrade = |accept: Value| {
        json!({
            "name": "image",
            "content_hash": content_hash(dropped),
            "replaces": content_hash(REVIEWED),
            "carry_grants": ["registry_credential"],
            "accept": accept,
        })
    };
    let (st, b) = h.cookie("POST", URI, Some(upgrade(json!([]))), &s).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("`secret:npm_token` is new"), "{b}");

    // A choice made after the review: the install names what it was shown,
    // and is refused before anyone is asked for a passkey.
    let mut again = install(
        json!(["cloud_identity:registry", "registry_credential"]),
        json!([]),
        json!({ "registry": "ecr-push" }),
    );
    again["name"] = json!("image-2");
    again["carry_grants"] = json!(["registry_credential"]);
    let (st, b) = h.cookie("POST", URI, Some(again.clone()), &s).await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.to_string().contains("`ecr-push` is chosen now"), "{b}");
    again["shown_cloud_identities"] = json!({ "registry": "ecr-push" });
    let (st, b) = h.cookie("POST", URI, Some(again), &s).await;
    crate::step_up_harness::assert_step_up(st, &b, "action");

    // The library's page.
    let choice = json!({ "source": FILE, "request": "registry", "identity": "other" });
    let unasked = json!({ "source": FILE, "request": "signing", "identity": "other" });
    let (st, b) = h.cookie("PUT", CHOICES, Some(choice.clone()), &s).await;
    crate::step_up_harness::assert_step_up(st, &b, "window");
    assert_eq!(chosen(store.clone()).await.as_deref(), Some("ecr-push"));
    let (st, conf) = h.answer(&s, &mut soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = h.cookie("PUT", CHOICES, Some(choice), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(chosen(store.clone()).await.as_deref(), Some("other"));
    let (st, b) = h.cookie("PUT", CHOICES, Some(unasked), &s).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    let one = format!("{CHOICES}?source={FILE}&request=registry");
    let (st, b) = h.cookie("DELETE", &one, None, &s).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    assert_eq!(chosen(store).await, None);
}
