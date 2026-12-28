//! A `certificate` cloud identity (ADR-0090) served end to end, with no
//! network beyond 127.0.0.1: a Step's launch asks a fake plugin for its
//! credential; the plugin makes a P-256 key, has core sign a CSR for it on
//! the broker, sends a fake cloud the exchange request its manifest
//! declares on the passthrough connection, and answers with a credential
//! document.
//!
//! Real servers and fakes: [`super::exchange_stack`].

use std::sync::{Arc, Mutex};

use axum::http::StatusCode;
use axum::response::Response;
use base64::Engine;
use serde_json::{json, Value};
use x509_parser::prelude::*;

use scarab_engine::ports::{ExecState, IdentityRefresh};
use scarab_engine::{AdmittedCloudIdentity, FailureKind, RunStatus};
use scarab_plugin::{PluginConnection, PluginConnectionAuthScheme, PluginStore};
use scarab_secrets::SecretScope;
use scarab_testkit::environment_id_for;

use super::exchange_stack::*;

/// What the plugin did in its last exchange.
#[derive(Default, Clone)]
struct Exchanged {
    /// The leaf core signed, DER.
    leaf: Vec<u8>,
    /// The broker's status for each passthrough call, in order: an extra
    /// body field, another trust anchor, the declared request twice, and
    /// one past the call budget.
    statuses: Vec<StatusCode>,
}

#[derive(Clone, Default)]
struct Plugin {
    exchanged: Arc<Mutex<Exchanged>>,
    /// When set, the plugin adds this string to the document: a credential
    /// it got in another exchange, which no response of this one carried.
    smuggle: Arc<Mutex<Option<String>>>,
}

impl Plugin {
    async fn exchange(self, core: Exchange) -> Response {
        let (leaf, expires_at) = core.sign().await;
        let declared = core.declared_body();
        let with = |field: &str, value: &str| {
            let mut body = declared.clone();
            body[field] = json!(value);
            body
        };
        let mut statuses = Vec::new();
        for wrong in [
            with("extra", "x"),
            with("trustAnchorArn", "anchor/other-account"),
        ] {
            statuses.push(core.send(&leaf, &wrong, &[]).await.status());
        }
        let answered = core.send(&leaf, &declared, &[]).await;
        statuses.push(answered.status());
        let mut document = answered.text().await.unwrap();
        for _ in 0..2 {
            statuses.push(core.send(&leaf, &declared, &[]).await.status());
        }
        *self.exchanged.lock().unwrap() = Exchanged {
            leaf: base64::engine::general_purpose::STANDARD
                .decode(&leaf)
                .unwrap(),
            statuses,
        };
        if let Some(other) = self.smuggle.lock().unwrap().clone() {
            let mut doc: Value = serde_json::from_str(&document).unwrap();
            doc["SecretAccessKey"] = Value::String(other);
            document = doc.to_string();
        }
        gives(&document, expires_at + 600)
    }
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
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let deploy = identity(9, "deploy", "cloud", settings());
    stack.define(&deploy).await;
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    let bound = passthrough(PLUGIN_ID, &stack.cloud.url);
    stack.bind(&bound).await;
    let plugin = Plugin::default();
    let does = plugin.clone();
    stack.plugin_does(move |core| does.clone().exchange(core));

    let run = stack.push("deploy").await;
    stack.backend.script_outcome(ExecState::Succeeded);
    stack.launch(&run).await;
    let (step, launched) = stack.launched(&run).await;
    let launched = launched.expect("`build` was launched");
    let attempt = step
        .current_attempt()
        .expect("`build` was tried")
        .id
        .clone();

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
    let exchanged = plugin.exchanged.lock().unwrap().clone();
    let (_, leaf) = parse_x509_certificate(&exchanged.leaf).unwrap();
    let names = |it: &mut dyn Iterator<Item = &AttributeTypeAndValue>| -> Vec<String> {
        it.map(|a| a.as_str().unwrap().to_string()).collect()
    };
    let subject = leaf.subject();
    assert_eq!(
        names(&mut subject.iter_common_name()),
        [deploy.id.to_string()]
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
    let seen = stack.cloud.seen();
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert!(seen
        .iter()
        .all(|b| b["trustAnchorArn"] == TRUST_ANCHOR && b.get("extra").is_none()));

    // The document is in the unit's redaction set before the backend
    // writes it: a Step that prints it stores it masked.
    let logs = &stack.logs;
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

    // A plugin that returns a credential it got in another exchange: the
    // launch fails (an infrastructure failure, retried), and nothing reaches
    // the backend.
    *plugin.smuggle.lock().unwrap() = Some("s3cr3t-of-another-identity".into());
    let again = stack.push("deploy").await;
    assert_ne!(again, run);
    stack.launch(&again).await;
    assert!(
        stack.launched(&again).await.1.is_none(),
        "a smuggled credential reached the launch"
    );
    // The exchange itself went through: the cloud answered it.
    assert_eq!(stack.cloud.seen().len(), 4);

    // A suspended exchange connection (ADR 0097 §7): the Run is created,
    // the broker refuses the declared request (403, journaled
    // `suspended`), the cloud sees nothing more, and the Step is not
    // launched. Kills: the exchange route without the suspension check.
    *plugin.smuggle.lock().unwrap() = None;
    suspend(&stack).await;
    let third = stack.push("deploy").await;
    stack.launch(&third).await;
    assert!(
        stack.launched(&third).await.1.is_none(),
        "a Step launched through a suspended connection"
    );
    assert_eq!(stack.cloud.seen().len(), 4);
    assert_eq!(
        plugin.exchanged.lock().unwrap().statuses.get(2),
        Some(&StatusCode::FORBIDDEN),
        "the declared request"
    );
    let journaled = stack.journaled().await;
    assert!(
        journaled.iter().any(|(_, why)| why == "suspended"),
        "no `suspended` row in the journal: {journaled:?}"
    );
}

/// The leaf core signs for the plugin names the Project and the forge's id of
/// the repository its Run was created from; a renewal after another repository
/// became the Project names no id.
///
/// Kills: an id lost between the launch and the replica that signs; the id of
/// the repository created again under the name in an older Run's certificate.
#[tokio::test]
async fn a_leaf_names_the_project_and_the_repository_its_run_was_created_from() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    stack
        .define(&identity(9, "deploy", "cloud", settings()))
        .await;
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    let plugin = Plugin::default();
    let does = plugin.clone();
    stack.plugin_does(move |core| does.clone().exchange(core));
    let named = || {
        let der = plugin.exchanged.lock().unwrap().leaf.clone();
        let (_, leaf) = parse_x509_certificate(&der).unwrap();
        let subject = leaf.subject();
        let locality = subject.iter_locality().map(|a| a.as_str().unwrap());
        let id = subject
            .iter_state_or_province()
            .map(|a| a.as_str().unwrap());
        locality.chain(id).map(String::from).collect::<Vec<_>>()
    };

    stack.enable_repository(100).await;
    let run = stack.push("deploy").await;
    stack.backend.script_outcome(ExecState::Running);
    stack.launch(&run).await;
    assert!(stack.launched(&run).await.1.is_some(), "launched");
    assert_eq!(named(), ["web", "100"]);

    stack.enable_repository(200).await;
    let renewed = stack.refresh(&run).await;
    assert!(
        matches!(renewed, IdentityRefresh::Replaced { .. }),
        "{renewed:?}"
    );
    assert_eq!(named(), ["web"]);
    stack.cleanup().await;
}

/// Suspend the installation's exchange connection.
async fn suspend(stack: &Stack) {
    let by_amy = scarab_plugin::ConnectionSuspension {
        by: "amy".into(),
        at: 2,
    };
    stack
        .pg
        .set_connection_suspended(PLUGIN_ID, "sessions", "default", Some(&by_amy), None)
        .await
        .unwrap()
        .expect("bound");
}

/// Kills: a Run created for a `certificate` identity whose plugin's
/// exchange connection is not bound, or bound with a credential: its launch
/// failed later as the plugin's 5xx, with the reason only in the broker's
/// journal (flow audit 0.18.0 L17a). A suspended connection is not a
/// reason to refuse the Run.
#[tokio::test]
async fn run_creation_refuses_a_plugin_whose_exchange_connection_is_not_passthrough() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let deploy = identity(9, "deploy", "cloud", settings());
    stack.define(&deploy).await;
    stack.install(PLUGIN_ID, "cloud", manifest()).await;

    assert!(stack.trigger("deploy").await.is_empty());
    let why = stack.refusal().await;
    assert!(
        why.contains("`deploy`") && why.contains("connection `sessions` is not bound"),
        "{why}"
    );

    let unsigned = passthrough(PLUGIN_ID, "https://sessions.example");
    let signed = PluginConnection {
        auth_scheme: PluginConnectionAuthScheme::Bearer,
        ..unsigned.clone()
    };
    stack.bind(&signed).await;
    assert!(stack.trigger("deploy").await.is_empty());
    let why = stack.refusal().await;
    assert!(why.contains("must bind it as passthrough"), "{why}");

    // A suspended passthrough connection does not refuse the Run (ADR 0097
    // §7, O12): the binding stays, and the broker refuses the exchange's
    // calls (`suspended`) when the step launches.
    stack.bind(&unsigned).await;
    suspend(&stack).await;
    assert_eq!(stack.trigger("deploy").await.len(), 1);
    stack.cleanup().await;
}

/// Run creation refuses a Step that would get one variable twice, once per
/// pair of identities, however many variables the two share. A Step a
/// `when:` leaves out is not checked.
///
/// Kills: the clash found only at the launch, which may be long after; a
/// fork's pull request refused for one, or created when an identity it asks
/// for is not defined; a secret that is a file only, or a variable no
/// identity binds, taken for a clash.
#[tokio::test]
async fn run_creation_refuses_a_step_that_would_get_a_variable_twice() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    for (seed, name) in [(1, "files"), (2, "deploy")] {
        stack
            .define(&identity(seed, name, "cloud", settings()))
            .await;
    }

    for (step, refused) in [
        (
            build_step("files, deploy", ""),
            "step `build`: cloud identities `files` and `deploy` both set \
             `CLOUD_CREDENTIALS_URI`. A step can use one of them",
        ),
        (
            build_step("deploy", ", env: [[OTHER, x], [CLOUD_ROLE, mine]]"),
            "step `build`: cloud identity `deploy` sets `CLOUD_ROLE`, and the step's `env:` sets \
             it too",
        ),
        (
            build_step("deploy", ", secrets: [{ name: CLOUD_ROLE, env: true }]"),
            "step `build`: cloud identity `deploy` sets `CLOUD_ROLE`, and the step reads secret \
             `CLOUD_ROLE` as a variable",
        ),
    ] {
        assert!(stack.trigger_steps(&step).await.is_empty(), "{step}");
        let why = stack.refusal().await;
        assert!(why.contains(refused), "{step}: {why}");
        assert_eq!(why.matches("step `build`").count(), 1, "{step}: {why}");
        // Fork code launches without its identities, and its author is not
        // told which variables they set.
        assert_eq!(stack.trigger_from_fork(&step).await.len(), 1, "{step}");
    }
    let undefined = build_step("nobodys", "");
    assert!(stack.trigger_from_fork(&undefined).await.is_empty());
    let why = stack.refusal().await;
    assert!(why.contains("`nobodys`"), "{why}");

    let other = "  - { id: test, image: busybox, command: [\"true\"] }\n".to_string();
    for steps in [
        build_step("deploy", ", env: [[OTHER, x]], secrets: [CLOUD_ROLE]"),
        other + &build_step("files, deploy", ", when: \"event.branch == 'release'\""),
    ] {
        assert_eq!(stack.trigger_steps(&steps).await.len(), 1, "{steps}");
    }
    stack.cleanup().await;
}

/// An identity defined for a narrower scope after the Run was created takes
/// the name of one that set no variable. The launch refuses the Step before
/// any plugin is asked, in a Run whose Step has not started and in a Rerun,
/// which Run creation never sees again.
///
/// Before that, a `certificate` and a `token` identity are given together.
///
/// Kills: a launch that relies on Run creation's check; a credential fetched
/// for a Step that is then refused.
#[tokio::test]
async fn a_variable_set_twice_since_the_run_was_created_refuses_the_launch() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    stack
        .define(&identity(1, "files", "cloud", settings()))
        .await;
    stack.define(&token_identity(2, "deploy")).await;
    stack.plugin_does(|core| async move {
        let (leaf, expires_at) = core.sign().await;
        let session = core.send(&leaf, &core.declared_body(), &[]).await;
        gives(&session.text().await.unwrap(), expires_at)
    });

    let ran = stack.push("files, deploy").await;
    stack.backend.script_outcome(ExecState::Succeeded);
    for _ in 0..2 {
        stack.launch(&ran).await;
    }
    assert_eq!(stack.status(&ran).await, Some(RunStatus::Succeeded));
    let (_, launched) = stack.launched(&ran).await;
    let variables: Vec<String> = launched
        .expect("`build` was launched")
        .admitted_identities
        .iter()
        .map(|i| format!("{} sets {}", i.name, i.env().len()))
        .collect();
    assert_eq!(variables, ["files sets 3", "deploy sets 0"]);
    let waiting = stack.push("files, deploy").await;

    stack
        .define(&scarab_cloud_identity::CloudIdentity {
            scope: SecretScope::EnvironmentProject {
                org: "acme".into(),
                project: "web".into(),
                environment: "prod".into(),
            },
            ..identity(3, "deploy", "cloud", settings())
        })
        .await;
    stack.rerun(&ran).await;
    for run in [&waiting, &ran] {
        for _ in 0..2 {
            stack.launch(run).await;
        }
        let (step, launched) = stack.launched(run).await;
        assert!(launched.is_none(), "launched with a variable set twice");
        let last = step.current_attempt().expect("`build` was tried");
        assert_eq!(last.failure, Some(FailureKind::Config));
        let why = last.failure_detail.clone().unwrap_or_default();
        assert!(
            why.contains(
                "cloud identity `deploy` sets the environment variable `CLOUD_CREDENTIALS_URI`, \
                 and cloud identity `files` sets it too"
            ),
            "{why}"
        );
    }
    assert_eq!(stack.asked().len(), 1, "only the first launch asked");
    stack.cleanup().await;
}
