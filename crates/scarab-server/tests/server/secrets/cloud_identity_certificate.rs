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

use scarab_engine::ports::ExecState;
use scarab_engine::AdmittedCloudIdentity;
use scarab_plugin::{PluginConnection, PluginConnectionAuthScheme, PluginStore};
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
    let refused = stack.refused_requests().await;
    assert!(
        refused.iter().any(|(_, why)| why == "suspended"),
        "no `suspended` row in the journal: {refused:?}"
    );
}

/// Suspend the installation's exchange connection.
async fn suspend(stack: &Stack) {
    let by_amy = scarab_plugin::ConnectionSuspension {
        by: "amy".into(),
        at: 2,
    };
    stack
        .pg
        .set_connection_suspended(PLUGIN_ID, "sessions", "default", Some(&by_amy))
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
