//! Plugins from other publishers: a third-party plugin installs through the
//! same path, gets only what an admin approved, and an endpoint plugin needs
//! a listed publisher.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_db_postgres::PostgresDb;
use scarab_plugin::PluginStore;
use scarab_server::plugin::policy::PluginPolicy;
use scarab_server::test_support::{
    argocd_fetcher, manifest_sha256, StaticFetcher, ARGOCD_MANIFEST, ARGOCD_MANIFEST_SOURCE,
};
use scarab_server::{broker, router};

use crate::plugin::install::upgrade::{argocd_manifest_with, upgrade, upgrade_fetch};
use crate::plugin::install::{
    apps_with, argocd, call, fetch, image, install, installed, migrated, policy, state_with,
    whoami, with, Apps,
};

/// A plugin nobody at Scarab wrote, from someone else's repository.
pub(super) const SLACK_SOURCE: &str =
    "github.com/someone-else/scarab-slack//manifest.yaml@5ac4000000000000000000000000000000000001";

pub(super) const SLACK_MANIFEST: &str = "\
plugin: slack-notify
capabilities: [use_connection]
connections:
  - name: slack
    auth_schemes: [bearer]
    read_rules:
      - { method: GET, path: /api/conversations.info, query: [channel] }
config_keys: [SLACK_CHANNEL]
";

pub(super) fn slack_image() -> String {
    format!("ghcr.io/someone-else/slack@sha256:{}", "b".repeat(64))
}

/// Fetch `source` for review in `org`, then install it as `name` from
/// `image` with the hash the fetch returned: (the fetch, the installation).
pub(super) async fn fetch_and_install(
    app: &axum::Router,
    org: &str,
    name: &str,
    source: &str,
    image: &str,
    config: Value,
) -> (Value, Value) {
    let (status, fetched) = fetch(app, org, source).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    let (status, installation) = call(
        app,
        "POST",
        &format!("/v1/orgs/{org}/plugins"),
        None,
        Some(json!({
            "name": name,
            "image": image,
            "source": source,
            "manifest_sha256": fetched["manifest_sha256"],
            "config": config,
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{installation}");
    (fetched, installation)
}

/// A plugin from another publisher, under an image of another repository,
/// installs through the same fetch and install as the Argo CD plugin. The
/// installation records the manifest the file holds, its hash and the
/// image, and the broker and the connections view treat it as they treat
/// Argo CD's.
#[tokio::test]
async fn a_third_party_plugin_installs_through_the_same_path_as_argocd() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(argocd_fetcher());
    fetcher.serve(SLACK_SOURCE, SLACK_MANIFEST);
    let apps = apps_with(pg.clone(), fetcher);

    let (fetched, slack) = fetch_and_install(
        &apps.public,
        "acme",
        "slack",
        SLACK_SOURCE,
        &slack_image(),
        json!({ "SLACK_CHANNEL": "deploys" }),
    )
    .await;
    assert_eq!(fetched["source"], json!(SLACK_SOURCE));
    assert_eq!(fetched["content"], json!(SLACK_MANIFEST));
    assert_eq!(fetched["manifest"]["plugin"], json!("slack-notify"));
    assert_eq!(
        fetched["manifest"]["capabilities"],
        json!(["use_connection"])
    );
    assert_eq!(fetched["installed"], json!([]));
    let sha = fetched["manifest_sha256"].as_str().unwrap();

    assert_eq!(slack["plugin"], json!("slack-notify"));
    assert_eq!(slack["principal"], json!("plugin:slack"));
    assert_eq!(slack["image"], json!(slack_image()));
    assert_eq!(slack["manifest_sha256"], json!(sha));
    assert_eq!(slack["manifest"], fetched["manifest"]);
    assert_eq!(slack["config"], json!({ "SLACK_CHANNEL": "deploys" }));

    let row = pg.installation("acme", "slack").await.unwrap().unwrap();
    let file: scarab_plugin::PluginManifest = scarab_yaml::from_str(SLACK_MANIFEST).unwrap();
    assert_eq!(row.manifest, file);
    assert_eq!(row.manifest_sha256, sha);
    assert_eq!(row.image, slack_image());
    assert_eq!(row.plugin, "slack-notify");

    let argocd_token = install(&apps.public, "acme", "argocd").await;
    let slack_token = format!("tok-{}", slack["id"].as_str().unwrap());
    for (name, plugin, token, slot) in [
        ("slack", "slack-notify", slack_token, "slack"),
        ("argocd", "argocd", argocd_token, "argocd"),
    ] {
        let (status, me) = whoami(&apps, Some(&token)).await;
        assert_eq!(status, StatusCode::OK, "{name}: {me}");
        assert_eq!(me["name"], json!(name));
        assert_eq!(me["plugin"], json!(plugin));
        let (status, slots) = call(
            &apps.public,
            "GET",
            &format!("/v1/orgs/acme/plugins/{name}/connections"),
            None,
            None,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name}: {slots}");
        let slots = slots.as_array().unwrap();
        assert_eq!(slots.len(), 1, "{name}: {slots:?}");
        assert_eq!(slots[0]["slot"], json!(slot));
        assert_eq!(slots[0]["configured"], json!(false));
    }
    tdb.cleanup().await;
}

/// The Argo CD plugin gets what an admin approved and nothing else: its
/// installation's manifest is the fetched file's, the install read the
/// source again, and with no source the server can read there is no
/// install at all.
#[tokio::test]
async fn the_argocd_plugin_gets_nothing_an_admin_did_not_approve() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(argocd_fetcher());
    let apps = apps_with(pg.clone(), fetcher.clone());

    let (fetched, installation) = fetch_and_install(
        &apps.public,
        "acme",
        "argocd",
        ARGOCD_MANIFEST_SOURCE,
        &image(),
        json!({}),
    )
    .await;
    assert_eq!(fetched["content"], json!(ARGOCD_MANIFEST));
    assert_eq!(installation["manifest"], fetched["manifest"]);
    assert_eq!(installation["manifest_sha256"], fetched["manifest_sha256"]);
    let row = pg.installation("acme", "argocd").await.unwrap().unwrap();
    let file: scarab_plugin::PluginManifest = serde_json::from_str(ARGOCD_MANIFEST).unwrap();
    assert_eq!(row.manifest, file);
    assert_eq!(row.manifest_sha256, manifest_sha256(ARGOCD_MANIFEST));
    // Read once to review and once again at install.
    let asked = fetcher.asked();
    assert_eq!(asked.len(), 2, "{asked:?}");
    assert_eq!(asked[0], asked[1]);

    // A commit the forge does not serve: 400. A host Scarab does not read
    // from anonymously: 403. Neither installs.
    for (source, want) in [
        (
            format!(
                "github.com/thulasi-ram/scarab-ci//crates/scarab-plugin-argocd/manifest.json@{}",
                "e".repeat(40)
            ),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!(
                "forge.example.com/acme/plugins//argocd.json@{}",
                "e".repeat(40)
            ),
            StatusCode::FORBIDDEN,
        ),
    ] {
        let (status, body) = fetch(&apps.public, "acme", &source).await;
        assert_eq!(status, want, "fetch {source}: {body}");
        let (status, body) = call(
            &apps.public,
            "POST",
            "/v1/orgs/acme/plugins",
            None,
            Some(with(argocd("argocd-2"), "source", json!(source))),
        )
        .await;
        assert_eq!(status, want, "install {source}: {body}");
    }
    assert_eq!(
        installed(&apps.public, "acme").await,
        vec!["argocd".to_string()]
    );
    tdb.cleanup().await;
}

/// A fetch lists the org's existing installations of the plugin it read,
/// each with its image and the manifest hash it was approved with; not
/// another plugin's, nor another org's.
#[tokio::test]
async fn a_fetch_lists_the_org_s_installations_of_the_same_plugin() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(argocd_fetcher());
    fetcher.serve(SLACK_SOURCE, SLACK_MANIFEST);
    let apps = apps_with(pg, fetcher);
    let (status, fetched) = fetch(&apps.public, "acme", ARGOCD_MANIFEST_SOURCE).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["installed"], json!([]));

    install(&apps.public, "acme", "argocd-stage").await;
    install(&apps.public, "acme", "argocd-prod").await;
    install(&apps.public, "globex", "argocd-prod").await;
    fetch_and_install(
        &apps.public,
        "acme",
        "slack",
        SLACK_SOURCE,
        &slack_image(),
        json!({}),
    )
    .await;

    let (status, fetched) = fetch(&apps.public, "acme", ARGOCD_MANIFEST_SOURCE).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    let mut entries = fetched["installed"].as_array().unwrap().clone();
    entries.sort_by_key(|e| e["name"].as_str().unwrap().to_string());
    let sha = manifest_sha256(ARGOCD_MANIFEST);
    assert_eq!(
        entries,
        vec![
            json!({ "name": "argocd-prod", "image": image(), "manifest_sha256": sha }),
            json!({ "name": "argocd-stage", "image": image(), "manifest_sha256": sha }),
        ]
    );
    tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// `trusted_service`: endpoint plugins and the operator's allowlist
// (ADR-0086 §4, §8)
// ---------------------------------------------------------------------------

/// [`apps_with`], the operator listing `publishers` in
/// `plugins.trustedPublishers`.
fn apps_trusting(pg: Arc<PostgresDb>, fetcher: Arc<StaticFetcher>, publishers: &[&str]) -> Apps {
    let mut st = state_with(pg, true, fetcher);
    st.plugin_policy = Arc::new(PluginPolicy {
        trusted_publishers: publishers.iter().map(|p| p.to_string()).collect(),
        ..policy(true)
    });
    Apps {
        public: router(st.clone()),
        broker: broker::router(st),
    }
}

const MCP_PUBLISHER: &str = "ghcr.io/someone-else/mcp";

fn mcp_image() -> String {
    format!("{MCP_PUBLISHER}@sha256:{}", "d".repeat(64))
}

/// The Slack plugin's manifest with one endpoint `mcp` whose `read_run`
/// may use `may`.
fn slack_with_endpoint(may: &[&str]) -> String {
    json!({
        "plugin": "slack-notify",
        "capabilities": ["use_connection"],
        "connections": [{
            "name": "slack",
            "auth_schemes": ["bearer"],
            "read_rules": [{ "method": "GET", "path": "/api/conversations.info", "query": ["channel"] }]
        }],
        "config_keys": ["SLACK_CHANNEL"],
        "extensions": [{
            "point": "endpoint",
            "path": "mcp",
            "operations": {
                "read_run": {
                    "match": { "method": "POST", "json": { "/params/name": "read_run" } },
                    "may": may
                }
            }
        }]
    })
    .to_string()
}

/// `POST /v1/orgs/acme/plugins` of `source`'s manifest as `name`.
async fn install_source(
    app: &axum::Router,
    name: &str,
    source: &str,
    manifest: &str,
    image: &str,
) -> (StatusCode, Value) {
    call(
        app,
        "POST",
        "/v1/orgs/acme/plugins",
        None,
        Some(json!({
            "name": name,
            "image": image,
            "source": source,
            "manifest_sha256": manifest_sha256(manifest),
        })),
    )
    .await
}

/// A plugin that registers an endpoint runs as `trusted_service`: it
/// installs only from an image repository the operator lists whole (none by
/// default, a namespace or another repository is not enough), and its
/// endpoint's `may` names only operations a plugin may use for its caller,
/// refused at fetch and at install. An endpoint never comes with
/// `resolve_gates`.
#[tokio::test]
async fn an_endpoint_plugin_installs_only_from_a_listed_publisher_and_only_delegable_operations() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(StaticFetcher::new());
    let source = format!(
        "github.com/someone-else/scarab-mcp//manifest.json@{}",
        "1".repeat(40)
    );
    let manifest = slack_with_endpoint(&["run.read", "run.cancel"]);
    fetcher.serve(&source, &manifest);

    for publishers in [
        vec![],
        vec!["ghcr.io/someone-else/other"],
        vec!["ghcr.io/someone-else"],
    ] {
        let apps = apps_trusting(pg.clone(), fetcher.clone(), &publishers);
        let (status, fetched) = fetch(&apps.public, "acme", &source).await;
        assert_eq!(status, StatusCode::OK, "{fetched}");
        assert_eq!(fetched["manifest"]["trust_tier"], json!("trusted_service"));
        let (status, body) =
            install_source(&apps.public, "mcp", &source, &manifest, &mcp_image()).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{publishers:?}: {body}");
        assert!(body.to_string().contains(MCP_PUBLISHER), "{body}");
        assert_eq!(installed(&apps.public, "acme").await, Vec::<String>::new());
    }

    let apps = apps_trusting(pg.clone(), fetcher.clone(), &[MCP_PUBLISHER]);
    let (status, body) =
        install_source(&apps.public, "mcp", &source, &manifest, &mcp_image()).await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["manifest"]["trust_tier"], json!("trusted_service"));

    for (n, op) in [
        "gate.approve",
        "step.debug_pod",
        "token.mint_own",
        "policy.create",
        "plugin.kill",
        "run.create",
        "account.read",
        "settings.read",
        "no.such",
    ]
    .into_iter()
    .enumerate()
    {
        let source = format!(
            "github.com/someone-else/scarab-mcp//manifest.json@{}",
            format!("{:x}", n + 2).repeat(40)
        );
        let manifest = slack_with_endpoint(&["run.read", op]);
        fetcher.serve(&source, &manifest);
        let (status, body) = fetch(&apps.public, "acme", &source).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{op}: {body}");
        assert!(body.to_string().contains(op), "{op}: {body}");
        let (status, body) =
            install_source(&apps.public, "bad", &source, &manifest, &mcp_image()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{op}: {body}");
    }

    let gates_and_endpoint = argocd_manifest_with(|m| {
        let endpoint: Value = serde_json::from_str(&slack_with_endpoint(&["run.read"])).unwrap();
        m["extensions"] = endpoint["extensions"].clone();
    });
    let source = format!(
        "github.com/someone-else/scarab-mcp//gates.json@{}",
        "f".repeat(40)
    );
    fetcher.serve(&source, &gates_and_endpoint);
    let (status, body) = fetch(&apps.public, "acme", &source).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert!(body.to_string().contains("resolve_gates"), "{body}");

    assert_eq!(
        installed(&apps.public, "acme").await,
        vec!["mcp".to_string()]
    );
    tdb.cleanup().await;
}

/// An upgrade that adds an endpoint widens the plugin: it is refused, at
/// fetch and at upgrade, unless the operator lists the image's repository,
/// and once listed it names the endpoint operation it adds and needs a
/// step-up. Enabling a killed `trusted_service` plugin is refused while its
/// publisher is not listed.
#[tokio::test]
async fn an_upgrade_or_enable_of_an_endpoint_plugin_needs_its_publisher_listed() {
    let Some((tdb, pg)) = migrated().await else {
        return;
    };
    let fetcher = Arc::new(argocd_fetcher());
    fetcher.serve(SLACK_SOURCE, SLACK_MANIFEST);
    let with_endpoint = format!(
        "github.com/someone-else/scarab-slack//manifest.yaml@{}",
        "e".repeat(40)
    );
    fetcher.serve(&with_endpoint, &slack_with_endpoint(&["run.read"]));
    let unlisted = apps_trusting(pg.clone(), fetcher.clone(), &[]);
    let listed = apps_trusting(pg.clone(), fetcher.clone(), &["ghcr.io/someone-else/slack"]);
    fetch_and_install(
        &unlisted.public,
        "acme",
        "slack",
        SLACK_SOURCE,
        &slack_image(),
        json!({ "SLACK_CHANNEL": "deploys" }),
    )
    .await;

    let (status, body) = upgrade_fetch(
        &unlisted.public,
        "slack",
        json!({ "commit": "e".repeat(40) }),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");

    let (status, fetched) =
        upgrade_fetch(&listed.public, "slack", json!({ "commit": "e".repeat(40) })).await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(
        fetched["diff"]["endpoint_operations"]["added"],
        json!(["mcp/read_run"])
    );
    assert_eq!(fetched["needs_step_up"], json!(true));
    assert!(
        fetched["step_up_reasons"]
            .as_array()
            .unwrap()
            .contains(&json!(
                "adds endpoint operation `mcp/read_run`, which may: run.read"
            )),
        "{fetched}"
    );
    let body = json!({
        "image": slack_image(),
        "source": fetched["source"],
        "manifest_sha256": fetched["manifest_sha256"],
        "expected_current_sha256": fetched["current_manifest_sha256"],
    });
    let (status, refused) = upgrade(&unlisted.public, "slack", body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{refused}");
    let (status, upgraded) = upgrade(&listed.public, "slack", body).await;
    assert_eq!(status, StatusCode::OK, "{upgraded}");
    assert_eq!(upgraded["manifest"]["trust_tier"], json!("trusted_service"));

    let (status, killed) = call(
        &listed.public,
        "POST",
        "/v1/orgs/acme/plugins/slack/kill",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{killed}");
    let (status, body) = call(
        &unlisted.public,
        "POST",
        "/v1/orgs/acme/plugins/slack/enable",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    let (status, body) = call(
        &listed.public,
        "POST",
        "/v1/orgs/acme/plugins/slack/enable",
        None,
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    tdb.cleanup().await;
}
