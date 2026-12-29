//! What the step credential exchange tests (ADR-0090) run against: Runs
//! created from a push and launched as the server launches them, the
//! server's own broker and router, and a fake plugin and a fake cloud that
//! do what each test says.
//!
//! The broker, the plugin and the cloud are HTTP servers on ephemeral ports
//! of 127.0.0.1. Identities, plugins, connections and exchanges are in
//! Postgres (skipped without `SCARAB_TEST_DATABASE_URL`). The fakes are the
//! plugin, the cloud and the executor (true externals), and the token
//! verifier, which stands in for TokenReview.

use std::collections::{BTreeMap, VecDeque};
use std::future::Future;
use std::sync::{Arc, Mutex};

use axum::body::{Body, Bytes};
use axum::extract::{Request as AxumRequest, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_cloud_identity::signing::CloudIdentitySigner;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore,
};
use scarab_db_postgres::PostgresDb;
use scarab_engine::ports::IdentityRefresh;
use scarab_engine::{Clock, Db, Executor, RunId, RunStatus, Scheduler, StepId, StepRun, StepSpec};
use scarab_forge::{Event, ForgeConnection, ForgeIdRead, ForgeKind, RepoRef};
use scarab_plugin::{
    InstallationState, PluginConnection, PluginConnectionAuthScheme, PluginInstallation,
    PluginStore, PluginTokenVerifier, RuntimeStatus, TokenRejected, VerifiedServiceAccount,
    PLUGIN_BROKER_TOKEN_HEADER, PLUGIN_EXCHANGE_TOKEN_HEADER,
};
use scarab_secrets::SecretScope;
use scarab_server::exec::step_credential::StepCredentialExchanger;
use scarab_server::plugin::broker_proxy::BrokerJournalDrain;
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::{
    broker, trigger_run_from_event, AdmissionPorts, AppState, LogService, RedactionLedgerExecutor,
    SecretInjectingExecutor,
};
use scarab_testkit::{
    FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb, InMemoryEnvironmentGovernance,
    InMemoryObjectStore,
};

use crate::common::TestDb;

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
const NAMESPACE: &str = "scarab-plugins";
/// The installation named `cloud`, which the fake plugin speaks as.
pub const PLUGIN_ID: &str = "00000000c5";
/// 2026-12-09, unix ms: certificates and documents are judged by it.
pub const NOW_MS: i64 = 1_765_280_000_000;
pub const ROLE: &str = "role/deploy";
pub const TRUST_ANCHOR: &str = "anchor/acme-prod";
/// What the fake cloud answers unless a test says otherwise: the credential.
pub const SESSION: &str =
    r#"{"AccessKeyId":"AKIDEXAMPLE","SecretAccessKey":"s3cr3t-from-the-cloud"}"#;

fn web() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "web".into(),
    }
}

/// Stands in for TokenReview: `tok-<id>` is installation `<id>`'s token.
struct FakeTokenReview;

#[async_trait::async_trait]
impl PluginTokenVerifier for FakeTokenReview {
    async fn verify(&self, token: &str) -> Result<VerifiedServiceAccount, TokenRejected> {
        let id = token
            .strip_prefix("tok-")
            .ok_or_else(|| TokenRejected("unknown token".into()))?;
        Ok(VerifiedServiceAccount {
            namespace: NAMESPACE.into(),
            service_account: format!("plugin-{id}"),
        })
    }
}

/// The manifest of a plugin that serves `certificate` identities: two
/// settings, one exchange request whose every header and body field is
/// bound, and three variables.
pub fn manifest() -> Value {
    json!({
        "plugin": "cloud-sessions",
        "capabilities": ["use_connection", "provide_step_credentials"],
        "connections": [{"name": "sessions", "auth_schemes": ["none"]}],
        "extensions": [{
            "point": "step_credential",
            "settings": {
                "role": {"pattern": "role/[a-z0-9-]+"},
                "trust_anchor": {"pattern": "anchor/[a-z0-9-]+"}
            },
            "exchange": {
                "connection": "sessions",
                "requests": {
                    "create_session": {
                        "method": "POST",
                        "path": "/sessions",
                        "headers": {
                            "accept": {"constant": "*/*"},
                            "content-type": {"constant": "application/json"},
                            "x-cert": "issued_certificate",
                            "x-date": {"pattern": "[0-9]{8}T[0-9]{6}Z"}
                        },
                        "body": {
                            "roleArn": {"setting": "role"},
                            "trustAnchorArn": {"setting": "trust_anchor"},
                            "durationSeconds": {"constant": 900}
                        }
                    }
                }
            },
            "env": {
                "CLOUD_CREDENTIALS_URI": "credential_server_url",
                "CLOUD_TOKEN_FILE": "credential_server_token_file",
                "CLOUD_ROLE": {"setting": "role"}
            }
        }]
    })
}

/// [`manifest`] with a `region` setting that fills in the exchange's host.
pub fn regional_manifest() -> Value {
    let mut m = manifest();
    let extension = &mut m["extensions"][0];
    extension["settings"]["region"] = json!({"pattern": "[a-z0-9-]+"});
    extension["exchange"]["host"] = json!("sessions.{region}.vendor.example");
    m
}

/// The settings of the tests' identities, for [`manifest`].
pub fn settings() -> Value {
    json!({"role": ROLE, "trust_anchor": TRUST_ANCHOR})
}

/// [`settings`] in `region`, for [`regional_manifest`].
pub fn settings_in(region: &str) -> Value {
    json!({"role": ROLE, "trust_anchor": TRUST_ANCHOR, "region": region})
}

/// A `certificate` identity named `name` at the org's `prod`, served by the
/// installation named `plugin`. `seed` makes its id.
pub fn identity(seed: u8, name: &str, plugin: &str, settings: Value) -> CloudIdentity {
    CloudIdentity {
        usable_before_approval: false,
        only_library: None,
        id: CloudIdentityId::from_random_bytes([seed; 24]),
        scope: SecretScope::OrgEnvironment {
            org: "acme".into(),
            environment: "prod".into(),
        },
        name: CloudIdentityName::parse(name).unwrap(),
        service: service(plugin, settings),
        created_at: 1,
        updated_at: 1,
        created_by: "amy".into(),
    }
}

pub fn service(plugin: &str, settings: Value) -> CloudIdentityService {
    let form = CloudIdentityForm::Certificate;
    CloudIdentityService::new(form, None, Some(plugin.into()), Some(settings)).unwrap()
}

/// The `token` identity `name` at the org's `prod`.
pub fn token_identity(seed: u8, name: &str) -> CloudIdentity {
    let form = CloudIdentityForm::Token;
    CloudIdentity {
        service: CloudIdentityService::new(form, Some("sts.example".into()), None, None).unwrap(),
        ..identity(seed, name, "cloud", settings())
    }
}

/// `acme`'s enabled installation `name` with `manifest`.
pub fn installation(id: &str, name: &str, manifest: Value) -> PluginInstallation {
    PluginInstallation {
        id: id.into(),
        org: "acme".into(),
        name: name.into(),
        plugin: "cloud-sessions".into(),
        image: format!("ghcr.io/acme/cloud-sessions@sha256:{}", "a".repeat(64)),
        manifest: serde_json::from_value(manifest).unwrap(),
        manifest_sha256: "0".repeat(64),
        source: None,
        source_connection: None,
        config: Default::default(),
        state: InstallationState::Enabled,
        state_version: 0,
        runtime_status: RuntimeStatus::Pending,
        runtime_message: String::new(),
        probe_passed_at: None,
        approved_by: "amy".into(),
        approved_at: 0,
        killed_by: None,
        killed_at: None,
        storage: None,
    }
}

/// The passthrough connection of installation `id`, bound to `base_url`.
pub fn passthrough(id: &str, base_url: &str) -> PluginConnection {
    PluginConnection {
        installation_id: id.into(),
        slot: "sessions".into(),
        name: "default".into(),
        base_url: base_url.into(),
        auth_scheme: PluginConnectionAuthScheme::None,
        // Unique across the server's connections.
        credential_ref: format!("passthrough-{id}"),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 1,
        suspended: None,
    }
}

/// Serve `app` on an ephemeral 127.0.0.1 port; its base URL.
async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

type CloudAnswer = (StatusCode, HeaderMap, String);

/// The fake cloud: answers each request with the next queued answer, or
/// with [`SESSION`], and records the body of each request that reached it.
#[derive(Clone)]
pub struct Cloud {
    pub url: String,
    seen: Arc<Mutex<Vec<Value>>>,
    answers: Arc<Mutex<VecDeque<CloudAnswer>>>,
}

impl Cloud {
    pub async fn new() -> Self {
        let mut cloud = Self {
            url: String::new(),
            seen: Default::default(),
            answers: Default::default(),
        };
        let app = axum::Router::new()
            .fallback(|State(cloud): State<Cloud>, body: Bytes| async move {
                let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                cloud.seen.lock().unwrap().push(body);
                let next = cloud.answers.lock().unwrap().pop_front();
                next.map_or_else(|| SESSION.into_response(), IntoResponse::into_response)
            })
            .with_state(cloud.clone());
        cloud.url = serve(app).await;
        cloud
    }

    /// The bodies of the requests that reached it, in order.
    pub fn seen(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }

    /// Answer the next request without an answer yet with this one.
    pub fn answer(&self, status: StatusCode, headers: HeaderMap, body: &str) {
        self.answers
            .lock()
            .unwrap()
            .push_back((status, headers, body.to_string()));
    }
}

/// One exchange from the plugin's side: what core asked it, and the calls it
/// makes on the broker for it.
#[derive(Clone)]
pub struct Exchange {
    /// Core's request, as it came.
    pub request: Value,
    broker: String,
}

impl Exchange {
    fn token(&self) -> &str {
        self.request["exchange_token"].as_str().unwrap()
    }

    /// Have core sign a CSR for a new key: the leaf, base64 of its DER, and
    /// when it expires. The CSR's subject is one core must ignore.
    pub async fn sign(&self) -> (String, i64) {
        let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut asked = rcgen::CertificateParams::new(vec!["evil.example".to_string()]).unwrap();
        asked
            .distinguished_name
            .push(rcgen::DnType::CommonName, "someone-else");
        let csr = asked.serialize_request(&key).unwrap();
        let csr = base64::engine::general_purpose::STANDARD.encode(csr.der());
        let signed: Value = reqwest::Client::new()
            .post(format!(
                "{}/_scarab/plugin/v1/step-credential/sign",
                self.broker
            ))
            .bearer_auth(format!("tok-{PLUGIN_ID}"))
            .json(&json!({"exchange_token": self.token(), "csr": csr}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        (
            signed["certificate"].as_str().unwrap().to_string(),
            signed["expires_at"].as_i64().unwrap(),
        )
    }

    /// The body the manifest declares, for the identity's settings.
    pub fn declared_body(&self) -> Value {
        let settings = &self.request["settings"];
        json!({
            "roleArn": settings["role"],
            "trustAnchorArn": settings["trust_anchor"],
            "durationSeconds": 900
        })
    }

    /// Send `body` through the broker's passthrough route with the headers
    /// the manifest declares, and `more`.
    pub async fn send(
        &self,
        leaf: &str,
        body: &impl ToString,
        more: &[(&str, &str)],
    ) -> reqwest::Response {
        let mut request = reqwest::Client::new()
            .post(format!(
                "{}/_scarab/plugin/v1/step-credential/connections/sessions/sessions",
                self.broker
            ))
            .header(PLUGIN_BROKER_TOKEN_HEADER, format!("tok-{PLUGIN_ID}"))
            .header(PLUGIN_EXCHANGE_TOKEN_HEADER, self.token())
            .header("content-type", "application/json")
            .header("x-cert", leaf)
            .header("x-date", "20261209T120000Z")
            .body(body.to_string());
        for (name, value) in more {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap()
    }
}

/// The plugin's answer with the credential document `document`.
pub fn gives(document: &str, expires_at: i64) -> Response {
    let document = base64::engine::general_purpose::STANDARD.encode(document);
    Json(json!({"credential_document": document, "expires_at": expires_at})).into_response()
}

/// The plugin's answer when it has no credential, in its words.
pub fn refuses(words: &str) -> Response {
    (StatusCode::BAD_GATEWAY, Json(json!({"error": words}))).into_response()
}

/// The Step `build`, which uses `identities`, with `more` keys, each after a
/// comma.
pub fn build_step(identities: &str, more: &str) -> String {
    format!(
        "  - {{ id: build, image: busybox, command: [\"true\"], identities: [{identities}]{more} \
         }}\n"
    )
}

type Act = Arc<dyn Fn(Exchange) -> BoxFuture<'static, Response> + Send + Sync>;

/// The fake plugin: does what [`Stack::plugin_does`] was last given.
#[derive(Clone)]
struct FakePlugin {
    broker: String,
    act: Arc<Mutex<Act>>,
    asked: Arc<Mutex<Vec<Value>>>,
}

pub struct Stack {
    pub pg: Arc<PostgresDb>,
    pub logs: Arc<LogService>,
    pub backend: Arc<FakeExecutor>,
    pub cloud: Cloud,
    db: Arc<dyn Db>,
    /// The same store as `db`, for the repositories Runs are created from.
    repositories: Arc<InMemoryDb>,
    clock: Arc<FakeClock>,
    signer: Arc<CloudIdentitySigner>,
    governance: Arc<InMemoryEnvironmentGovernance>,
    exec: Arc<dyn Executor>,
    app: axum::Router,
    journal: BrokerJournalDrain,
    plugin: FakePlugin,
    tdb: TestDb,
}

impl Stack {
    /// The stack with nothing installed or defined. The broker reaches each
    /// host name of `ports` at that port of 127.0.0.1. `None` without
    /// Postgres.
    pub async fn new(ports: BTreeMap<String, u16>) -> Option<Self> {
        let (tdb, pg) = crate::common::fresh_pg().await?;
        let clock = Arc::new(FakeClock::new(NOW_MS));
        let signer = crate::common::cloud_identity::signer();
        let repositories = Arc::new(InMemoryDb::new());
        let db: Arc<dyn Db> = repositories.clone();
        let logs = Arc::new(
            LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone())
                .with_clock(clock.clone()),
        );
        let policy = PluginPolicy {
            enabled: true,
            namespace: NAMESPACE.into(),
            dev_allow_tag: false,
            trusted_publishers: Vec::new(),
        };
        let state = AppState::new(db.clone(), clock.clone(), logs.clone())
            .with_plugins(pg.clone(), policy)
            .with_plugin_tokens(Arc::new(FakeTokenReview))
            .with_cloud_identities(pg.clone())
            .with_cloud_identity_signer(signer.clone())
            .with_step_credential_exchanges(pg.clone())
            .with_broker_upstream_loopback_allowed(true)
            .with_broker_upstream_loopback_ports(ports);
        let app = scarab_server::router(state.clone());
        let (broker, journal) = broker::router_with_journal(state);

        let plugin = FakePlugin {
            broker: serve(broker).await,
            act: Arc::new(Mutex::new(Arc::new(|_| {
                Box::pin(async { panic!("the test says nothing of what the plugin does") })
            }))),
            asked: Default::default(),
        };
        let upstream = serve(
            axum::Router::new()
                .route(
                    "/step-credential",
                    axum::routing::post(
                        |State(plugin): State<FakePlugin>, body: Bytes| async move {
                            let request: Value = serde_json::from_slice(&body).unwrap();
                            plugin.asked.lock().unwrap().push(request.clone());
                            let act = plugin.act.lock().unwrap().clone();
                            let broker = plugin.broker;
                            act(Exchange { request, broker }).await
                        },
                    ),
                )
                .with_state(plugin.clone()),
        )
        .await;

        let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_project_overlay(
            "acme",
            "web",
            "prod",
            Default::default(),
        ));
        // A Step launches through the secret decorator and the value ledger.
        let backend = Arc::new(FakeExecutor::new());
        let ledger = RedactionLedgerExecutor::new(backend.clone(), logs.clone(), clock.clone());
        let exchanger =
            StepCredentialExchanger::new(pg.clone(), pg.clone(), NAMESPACE, clock.clone())
                .with_upstream_override(upstream);
        let exec = SecretInjectingExecutor::new(
            Arc::new(ledger),
            db.clone(),
            Arc::new(FakeSecrets::new()),
            logs.clone(),
        )
        .with_clock(clock.clone())
        .with_environment_governance(governance.clone())
        .with_cloud_identities(pg.clone(), repositories.clone(), Some(signer.clone()))
        .with_step_credentials(Arc::new(exchanger));
        Some(Self {
            pg,
            logs,
            backend,
            cloud: Cloud::new().await,
            db,
            repositories,
            clock,
            signer,
            governance,
            exec: Arc::new(exec),
            app,
            journal: journal.expect("the broker journals"),
            plugin,
            tdb,
        })
    }

    /// Install `manifest` as `name`.
    pub async fn install(&self, id: &str, name: &str, manifest: Value) {
        self.pg
            .install(&installation(id, name, manifest))
            .await
            .unwrap();
    }

    /// Leave installation `id` with `manifest` as a server older or newer than this
    /// one stored it: the store refuses one this server would not write.
    pub async fn left_by_another_server(&self, id: &str, manifest: &Value) {
        let updated = sqlx::query("UPDATE plugin_installations SET manifest = $2 WHERE id = $1")
            .bind(id)
            .bind(manifest)
            .execute(&self.tdb.pool)
            .await
            .unwrap();
        assert_eq!(updated.rows_affected(), 1);
    }

    pub async fn bind(&self, connection: &PluginConnection) {
        self.pg.put_connection(connection).await.unwrap();
    }

    pub async fn define(&self, identity: &CloudIdentity) {
        assert!(self.pg.insert_cloud_identity(identity).await.unwrap());
    }

    /// The plugin does `act` with each exchange from now on.
    pub fn plugin_does<F>(&self, act: impl Fn(Exchange) -> F + Send + Sync + 'static)
    where
        F: Future<Output = Response> + Send + 'static,
    {
        *self.plugin.act.lock().unwrap() = Arc::new(move |exchange| Box::pin(act(exchange)));
    }

    /// Every request core sent the plugin, as it came.
    pub fn asked(&self) -> Vec<Value> {
        self.plugin.asked.lock().unwrap().clone()
    }

    /// The Runs a push creates whose Step `build`, in `prod`, uses
    /// `identities`.
    pub async fn trigger(&self, identities: &str) -> Vec<RunId> {
        self.trigger_steps(&build_step(identities, "")).await
    }

    /// The Runs a push creates of a Pipeline in `prod` with `steps`, the
    /// lines under `steps:`.
    pub async fn trigger_steps(&self, steps: &str) -> Vec<RunId> {
        let push = Event::Push {
            actor: "octocat".into(),
            actor_id: String::new(),
            repo: web(),
            r#ref: "refs/heads/main".into(),
            after: SHA.into(),
            message: "ship it".into(),
            before: String::new(),
            changed_paths: Default::default(),
        };
        self.trigger_event(steps, &push).await
    }

    /// The Runs a pull request from a fork creates of that Pipeline.
    pub async fn trigger_from_fork(&self, steps: &str) -> Vec<RunId> {
        let pull_request = Event::PullRequest {
            actor: "mallory".into(),
            actor_id: String::new(),
            repo: web(),
            number: 7,
            head: SHA.into(),
            title: "fix".into(),
            base: "main".into(),
            head_branch: "feature".into(),
            fork: true,
        };
        self.trigger_event(steps, &pull_request).await
    }

    async fn trigger_event(&self, steps: &str, event: &Event) -> Vec<RunId> {
        let on = "on:\n  push: {}\n  pull_request: {}\n";
        let forge = FakeForge::new()
            .with_minted_tokens()
            .with_file(
                ".scarab/ci.yaml",
                format!("{on}environment: prod\nsteps:\n{steps}"),
            )
            .with_commit("refs/heads/main", SHA)
            .with_commit("refs/heads/feature", SHA);
        let mut ports = AdmissionPorts::governance(Some(self.governance.as_ref()));
        ports.cloud_identities = Some(self.pg.as_ref());
        ports.cloud_identity_signer = Some(self.signer.as_ref());
        ports.plugins = Some(self.pg.as_ref());
        trigger_run_from_event(&forge, self.db.as_ref(), self.clock.as_ref(), ports, event)
            .await
            .expect("admission answers")
    }

    /// The Run [`Self::trigger`] creates.
    pub async fn push(&self, identities: &str) -> RunId {
        let [run] = self.trigger(identities).await.try_into().expect("one Run");
        run
    }

    /// Why the latest refused Run was refused.
    pub async fn refusal(&self) -> String {
        let refused = self
            .db
            .refused_runs_for_tenant("acme", "web", 10)
            .await
            .unwrap();
        refused.first().expect("a refused Run").message.clone()
    }

    fn scheduler(&self) -> Scheduler<'_> {
        Scheduler::new(
            self.db.as_ref(),
            self.clock.as_ref() as &dyn Clock,
            self.exec.as_ref(),
            "sched",
        )
    }

    /// Try `run`'s Step once. A launch that fails here is held for the
    /// server's window of 30 s, so [`Self::launch_again`] does not try it
    /// again: a test that wants a second try makes the first with that too.
    pub async fn launch(&self, run: &RunId) {
        self.scheduler().tick(run).await.unwrap();
    }

    /// Try `run`'s Step, holding nothing: a launch that fails here is due
    /// again at once.
    pub async fn launch_again(&self, run: &RunId) {
        let due = self.scheduler().with_outbox_visibility_ms(0);
        due.tick(run).await.unwrap();
    }

    /// Rerun `run`'s Step `build`, three seconds later.
    pub async fn rerun(&self, run: &RunId) {
        self.clock.advance(3_000);
        let (db, clock) = (self.db.as_ref(), self.clock.as_ref());
        let step = StepId("build".into());
        scarab_engine::rerun_step(db, clock, run, &step, Some("amy".into()))
            .await
            .unwrap();
    }

    /// `run`'s Step, and what its latest Attempt launched with, if it was.
    pub async fn launched(&self, run: &RunId) -> (StepRun, Option<StepSpec>) {
        let steps = self.db.steps_of_run(run).await.unwrap();
        let [step] = steps.try_into().expect("one Step");
        let spec = self.backend.launched_spec(&FakeExecutor::handle_for(&step));
        (step, spec)
    }

    /// Renew the credentials of `run`'s Step, as the server's refresher does.
    pub async fn refresh(&self, run: &RunId) -> IdentityRefresh {
        let (step, _) = self.launched(run).await;
        let spec = self.db.step_spec(run, &step.step).await.unwrap();
        self.exec
            .refresh_identity_tokens(&step, &spec.expect("a stored spec"))
            .await
            .unwrap()
    }

    /// Enable repository `acme/web`, disabled first if it is enabled, as the
    /// one the forge knows by `id`.
    pub async fn enable_repository(&self, id: u64) {
        let web = web();
        let forges: &dyn scarab_forge::ForgeConnectionStore = self.repositories.as_ref();
        forges
            .put_connection(&ForgeConnection {
                id: "gh".into(),
                kind: ForgeKind::GitHub,
                base_url: "https://api.github.com".into(),
                credential_ref: "gh-token".into(),
                org: Some("acme".into()),
                installation_id: None,
                account_id: None,
                account_login: None,
            })
            .await
            .unwrap();
        forges.unbind_repo("gh", &web).await.unwrap();
        forges.bind_repo("gh", &web, "acme", "web").await.unwrap();
        forges
            .record_repo_forge_id("gh", &web, id, ForgeIdRead::ByAdmin)
            .await
            .unwrap();
    }

    pub async fn status(&self, run: &RunId) -> Option<RunStatus> {
        self.db.run_status(run).await.unwrap()
    }

    async fn get(&self, uri: String) -> String {
        let request: AxumRequest = Request::get(uri).body(Body::empty()).unwrap();
        let answer = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(answer.status(), StatusCode::OK);
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }

    /// Everything the server sends the Run page of `run`: the Run and its
    /// events.
    pub async fn page(&self, run: &RunId) -> String {
        self.get(format!("/v1/runs/{}", run.0)).await
            + &self.get(format!("/v1/runs/{}/events", run.0)).await
    }

    /// Stop the broker's journal, then drop the database: each passthrough
    /// request, in order, as where it was to go and why it did not get there,
    /// which is empty when it did.
    pub async fn journaled(self) -> Vec<(String, String)> {
        assert!(self.journal.finish(std::time::Duration::from_secs(5)).await);
        let rows = sqlx::query_as(
            "SELECT COALESCE(upstream_path, ''), COALESCE(denied_reason, '')
               FROM plugin_broker_journal WHERE phase IN ('refused', 'end') ORDER BY id",
        )
        .fetch_all(&self.tdb.pool)
        .await
        .unwrap();
        self.tdb.cleanup().await;
        rows
    }

    pub async fn cleanup(self) {
        self.tdb.cleanup().await;
    }
}
