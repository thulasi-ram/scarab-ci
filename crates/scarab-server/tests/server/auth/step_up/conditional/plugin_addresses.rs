//! The readable address of a Plugin endpoint (ADR-0102): pointing one at an
//! endpoint, moving it and no longer using it each ask for a passkey of their
//! own, which an open window does not stand for, and each change is in the
//! org's security log with its confirmation.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_db_postgres::PostgresDb;
use scarab_identity::{Role, Scope};
use scarab_plugin::PluginStore;

use crate::common::migrated_db;
use crate::step_up_harness::*;

use super::plugins::plugin_installation;
use super::{assert_ok, signed_in_admin};

const ADDRESS: &str = "/v1/orgs/acme/plugin-addresses/tools";

/// The Plugin of [`plugin_installation`] with one endpoint `mcp`.
fn with_endpoint(id: &str, name: &str) -> scarab_plugin::PluginInstallation {
    let mut i = plugin_installation();
    i.id = id.into();
    i.name = name.into();
    i.manifest.extensions = serde_json::from_value(json!([{
        "point": "endpoint",
        "path": "mcp",
        "operations": { "list": { "match": { "method": "POST", "json": { "/method": "list" } }, "may": [] } }
    }]))
    .unwrap();
    i
}

#[tokio::test]
async fn every_change_of_an_address_asks_for_a_passkey_of_its_own_and_is_recorded() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    for (id, name) in [("0000000001", "mcp"), ("0000000002", "mcp-2")] {
        pg.install(&with_endpoint(id, name)).await.unwrap();
    }
    let stores = pg.clone();
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        st.with_plugins(
            stores.clone(),
            scarab_server::plugin::policy::PluginPolicy {
                enabled: true,
                namespace: "scarab-plugins".into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_oauth_server(stores.clone(), vec![9u8; 32])
        .with_plugin_endpoint_addresses(stores)
    });
    let (s, mut soft) = signed_in_admin(&h).await;
    let stored = || async {
        sqlx::query_as::<_, (String, i64, bool)>(
            "SELECT installation_id, version, stopped_at IS NOT NULL FROM plugin_endpoint_addresses",
        )
        .fetch_optional(&tdb.pool)
        .await
        .unwrap()
    };
    let to = |id: &str, version: i64| json!({ "installation_id": id, "endpoint_path": "mcp", "version": version });
    let stop = format!("{ADDRESS}/stop");
    let changes: [(&str, &str, Value, &str, Vec<&str>); 3] = [
        (
            "PUT",
            ADDRESS,
            to("0000000001", 0),
            "plugin.address.set",
            vec!["plugin = mcp (0000000001), endpoint mcp"],
        ),
        (
            "PUT",
            ADDRESS,
            to("0000000002", 1),
            "plugin.address.set",
            vec![
                "plugin = mcp-2 (0000000002), endpoint mcp",
                "was plugin = mcp (0000000001), endpoint mcp",
            ],
        ),
        (
            "POST",
            &stop,
            json!({ "version": 2 }),
            "plugin.address.stop",
            vec!["plugin = mcp-2"],
        ),
    ];
    for (n, (method, uri, body, op, says)) in changes.into_iter().enumerate() {
        let before = stored().await;
        h.open_window(&s, &mut soft).await;
        let (st, b) = h.cookie(method, uri, Some(body.clone()), &s).await;
        assert_step_up(st, &b, "action");
        assert_eq!(b["op"], op, "{b}");
        let shown = b["summary"]["changes"].as_array().unwrap();
        for line in says {
            assert!(shown.contains(&json!(line)), "{line} in {b}");
        }
        assert_eq!(stored().await, before, "a refused change stores nothing");
        let (st, conf) = h.answer(&s, &mut soft, &b["challenge"]).await;
        assert_eq!(st, StatusCode::OK, "{conf}");
        let (st, b) = h.cookie(method, uri, Some(body), &s).await;
        assert_ok(st, &b);
        assert_eq!(stored().await.unwrap().1, n as i64 + 1);
    }
    assert_eq!(stored().await, Some(("0000000002".into(), 3, true)));

    let set = h.events("plugin_address.set").await;
    let stopped = h.events("plugin_address.stopped").await;
    assert_eq!((set.len(), stopped.len()), (2, 1));
    for e in set.iter().chain(&stopped) {
        assert_eq!(e.org.as_deref(), Some("acme"));
        assert!(e
            .target
            .as_deref()
            .unwrap()
            .ends_with("/v1/plugins/acme/tools"));
        assert!(e.confirmation_id.is_some(), "{e:?}");
        assert_eq!(e.detail["grants_revoked"], 0, "{e:?}");
    }
    assert_eq!(set[1].detail["installation"], "mcp-2");
    assert_eq!(set[1].detail["was"]["installation"], "mcp");

    // One who may not change it is refused for the role, not asked.
    h.grant("mia", Scope::Org("acme".into()), Role::Member)
        .await;
    let mia = h.browser_session(scoped("mia")).await;
    let body = to("0000000001", 3);
    let (st, b) = h.cookie("PUT", ADDRESS, Some(body), &mia).await;
    assert_eq!(
        (st, b),
        (
            StatusCode::FORBIDDEN,
            Value::String("insufficient role".into())
        )
    );
    tdb.cleanup().await;
}
