//! Where a step credential exchange goes, what the plugin sees of the
//! cloud's answer, and what a person sees when there is no credential
//! (ADR-0090, git-bug b4f62b0).
//!
//! Real servers and fakes: [`super::exchange_stack`], and for the clouds
//! behind a host template [`super::tls_cloud`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use base64::Engine;
use serde_json::{json, Value};

use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityService, CloudIdentityStore, LibraryLimit,
};
use scarab_engine::ports::ExecState;
use scarab_engine::{RunStatus, StepStatus, MAX_DELIVERY_ATTEMPTS};
use scarab_plugin::{PluginConnection, PluginStore};
use scarab_server::plugin::broker_proxy::CONNECTION_HEADER;

use super::exchange_stack::*;
use super::tls_cloud::{Received, TlsCloud};
use super::withheld::Captured;

const TEMPLATE: &str = "https://sessions.{region}.vendor.example";
const EU: &str = "sessions.eu-west-1.vendor.example";
const US: &str = "sessions.us-east-1.vendor.example";
/// A second installation, beside [`PLUGIN_ID`].
const OTHER_ID: &str = "00000000c6";
const WORDS: &str = "the role does not trust this anchor";

/// The binding of [`PLUGIN_ID`] on [`TEMPLATE`], for the hosts of `cloud`.
fn regional_binding(cloud: &TlsCloud) -> PluginConnection {
    PluginConnection {
        ca_pem: Some(cloud.ca_pem.clone()),
        ..passthrough(PLUGIN_ID, TEMPLATE)
    }
}

/// The declared body of the tests' identities with the plugin's own spacing:
/// one core must not write anew, as the plugin signs its bytes.
fn signed_body(core: &Exchange) -> String {
    serde_json::to_string_pretty(&core.declared_body()).unwrap()
}

/// The request a plugin signed for `host`, as `host` receives it.
fn signed_for(host: &str) -> Received {
    let body = json!({
        "roleArn": ROLE,
        "trustAnchorArn": TRUST_ANCHOR,
        "durationSeconds": 900
    });
    Received {
        sni: host.into(),
        alpn: "http/1.1".into(),
        host: host.into(),
        path: "/sessions".into(),
        body: serde_json::to_string_pretty(&body).unwrap(),
    }
}

/// Kills: a `destination` sent, null or not, to a plugin whose manifest
/// declares no host: one built before the field refuses the request. The
/// other row is a fixed destination that differs from the one the broker
/// sends to.
#[tokio::test]
async fn only_a_plugin_that_declares_a_host_is_told_the_destination() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let url = stack.cloud.url.clone();
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack
        .install(OTHER_ID, "regional", regional_manifest())
        .await;
    for id in [PLUGIN_ID, OTHER_ID] {
        stack.bind(&passthrough(id, &url)).await;
    }
    let plain = identity(1, "deploy", "cloud", settings());
    let regional = identity(2, "deploy-eu", "regional", settings_in("eu-west-1"));
    stack.plugin_does(|_| async { refuses(WORDS) });
    for identity in [&plain, &regional] {
        stack.define(identity).await;
        let run = stack.push(identity.name.as_str()).await;
        stack.launch(&run).await;
    }

    let asked = stack.asked();
    let fields =
        |request: &Value| -> Vec<String> { request.as_object().unwrap().keys().cloned().collect() };
    assert_eq!(asked.len(), 2);
    assert_eq!(
        fields(&asked[0]),
        ["exchange_token", "identity", "settings"]
    );
    assert_eq!(
        asked[1]["destination"],
        json!(url.strip_prefix("http://").unwrap())
    );
    stack.cleanup().await;
}

/// One installation, one binding, two regions: each identity's request goes
/// to the host its own region names, the one the plugin was told to sign
/// for. It arrives as signed, `Host` and body, over HTTP/1.1 although the
/// host prefers `h2` (where there is no `Host` header to sign), and that
/// host's answer is the one the plugin reads. The journal says which.
///
/// Kills: both identities' requests in one region; a signed host that
/// differs from the one connected to; a body written anew; a client that
/// takes `h2`; a journal that cannot tell the two apart.
#[tokio::test]
async fn each_identity_goes_to_its_own_region() {
    let cloud = TlsCloud::new(&[EU, US]).await;
    let Some(stack) = Stack::new(cloud.ports()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", regional_manifest()).await;
    stack.bind(&regional_binding(&cloud)).await;
    let answers = Arc::new(Mutex::new(Vec::new()));
    let read = answers.clone();
    stack.plugin_does(move |core| {
        let read = read.clone();
        async move {
            let (leaf, expires_at) = core.sign().await;
            let answer = core.send(&leaf, &signed_body(&core), &[]).await;
            let status = answer.status();
            let session = answer.text().await.unwrap();
            read.lock().unwrap().push((status, session.clone()));
            gives(&session, expires_at)
        }
    });
    for (seed, name, region) in [(1, "eu", "eu-west-1"), (2, "us", "us-east-1")] {
        let identity = identity(seed, name, "cloud", settings_in(region));
        stack.define(&identity).await;
        let run = stack.push(name).await;
        stack.backend.script_outcome(ExecState::Succeeded);
        stack.launch(&run).await;
        let (_, launched) = stack.launched(&run).await;
        let admitted = launched.expect("`build` was launched").admitted_identities;
        assert_eq!(admitted.len(), 1, "{name}");
    }

    let told: Vec<Value> = stack
        .asked()
        .iter()
        .map(|request| request["destination"].clone())
        .collect();
    assert_eq!(told, [json!(EU), json!(US)]);
    assert_eq!(cloud.received(EU), [signed_for(EU)]);
    assert_eq!(cloud.received(US), [signed_for(US)]);
    let session_of = |host: &str| (StatusCode::OK, TlsCloud::session_of(host));
    assert_eq!(*answers.lock().unwrap(), [session_of(EU), session_of(US)]);
    let delivered = |host: &str| (format!("{host}/sessions"), String::new());
    assert_eq!(stack.journaled().await, [delivered(EU), delivered(US)]);
}

/// An identity with two targets, and a Step that names one: the plugin is
/// told that target's settings and no other's, the certificate names it, and
/// the broker refuses the plugin a request for the other target's role. The
/// Run page says which target the Step was given.
///
/// Kills: an exchange, or its binding on the broker, that has the settings of
/// every target, with which a Step for `data` gets a session in `web`; a
/// certificate a cloud's rule cannot tell from the other target's.
#[tokio::test]
async fn an_exchange_is_for_the_target_the_step_names() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    let settings_of = |role: &str| json!({"role": role, "trust_anchor": TRUST_ANCHOR});
    let deploy = CloudIdentity {
        service: CloudIdentityService::with_targets(
            CloudIdentityForm::Certificate,
            Some("cloud".into()),
            json!({"data": settings_of("role/data"), "web": settings_of("role/web")}),
        )
        .unwrap(),
        ..identity(1, "deploy", "cloud", settings())
    };
    stack.define(&deploy).await;
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    stack.plugin_does(move |core| {
        let record = record.clone();
        async move {
            let (leaf, expires_at) = core.sign().await;
            let mut other = core.declared_body();
            other["roleArn"] = json!("role/web");
            let refused = core.send(&leaf, &other, &[]).await.status();
            let session = core.send(&leaf, &core.declared_body(), &[]).await;
            let statuses = [refused, session.status()];
            record.lock().unwrap().push((statuses, leaf));
            gives(&session.text().await.unwrap(), expires_at)
        }
    });
    let run = stack.push("{ name: deploy, target: data }").await;
    stack.backend.script_outcome(ExecState::Succeeded);
    stack.launch(&run).await;

    let asked = stack.asked();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["settings"], settings_of("role/data"));
    let (statuses, leaf) = seen.lock().unwrap().pop().expect("one exchange");
    assert_eq!(statuses, [StatusCode::FORBIDDEN, StatusCode::OK]);
    let roles: Vec<Value> = stack
        .cloud
        .seen()
        .iter()
        .map(|body| body["roleArn"].clone())
        .collect();
    assert_eq!(roles, ["role/data"]);
    let leaf = base64::engine::general_purpose::STANDARD
        .decode(leaf)
        .unwrap();
    let (_, leaf) = x509_parser::parse_x509_certificate(&leaf).unwrap();
    let uid: Vec<&str> = leaf
        .subject()
        .iter_attributes()
        .filter(|a| a.attr_type().to_id_string() == "0.9.2342.19200300.100.1.1")
        .map(|a| a.as_str().unwrap())
        .collect();
    assert_eq!(uid, ["data"]);

    let (_, launched) = stack.launched(&run).await;
    let admitted = launched.expect("`build` was launched").admitted_identities;
    assert_eq!(admitted.len(), 1);
    let given = format!(
        r#""cloud_identities":[{{"name":"deploy","id":"{}","target":"data"}}]"#,
        deploy.id
    );
    let page = stack.page(&run).await;
    assert!(page.contains(&given), "{page}");
    assert!(!page.contains("role/data"), "settings: {page}");
    stack.cleanup().await;
}

/// One Step with two identities, the `certificate` one usable before approval
/// (ADR 0107): its certificate says so, and the token of the other names the
/// Environment that admitted the Step.
/// Kills: an exchange row with the Environment of the Step, not of the
/// identity, whose certificate for a plan role the apply role's rule trusts.
#[tokio::test]
async fn a_certificate_of_an_identity_usable_before_approval_says_so() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    stack.define(&token_identity(1, "deploy")).await;
    let plan = CloudIdentity {
        usable_before_approval: true,
        ..identity(2, "plan", "cloud", settings())
    };
    stack.define(&plan).await;
    let signed = Arc::new(Mutex::new(String::new()));
    let record = signed.clone();
    stack.plugin_does(move |core| {
        let record = record.clone();
        async move {
            let (leaf, expires_at) = core.sign().await;
            let session = core.send(&leaf, &core.declared_body(), &[]).await;
            *record.lock().unwrap() = leaf;
            gives(&session.text().await.unwrap(), expires_at)
        }
    });
    let run = stack.push("deploy, plan").await;
    stack.backend.script_outcome(ExecState::Succeeded);
    stack.launch(&run).await;

    let id = scarab_testkit::environment_id_for("acme", "prod").to_string();
    let before_approval = format!("before-approval-{id}");
    let (_, launched) = stack.launched(&run).await;
    let admitted = launched.expect("`build` was launched").admitted_identities;
    let named: Vec<_> = admitted
        .iter()
        .map(|i| (i.name.as_str(), i.environment.as_deref()))
        .collect();
    assert_eq!(
        named,
        [
            ("deploy", Some(id.as_str())),
            ("plan", Some(before_approval.as_str()))
        ]
    );
    let leaf = base64::engine::general_purpose::STANDARD
        .decode(signed.lock().unwrap().as_str())
        .unwrap();
    let (_, leaf) = x509_parser::parse_x509_certificate(&leaf).unwrap();
    let units: Vec<&str> = leaf
        .subject()
        .iter_organizational_unit()
        .map(|unit| unit.as_str().unwrap())
        .collect();
    assert_eq!(units, [before_approval.as_str()]);
    stack.cleanup().await;
}

/// The host is the one of the settings the exchange started with. During an
/// exchange that started for the EU: the plugin asks for another `Host`; the
/// identity moves to another region; the connection is bound to a template
/// the manifest does not declare. The first two still reach the EU as signed
/// for it, and the third goes nowhere.
///
/// Kills: a plugin, or an edit while a plugin signs, that picks the host.
#[tokio::test]
async fn nothing_during_an_exchange_moves_its_host() {
    let cloud = TlsCloud::new(&[EU, US]).await;
    let Some(stack) = Stack::new(cloud.ports()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", regional_manifest()).await;
    stack.bind(&regional_binding(&cloud)).await;
    let deploy = identity(1, "deploy", "cloud", settings_in("eu-west-1"));
    stack.define(&deploy).await;
    let statuses = Arc::new(Mutex::new(Vec::new()));

    let seen = statuses.clone();
    stack.plugin_does(move |core| {
        let seen = seen.clone();
        async move {
            let (leaf, _) = core.sign().await;
            let sent = core.send(&leaf, &signed_body(&core), &[("host", US)]).await;
            seen.lock().unwrap().push(sent.status());
            refuses(WORDS)
        }
    });
    let run = stack.push("deploy").await;
    stack.launch(&run).await;
    assert_eq!(cloud.received(EU), [signed_for(EU)], "the plugin's `Host`");

    let moved = CloudIdentity {
        service: service("cloud", settings_in("us-east-1")),
        updated_at: 2,
        ..deploy.clone()
    };
    let (seen, pg) = (statuses.clone(), stack.pg.clone());
    stack.plugin_does(move |core| {
        let (seen, pg, moved) = (seen.clone(), pg.clone(), moved.clone());
        async move {
            let (leaf, _) = core.sign().await;
            assert!(pg.update_cloud_identity(&moved, &moved).await.unwrap());
            let sent = core.send(&leaf, &signed_body(&core), &[]).await;
            seen.lock().unwrap().push(sent.status());
            refuses(WORDS)
        }
    });
    let run = stack.push("deploy").await;
    stack.launch(&run).await;
    let back = CloudIdentity {
        updated_at: 3,
        ..deploy
    };
    assert!(stack.pg.update_cloud_identity(&back, &back).await.unwrap());

    let (seen, pg) = (statuses.clone(), stack.pg.clone());
    stack.plugin_does(move |core| {
        let (seen, pg) = (seen.clone(), pg.clone());
        async move {
            let (leaf, _) = core.sign().await;
            let undeclared = passthrough(PLUGIN_ID, "https://old.{region}.vendor.example");
            pg.put_connection(&undeclared).await.unwrap();
            let sent = core.send(&leaf, &signed_body(&core), &[]).await;
            seen.lock().unwrap().push(sent.status());
            refuses(WORDS)
        }
    });
    let run = stack.push("deploy").await;
    stack.launch(&run).await;

    assert_eq!(
        *statuses.lock().unwrap(),
        [StatusCode::OK, StatusCode::OK, StatusCode::CONFLICT]
    );
    assert_eq!(cloud.received(EU), [signed_for(EU), signed_for(EU)]);
    assert!(cloud.received(US).is_empty());
    let to_eu = || (format!("{EU}/sessions"), String::new());
    assert_eq!(
        stack.journaled().await,
        [
            to_eu(),
            to_eu(),
            ("/sessions".to_string(), "no destination".to_string())
        ]
    );
}

/// What the plugin reads of a cloud's 403: the headers its manifest names,
/// once each and only when they are short and printable, and the broker's
/// own mark. The broker's own 403 has no mark, so the plugin can tell them
/// apart.
///
/// Kills: a plugin that takes the broker's refusal for the cloud's; a cloud
/// that forges the mark; an undeclared header passed on.
#[tokio::test]
async fn the_plugin_reads_the_declared_headers_of_the_clouds_answer() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let mut asks = manifest();
    asks["extensions"][0]["exchange"]["requests"]["create_session"]["response_headers"] = json!([
        "x-vendor-errortype",
        "x-vendor-longest",
        "x-vendor-too-long",
        "x-vendor-latin",
        "x-vendor-hop",
        "x-vendor-unsent"
    ]);
    stack.install(PLUGIN_ID, "cloud", asks).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    stack
        .define(&identity(1, "deploy", "cloud", settings()))
        .await;

    let longest = "x".repeat(256);
    let mut sent = HeaderMap::new();
    for (name, value) in [
        ("x-vendor-errortype", "AccessDenied".as_bytes()),
        ("x-vendor-errortype", b"Second"),
        ("x-vendor-undeclared", b"trace"),
        (CONNECTION_HEADER, b"forged"),
        ("x-vendor-longest", longest.as_bytes()),
        ("x-vendor-too-long", "x".repeat(257).as_bytes()),
        ("x-vendor-latin", b"caf\xe9"),
        ("x-vendor-hop", b"one hop"),
        (header::CONNECTION.as_str(), b"x-vendor-hop"),
    ] {
        let name: HeaderName = name.parse().unwrap();
        sent.append(name, HeaderValue::from_bytes(value).unwrap());
    }
    stack.cloud.answer(StatusCode::FORBIDDEN, sent, "{}");

    let read = Arc::new(Mutex::new(Vec::new()));
    let reads = read.clone();
    stack.plugin_does(move |core| {
        let reads = reads.clone();
        async move {
            let (leaf, _) = core.sign().await;
            for body in [core.declared_body(), json!({"roleArn": "role/other"})] {
                let answer = core.send(&leaf, &body, &[]).await;
                let answer = (answer.status(), answer.headers().clone());
                reads.lock().unwrap().push(answer);
            }
            refuses(WORDS)
        }
    });
    let run = stack.push("deploy").await;
    stack.launch(&run).await;

    // The two 403s, by the headers a plugin can tell them apart with. The
    // server gives every response an `x-request-id`, a random one.
    let vendor_and_mark = |(status, headers): &(StatusCode, HeaderMap)| {
        let mut of: Vec<(String, String)> = headers
            .iter()
            .filter(|(n, _)| n.as_str().starts_with("x-") && *n != "x-request-id")
            .map(|(n, v)| (n.to_string(), v.to_str().unwrap().to_string()))
            .collect();
        of.sort();
        (*status, of)
    };
    let read: Vec<_> = read.lock().unwrap().iter().map(vendor_and_mark).collect();
    let pair = |name: &str, value: &str| (name.to_string(), value.to_string());
    assert_eq!(
        read,
        [
            (
                StatusCode::FORBIDDEN,
                vec![
                    pair(CONNECTION_HEADER, "default"),
                    pair("x-vendor-errortype", "AccessDenied"),
                    pair("x-vendor-longest", &longest),
                ]
            ),
            (StatusCode::FORBIDDEN, vec![]),
        ]
    );
    assert_eq!(stack.cloud.seen().len(), 1);
    stack.cleanup().await;
}

/// The Run page says what the broker saw of the cloud's last answer: its
/// status, and the error type in the header the manifest names. The plugin's
/// words are in the server's log only, and once the cloud answered a request
/// of the exchange with success not there either, whatever the answer's body
/// and whatever came after it.
///
/// Kills: a plugin whose words reach everyone who can view the Run, or that
/// says something else than the cloud did; an error type taken from a header
/// that is not the declared one, or shown with what a cloud adds to it; a
/// refusal still shown after a success; a plugin that publishes the
/// credential it just got; a success that is recorded only for a JSON body;
/// an answer core cannot read quoted back; a string of a refusal passed off
/// as a credential.
#[tokio::test]
async fn the_run_page_has_the_clouds_answer_and_the_log_the_plugins_words() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let log = Captured::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_writer(move || writer.clone())
        .with_ansi(false)
        .with_max_level(tracing::Level::WARN)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut asks = manifest();
    let request = &mut asks["extensions"][0]["exchange"]["requests"]["create_session"];
    request["response_headers"] = json!(["x-vendor-errortype", "x-vendor-reason"]);
    request["error_type_header"] = json!("x-vendor-errortype");
    stack.install(PLUGIN_ID, "cloud", asks).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    stack
        .define(&identity(1, "deploy", "cloud", settings()))
        .await;

    const REFUSAL: &str = r#"{"message":"no-session-for-this-anchor"}"#;
    const XML: &str = "<Session><Key>AKIDEXAMPLE</Key></Session>";
    let ok = StatusCode::OK;
    let no = StatusCode::FORBIDDEN;
    let says = json!({"error": WORDS}).to_string();
    let shown = format!("plugin_said=\"{WORDS}\"");
    let nothing = "plugin_said=nothing that can be shown";
    let denied = "the cloud answered 403 (AccessDenied)";
    let answered = "the cloud answered with success, and plugin `cloud` gave no usable credential";
    let named = "AccessDenied:http://internal.vendor.example/";
    for (case, cloud, plugin, logged, seen) in [
        // The control: without it every row could pass with no words at all.
        (
            "refused",
            vec![(no, named, REFUSAL)],
            says.clone(),
            shown.as_str(),
            denied,
        ),
        (
            "refused, with a reason core knows",
            vec![(no, named, REFUSAL)],
            json!({"error": WORDS, "reason": "profile_not_found"}).to_string(),
            shown.as_str(),
            "the cloud answered 403 (AccessDenied). Plugin `cloud` says that the profile in the \
             identity's settings does not exist. Check ",
        ),
        (
            "refused, with a reason of the plugin's own",
            vec![(no, named, REFUSAL)],
            json!({"error": WORDS, "reason": WORDS}).to_string(),
            shown.as_str(),
            "the cloud answered 403 (AccessDenied)\"",
        ),
        (
            "refused in no plain name",
            vec![(no, "Access denied!", REFUSAL)],
            says.clone(),
            shown.as_str(),
            "the cloud answered 403\"",
        ),
        (
            "refused, then throttled",
            vec![
                (no, named, REFUSAL),
                (StatusCode::TOO_MANY_REQUESTS, "", ""),
            ],
            says.clone(),
            shown.as_str(),
            "the cloud answered 429\"",
        ),
        (
            "a JSON session",
            vec![(ok, "", SESSION)],
            says.clone(),
            nothing,
            answered,
        ),
        (
            "an XML session",
            vec![(ok, "", XML)],
            says.clone(),
            nothing,
            answered,
        ),
        (
            "a refusal, then a session",
            vec![(no, named, REFUSAL), (ok, "", SESSION)],
            says.clone(),
            nothing,
            answered,
        ),
        (
            "a session, then a refusal",
            vec![(ok, "", SESSION), (no, named, REFUSAL)],
            says,
            nothing,
            denied,
        ),
        (
            "not JSON",
            vec![(no, named, REFUSAL)],
            WORDS.to_string(),
            nothing,
            denied,
        ),
        (
            "not words",
            vec![(no, named, REFUSAL)],
            json!({"error": 5, "message": WORDS}).to_string(),
            nothing,
            denied,
        ),
    ] {
        let calls = cloud.len();
        for (status, error_type, body) in cloud {
            let mut headers = HeaderMap::new();
            headers.insert("x-vendor-reason", HeaderValue::from_static("Another"));
            if !error_type.is_empty() {
                headers.insert("x-vendor-errortype", error_type.parse().unwrap());
            }
            stack.cloud.answer(status, headers, body);
        }
        stack.plugin_does(move |core| {
            let answer = (StatusCode::BAD_GATEWAY, plugin.clone());
            async move {
                let (leaf, _) = core.sign().await;
                for _ in 0..calls {
                    core.send(&leaf, &core.declared_body(), &[]).await;
                }
                answer.into_response()
            }
        });
        let run = stack.push("deploy").await;
        stack.launch(&run).await;
        let log = log.take();
        assert!(log.contains(logged), "{case}: {log}");
        assert_eq!(log.contains(WORDS), logged == shown, "{case}: {log}");
        assert!(stack.launched(&run).await.1.is_none(), "{case}");
        let page = stack.page(&run).await;
        let note = format!("\"message\":\"cloud identity `deploy`: {seen}");
        assert!(page.contains(&note), "{case}: {page}");
        for text in [WORDS, "internal.vendor", "Another"] {
            assert!(!page.contains(text), "{case}: {page}");
        }
    }

    stack.cloud.answer(no, HeaderMap::new(), REFUSAL);
    stack.plugin_does(|core| async move {
        let (leaf, expires_at) = core.sign().await;
        core.send(&leaf, &core.declared_body(), &[]).await;
        gives(r#"{"Key":"no-session-for-this-anchor"}"#, expires_at)
    });
    let run = stack.push("deploy").await;
    stack.launch(&run).await;
    let log = log.take();
    assert!(log.contains("holds 1 string(s) of 16 bytes"), "{log}");
    assert!(stack.launched(&run).await.1.is_none());
    stack.cleanup().await;
}

/// A manifest whose pattern closes core's anchors, approved by a server that
/// did not check it (5abb965b7), beside a good one. Its identity is withheld
/// and its plugin never asked; the Step still gets the other's credential.
/// The Run page says which setting, and not the pattern, which is the
/// plugin's text.
///
/// Kills: a stored bad pattern that keeps admitting any role; one that
/// fails every identity of the Step.
#[tokio::test]
async fn a_stored_pattern_core_cannot_use_withholds_only_its_own_identity() {
    const ESCAPE: &str = "role/deploy)|(?:.*";
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let mut bad = manifest();
    bad["extensions"][0]["settings"]["role"]["pattern"] = json!(ESCAPE);
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.install(OTHER_ID, "old-cloud", manifest()).await;
    stack.left_by_another_server(OTHER_ID, &bad).await;
    for (seed, id, name, plugin) in [
        (1, PLUGIN_ID, "deploy", "cloud"),
        (2, OTHER_ID, "old-deploy", "old-cloud"),
    ] {
        stack.bind(&passthrough(id, &stack.cloud.url)).await;
        stack
            .define(&identity(seed, name, plugin, settings()))
            .await;
    }
    stack.plugin_does(|core| async move {
        let (leaf, expires_at) = core.sign().await;
        let session = core.send(&leaf, &core.declared_body(), &[]).await;
        gives(&session.text().await.unwrap(), expires_at)
    });

    let run = stack.push("old-deploy, deploy").await;
    stack.backend.script_outcome(ExecState::Succeeded);
    stack.launch(&run).await;
    let (_, launched) = stack.launched(&run).await;
    let admitted = launched.expect("`build` was launched").admitted_identities;
    let names: Vec<&str> = admitted.iter().map(|a| a.name.as_str()).collect();
    assert_eq!(names, ["deploy"]);
    let asked: Vec<Value> = stack
        .asked()
        .iter()
        .map(|request| request["identity"]["name"].clone())
        .collect();
    assert_eq!(asked, ["deploy"]);
    let page = stack.page(&run).await;
    assert!(
        page.contains("cloud identity `old-deploy` has settings plugin `old-cloud` does not")
            && page.contains("setting `role` has a pattern core cannot use"),
        "{page}"
    );
    assert!(!page.contains(ESCAPE), "{page}");
    stack.cleanup().await;
}

/// A plugin a newer server stored serves nobody here, and withholds nothing
/// for good: a Step that uses it is not started without its credential, says
/// why on the Run page, and is tried again once the plugin can be read. A
/// Run created meanwhile is refused with the same words. Another plugin's
/// Step gets its credential.
///
/// Kills: one unreadable installation failing every launch of the org; a
/// Step started without the credential it asks for; a page that quotes the
/// stored manifest.
#[tokio::test]
async fn an_unreadable_plugin_holds_back_only_the_steps_it_serves() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let mut newer = manifest();
    newer["a_later_field"] = json!(true);
    newer["minimum_scarab_version"] = json!("999.0.0");
    for (seed, id, name, plugin) in [
        (1, PLUGIN_ID, "deploy", "cloud"),
        (2, OTHER_ID, "new-deploy", "new-cloud"),
    ] {
        stack.install(id, plugin, manifest()).await;
        stack.bind(&passthrough(id, &stack.cloud.url)).await;
        stack
            .define(&identity(seed, name, plugin, settings()))
            .await;
    }
    let waiting = stack.push("new-deploy").await;
    stack.left_by_another_server(OTHER_ID, &newer).await;
    stack.plugin_does(|core| async move {
        let (leaf, expires_at) = core.sign().await;
        let session = core.send(&leaf, &core.declared_body(), &[]).await;
        gives(&session.text().await.unwrap(), expires_at)
    });
    stack.backend.script_outcome(ExecState::Succeeded);

    let served = stack.push("deploy").await;
    stack.launch(&served).await;
    let (_, launched) = stack.launched(&served).await;
    let admitted = launched.expect("`build` was launched").admitted_identities;
    assert_eq!(admitted.len(), 1);

    let why = "plugin `new-cloud` needs Scarab 999.0.0 or later; this server is ";
    stack.launch_again(&waiting).await;
    assert!(stack.launched(&waiting).await.1.is_none());
    let page = stack.page(&waiting).await;
    assert!(page.contains(why), "{page}");
    for text in ["StepWithheld", "a_later_field"] {
        assert!(!page.contains(text), "{page}");
    }
    assert!(stack.trigger("new-deploy").await.is_empty());
    let refusal = stack.refusal().await;
    assert!(refusal.contains(why), "{refusal}");
    assert_eq!(stack.asked().len(), 1, "the unreadable one is not asked");

    stack.left_by_another_server(OTHER_ID, &manifest()).await;
    stack.plugin_does(|_| async { refuses(WORDS) });
    stack.launch_again(&waiting).await;
    assert_eq!(stack.asked()[1]["identity"]["name"], json!("new-deploy"));
    stack.cleanup().await;
}

/// A launch the plugin refuses twice and then serves: the Step runs with the
/// credential. The activity log says once why it waited, and neither that the
/// Step got less than it declares nor what the plugin said.
///
/// Kills: a Step marked as given less after it got its credential; an entry
/// for each try.
#[tokio::test]
async fn a_step_served_at_the_third_try_was_given_everything() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, &stack.cloud.url)).await;
    stack
        .define(&identity(1, "deploy", "cloud", settings()))
        .await;
    let run = stack.push("deploy").await;
    stack.plugin_does(|_| async { refuses(WORDS) });
    for _ in 0..2 {
        stack.launch_again(&run).await;
        assert!(stack.launched(&run).await.1.is_none());
    }
    stack.plugin_does(|core| async move {
        let (leaf, expires_at) = core.sign().await;
        let session = core.send(&leaf, &core.declared_body(), &[]).await;
        gives(&session.text().await.unwrap(), expires_at)
    });
    stack.backend.script_outcome(ExecState::Succeeded);
    stack.launch_again(&run).await;

    assert_eq!(stack.asked().len(), 3);
    let (_, launched) = stack.launched(&run).await;
    let admitted = launched.expect("`build` was launched").admitted_identities;
    assert_eq!(admitted.len(), 1);
    let page = stack.page(&run).await;
    // Once when it began, and once when the Step launched.
    let entries = page.matches("CloudIdentityNotGiven").count();
    assert_eq!(entries, 2, "{page}");
    assert!(!page.contains("held_by"), "nothing holds it now: {page}");
    assert!(
        page.contains("cloud identity `deploy`: plugin `cloud` gave no usable"),
        "{page}"
    );
    for text in ["StepWithheld", WORDS] {
        assert!(!page.contains(text), "{page}");
    }
    stack.cleanup().await;
}

/// Why a Step has no credential, on the Run page: core's own words, once
/// the launch was tried as often as core tries it. What the plugin answered
/// and what its manifest says are text of the plugin's, and the settings are
/// for those who may read the identity; the page is for everyone who can
/// view the Run.
///
/// Kills: a JSON error that quotes the field or value it stopped at; a
/// refusal that quotes the manifest's pattern (c7f250cd0); a dead-lettered
/// Run that does not say why.
#[tokio::test]
async fn the_run_page_says_why_in_cores_words_only() {
    /// Text only the plugin sent.
    const MARK: &str = "BEARER-OF-SOMETHING";
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    let regional = regional_manifest();
    let pattern = regional["extensions"][0]["settings"]["region"]["pattern"].clone();
    let pattern = pattern.as_str().unwrap();
    stack.install(PLUGIN_ID, "cloud", regional.clone()).await;
    stack.bind(&passthrough(PLUGIN_ID, TEMPLATE)).await;
    // A DNS label the manifest's pattern admits and no URL can hold.
    let nowhere = "xn--99999999";
    let unmatched = "Old_Region";
    for (seed, name, region) in [
        (1, "deploy", "eu-west-1"),
        (2, "nowhere", nowhere),
        (3, "unmatched", unmatched),
    ] {
        stack
            .define(&identity(seed, name, "cloud", settings_in(region)))
            .await;
    }

    let unseen = "plugin `cloud` gave no usable credential, and Scarab saw no answer from the \
                  cloud";
    for (case, name, status, answer, why) in [
        (
            "words",
            "deploy",
            StatusCode::BAD_GATEWAY,
            json!({"error": format!("no {MARK}")}),
            unseen,
        ),
        (
            "a value of the wrong type",
            "deploy",
            StatusCode::OK,
            json!({"credential_document": "e30=", "expires_at": MARK}),
            unseen,
        ),
        (
            "an unknown field",
            "deploy",
            StatusCode::OK,
            json!({"credential_document": "e30=", "expires_at": 1, MARK: 1}),
            unseen,
        ),
        (
            "no destination",
            "nowhere",
            StatusCode::OK,
            json!({}),
            "the identity's settings give the exchange no destination",
        ),
    ] {
        stack.plugin_does(move |_| {
            let answer = (status, axum::Json(answer.clone()));
            async move { answer.into_response() }
        });
        let asked = stack.asked().len();
        let run = stack.push(name).await;
        for _ in 0..MAX_DELIVERY_ATTEMPTS {
            stack.launch_again(&run).await;
            let page = stack.page(&run).await;
            if stack.launched(&run).await.0.status == StepStatus::Running {
                assert!(page.contains("\"held_by\":{"), "{case}: {page}");
            }
        }
        // Settings that name no host stay wrong until someone changes them.
        let ended = match case {
            "no destination" => RunStatus::Failed,
            _ => RunStatus::DeadLettered,
        };
        assert_eq!(stack.status(&run).await, Some(ended), "{case}");
        let step = stack.launched(&run).await.0;
        assert_eq!(step.status, StepStatus::Failed, "{case}");
        let page = stack.page(&run).await;
        // On the Step, and in the activity log.
        let why = format!("cloud identity `{name}`: {why}");
        let detail = step.attempts[0].failure_detail.as_deref().unwrap();
        assert!(detail.starts_with(&why), "{case}: {detail}");
        assert!(
            page.contains(&format!("\"failure_detail\":\"{why}")),
            "{case}: {page}"
        );
        for text in [MARK, pattern, nowhere] {
            assert!(!page.contains(text), "{case}: {page}");
        }
        assert_eq!(stack.asked().len() > asked, name == "deploy", "{case}");
    }

    let run = stack.push("unmatched").await;
    stack.backend.script_outcome(ExecState::Succeeded);
    stack.launch_again(&run).await;
    let (_, launched) = stack.launched(&run).await;
    let admitted = launched.expect("`build` was launched").admitted_identities;
    assert!(admitted.is_empty());
    let page = stack.page(&run).await;
    assert!(
        page.contains("cloud identity `unmatched` has settings plugin `cloud` does not accept")
            && page.contains("setting `region`"),
        "{page}"
    );
    for text in [pattern, unmatched] {
        assert!(!page.contains(text), "{page}");
    }
    stack.cleanup().await;
}

/// An identity limited to a library after the Run was created: the
/// Pipeline's own Step launches without it, and neither its plugin nor the
/// cloud hears of the Step.
/// Kills: the limit checked after the exchange.
#[tokio::test]
async fn an_identity_limited_to_a_library_asks_its_plugin_nothing_for_another_step() {
    let cloud = Cloud::new().await;
    let Some(stack) = Stack::new(BTreeMap::new()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, &cloud.url)).await;
    let deploy = identity(1, "deploy", "cloud", settings());
    stack.define(&deploy).await;
    let run = stack.push("deploy").await;
    let limited = CloudIdentity {
        only_library: Some(LibraryLimit {
            source: "github.com/acme/libs//image.yaml".into(),
            repository_id: 100,
        }),
        ..deploy.clone()
    };
    assert!(stack
        .pg
        .update_cloud_identity(&limited, &deploy)
        .await
        .unwrap());
    stack.launch(&run).await;
    let (_, launched) = stack.launched(&run).await;
    let spec = launched.expect("`build` launches without it");
    assert!(spec.admitted_identities.is_empty());
    assert!(stack.asked().is_empty());
    assert!(cloud.seen().is_empty());
    assert!(stack.page(&run).await.contains("other_library"));
}
