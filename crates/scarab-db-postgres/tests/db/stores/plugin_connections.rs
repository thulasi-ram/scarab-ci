//! PluginConnections and the broker journal (ADR-0072 §5, migration 0056)
//! against *real* Postgres.
//!
//! What only Postgres can show: a re-bind replaces the slot's binding whole
//! and hands back the previous credential key (whose secret the server then
//! deletes); a bind to an installation that is gone stores nothing; an
//! uninstall takes the bindings with it and returns their keys; a scheme
//! other than `bearer` cannot reach a row; the journal keeps entries in
//! order, outlives an uninstall, and is pruned by age. Every test gets its
//! own database (`fresh_db`). Skips cleanly when `SCARAB_TEST_DATABASE_URL`
//! is unset.

use std::collections::BTreeMap;

use crate::common::fresh_db;
use scarab_db_postgres::PostgresDb;
use scarab_plugin::{
    BrokerJournalEntry, BrokerJournalFilter, BrokerJournalPhase, ConnectionSlot, InstallationState,
    PluginCapability, PluginConnection, PluginConnectionAuthScheme, PluginInstallation,
    PluginManifest, PluginStore, PluginStoreError, RequestRule, RuntimeStatus, DEFAULT_CONNECTION,
};

async fn migrated() -> Option<(crate::common::TestDb, PostgresDb)> {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    Some((tdb, db))
}

fn installation(org: &str, name: &str, id: &str) -> PluginInstallation {
    PluginInstallation {
        id: id.into(),
        org: org.into(),
        name: name.into(),
        plugin: "argocd".into(),
        image: format!("ghcr.io/acme/argocd@sha256:{}", "a".repeat(64)),
        manifest: PluginManifest {
            plugin: "argocd".into(),
            image: None,
            capabilities: vec![PluginCapability::UseConnection],
            connections: vec![ConnectionSlot {
                name: "argocd".into(),
                auth_schemes: vec!["bearer".into()],
                read_rules: vec![RequestRule {
                    method: "GET".into(),
                    path: "/api/v1/applications".into(),
                    query: vec!["projects".into()],
                }],
                multiple: false,
            }],
            config_keys: vec![],
            gates: Default::default(),
            extensions: Vec::new(),
            ui: Vec::new(),
            links: Default::default(),
        },
        manifest_sha256: "0".repeat(64),
        source: None,
        source_connection: None,
        config: BTreeMap::new(),
        state: InstallationState::Enabled,
        state_version: 0,
        runtime_status: RuntimeStatus::Pending,
        runtime_message: String::new(),
        probe_passed_at: None,
        approved_by: "amy".into(),
        approved_at: 1_000,
        killed_by: None,
        killed_at: None,
        storage: None,
    }
}

fn binding(installation_id: &str, base_url: &str, credential_ref: &str) -> PluginConnection {
    PluginConnection {
        installation_id: installation_id.into(),
        slot: "argocd".into(),
        name: DEFAULT_CONNECTION.into(),
        base_url: base_url.into(),
        auth_scheme: PluginConnectionAuthScheme::Bearer,
        credential_ref: credential_ref.into(),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 2_000,
    }
}

fn entry(installation_id: &str, path: &str, started_at: i64) -> BrokerJournalEntry {
    BrokerJournalEntry {
        request_id: format!("req-{started_at}"),
        phase: BrokerJournalPhase::End,
        installation_id: installation_id.into(),
        slot: "argocd".into(),
        connection: Some(DEFAULT_CONNECTION.into()),
        method: "GET".into(),
        path: path.into(),
        upstream_path: Some(path.into()),
        query: Some("projects=prod".into()),
        rule: Some("GET /api/v1/applications".into()),
        status: Some(200),
        bytes: Some(42),
        started_at,
        duration_ms: Some(7),
        denied_reason: None,
    }
}

/// The installation's newest `limit` journal entries, newest first.
async fn journal(db: &PostgresDb, installation_id: &str, limit: usize) -> Vec<BrokerJournalEntry> {
    db.broker_journal(installation_id, &BrokerJournalFilter::newest(limit))
        .await
        .unwrap()
        .into_iter()
        .map(|r| r.entry)
        .collect()
}

#[tokio::test]
async fn a_re_bind_replaces_the_binding_whole_and_returns_the_old_key() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    assert_eq!(db.connection("0000000001", "argocd", DEFAULT_CONNECTION).await.unwrap(), None);

    let first = binding("0000000001", "https://argo.acme.test", "pc-one");
    assert_eq!(db.put_connection(&first).await.unwrap(), None);
    assert_eq!(
        db.connection("0000000001", "argocd", DEFAULT_CONNECTION).await.unwrap(),
        Some(first.clone())
    );

    // A new destination comes with a new credential key: the old key is
    // handed back so its secret can be deleted, and nothing of the first
    // binding survives on the row.
    let second = PluginConnection {
        ca_pem: Some("-----BEGIN CERTIFICATE-----\n…\n-----END CERTIFICATE-----\n".into()),
        updated_by: "bob".into(),
        updated_at: 3_000,
        ..binding("0000000001", "https://argo.internal.test/argo", "pc-two")
    };
    assert_eq!(
        db.put_connection(&second).await.unwrap(),
        Some("pc-one".into())
    );
    assert_eq!(db.connections("0000000001").await.unwrap(), vec![second]);
    tdb.cleanup().await;
}

#[tokio::test]
async fn a_bind_to_a_gone_installation_stores_nothing() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    assert_eq!(
        db.put_connection(&binding("0000000009", "https://argo.test", "pc-x"))
            .await,
        Err(PluginStoreError::NotFound)
    );
    assert!(db.connections("0000000009").await.unwrap().is_empty());
    // And a malformed binding never reaches the table.
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    assert!(matches!(
        db.put_connection(&binding("0000000001", "ftp://argo.test", "pc-x"))
            .await,
        Err(PluginStoreError::Invalid(_))
    ));
    tdb.cleanup().await;
}

/// A bind reads the slot from the manifest the installation has under its
/// lock, as a link bind does: a slot an upgrade dropped after the handler
/// read the manifest stores nothing (flow audit C20). The handler's own
/// check ran against the manifest before; here the row says otherwise.
#[tokio::test]
async fn a_bind_to_a_slot_the_manifest_no_longer_declares_stores_nothing() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    let mut other = binding("0000000001", "https://argo.test", "pc-x");
    other.slot = "github".into();
    assert_eq!(
        db.put_connection(&other).await,
        Err(PluginStoreError::NotFound)
    );
    // An upgrade that dropped `argocd` landed between the handler's read
    // and the bind.
    sqlx::query(
        "UPDATE plugin_installations
            SET manifest = jsonb_set(manifest, '{connections}', '[]'::jsonb)
          WHERE id = '0000000001'",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        db.put_connection(&binding("0000000001", "https://argo.test", "pc-y"))
            .await,
        Err(PluginStoreError::NotFound)
    );
    assert!(db.connections("0000000001").await.unwrap().is_empty());
    tdb.cleanup().await;
}

#[tokio::test]
async fn the_schema_admits_bearer_only() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    // The domain cannot spell another scheme; the CHECK is the backstop for
    // anything that writes the table some other way.
    let refused = sqlx::query(
        "INSERT INTO plugin_slot_connections
             (installation_id, slot, name, base_url, auth_scheme, credential_ref, updated_by,
              updated_at)
         VALUES ('0000000001', 'argocd', 'default', 'https://argo.test', 'basic', 'pc-x', 'amy',
                 1)",
    )
    .execute(&tdb.pool)
    .await;
    assert!(refused.is_err(), "a non-bearer scheme was stored");
    tdb.cleanup().await;
}

#[tokio::test]
async fn unbind_and_uninstall_return_the_credential_keys() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    db.install(&installation("acme", "flux", "0000000002"))
        .await
        .unwrap();
    db.put_connection(&binding("0000000001", "https://argo.test", "pc-argo"))
        .await
        .unwrap();
    db.put_connection(&binding("0000000002", "https://flux.test", "pc-flux"))
        .await
        .unwrap();

    let removed = db
        .delete_connection("0000000002", "argocd", DEFAULT_CONNECTION)
        .await
        .unwrap()
        .expect("it was bound");
    assert_eq!(removed.credential_ref, "pc-flux");
    assert_eq!(
        db.delete_connection("0000000002", "argocd", DEFAULT_CONNECTION).await.unwrap(),
        None
    );

    let uninstalled = db
        .uninstall("acme", "argocd", "amy", 4_000)
        .await
        .unwrap()
        .expect("it existed");
    assert_eq!(uninstalled.connection_credential_refs, vec!["pc-argo"]);
    assert!(db.connections("0000000001").await.unwrap().is_empty());
    tdb.cleanup().await;
}

#[tokio::test]
async fn the_journal_keeps_order_outlives_an_uninstall_and_is_pruned_by_age() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    let refused = BrokerJournalEntry {
        phase: BrokerJournalPhase::Refused,
        upstream_path: None,
        query: None,
        rule: None,
        status: Some(403),
        bytes: None,
        duration_ms: None,
        denied_reason: Some("no read rule admits it".into()),
        ..entry("0000000001", "/api/v1/session", 2_000)
    };
    db.append_broker_journal(&[
        entry("0000000001", "/api/v1/applications", 1_000),
        refused.clone(),
    ])
    .await
    .unwrap();
    db.append_broker_journal(&[entry("0000000002", "/elsewhere", 1_500)])
        .await
        .unwrap();
    db.append_broker_journal(&[]).await.unwrap();

    let newest_first = journal(&db, "0000000001", 10).await;
    assert_eq!(
        newest_first,
        vec![
            refused.clone(),
            entry("0000000001", "/api/v1/applications", 1_000)
        ]
    );
    assert_eq!(journal(&db, "0000000001", 1).await.len(), 1);

    // Audit outlives the installation.
    db.uninstall("acme", "argocd", "amy", 3_000).await.unwrap();
    assert_eq!(journal(&db, "0000000001", 10).await.len(), 2);

    assert_eq!(db.prune_broker_journal(1_600).await.unwrap(), 2);
    assert_eq!(journal(&db, "0000000001", 10).await, vec![refused]);
    assert!(journal(&db, "0000000002", 10).await.is_empty());
    tdb.cleanup().await;
}

/// A page of the journal is one keyset read: `before` continues from the
/// previous page's last id, and the phase and denied filters narrow the
/// rows in the database, not after the page is cut.
#[tokio::test]
async fn the_journal_reads_newest_first_by_page_phase_and_denial() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let refused = |started_at: i64| BrokerJournalEntry {
        phase: BrokerJournalPhase::Refused,
        status: Some(403),
        bytes: None,
        denied_reason: Some("no read rule".into()),
        ..entry("0000000001", "/api/v1/session", started_at)
    };
    let cut = BrokerJournalEntry {
        denied_reason: Some("cut: killed".into()),
        ..entry("0000000001", "/api/v1/stream", 6)
    };
    // Oldest first: end 1, refused 2, end 3, refused 4, end 5, cut end 6,
    // and another installation's row between them.
    db.append_broker_journal(&[
        entry("0000000001", "/a", 1),
        refused(2),
        entry("0000000002", "/elsewhere", 2),
        entry("0000000001", "/a", 3),
        refused(4),
        entry("0000000001", "/a", 5),
        cut.clone(),
    ])
    .await
    .unwrap();
    let read = |filter: BrokerJournalFilter| {
        let db = &db;
        async move {
            db.broker_journal("0000000001", &filter)
                .await
                .unwrap()
                .into_iter()
                .map(|r| (r.id, r.entry.started_at))
                .collect::<Vec<_>>()
        }
    };

    let first = read(BrokerJournalFilter::newest(4)).await;
    assert_eq!(
        first.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![6, 5, 4, 3]
    );
    let second = read(BrokerJournalFilter {
        before: Some(first[3].0),
        ..BrokerJournalFilter::newest(4)
    })
    .await;
    assert_eq!(second.iter().map(|r| r.1).collect::<Vec<_>>(), vec![2, 1]);

    let refusals = read(BrokerJournalFilter {
        phase: Some(BrokerJournalPhase::Refused),
        ..BrokerJournalFilter::newest(1)
    })
    .await;
    assert_eq!(refusals.iter().map(|r| r.1).collect::<Vec<_>>(), vec![4]);
    let older_refusals = read(BrokerJournalFilter {
        phase: Some(BrokerJournalPhase::Refused),
        before: Some(refusals[0].0),
        ..BrokerJournalFilter::newest(10)
    })
    .await;
    assert_eq!(
        older_refusals.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![2]
    );

    let denied = read(BrokerJournalFilter {
        denied_only: true,
        ..BrokerJournalFilter::newest(10)
    })
    .await;
    assert_eq!(
        denied.iter().map(|r| r.1).collect::<Vec<_>>(),
        vec![6, 4, 2]
    );
    let denied_ends = read(BrokerJournalFilter {
        denied_only: true,
        phase: Some(BrokerJournalPhase::End),
        ..BrokerJournalFilter::newest(10)
    })
    .await;
    assert_eq!(denied_ends.iter().map(|r| r.1).collect::<Vec<_>>(), vec![6]);
    tdb.cleanup().await;
}

/// An upgrade that keeps a slot but turns it from bearer to passthrough
/// drops the bearer binding and hands back its key (flow audit 0.18.0
/// L12), as it does for a slot the manifest no longer declares. Kills: a
/// binding shown as bound while the broker refuses every request on it,
/// its credential still stored.
#[tokio::test]
async fn an_upgrade_that_turns_a_slot_passthrough_drops_its_bearer_binding() {
    use scarab_plugin::{PluginUpgrade, UpgradeBase};
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let current = installation("acme", "argocd", "0000000001");
    db.install(&current).await.unwrap();
    db.put_connection(&binding("0000000001", "https://argo.acme.test", "pc-one"))
        .await
        .unwrap();

    let manifest: PluginManifest = serde_json::from_value(serde_json::json!({
        "plugin": "argocd",
        "capabilities": ["use_connection", "provide_step_credentials"],
        "connections": [{"name": "argocd", "auth_schemes": ["none"]}],
        "extensions": [{
            "point": "step_credential",
            "settings": {"role": {"pattern": "role/[a-z0-9-]+"}},
            "exchange": {
                "connection": "argocd",
                "requests": {
                    "create_session": {
                        "method": "POST",
                        "path": "/sessions",
                        "body": {"roleArn": {"setting": "role"}}
                    }
                }
            },
            "env": {"CLOUD_ROLE": {"setting": "role"}}
        }]
    }))
    .unwrap();
    let upgraded = db
        .upgrade_installation(
            "acme",
            "argocd",
            &UpgradeBase::of(&current),
            &PluginUpgrade {
                image: format!("ghcr.io/acme/argocd@sha256:{}", "b".repeat(64)),
                manifest,
                manifest_sha256: "1".repeat(64),
                source: format!("github.com/acme/argocd//manifest.json@{}", "2".repeat(40)),
                source_connection: None,
                approved_by: "bob".into(),
                approved_at: 9_000,
                step_up_ref: None,
            },
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(upgraded.connection_credential_refs, vec!["pc-one"]);
    assert_eq!(db.connections("0000000001").await.unwrap(), vec![]);
    tdb.cleanup().await;
}
