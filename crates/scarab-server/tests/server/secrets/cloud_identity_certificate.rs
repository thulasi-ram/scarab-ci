//! A `certificate` cloud identity (ADR-0090) served end to end, with no
//! network beyond 127.0.0.1: a Step's launch asks a fake plugin for its
//! credential; the plugin makes a P-256 key, has core sign a CSR for it on
//! the broker, sends a fake cloud the exchange request its manifest
//! declares on the passthrough connection, and answers with a credential
//! document.
//!
//! The broker, the plugin and the cloud are real HTTP servers on ephemeral
//! loopback ports; the broker is the server's own router. The fakes are the
//! plugin and the cloud (true externals) and the token verifier, which
//! stands in for TokenReview. Identities, plugins, connections and
//! exchanges are in Postgres (skipped without `SCARAB_TEST_DATABASE_URL`).

use std::sync::{Arc, Mutex};

use axum::extract::{Request as AxumRequest, State};
use axum::http::StatusCode;
use axum::Json;
use base64::Engine;
use serde_json::{json, Value};
use x509_parser::prelude::*;

use scarab_cloud_identity::signing::CloudIdentitySigner;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore,
};
use scarab_engine::ports::ExecState;
use scarab_engine::{AdmittedCloudIdentity, AttemptId, Clock, Db, Executor, RunId, Scheduler};
use scarab_forge::{Event, RepoRef};
use scarab_plugin::{
    InstallationState, PluginConnection, PluginConnectionAuthScheme, PluginInstallation,
    PluginManifest, PluginStore, PluginTokenVerifier, RuntimeStatus, StepCredentialAnswer,
    StepCredentialRequest, TokenRejected, VerifiedServiceAccount, PLUGIN_BROKER_TOKEN_HEADER,
    PLUGIN_EXCHANGE_TOKEN_HEADER,
};
use scarab_secrets::SecretScope;
use scarab_server::exec::step_credential::StepCredentialExchanger;
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::{
    broker, trigger_run_from_event, AdmissionPorts, AppState, LogService, RedactionLedgerExecutor,
    SecretInjectingExecutor,
};
use scarab_testkit::{
    environment_id_for, FakeClock, FakeExecutor, FakeForge, FakeSecrets, InMemoryDb,
    InMemoryEnvironmentGovernance, InMemoryObjectStore,
};

const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
const NAMESPACE: &str = "scarab-plugins";
const PLUGIN_ID: &str = "00000000c5";
/// 2026-12-09, unix ms: certificates and documents are judged by it.
const NOW_MS: i64 = 1_765_280_000_000;
const ROLE: &str = "role/deploy";
const TRUST_ANCHOR: &str = "anchor/acme-prod";
/// What the fake cloud answers a session request with: the credential.
const SESSION: &str = r#"{"AccessKeyId":"AKIDEXAMPLE","SecretAccessKey":"s3cr3t-from-the-cloud"}"#;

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

/// A plugin that serves `certificate` identities: two settings, one
/// exchange request whose every header and body field is bound, and three
/// variables.
fn manifest() -> PluginManifest {
    serde_json::from_value(json!({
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
    }))
    .unwrap()
}

fn installation() -> PluginInstallation {
    PluginInstallation {
        id: PLUGIN_ID.into(),
        org: "acme".into(),
        name: "cloud".into(),
        plugin: "cloud-sessions".into(),
        image: format!("ghcr.io/acme/cloud-sessions@sha256:{}", "a".repeat(64)),
        manifest: manifest(),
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

/// `deploy` at the org's `prod`, served by installation `cloud`.
fn identity() -> CloudIdentity {
    CloudIdentity {
        id: CloudIdentityId::from_random_bytes([9; 24]),
        scope: SecretScope::OrgEnvironment {
            org: "acme".into(),
            environment: "prod".into(),
        },
        name: CloudIdentityName::parse("deploy").unwrap(),
        service: CloudIdentityService::new(
            CloudIdentityForm::Certificate,
            None,
            Some("cloud".into()),
            Some(json!({"role": ROLE, "trust_anchor": TRUST_ANCHOR})),
        )
        .unwrap(),
        created_at: 1,
        updated_at: 1,
        created_by: "amy".into(),
    }
}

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

/// Serve `app` on an ephemeral 127.0.0.1 port; its base URL.
async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{addr}")
}

/// The fake cloud: answers `POST /sessions` with [`SESSION`], and records
/// the body of each request that reached it.
async fn cloud() -> (Arc<Mutex<Vec<Value>>>, String) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .fallback(
            |State(seen): State<Arc<Mutex<Vec<Value>>>>, req: AxumRequest| async move {
                let body = axum::body::to_bytes(req.into_body(), 64 * 1024)
                    .await
                    .unwrap();
                seen.lock()
                    .unwrap()
                    .push(serde_json::from_slice(&body).unwrap_or(Value::Null));
                SESSION
            },
        )
        .with_state(seen.clone());
    (seen, serve(app).await)
}

/// What the fake plugin did in its one exchange.
#[derive(Default)]
struct Exchanged {
    /// The leaf core signed, DER.
    leaf: Vec<u8>,
    /// The broker's status for each passthrough call, in order: an extra
    /// body field, another trust anchor, the declared request twice, and
    /// one past the call budget.
    statuses: Vec<StatusCode>,
}

#[derive(Clone)]
struct FakePlugin {
    broker: String,
    exchanged: Arc<Mutex<Exchanged>>,
    /// When set, the plugin adds this string to the document: a credential
    /// it got in another exchange, which no response of this one carried.
    smuggle: Arc<Mutex<Option<String>>>,
}

/// The fake plugin's `POST /step-credential`.
async fn step_credential(
    State(plugin): State<FakePlugin>,
    Json(req): Json<StepCredentialRequest>,
) -> Json<StepCredentialAnswer> {
    let b64 = base64::engine::general_purpose::STANDARD;
    let http = reqwest::Client::new();
    // A key, and a CSR whose subject core must ignore.
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
    let mut asked = rcgen::CertificateParams::new(vec!["evil.example".to_string()]).unwrap();
    asked
        .distinguished_name
        .push(rcgen::DnType::CommonName, "someone-else");
    let csr = asked.serialize_request(&key).unwrap();
    let signed: Value = http
        .post(format!(
            "{}/_scarab/plugin/v1/step-credential/sign",
            plugin.broker
        ))
        .bearer_auth(format!("tok-{PLUGIN_ID}"))
        .json(&json!({"exchange_token": req.exchange_token, "csr": b64.encode(csr.der())}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let leaf = signed["certificate"].as_str().unwrap().to_string();
    let send = |body: Value| {
        let http = http.clone();
        let url = format!(
            "{}/_scarab/plugin/v1/step-credential/connections/sessions/sessions",
            plugin.broker
        );
        let token = req.exchange_token.clone();
        let leaf = leaf.clone();
        async move {
            http.post(url)
                .header(PLUGIN_BROKER_TOKEN_HEADER, format!("tok-{PLUGIN_ID}"))
                .header(PLUGIN_EXCHANGE_TOKEN_HEADER, token)
                .header("content-type", "application/json")
                .header("x-cert", leaf)
                .header("x-date", "20261209T120000Z")
                .body(body.to_string())
                .send()
                .await
                .unwrap()
        }
    };
    let role = req.settings["role"].clone();
    let anchor = req.settings["trust_anchor"].clone();
    let mut statuses = Vec::new();
    statuses.push(
        send(
            json!({"roleArn": role, "trustAnchorArn": anchor, "durationSeconds": 900,
                    "extra": "x"}),
        )
        .await
        .status(),
    );
    statuses.push(
        send(
            json!({"roleArn": role, "trustAnchorArn": "anchor/other-account",
                    "durationSeconds": 900}),
        )
        .await
        .status(),
    );
    let declared = json!({"roleArn": role, "trustAnchorArn": anchor, "durationSeconds": 900});
    let answered = send(declared.clone()).await;
    statuses.push(answered.status());
    let session = answered.text().await.unwrap();
    statuses.push(send(declared.clone()).await.status());
    statuses.push(send(declared).await.status());
    let expires_at = signed["expires_at"].as_i64().unwrap() + 600;
    *plugin.exchanged.lock().unwrap() = Exchanged {
        leaf: b64.decode(&leaf).unwrap(),
        statuses,
    };
    let document = match plugin.smuggle.lock().unwrap().clone() {
        Some(other) => {
            let mut doc: Value = serde_json::from_str(&session).unwrap();
            doc["SecretAccessKey"] = Value::String(other);
            doc.to_string()
        }
        None => session,
    };
    Json(StepCredentialAnswer {
        credential_document: b64.encode(document.as_bytes()),
        expires_at,
    })
}

/// Kills: a document that does not reach the launch, or reaches it
/// unrecorded (a Step that prints it stores it in clear); variables the
/// manifest does not bind; a leaf whose subject is the CSR's; a broker that
/// forwards a request with a field the manifest does not declare, or a
/// setting's value swapped for another account's; an exchange token that
/// drives more calls than its budget; a document holding a credential no
/// response of its exchange carried.
#[tokio::test]
async fn a_certificate_identity_reaches_the_step_through_its_plugin() {
    let Some((tdb, pg)) = crate::common::fresh_pg().await else {
        return;
    };
    let clock = Arc::new(FakeClock::new(NOW_MS));
    let signer = signer();
    assert!(pg.insert_cloud_identity(&identity()).await.unwrap());
    pg.install(&installation()).await.unwrap();
    let (cloud_seen, cloud_url) = cloud().await;
    pg.put_connection(&PluginConnection {
        installation_id: PLUGIN_ID.into(),
        slot: "sessions".into(),
        name: "default".into(),
        base_url: cloud_url,
        auth_scheme: PluginConnectionAuthScheme::None,
        credential_ref: "passthrough-sessions".into(),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 1,
        suspended: None,
    })
    .await
    .unwrap();

    // The broker: the server's own router over Postgres.
    let db: Arc<dyn Db> = Arc::new(InMemoryDb::new());
    let logs = Arc::new(
        LogService::new(Arc::new(InMemoryObjectStore::new()), db.clone()).with_clock(clock.clone()),
    );
    let st = AppState::new(db.clone(), clock.clone(), logs.clone())
        .with_plugins(
            pg.clone(),
            PluginPolicy {
                enabled: true,
                namespace: NAMESPACE.into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_plugin_tokens(Arc::new(FakeTokenReview))
        .with_cloud_identities(pg.clone())
        .with_cloud_identity_signer(signer.clone())
        .with_step_credential_exchanges(pg.clone())
        .with_broker_upstream_loopback_allowed(true);
    let (broker, journal) = broker::router_with_journal(st);
    let broker = serve(broker).await;
    let exchanged = Arc::new(Mutex::new(Exchanged::default()));
    // Read again after the guard below shadows `exchanged`.
    let last_exchange = exchanged.clone();
    let smuggle = Arc::new(Mutex::new(None));
    let plugin = serve(
        axum::Router::new()
            .route("/step-credential", axum::routing::post(step_credential))
            .with_state(FakePlugin {
                broker,
                exchanged: exchanged.clone(),
                smuggle: smuggle.clone(),
            }),
    )
    .await;

    // A push creates the Run.
    let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_project_overlay(
        "acme",
        "web",
        "prod",
        Default::default(),
    ));
    let forge = FakeForge::new()
        .with_minted_tokens()
        .with_file(
            ".scarab/ci.yaml",
            "on:\n  push: {}\nenvironment: prod\nsteps:\n  - { id: build, image: busybox, \
             command: [\"true\"], identities: [deploy] }\n",
        )
        .with_commit("refs/heads/main", SHA);
    let ports = || {
        let mut ports = AdmissionPorts::governance(Some(governance.as_ref()));
        ports.cloud_identities = Some(pg.as_ref());
        ports.cloud_identity_signer = Some(signer.as_ref());
        ports.plugins = Some(pg.as_ref());
        ports
    };
    let push = Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: SHA.into(),
        message: "ship it".into(),
        before: String::new(),
        changed_paths: Default::default(),
    };
    let run: RunId = trigger_run_from_event(&forge, db.as_ref(), clock.as_ref(), ports(), &push)
        .await
        .expect("admission answers")[0]
        .clone();

    // Its Step launches through the secret decorator and the value ledger.
    let backend = Arc::new(FakeExecutor::new());
    let exchanger = Arc::new(
        StepCredentialExchanger::new(pg.clone(), pg.clone(), NAMESPACE, clock.clone())
            .with_upstream_override(plugin),
    );
    let exec: Arc<dyn Executor> = Arc::new(
        SecretInjectingExecutor::new(
            Arc::new(RedactionLedgerExecutor::new(
                backend.clone(),
                logs.clone(),
                clock.clone(),
            )),
            db.clone(),
            Arc::new(FakeSecrets::new()),
            logs.clone(),
        )
        .with_clock(clock.clone())
        .with_environment_governance(governance.clone())
        .with_cloud_identities(pg.clone(), Some(signer.clone()))
        .with_step_credentials(exchanger),
    );
    backend.script_outcome(ExecState::Succeeded);
    let scheduler = Scheduler::new(
        db.as_ref(),
        clock.as_ref() as &dyn Clock,
        exec.as_ref(),
        "sched",
    );
    scheduler.tick(&run).await.unwrap();
    let mut step = db
        .steps_of_run(&run)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == "build")
        .unwrap();
    let last = step.attempts.pop().expect("`build` was tried");
    let attempt: AttemptId = last.id.clone();
    step.attempts = vec![last];
    let launched = backend
        .launched_spec(&FakeExecutor::handle_for(&step))
        .expect("`build` was launched");

    // The launch carries the document and the bound variables.
    let [admitted]: [AdmittedCloudIdentity; 1] =
        launched.admitted_identities.clone().try_into().unwrap();
    assert_eq!(admitted.name, "deploy");
    assert!(admitted.served());
    assert_eq!(
        admitted.env(),
        [
            (
                "CLOUD_CREDENTIALS_URI".to_string(),
                scarab_pipeline::cloud_identity_credential_server_url("deploy")
            ),
            ("CLOUD_ROLE".to_string(), ROLE.to_string()),
            (
                "CLOUD_TOKEN_FILE".to_string(),
                scarab_pipeline::CLOUD_IDENTITY_SERVER_TOKEN_FILE.to_string()
            ),
        ]
    );
    let scarab_engine::AdmittedCredential::Document { document, .. } = &admitted.credential else {
        panic!("a certificate identity's credential is a document");
    };
    assert_eq!(document.as_slice(), SESSION.as_bytes());
    assert!(launched.credential_server_token.is_some());

    // The leaf's subject is core's: the identity id, the Environment's id,
    // the org.
    let exchanged = exchanged.lock().unwrap();
    let (_, leaf) = parse_x509_certificate(&exchanged.leaf).unwrap();
    let names = |it: &mut dyn Iterator<Item = &AttributeTypeAndValue>| -> Vec<String> {
        it.map(|a| a.as_str().unwrap().to_string()).collect()
    };
    let subject = leaf.subject();
    assert_eq!(
        names(&mut subject.iter_common_name()),
        [identity().id.to_string()]
    );
    assert_eq!(
        names(&mut subject.iter_organizational_unit()),
        [environment_id_for("acme", "prod").as_str().to_string()]
    );
    assert_eq!(names(&mut subject.iter_organization()), ["acme"]);

    // The broker refused the extra field and the other trust anchor,
    // forwarded the declared request, and refused the call past the
    // budget; the cloud saw only what it forwarded.
    assert_eq!(
        exchanged.statuses,
        [
            StatusCode::FORBIDDEN,
            StatusCode::FORBIDDEN,
            StatusCode::OK,
            StatusCode::OK,
            StatusCode::FORBIDDEN,
        ]
    );
    let seen = cloud_seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen
        .iter()
        .all(|b| b["trustAnchorArn"] == TRUST_ANCHOR && b.get("extra").is_none()));

    // The document is in the unit's redaction set before the backend
    // writes it: a Step that prints it stores it masked.
    logs.append(
        &run,
        &step.step,
        &attempt,
        format!("DOC={SESSION}\n").as_bytes(),
    )
    .await
    .unwrap();
    let stored = logs.read_all(&run, &step.step, &attempt).await.unwrap();
    let stored = String::from_utf8_lossy(&stored);
    assert!(!stored.contains("s3cr3t-from-the-cloud"), "{stored}");
    drop(exchanged);

    // A plugin that returns a credential it got in another exchange: the
    // launch fails (an infrastructure failure, retried), and nothing reaches
    // the backend.
    *smuggle.lock().unwrap() = Some("s3cr3t-of-another-identity".into());
    let again: RunId = trigger_run_from_event(&forge, db.as_ref(), clock.as_ref(), ports(), &push)
        .await
        .expect("admission answers")[0]
        .clone();
    assert_ne!(again, run);
    scheduler.tick(&again).await.unwrap();
    let step = db
        .steps_of_run(&again)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == "build")
        .unwrap();
    assert!(
        backend
            .launched_spec(&FakeExecutor::handle_for(&step))
            .is_none(),
        "a smuggled credential reached the launch"
    );
    // The exchange itself went through: the cloud answered it.
    assert_eq!(cloud_seen.lock().unwrap().len(), 4);

    // A suspended exchange connection (ADR 0097 §7): the Run is created,
    // the broker refuses the declared request (403, journaled
    // `suspended`), the cloud sees nothing more, and the Step is not
    // launched. Kills: the exchange route without the suspension check.
    *smuggle.lock().unwrap() = None;
    pg.set_connection_suspended(
        PLUGIN_ID,
        "sessions",
        "default",
        Some(&scarab_plugin::ConnectionSuspension {
            by: "amy".into(),
            at: 2,
        }),
    )
    .await
    .unwrap()
    .expect("bound");
    let third: RunId = trigger_run_from_event(&forge, db.as_ref(), clock.as_ref(), ports(), &push)
        .await
        .expect("admission answers")[0]
        .clone();
    scheduler.tick(&third).await.unwrap();
    let step = db
        .steps_of_run(&third)
        .await
        .unwrap()
        .into_iter()
        .find(|s| s.step.0 == "build")
        .unwrap();
    assert!(
        backend
            .launched_spec(&FakeExecutor::handle_for(&step))
            .is_none(),
        "a Step launched through a suspended connection"
    );
    assert_eq!(cloud_seen.lock().unwrap().len(), 4);
    assert_eq!(
        last_exchange.lock().unwrap().statuses.get(2),
        Some(&StatusCode::FORBIDDEN),
        "the declared request"
    );
    assert!(
        journal
            .expect("the broker journals")
            .finish(std::time::Duration::from_secs(5))
            .await
    );
    let suspended: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plugin_broker_journal
          WHERE installation_id = $1 AND denied_reason = 'suspended'",
    )
    .bind(PLUGIN_ID)
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert!(suspended >= 1, "no `suspended` row in the journal");
    tdb.cleanup().await;
}

/// Kills: a Run created for a `certificate` identity whose plugin's
/// exchange connection is not bound, or bound with a credential: its launch
/// failed later as the plugin's 5xx, with the reason only in the broker's
/// journal (flow audit 0.18.0 L17a). A suspended connection is not a
/// reason to refuse the Run.
#[tokio::test]
async fn run_creation_refuses_a_plugin_whose_exchange_connection_is_not_passthrough() {
    let Some((tdb, pg)) = crate::common::fresh_pg().await else {
        return;
    };
    let clock = Arc::new(FakeClock::new(NOW_MS));
    let signer = signer();
    assert!(pg.insert_cloud_identity(&identity()).await.unwrap());
    pg.install(&installation()).await.unwrap();
    let db: Arc<dyn Db> = Arc::new(InMemoryDb::new());
    let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_project_overlay(
        "acme",
        "web",
        "prod",
        Default::default(),
    ));
    let forge = FakeForge::new()
        .with_minted_tokens()
        .with_file(
            ".scarab/ci.yaml",
            "on:\n  push: {}\nenvironment: prod\nsteps:\n  - { id: build, image: busybox, \
             command: [\"true\"], identities: [deploy] }\n",
        )
        .with_commit("refs/heads/main", SHA);
    let push = Event::Push {
        actor: "octocat".into(),
        actor_id: String::new(),
        repo: RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        r#ref: "refs/heads/main".into(),
        after: SHA.into(),
        message: "ship it".into(),
        before: String::new(),
        changed_paths: Default::default(),
    };
    let trigger = || async {
        let mut ports = AdmissionPorts::governance(Some(governance.as_ref()));
        ports.cloud_identities = Some(pg.as_ref());
        ports.cloud_identity_signer = Some(signer.as_ref());
        ports.plugins = Some(pg.as_ref());
        trigger_run_from_event(&forge, db.as_ref(), clock.as_ref(), ports, &push)
            .await
            .expect("admission answers")
    };
    let refusal = || async {
        let refused = db.refused_runs_for_tenant("acme", "web", 10).await.unwrap();
        refused.first().expect("a refused Run").message.clone()
    };
    let bind = |auth_scheme| PluginConnection {
        installation_id: PLUGIN_ID.into(),
        slot: "sessions".into(),
        name: "default".into(),
        base_url: "https://sessions.example".into(),
        auth_scheme,
        credential_ref: "sessions".into(),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 1,
        suspended: None,
    };

    assert!(trigger().await.is_empty());
    let why = refusal().await;
    assert!(
        why.contains("`deploy`") && why.contains("connection `sessions` is not bound"),
        "{why}"
    );

    pg.put_connection(&bind(PluginConnectionAuthScheme::Bearer))
        .await
        .unwrap();
    assert!(trigger().await.is_empty());
    let why = refusal().await;
    assert!(why.contains("must bind it as passthrough"), "{why}");

    pg.put_connection(&bind(PluginConnectionAuthScheme::None))
        .await
        .unwrap();
    // A suspended passthrough connection does not refuse the Run (ADR 0097
    // §7, O12): the binding stays, and the broker refuses the exchange's
    // calls (`suspended`) when the step launches.
    pg.set_connection_suspended(
        PLUGIN_ID,
        "sessions",
        "default",
        Some(&scarab_plugin::ConnectionSuspension {
            by: "amy".into(),
            at: 2,
        }),
    )
    .await
    .unwrap()
    .expect("bound");
    assert_eq!(trigger().await.len(), 1);
    tdb.cleanup().await;
}
