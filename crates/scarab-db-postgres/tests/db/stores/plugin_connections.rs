//! PluginConnections and the broker journal (ADR-0072 §5, migration 0056)
//! against *real* Postgres.
//!
//! What only Postgres can show: a re-bind replaces the slot's binding whole
//! and hands back the previous credential key (whose secret the server then
//! deletes); a bind to an installation that is gone stores nothing; an
//! uninstall takes the bindings with it and returns their keys; a scheme
//! other than `bearer` cannot reach a row; the journal keeps entries in
//! order, outlives an uninstall, and is pruned by age. Since 0146 a slot
//! holds named connections (ADR 0097): `multiple`, the 32 cap and an
//! upgrade that drops `multiple` are checked under the installation's lock,
//! which the race tests hold. Every test gets its
//! own database (`migrated_db`). Skips cleanly when `SCARAB_TEST_DATABASE_URL`
//! is unset.

use std::collections::BTreeMap;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_plugin::{
    BrokerJournalEntry, BrokerJournalFilter, BrokerJournalPhase, ConnectionSlot,
    ConnectionSuspension, InstallationState, PluginCapability, PluginConnection,
    PluginConnectionAuthScheme, PluginInstallation, PluginManifest, PluginStore, PluginStoreError,
    RequestRule, RuntimeStatus, DEFAULT_CONNECTION, MAX_CONNECTIONS_PER_SLOT,
};

async fn migrated() -> Option<(crate::common::TestDb, PostgresDb)> {
    let Some(tdb) = migrated_db().await else {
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
            minimum_scarab_version: None,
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
        suspended: None,
    }
}

fn entry(installation_id: &str, path: &str, started_at: i64) -> BrokerJournalEntry {
    BrokerJournalEntry {
        request_id: format!("req-{started_at}"),
        phase: BrokerJournalPhase::End,
        installation_id: installation_id.into(),
        slot: "argocd".into(),
        connection: DEFAULT_CONNECTION.into(),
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
    assert_eq!(
        db.connection("0000000001", "argocd", DEFAULT_CONNECTION)
            .await
            .unwrap(),
        None
    );

    let first = binding("0000000001", "https://argo.acme.test", "pc-one");
    assert_eq!(db.put_connection(&first).await.unwrap(), None);
    assert_eq!(
        db.connection("0000000001", "argocd", DEFAULT_CONNECTION)
            .await
            .unwrap(),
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
        db.delete_connection("0000000002", "argocd", DEFAULT_CONNECTION)
            .await
            .unwrap(),
        None
    );

    let uninstalled = db
        .uninstall("acme", "argocd", "amy", 4_000, None)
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
    db.uninstall("acme", "argocd", "amy", 3_000, None)
        .await
        .unwrap();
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

// ---------------------------------------------------------------------------
// Named connections (ADR 0097 §5, §8; migration 0146).
// ---------------------------------------------------------------------------

/// `installation` with its `argocd` slot declaring `multiple`.
fn several(org: &str, name: &str, id: &str) -> PluginInstallation {
    let mut i = installation(org, name, id);
    i.manifest.connections[0].multiple = true;
    i
}

/// The connection `name` of slot `argocd`, with a credential key of its own.
fn named(installation_id: &str, name: &str) -> PluginConnection {
    PluginConnection {
        name: name.into(),
        ..binding(
            installation_id,
            &format!("https://{name}.argo.test"),
            &format!("pc-{installation_id}-{name}"),
        )
    }
}

/// An upgrade to `manifest`, approved by bob.
fn upgrade_to(manifest: PluginManifest) -> scarab_plugin::PluginUpgrade {
    scarab_plugin::PluginUpgrade {
        image: format!("ghcr.io/acme/argocd@sha256:{}", "b".repeat(64)),
        manifest,
        manifest_sha256: "1".repeat(64),
        source: format!("github.com/acme/argocd//manifest.json@{}", "2".repeat(40)),
        source_connection: None,
        approved_by: "bob".into(),
        approved_at: 9_000,
        step_up_ref: None,
    }
}

/// Hold the installation row's lock, as a bind or an upgrade does, until
/// the returned transaction ends.
async fn hold_installation(
    pool: &sqlx::PgPool,
    id: &str,
) -> sqlx::Transaction<'static, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM plugin_installations WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// A bind's read of the installation row under its lock.
const BIND_LOCK: &str = "%manifest%FROM plugin_installations%FOR UPDATE%";

/// Wait until `n` binds wait on the installation row's lock.
async fn until_binds_blocked(pool: &sqlx::PgPool, n: i64) {
    for _ in 0..200 {
        if crate::common::blocked_count(pool, BIND_LOCK).await >= n {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    panic!("{n} binds did not wait on the installation row within 5 s");
}

/// A `multiple` slot holds several named connections; each is read and
/// removed by its name alone. A slot without `multiple` holds only
/// `default`, and a name that is not a DNS-1123 label is never stored.
/// Kills: a read by slot that returns another name's row (the broker would
/// send `qa`'s request with `staging`'s credential), a delete by slot that
/// takes every name, a plain slot that holds a second name.
#[tokio::test]
async fn a_multiple_slot_holds_named_connections_each_read_and_removed_alone() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&several("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    for name in [DEFAULT_CONNECTION, "staging", "qa"] {
        assert_eq!(
            db.put_connection(&named("0000000001", name)).await,
            Ok(None),
            "{name}"
        );
    }
    assert_eq!(
        db.connection("0000000001", "argocd", "qa").await.unwrap(),
        Some(named("0000000001", "qa"))
    );
    assert_eq!(
        db.connections("0000000001").await.unwrap(),
        vec![
            named("0000000001", DEFAULT_CONNECTION),
            named("0000000001", "qa"),
            named("0000000001", "staging"),
        ]
    );

    assert_eq!(
        db.delete_connection("0000000001", "argocd", "qa")
            .await
            .unwrap(),
        Some(named("0000000001", "qa"))
    );
    assert_eq!(
        db.connection("0000000001", "argocd", "qa").await.unwrap(),
        None
    );
    assert_eq!(
        db.connections("0000000001").await.unwrap(),
        vec![
            named("0000000001", DEFAULT_CONNECTION),
            named("0000000001", "staging"),
        ]
    );

    for bad in ["Qa", "", "a_b", "-x"] {
        assert!(
            matches!(
                db.put_connection(&named("0000000001", bad)).await,
                Err(PluginStoreError::Invalid(_))
            ),
            "{bad:?} was stored"
        );
    }

    db.install(&installation("acme", "flux", "0000000002"))
        .await
        .unwrap();
    assert!(matches!(
        db.put_connection(&named("0000000002", "qa")).await,
        Err(PluginStoreError::Invalid(msg)) if msg.contains("`multiple`")
    ));
    assert!(db.connections("0000000002").await.unwrap().is_empty());
    tdb.cleanup().await;
}

/// A slot holds at most 32 connections: the 33rd is a Conflict, a re-bind
/// of one it holds is not. Two binds racing for the last place, held on the
/// installation row and released together, store one.
/// Kills: a count read outside the installation's lock (both racers see
/// 31 and both store), a cap that also refuses a re-bind.
#[tokio::test]
async fn a_slot_holds_at_most_32_connections_even_when_binds_race() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&several("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    for i in 0..MAX_CONNECTIONS_PER_SLOT - 1 {
        db.put_connection(&named("0000000001", &format!("c{i}")))
            .await
            .unwrap();
    }

    let held = hold_installation(&tdb.pool, "0000000001").await;
    let racers: Vec<_> = ["late-a", "late-b"]
        .into_iter()
        .map(|name| {
            let db = PostgresDb::with_pool(tdb.pool.clone());
            tokio::spawn(async move { db.put_connection(&named("0000000001", name)).await })
        })
        .collect();
    until_binds_blocked(&tdb.pool, 2).await;
    held.rollback().await.unwrap();
    let mut results = Vec::new();
    for racer in racers {
        results.push(racer.await.unwrap());
    }
    assert_eq!(
        results.iter().filter(|r| **r == Ok(None)).count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(PluginStoreError::Conflict(_))))
            .count(),
        1,
        "{results:?}"
    );
    assert_eq!(
        db.connections("0000000001").await.unwrap().len(),
        MAX_CONNECTIONS_PER_SLOT
    );

    // Full: a new name is refused, naming the slot; a re-bind is not.
    assert!(matches!(
        db.put_connection(&named("0000000001", "one-more")).await,
        Err(PluginStoreError::Conflict(msg)) if msg.contains("`argocd`")
    ));
    let rebind = PluginConnection {
        credential_ref: "pc-c5-again".into(),
        ..named("0000000001", "c5")
    };
    assert_eq!(
        db.put_connection(&rebind).await,
        Ok(Some("pc-0000000001-c5".into()))
    );
    assert_eq!(
        db.connections("0000000001").await.unwrap().len(),
        MAX_CONNECTIONS_PER_SLOT
    );
    tdb.cleanup().await;
}

/// An upgrade that drops `multiple` lands while a bind of `qa` waits on the
/// installation row: the bind reads the new manifest under that lock and
/// stores nothing. And an upgrade that drops `multiple` while the slot holds
/// other names is refused, naming them, and writes nothing; once only
/// `default` is left it goes through.
/// Kills: a bind that checks `multiple` against a manifest read before the
/// lock; an upgrade that leaves `qa` bound on a slot that holds only
/// `default`, or deletes it without a word.
#[tokio::test]
async fn dropping_multiple_is_refused_while_other_names_are_bound_and_wins_a_race() {
    use scarab_plugin::UpgradeBase;
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let argo = several("acme", "argocd", "0000000001");
    db.install(&argo).await.unwrap();
    db.put_connection(&named("0000000001", DEFAULT_CONNECTION))
        .await
        .unwrap();

    let mut held = hold_installation(&tdb.pool, "0000000001").await;
    let bind = tokio::spawn({
        let db = PostgresDb::with_pool(tdb.pool.clone());
        async move { db.put_connection(&named("0000000001", "qa")).await }
    });
    crate::common::wait_until_blocked(&tdb.pool, BIND_LOCK).await;
    let plain = installation("acme", "argocd", "0000000001").manifest;
    sqlx::query("UPDATE plugin_installations SET manifest = $1 WHERE id = '0000000001'")
        .bind(serde_json::to_value(&plain).unwrap())
        .execute(&mut *held)
        .await
        .unwrap();
    held.commit().await.unwrap();
    assert!(matches!(
        bind.await.unwrap(),
        Err(PluginStoreError::Invalid(msg)) if msg.contains("`multiple`")
    ));
    assert_eq!(
        db.connections("0000000001").await.unwrap(),
        vec![named("0000000001", DEFAULT_CONNECTION)]
    );

    // Back to `multiple`, with `qa` and `staging` bound.
    sqlx::query("UPDATE plugin_installations SET manifest = $1 WHERE id = '0000000001'")
        .bind(serde_json::to_value(&argo.manifest).unwrap())
        .execute(&tdb.pool)
        .await
        .unwrap();
    for name in ["qa", "staging"] {
        db.put_connection(&named("0000000001", name)).await.unwrap();
    }
    let current = db.installation("acme", "argocd").await.unwrap().unwrap();
    assert_eq!(
        db.upgrade_installation(
            "acme",
            "argocd",
            &UpgradeBase::of(&current),
            &upgrade_to(plain.clone())
        )
        .await,
        Err(PluginStoreError::Conflict(
            "connection slot `argocd` holds `qa`, `staging`: remove them before an upgrade \
             that drops `multiple`"
                .into()
        ))
    );
    assert_eq!(db.connections("0000000001").await.unwrap().len(), 3);
    assert_eq!(
        db.installation("acme", "argocd").await.unwrap().unwrap(),
        current,
        "nothing written"
    );
    assert!(db
        .installation_versions("0000000001")
        .await
        .unwrap()
        .is_empty());

    for name in ["qa", "staging"] {
        db.delete_connection("0000000001", "argocd", name)
            .await
            .unwrap();
    }
    let upgraded = db
        .upgrade_installation(
            "acme",
            "argocd",
            &UpgradeBase::of(&current),
            &upgrade_to(plain),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(upgraded.connection_credential_refs.is_empty());
    assert_eq!(
        db.connections("0000000001").await.unwrap(),
        vec![named("0000000001", DEFAULT_CONNECTION)]
    );
    tdb.cleanup().await;
}

/// An upgrade that drops a `multiple` slot entirely deletes every
/// connection it held and hands back every credential key (owner pick Q1),
/// and an uninstall hands back every row's key, whatever its name.
/// Kills: a delete or a returned key list that covers only `default`,
/// leaving the other names' secrets stored with nothing pointing at them.
#[tokio::test]
async fn dropping_a_slot_or_uninstalling_returns_every_connections_key() {
    use scarab_plugin::UpgradeBase;
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let mut argo = several("acme", "argocd", "0000000001");
    argo.manifest.connections.push(ConnectionSlot {
        name: "github".into(),
        ..argo.manifest.connections[0].clone()
    });
    argo.manifest.connections[1].multiple = false;
    db.install(&argo).await.unwrap();
    for name in [DEFAULT_CONNECTION, "qa", "staging"] {
        db.put_connection(&named("0000000001", name)).await.unwrap();
    }
    let github = PluginConnection {
        slot: "github".into(),
        ..binding("0000000001", "https://github.test", "pc-github")
    };
    db.put_connection(&github).await.unwrap();

    let mut next = argo.manifest.clone();
    next.connections.retain(|s| s.name == "github");
    let upgraded = db
        .upgrade_installation("acme", "argocd", &UpgradeBase::of(&argo), &upgrade_to(next))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        upgraded.connection_credential_refs,
        vec![
            "pc-0000000001-default",
            "pc-0000000001-qa",
            "pc-0000000001-staging"
        ]
    );
    assert_eq!(db.connections("0000000001").await.unwrap(), vec![github]);

    db.install(&several("acme", "flux", "0000000002"))
        .await
        .unwrap();
    for name in [DEFAULT_CONNECTION, "qa", "staging"] {
        db.put_connection(&named("0000000002", name)).await.unwrap();
    }
    let uninstalled = db
        .uninstall("acme", "flux", "amy", 9_500, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        uninstalled.connection_credential_refs,
        vec![
            "pc-0000000002-default",
            "pc-0000000002-qa",
            "pc-0000000002-staging"
        ]
    );
    assert!(db.connections("0000000002").await.unwrap().is_empty());
    tdb.cleanup().await;
}

/// A connection's last call is its newest forwarded call (`head`), keyed by
/// slot and name: a refused call never reached it. A journal read names a
/// connection by its slot and its name together, never one alone.
/// Kills: a last call that counts a refusal (the admin page would say
/// `prod` was called when every call to it was refused), a read by name
/// alone that mixes two slots' `qa`.
#[tokio::test]
async fn last_calls_count_forwarded_calls_and_the_journal_reads_one_connection() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&several("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    for name in [DEFAULT_CONNECTION, "qa", "prod"] {
        db.put_connection(&named("0000000001", name)).await.unwrap();
    }
    let call = |phase, connection: &str, started_at| BrokerJournalEntry {
        phase,
        connection: connection.into(),
        ..entry("0000000001", "/api/v1/applications", started_at)
    };
    db.append_broker_journal(&[
        call(BrokerJournalPhase::Head, DEFAULT_CONNECTION, 10),
        call(BrokerJournalPhase::Head, "qa", 20),
        call(BrokerJournalPhase::End, "qa", 30),
        BrokerJournalEntry {
            status: Some(403),
            denied_reason: Some("no read rule".into()),
            ..call(BrokerJournalPhase::Refused, "prod", 40)
        },
        BrokerJournalEntry {
            slot: "grafana".into(),
            ..call(BrokerJournalPhase::Head, "qa", 50)
        },
    ])
    .await
    .unwrap();

    assert_eq!(
        db.connection_last_calls("0000000001").await.unwrap(),
        BTreeMap::from([
            (("argocd".to_string(), DEFAULT_CONNECTION.to_string()), 10),
            (("argocd".to_string(), "qa".to_string()), 20),
        ])
    );

    let qa = db
        .broker_journal(
            "0000000001",
            &BrokerJournalFilter {
                slot: Some("argocd".into()),
                connection: Some("qa".into()),
                ..BrokerJournalFilter::newest(10)
            },
        )
        .await
        .unwrap();
    assert_eq!(
        qa.iter().map(|r| r.entry.started_at).collect::<Vec<_>>(),
        vec![30, 20]
    );
    for half in [
        BrokerJournalFilter {
            slot: Some("argocd".into()),
            ..BrokerJournalFilter::newest(10)
        },
        BrokerJournalFilter {
            connection: Some("qa".into()),
            ..BrokerJournalFilter::newest(10)
        },
    ] {
        assert!(
            matches!(
                db.broker_journal("0000000001", &half).await,
                Err(PluginStoreError::Invalid(_))
            ),
            "{half:?}"
        );
    }
    tdb.cleanup().await;
}

/// ADR 0097 §7: a second suspend keeps who suspended the connection first,
/// and when; a re-bind (a CJ-A step-up, not a resume) keeps it suspended; a
/// resume clears it; a name nobody bound is `None`. Kills: an upsert that
/// names the suspension columns, so a re-bind silently resumes.
#[tokio::test]
async fn suspend_keeps_the_first_and_a_rebind_does_not_resume() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&several("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    db.put_connection(&named("0000000001", "qa")).await.unwrap();
    db.put_connection(&named("0000000001", "staging"))
        .await
        .unwrap();
    let first = ConnectionSuspension {
        by: "amy".into(),
        at: 10,
    };
    let suspend = |by: &str, at: i64| ConnectionSuspension { by: by.into(), at };
    let got = db
        .set_connection_suspended("0000000001", "argocd", "qa", Some(&first), None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(got.suspended, Some(first.clone()));
    let again = db
        .set_connection_suspended(
            "0000000001",
            "argocd",
            "qa",
            Some(&suspend("bob", 20)),
            None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(again.suspended, Some(first.clone()), "the first is kept");

    let rebind = PluginConnection {
        credential_ref: "pc-qa-again".into(),
        ..named("0000000001", "qa")
    };
    db.put_connection(&rebind).await.unwrap();
    let read = db
        .connection("0000000001", "argocd", "qa")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(read.credential_ref, "pc-qa-again");
    assert_eq!(
        read.suspended,
        Some(first),
        "a re-bind keeps the suspension"
    );
    assert_eq!(
        db.connection("0000000001", "argocd", "staging")
            .await
            .unwrap()
            .unwrap()
            .suspended,
        None,
        "another connection of the slot is not suspended"
    );

    let resumed = db
        .set_connection_suspended("0000000001", "argocd", "qa", None, None)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(resumed.suspended, None);
    assert_eq!(
        db.set_connection_suspended(
            "0000000001",
            "argocd",
            "zz",
            Some(&suspend("amy", 30)),
            None
        )
        .await
        .unwrap(),
        None
    );
    tdb.cleanup().await;
}
