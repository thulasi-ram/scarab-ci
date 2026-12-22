//! Which host an org admin lets a plugin's step credential exchange go to
//! (ADR-0090, git-bug b4f62b0): the bindings a manifest's host template
//! admits, and what an upgrade to another host asks for before it works
//! again.
//!
//! Real Postgres (skipped without `SCARAB_TEST_DATABASE_URL`). The forge the
//! manifests are read from is a map.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_identity::{Role, Scope};
use scarab_plugin::PluginStore;
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::test_support::{manifest_sha256, StaticFetcher};
use scarab_webauthn::soft::SoftPasskey;

use super::broker_proxy::{admin, harness_with as plugin_harness_with};
use crate::secrets::exchange_stack::{
    identity, manifest, passthrough, regional_manifest, settings_in, Stack, PLUGIN_ID,
};
use crate::step_up_harness::{assert_step_up, harness_with, is_step_up, owner, passkey};
use crate::step_up_harness::{Harness, Sess};

const TEMPLATE: &str = "https://sessions.{region}.vendor.example";
const MOVED: &str = "https://sessions.{region}.elsewhere.example";

/// The file `<name>/manifest.json` of the repository the tests read.
fn source(name: &str) -> String {
    let commit = "1".repeat(40);
    format!("github.com/acme/plugins//{name}/manifest.json@{commit}")
}

/// Kills: a template the manifest does not declare, bound as typed or as the
/// URL parser reads it; a destination over plain http; a binding stored
/// although it was refused.
#[tokio::test]
async fn a_connection_is_bound_to_a_fixed_host_or_the_template_as_declared() {
    let files = [("plain", manifest()), ("regional", regional_manifest())];
    let fetcher = Arc::new(StaticFetcher::new());
    for (name, manifest) in &files {
        fetcher.serve(&source(name), &manifest.to_string());
    }
    let Some(h) = plugin_harness_with(|st| st.with_library_fetcher(fetcher)).await else {
        return;
    };
    let mut ids = Vec::new();
    for (name, manifest) in &files {
        let install = json!({
            "name": name,
            "image": format!("ghcr.io/acme/cloud-sessions@sha256:{}", "a".repeat(64)),
            "source": source(name),
            "manifest_sha256": manifest_sha256(&manifest.to_string()),
        });
        let (st, b) = admin(&h.public, "POST", "/v1/orgs/acme/plugins", Some(install)).await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        let b: Value = serde_json::from_str(&b).unwrap();
        ids.push(b["id"].as_str().unwrap().to_string());
    }
    let (plain, regional) = (ids[0].as_str(), ids[1].as_str());

    let undeclared = "is not the host the plugin's manifest declares";
    let refused = StatusCode::BAD_REQUEST;
    let stored = StatusCode::OK;
    for (name, id, base_url, status, says) in [
        ("regional", regional, MOVED, refused, undeclared),
        (
            "regional",
            regional,
            "https://sessions.%7Bregion%7D.vendor.example",
            refused,
            "base_url",
        ),
        (
            "regional",
            regional,
            "https://sessions.{region}.vendor.example/sessions",
            refused,
            undeclared,
        ),
        (
            "regional",
            regional,
            "http://sessions.{region}.vendor.example",
            refused,
            undeclared,
        ),
        (
            "regional",
            regional,
            "http://sessions.vendor.example",
            refused,
            "must be https",
        ),
        ("plain", plain, TEMPLATE, refused, "declares no host"),
        ("regional", regional, TEMPLATE, stored, TEMPLATE),
        (
            "regional",
            regional,
            "https://proxy.example:8443",
            stored,
            "https://proxy.example:8443",
        ),
        (
            "regional",
            regional,
            "https://sessions.{region}.vendor.example/",
            stored,
            TEMPLATE,
        ),
        (
            "plain",
            plain,
            "https://sessions.vendor.example",
            stored,
            "https://sessions.vendor.example",
        ),
    ] {
        let uri = format!("/v1/orgs/acme/plugins/{name}/connections/sessions");
        let body = json!({ "base_url": base_url });
        let (st, b) = admin(&h.public, "PUT", &uri, Some(body)).await;
        assert_eq!(st, status, "{base_url} on {name}: {b}");
        // The refused rows come first, so nothing is bound before them.
        let bound = h.pg.connection(id, "sessions", "default").await.unwrap();
        let bound = bound.map(|c| c.base_url);
        if status == stored {
            assert_eq!(bound.as_deref(), Some(says), "{base_url} on {name}");
        } else {
            assert!(b.contains(says), "{base_url} on {name}: {b}");
            assert_eq!(bound, None, "{base_url} on {name}");
        }
    }
    h.finish().await;
}

/// The admin's session, and the passkey that confirms what asks for one.
struct Admin {
    h: Harness,
    s: Sess,
    soft: SoftPasskey,
}

impl Admin {
    async fn send(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        self.h.cookie(method, uri, body, &self.s).await
    }

    /// [`Self::send`], confirmed with the passkey if the server asks.
    async fn confirmed(&mut self, method: &str, uri: &str, body: Value) -> (StatusCode, Value) {
        let (st, b) = self.send(method, uri, Some(body.clone())).await;
        if !is_step_up(st, &b) {
            return (st, b);
        }
        let (st, conf) = self
            .h
            .answer(&self.s, &mut self.soft, &b["challenge"])
            .await;
        assert_eq!(st, StatusCode::OK, "{conf}");
        self.send(method, uri, Some(body)).await
    }

    /// What the identity form shows of the one plugin's state.
    async fn plugin_state(&self) -> Value {
        let uri = "/v1/orgs/acme/cloud-identities/plugins";
        let (st, b) = self.send("GET", uri, None).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        b[0]["state"].clone()
    }
}

/// An upgrade whose manifest names another host. The review shows the line
/// and the upgrade asks for a passkey; until an admin binds the connection
/// again the plugin serves nothing, and a Run whose Step needs it is refused
/// with that reason. The template bound before is refused now.
///
/// Kills: an upgrade that sends credentials' requests to a host nobody
/// approved; one that keeps using the old host with nothing said.
#[tokio::test]
async fn an_upgrade_to_another_host_works_only_once_it_is_bound() {
    let Some(stack) = Stack::new(Default::default()).await else {
        return;
    };
    stack.install(PLUGIN_ID, "cloud", regional_manifest()).await;
    stack.bind(&passthrough(PLUGIN_ID, TEMPLATE)).await;
    let deploy = identity(1, "deploy", "cloud", settings_in("eu-west-1"));
    stack.define(&deploy).await;

    let mut moved = regional_manifest();
    let host = MOVED.strip_prefix("https://").unwrap();
    moved["extensions"][0]["exchange"]["host"] = json!(host);
    let fetcher = Arc::new(StaticFetcher::new());
    fetcher.serve(&source("moved"), &moved.to_string());
    let policy = PluginPolicy {
        enabled: true,
        namespace: "scarab-plugins".into(),
        dev_allow_tag: false,
        trusted_publishers: Vec::new(),
    };
    let pg = stack.pg.clone();
    let h = harness_with(|st| {
        st.with_plugins(pg.clone(), policy)
            .with_cloud_identities(pg)
            .with_library_fetcher(fetcher)
    });
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let mut amy = Admin { h, s, soft };
    assert_eq!(amy.plugin_state().await, "serving");

    let plugin = "/v1/orgs/acme/plugins/cloud";
    let (st, review) = amy
        .send(
            "POST",
            &format!("{plugin}/upgrade-fetch"),
            Some(json!({ "source": source("moved") })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{review}");
    assert_eq!(review["needs_step_up"], true, "{review}");
    let line = format!(
        "adds to its step credential registration: exchange host = {MOVED}, {{region}} = setting \
         region (one DNS label)"
    );
    let reasons = review["step_up_reasons"].as_array().unwrap();
    assert!(reasons.contains(&json!(line)), "{review}");

    let to_moved = json!({
        "image": review["current_image"],
        "source": review["source"],
        "manifest_sha256": review["manifest_sha256"],
        "expected_current_sha256": review["current_manifest_sha256"],
    });
    let upgrade = format!("{plugin}/upgrade");
    let (st, b) = amy.send("POST", &upgrade, Some(to_moved.clone())).await;
    assert_step_up(st, &b, "action");
    let (st, b) = amy.confirmed("POST", &upgrade, to_moved).await;
    assert_eq!(st, StatusCode::OK, "{b}");

    assert_eq!(amy.plugin_state().await, "connection_host_changed");
    assert!(stack.trigger("deploy").await.is_empty());
    let why = stack.refusal().await;
    assert!(
        why.contains("`deploy`") && why.contains("changed since it was bound"),
        "{why}"
    );

    let connection = format!("{plugin}/connections/sessions");
    let old = json!({ "base_url": TEMPLATE });
    let (st, b) = amy.confirmed("PUT", &connection, old).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert_eq!(amy.plugin_state().await, "connection_host_changed");
    let new = json!({ "base_url": MOVED });
    let (st, b) = amy.confirmed("PUT", &connection, new).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(amy.plugin_state().await, "serving");
    assert_eq!(stack.trigger("deploy").await.len(), 1);
    stack.cleanup().await;
}
