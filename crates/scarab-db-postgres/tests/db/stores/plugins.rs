//! PluginInstallations (ADR-0072, migration 0055) against *real* Postgres.
//!
//! The per-field rules are pure and tested in `scarab-plugin`; what only
//! Postgres can show is what spans rows: names unique per Org, a kill that
//! records who and when (and an enable that clears it), the runtime record
//! written only in the state it was decided in, and an uninstall that retires
//! its name for good, and an upgrade written only over the manifest it was
//! judged against (migration 0091). Report ingest went with the Deployment record
//! (ADR-0074). Every test gets its own database (`migrated_db`). Skips cleanly
//! when `SCARAB_TEST_DATABASE_URL` is unset.

use std::collections::BTreeMap;

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    OAuthAuthorizationCode, OAuthStore, PluginEndpointAddressStore, PluginEndpointTarget, Role,
};
use scarab_plugin::{
    ConnectionSlot, DelegatedCallJournalEntry, DelegatedCallSpend, DelegatedCallStore,
    DelegatedCallerHandle, InstallationState, LinkSlotState, PluginCapability, PluginConnection,
    PluginConnectionAuthScheme, PluginInstallation, PluginLinkBinding, PluginManifest,
    PluginStorage, PluginStorageState, PluginStore, PluginStoreError, PluginUpgrade, RequestRule,
    RuntimeStatus, StoredInstallation, UpgradeBase,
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

fn manifest() -> PluginManifest {
    PluginManifest {
        plugin: "argocd".into(),
        image: None,
        capabilities: vec![PluginCapability::UseConnection],
        connections: vec![ConnectionSlot {
            name: "argocd".into(),
            auth_schemes: vec!["bearer".into()],
            read_rules: vec![RequestRule {
                method: "GET".into(),
                path: "/api/version".into(),
                query: vec![],
            }],
            multiple: false,
        }],
        config_keys: vec![],
        gates: Default::default(),
        extensions: Vec::new(),
        ui: Vec::new(),
        links: Default::default(),
        minimum_scarab_version: None,
    }
}

fn readable(stored: Option<StoredInstallation>) -> PluginInstallation {
    match stored.expect("installed") {
        StoredInstallation::Readable(i) => *i,
        StoredInstallation::Unreadable(u) => panic!("{}", u.detail),
    }
}

fn installation(org: &str, name: &str, id: &str) -> PluginInstallation {
    PluginInstallation {
        id: id.into(),
        org: org.into(),
        name: name.into(),
        plugin: "argocd".into(),
        image: format!("ghcr.io/acme/argocd@sha256:{}", "a".repeat(64)),
        manifest: manifest(),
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

#[tokio::test]
async fn install_round_trips_and_names_are_unique_per_org() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let argo = installation("acme", "argocd", "0000000001");
    assert_eq!(db.install(&argo).await.unwrap(), argo);
    assert_eq!(
        db.installation("acme", "argocd").await.unwrap(),
        Some(argo.clone())
    );
    assert_eq!(
        db.installation_by_id("0000000001").await.unwrap(),
        Some(argo.clone())
    );
    assert!(matches!(
        db.install(&installation("acme", "argocd", "0000000002"))
            .await,
        Err(PluginStoreError::NameTaken(_))
    ));
    assert!(matches!(
        db.install(&installation("acme", "argocd-eu", "0000000001"))
            .await,
        Err(PluginStoreError::IdTaken)
    ));
    // Another Org may use the same name.
    db.install(&installation("initech", "argocd", "0000000003"))
        .await
        .unwrap();
    assert_eq!(db.installations("acme").await.unwrap().readable, vec![argo]);
    tdb.cleanup().await;
}

/// A manifest approved before ADR-0074 names `report_deployments`: the
/// stored row still reads back, so the installation can be listed, killed
/// and uninstalled.
#[tokio::test]
async fn an_installation_approved_with_report_deployments_still_reads_back() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let mut old = installation("acme", "argocd", "0000000001");
    old.manifest.capabilities = vec![
        PluginCapability::ReportDeployments,
        PluginCapability::UseConnection,
    ];
    db.install(&old).await.unwrap();
    assert_eq!(db.installation("acme", "argocd").await.unwrap(), Some(old));
    tdb.cleanup().await;
}

#[tokio::test]
async fn a_kill_records_who_and_when_and_an_enable_clears_it() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    let killed = readable(
        db.set_installation_state(
            "acme",
            "argocd",
            InstallationState::Killed,
            "amy",
            2_000,
            None,
        )
        .await
        .unwrap(),
    );
    assert_eq!(killed.state, InstallationState::Killed);
    assert_eq!(
        (killed.killed_by.as_deref(), killed.killed_at),
        (Some("amy"), Some(2_000))
    );
    assert_eq!(
        db.installation_by_id("0000000001")
            .await
            .unwrap()
            .unwrap()
            .state,
        InstallationState::Killed,
        "the broker's per-request read sees the kill"
    );
    let enabled = readable(
        db.set_installation_state(
            "acme",
            "argocd",
            InstallationState::Enabled,
            "bob",
            4_000,
            None,
        )
        .await
        .unwrap(),
    );
    assert_eq!((enabled.killed_by, enabled.killed_at), (None, None));
    assert_eq!(
        db.set_installation_state(
            "acme",
            "nope",
            InstallationState::Killed,
            "amy",
            5_000,
            None
        )
        .await
        .unwrap(),
        None
    );
    tdb.cleanup().await;
}

/// The plugin runtime's record (slice d2): a status decided for one state is
/// never written over a kill or enable that landed meanwhile, and re-enabling
/// a killed installation forgets its last probe so it is probed again before
/// it starts (ADR-0072 §9).
#[tokio::test]
async fn runtime_status_is_written_only_in_the_state_it_was_decided_in() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    db.install(&installation("globex", "argocd", "0000000002"))
        .await
        .unwrap();
    let ids: Vec<String> = db
        .all_installations()
        .await
        .unwrap()
        .readable
        .into_iter()
        .map(|i| i.id)
        .collect();
    assert_eq!(ids, ["0000000001", "0000000002"], "every Org, by id");

    assert!(db
        .set_runtime_status(
            "0000000001",
            InstallationState::Enabled,
            0,
            RuntimeStatus::Running,
            "",
            Some(2_000)
        )
        .await
        .unwrap());
    db.set_installation_state(
        "acme",
        "argocd",
        InstallationState::Killed,
        "amy",
        3_000,
        None,
    )
    .await
    .unwrap();
    // A pass that read `enabled` before the kill must not write `running`
    // over it.
    assert!(!db
        .set_runtime_status(
            "0000000001",
            InstallationState::Enabled,
            0,
            RuntimeStatus::Running,
            "",
            Some(2_000)
        )
        .await
        .unwrap());
    let killed = db.installation_by_id("0000000001").await.unwrap().unwrap();
    assert_eq!(
        (killed.runtime_status, killed.probe_passed_at),
        (RuntimeStatus::Running, Some(2_000)),
        "a kill alone leaves the runtime record to the runtime"
    );
    assert!(db
        .set_runtime_status(
            "0000000001",
            InstallationState::Killed,
            1,
            RuntimeStatus::Stopped,
            "",
            Some(2_000)
        )
        .await
        .unwrap());

    let enabled = readable(
        db.set_installation_state(
            "acme",
            "argocd",
            InstallationState::Enabled,
            "bob",
            4_000,
            None,
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        (
            enabled.runtime_status,
            enabled.runtime_message.as_str(),
            enabled.probe_passed_at
        ),
        (RuntimeStatus::Pending, "", None),
        "a re-enabled installation is probed again before it starts"
    );
    // git-bug da0af59: a pass that read `enabled` before the kill, and
    // writes after the re-enable, finds the state as it read it but not the
    // version: the probe the enable cleared does not come back.
    assert_eq!(enabled.state_version, 2, "killed, then enabled");
    assert!(!db
        .set_runtime_status(
            "0000000001",
            InstallationState::Enabled,
            0,
            RuntimeStatus::Running,
            "",
            Some(2_000)
        )
        .await
        .unwrap());
    let after = db.installation_by_id("0000000001").await.unwrap().unwrap();
    assert_eq!(
        (after.runtime_status, after.probe_passed_at),
        (RuntimeStatus::Pending, None)
    );
    // Enabling one already enabled resets nothing.
    db.set_runtime_status(
        "0000000002",
        InstallationState::Enabled,
        0,
        RuntimeStatus::Running,
        "",
        Some(5_000),
    )
    .await
    .unwrap();
    let again = readable(
        db.set_installation_state(
            "globex",
            "argocd",
            InstallationState::Enabled,
            "bob",
            6_000,
            None,
        )
        .await
        .unwrap(),
    );
    assert_eq!(
        (again.runtime_status, again.probe_passed_at),
        (RuntimeStatus::Running, Some(5_000))
    );
    tdb.cleanup().await;
}

/// An uninstall retires the name, so a later installation can never inherit
/// what the old one left behind.
#[tokio::test]
async fn uninstall_retires_its_name() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    let removed = db
        .uninstall("acme", "argocd", "amy", 2_000, None)
        .await
        .unwrap()
        .expect("it existed");
    assert!(removed.connection_credential_refs.is_empty());
    assert_eq!(db.installation("acme", "argocd").await.unwrap(), None);
    assert_eq!(db.installation_by_id("0000000001").await.unwrap(), None);
    assert!(matches!(
        db.install(&installation("acme", "argocd", "0000000003"))
            .await,
        Err(PluginStoreError::NameRetired(_))
    ));
    assert_eq!(
        db.uninstall("acme", "argocd", "amy", 4_000, None)
            .await
            .unwrap(),
        None
    );
    // The retired name is per Org.
    db.install(&installation("initech", "argocd", "0000000004"))
        .await
        .unwrap();
    tdb.cleanup().await;
}

/// An uninstall drops the codes made for the installation, exchanged or not,
/// and no other's: what they would have been exchanged for is gone.
#[tokio::test]
async fn uninstall_drops_the_codes_of_its_installation() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    for (name, id) in [("argocd", "0000000001"), ("argocd-eu", "0000000002")] {
        db.install(&installation("acme", name, id)).await.unwrap();
        let code = OAuthAuthorizationCode {
            org: "acme".into(),
            installation_id: id.into(),
            endpoint_path: Some("mcp".into()),
            resource: "https://ci.example.com/v1/plugins/acme/mcp".into(),
            client_id: "https://app.example/client".into(),
            client_host: "app.example".into(),
            redirect_uri: "https://app.example/callback".into(),
            code_challenge: "challenge".into(),
            principal_subject: "amy".into(),
            operations: vec!["run.read".into()],
            role: Role::Member,
            created_at: 1_000,
            expires_at: 9_000,
            grant_id: format!("g-{id}"),
        };
        db.put_authorization_code(&code, id).await.unwrap();
    }
    db.uninstall("acme", "argocd", "amy", 2_000, None)
        .await
        .unwrap();
    let left: Vec<String> =
        sqlx::query_scalar("SELECT installation_id FROM oauth_authorization_codes")
            .fetch_all(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(left, ["0000000002"]);
    tdb.cleanup().await;
}

/// A readable address (ADR-0102) leads nowhere once its installation is
/// uninstalled, whoever asks the store.
#[tokio::test]
async fn an_address_of_an_uninstalled_installation_has_no_target() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO plugin_endpoint_addresses
             (org, label, installation_id, endpoint_path, version, set_by, set_at)
         VALUES ('acme', 'mcp', '0000000001', 'mcp', 1, 'amy', 1000)",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    let target = PluginEndpointTarget {
        installation_id: "0000000001".into(),
        endpoint_path: "mcp".into(),
    };
    assert_eq!(
        db.address_target("acme", "mcp").await.unwrap(),
        Some(target)
    );
    db.uninstall("acme", "argocd", "amy", 2_000, None)
        .await
        .unwrap();
    assert_eq!(db.address_target("acme", "mcp").await.unwrap(), None);
    tdb.cleanup().await;
}

/// ADR-0074 §7: the storage write is conditional on where the storage stood
/// when the caller read it, current and last alike, so a step-up judged
/// against one claim never lands on another admin's newer one. A removal
/// keeps the last storage until the installation is uninstalled; and a
/// half-written storage row cannot exist.
#[tokio::test]
async fn storage_writes_only_over_the_storage_the_caller_read() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&installation("acme", "argocd", "0000000001"))
        .await
        .unwrap();
    let a = PluginStorage::new("state-a", None).unwrap();
    let b = PluginStorage::new("state-b", Some("/srv/b")).unwrap();
    let state = || async { db.storage_state("acme", "argocd").await.unwrap().unwrap() };
    let never = PluginStorageState::NeverSet;
    assert_eq!(state().await, never);

    let set = db
        .set_installation_storage("acme", "argocd", Some(&a), &never)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.storage, Some(a.clone()));
    assert_eq!(
        db.installation_by_id("0000000001")
            .await
            .unwrap()
            .unwrap()
            .storage,
        Some(a.clone())
    );
    assert_eq!(state().await, PluginStorageState::Set(a.clone()));
    // Judged against "never set", but A is there now.
    assert!(matches!(
        db.set_installation_storage("acme", "argocd", Some(&b), &never)
            .await,
        Err(PluginStoreError::Changed(_))
    ));
    let moved = db
        .set_installation_storage(
            "acme",
            "argocd",
            Some(&b),
            &PluginStorageState::Set(a.clone()),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(moved.storage, Some(b.clone()));
    // A stale removal is refused too.
    assert!(matches!(
        db.set_installation_storage("acme", "argocd", None, &PluginStorageState::Set(a.clone()))
            .await,
        Err(PluginStoreError::Changed(_))
    ));
    let removed = db
        .set_installation_storage("acme", "argocd", None, &PluginStorageState::Set(b.clone()))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(removed.storage, None);
    let was_b = PluginStorageState::Removed { last: b.clone() };
    assert_eq!(state().await, was_b);
    // No storage now, as when it was never set, but a write judged against
    // "never set" is refused: the last storage counts.
    assert!(matches!(
        db.set_installation_storage("acme", "argocd", Some(&a), &never)
            .await,
        Err(PluginStoreError::Changed(_))
    ));
    db.set_installation_storage("acme", "argocd", Some(&a), &was_b)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state().await, PluginStorageState::Set(a.clone()));
    // No such installation.
    assert_eq!(
        db.set_installation_storage("acme", "nope", Some(&a), &never)
            .await
            .unwrap(),
        None
    );
    assert_eq!(db.storage_state("acme", "nope").await.unwrap(), None);
    // A claim without a mount path cannot be stored.
    let half = sqlx::query(
        "UPDATE plugin_installations SET storage_mount_path = NULL WHERE id = '0000000001'",
    )
    .execute(&tdb.pool)
    .await;
    assert!(half.is_err(), "the CHECK keeps storage whole");
    // The last storage goes with the installation.
    db.uninstall("acme", "argocd", "amy", 2_000, None)
        .await
        .unwrap()
        .unwrap();
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM plugin_last_storages")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    tdb.cleanup().await;
}

/// Storage given at install time is set without a last storage row (as a
/// server before 0124 sets it): it stands as set, and removing it keeps it
/// as the last.
#[tokio::test]
async fn storage_set_at_install_is_kept_as_the_last_when_removed() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let a = PluginStorage::new("state-a", None).unwrap();
    let mut argo = installation("acme", "argocd", "0000000001");
    argo.storage = Some(a.clone());
    db.install(&argo).await.unwrap();
    let state = db.storage_state("acme", "argocd").await.unwrap().unwrap();
    assert_eq!(state, PluginStorageState::Set(a.clone()));
    db.set_installation_storage("acme", "argocd", None, &state)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        db.storage_state("acme", "argocd").await.unwrap().unwrap(),
        PluginStorageState::Removed { last: a }
    );
    tdb.cleanup().await;
}

/// The revert drops the table and runs twice; storage set while the
/// database is back at 0123 (as a 0.13.2 server sets it) becomes the last
/// storage when the migrator runs 0124 again, so a removal after the
/// upgrade keeps it.
#[tokio::test]
async fn migration_0124_remembers_the_storage_set_before_it_and_its_revert_runs_twice() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let pool = tdb.pool.clone();
    sqlx::raw_sql(REVERT_0124).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT_0124)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    let table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('plugin_last_storages')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(table, None);
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 124")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);

    let mut argo = installation("acme", "argocd", "0000000001");
    argo.storage = Some(PluginStorage::new("state-a", Some("/srv")).unwrap());
    db.install(&argo).await.unwrap();
    db.install(&installation("acme", "bare", "0000000002"))
        .await
        .unwrap();
    db.migrate().await.unwrap();
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT installation_id, claim, mount_path FROM plugin_last_storages
          ORDER BY installation_id",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        rows,
        vec![(
            "0000000001".to_string(),
            "state-a".to_string(),
            "/srv".to_string()
        )]
    );
    tdb.cleanup().await;
}

fn slot(name: &str) -> ConnectionSlot {
    ConnectionSlot {
        name: name.into(),
        auth_schemes: vec!["bearer".into()],
        read_rules: vec![RequestRule {
            method: "GET".into(),
            path: "/api/version".into(),
            query: vec![],
        }],
        multiple: false,
    }
}

/// An upgrade is written only over the manifest the caller judged it
/// against, keeps the installation's id, config it still declares, storage,
/// state and the bindings of slots it still declares, resets the runtime
/// record so isolation is proved again, and records the version it
/// replaced. A refused upgrade writes nothing.
#[tokio::test]
async fn an_upgrade_is_conditional_on_the_manifest_and_records_the_version_it_replaced() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let mut argo = installation("acme", "argocd", "0000000001");
    argo.manifest.connections.push(slot("github"));
    argo.manifest.config_keys = vec!["ARGOCD_UI_URL".into(), "OLD_KEY".into()];
    argo.config = BTreeMap::from([
        ("ARGOCD_UI_URL".to_string(), "https://argo".to_string()),
        ("OLD_KEY".to_string(), "x".to_string()),
    ]);
    argo.source = Some(format!(
        "github.com/acme/argocd//manifest.json@{}",
        "1".repeat(40)
    ));
    argo.storage = Some(PluginStorage::new("argocd-state", None).unwrap());
    db.install(&argo).await.unwrap();
    db.set_runtime_status(
        &argo.id,
        InstallationState::Enabled,
        0,
        RuntimeStatus::Running,
        "",
        Some(5_000),
    )
    .await
    .unwrap();
    for (slot, credential_ref) in [("argocd", "pc-argocd"), ("github", "pc-github")] {
        db.put_connection(&PluginConnection {
            installation_id: argo.id.clone(),
            slot: slot.into(),
            name: scarab_plugin::DEFAULT_CONNECTION.into(),
            base_url: "https://example.test".into(),
            auth_scheme: PluginConnectionAuthScheme::Bearer,
            credential_ref: credential_ref.into(),
            ca_pem: None,
            updated_by: "amy".into(),
            updated_at: 2_000,
            suspended: None,
        })
        .await
        .unwrap();
    }

    // The new manifest drops the `github` slot and the `OLD_KEY` config key.
    let mut next = argo.manifest.clone();
    next.connections.retain(|s| s.name == "argocd");
    next.config_keys = vec!["ARGOCD_UI_URL".into()];
    let upgrade = PluginUpgrade {
        image: format!("ghcr.io/acme/argocd@sha256:{}", "b".repeat(64)),
        manifest: next.clone(),
        manifest_sha256: "1".repeat(64),
        source: format!("github.com/acme/argocd//manifest.json@{}", "2".repeat(40)),
        source_connection: Some("forge-1".into()),
        approved_by: "bob".into(),
        approved_at: 9_000,
        step_up_ref: None,
    };

    // Judged against another manifest: refused, nothing written.
    assert_eq!(
        db.upgrade_installation(
            "acme",
            "argocd",
            &UpgradeBase {
                manifest_sha256: "f".repeat(64),
                ..UpgradeBase::of(&argo)
            },
            &upgrade
        )
        .await,
        Err(PluginStoreError::Changed("argocd".into()))
    );
    let unchanged = db.installation("acme", "argocd").await.unwrap().unwrap();
    assert_eq!(unchanged.manifest, argo.manifest);
    assert_eq!(db.connections(&argo.id).await.unwrap().len(), 2);
    assert_eq!(db.installation_versions(&argo.id).await.unwrap(), vec![]);
    assert_eq!(
        db.upgrade_installation("acme", "nope", &UpgradeBase::of(&argo), &upgrade)
            .await,
        Ok(None)
    );

    let done = db
        .upgrade_installation("acme", "argocd", &UpgradeBase::of(&argo), &upgrade)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        done.connection_credential_refs,
        vec!["pc-github".to_string()]
    );
    let now = done.installation;
    assert_eq!(
        now,
        db.installation("acme", "argocd").await.unwrap().unwrap()
    );
    assert_eq!(now.id, argo.id);
    assert_eq!(now.image, upgrade.image);
    assert_eq!(now.manifest, next);
    assert_eq!(now.manifest_sha256, upgrade.manifest_sha256);
    assert_eq!(now.source.as_deref(), Some(upgrade.source.as_str()));
    assert_eq!(now.source_connection.as_deref(), Some("forge-1"));
    assert_eq!(
        now.config,
        BTreeMap::from([("ARGOCD_UI_URL".to_string(), "https://argo".to_string())])
    );
    assert_eq!(now.storage, argo.storage);
    assert_eq!(now.state, InstallationState::Enabled);
    assert_eq!((now.approved_by.as_str(), now.approved_at), ("bob", 9_000));
    // The new image proves isolation again; a status decided for the old
    // one no longer lands.
    assert_eq!(now.runtime_status, RuntimeStatus::Pending);
    assert_eq!(now.probe_passed_at, None);
    assert_eq!(now.state_version, 1);
    assert!(!db
        .set_runtime_status(
            &argo.id,
            InstallationState::Enabled,
            0,
            RuntimeStatus::Running,
            "",
            Some(6_000)
        )
        .await
        .unwrap());
    let slots: Vec<String> = db
        .connections(&argo.id)
        .await
        .unwrap()
        .into_iter()
        .map(|c| c.slot)
        .collect();
    assert_eq!(slots, vec!["argocd".to_string()]);

    let history = db.installation_versions(&argo.id).await.unwrap();
    assert_eq!(history.len(), 1);
    let was = &history[0];
    assert_eq!(was.image, argo.image);
    assert_eq!(was.manifest, argo.manifest);
    assert_eq!(was.manifest_sha256, argo.manifest_sha256);
    assert_eq!(was.source, argo.source);
    assert_eq!((was.approved_by.as_str(), was.approved_at), ("amy", 1_000));
    assert_eq!((was.replaced_by.as_str(), was.replaced_at), ("bob", 9_000));

    // The history goes with the installation.
    db.uninstall("acme", "argocd", "amy", 10_000, None)
        .await
        .unwrap();
    assert_eq!(db.installation_versions(&argo.id).await.unwrap(), vec![]);
    tdb.cleanup().await;
}

/// An upgrade is written only over the image it was judged against too: one
/// judged on an image another upgrade has since replaced would put the old
/// image back (flow audit B14). An upgrade to the version installed
/// replaces nothing: it records where it was read, and keeps who approved
/// the installation, its runtime record and its versions.
#[tokio::test]
async fn an_upgrade_is_conditional_on_the_image_and_the_installed_version_replaces_nothing() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let argo = installation("acme", "argocd", "0000000001");
    db.install(&argo).await.unwrap();
    db.set_runtime_status(
        &argo.id,
        InstallationState::Enabled,
        0,
        RuntimeStatus::Running,
        "",
        Some(5_000),
    )
    .await
    .unwrap();
    let same = PluginUpgrade {
        image: argo.image.clone(),
        manifest: argo.manifest.clone(),
        manifest_sha256: argo.manifest_sha256.clone(),
        source: format!("github.com/acme/argocd//manifest.json@{}", "2".repeat(40)),
        source_connection: None,
        approved_by: "bob".into(),
        approved_at: 9_000,
        step_up_ref: None,
    };

    // Judged on another image: refused, nothing written.
    let other_image = UpgradeBase {
        image: format!("ghcr.io/acme/argocd@sha256:{}", "b".repeat(64)),
        ..UpgradeBase::of(&argo)
    };
    assert_eq!(
        db.upgrade_installation("acme", "argocd", &other_image, &same)
            .await,
        Err(PluginStoreError::Changed("argocd".into()))
    );
    assert_eq!(
        db.installation("acme", "argocd")
            .await
            .unwrap()
            .unwrap()
            .source,
        argo.source
    );

    // Judged on another recorded source: refused too. Whether recording a
    // source asks for a step-up is judged on the source read, so an
    // exempt upgrade cannot put back a source another one changed.
    let other_source = UpgradeBase {
        source: Some(format!(
            "github.com/acme/argocd//manifest.json@{}",
            "3".repeat(40)
        )),
        ..UpgradeBase::of(&argo)
    };
    assert_eq!(
        db.upgrade_installation("acme", "argocd", &other_source, &same)
            .await,
        Err(PluginStoreError::Changed("argocd".into()))
    );

    // The version installed: the source is recorded, nothing else moves.
    let done = db
        .upgrade_installation("acme", "argocd", &UpgradeBase::of(&argo), &same)
        .await
        .unwrap()
        .unwrap();
    assert!(!done.replaced);
    let now = db.installation("acme", "argocd").await.unwrap().unwrap();
    assert_eq!(done.installation, now);
    assert_eq!(now.source.as_deref(), Some(same.source.as_str()));
    assert_eq!((now.approved_by.as_str(), now.approved_at), ("amy", 1_000));
    assert_eq!(now.runtime_status, RuntimeStatus::Running);
    assert_eq!(now.probe_passed_at, Some(5_000));
    assert_eq!(now.state_version, 0);
    assert_eq!(db.installation_versions(&argo.id).await.unwrap(), vec![]);
    tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// DelegatedCallerHandles and the delegated-call journal (ADR-0086 §3, §4,
// migration 0112)
// ---------------------------------------------------------------------------

fn handle(id: &str, writes: u32, calls: u32, expires_at: i64) -> DelegatedCallerHandle {
    DelegatedCallerHandle {
        id: id.into(),
        installation_id: "0000000001".into(),
        org: "acme".into(),
        token_id: "t-amy".into(),
        operations: vec!["run.cancel".into(), "run.read".into()],
        writes_left: writes,
        calls_left: calls,
        created_at: 1_000,
        heartbeat_at: 1_000,
        expires_at,
    }
}

fn journal_entry(handle_id: &str, started_at: i64) -> DelegatedCallJournalEntry {
    DelegatedCallJournalEntry {
        installation_id: "0000000001".into(),
        org: "acme".into(),
        handle_id: handle_id.into(),
        caller_subject: "amy".into(),
        token_id: "t-amy".into(),
        token_kind: "oauth".into(),
        oauth_client: Some("https://claude.ai".into()),
        operation: "run.read".into(),
        method: "GET".into(),
        path: "/v1/runs/r1".into(),
        request_id: format!("req-{started_at}"),
        plugin_request_id: None,
        started_at,
    }
}

/// A handle is read back by its hash only. Each spend takes one call, and
/// one write for a write, in one statement that refuses at zero: a write
/// with no write left takes nothing and a read still goes through; at no
/// call left both are refused; past its expiry the handle is gone, not
/// exhausted. The sweep deletes expired handles only, and journal rows
/// older than the cut only; a journal row is finished with its status.
#[tokio::test]
async fn a_delegated_caller_handle_spends_to_zero_expires_and_is_swept() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let h = handle("h1", 1, 3, 10_000);
    db.put_delegated_caller_handle(&h, "hash-1").await.unwrap();
    db.put_delegated_caller_handle(&handle("h-old", 0, 50, 2_000), "hash-old")
        .await
        .unwrap();
    assert_eq!(
        db.delegated_caller_handle_by_hash("hash-1").await.unwrap(),
        Some(h)
    );
    assert_eq!(
        db.delegated_caller_handle_by_hash("h1").await.unwrap(),
        None
    );

    let counters = |id: &'static str| {
        let pool = tdb.pool.clone();
        async move {
            sqlx::query_as::<_, (i32, i32)>(
                "SELECT calls_left, writes_left FROM delegated_caller_handles WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    for (write, expected, left) in [
        (true, DelegatedCallSpend::Spent, (2, 0)),
        (true, DelegatedCallSpend::Exhausted, (2, 0)),
        (false, DelegatedCallSpend::Spent, (1, 0)),
        (false, DelegatedCallSpend::Spent, (0, 0)),
        (false, DelegatedCallSpend::Exhausted, (0, 0)),
    ] {
        assert_eq!(
            db.spend_delegated_caller_handle("h1", write, 5_000)
                .await
                .unwrap(),
            expected,
            "write={write}"
        );
        assert_eq!(counters("h1").await, left, "write={write}");
    }
    assert_eq!(
        db.spend_delegated_caller_handle("h1", false, 10_000)
            .await
            .unwrap(),
        DelegatedCallSpend::Gone
    );
    assert_eq!(
        db.spend_delegated_caller_handle("nope", false, 5_000)
            .await
            .unwrap(),
        DelegatedCallSpend::Gone
    );

    let old = db
        .journal_delegated_call(&journal_entry("h1", 1_000))
        .await
        .unwrap();
    let new = db
        .journal_delegated_call(&journal_entry("h1", 5_000))
        .await
        .unwrap();
    db.finish_delegated_call(new, 429, 5_001).await.unwrap();
    let finished: (Option<i32>, Option<i64>) =
        sqlx::query_as("SELECT status, finished_at FROM delegated_call_journal WHERE id = $1")
            .bind(new)
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(finished, (Some(429), Some(5_001)));

    assert_eq!(
        db.delete_expired_delegated_caller_handles(5_000)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        db.delegated_caller_handle_by_hash("hash-old")
            .await
            .unwrap(),
        None
    );
    assert!(db
        .delegated_caller_handle_by_hash("hash-1")
        .await
        .unwrap()
        .is_some());
    assert_eq!(db.prune_delegated_call_journal(5_000).await.unwrap(), 1);
    let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM delegated_call_journal")
        .fetch_all(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, vec![new]);
    assert_ne!(old, new);

    assert_eq!(
        db.delete_installation_delegated_caller_handles("0000000001")
            .await
            .unwrap(),
        1
    );
    tdb.cleanup().await;
}

/// A server before 0112 cannot read a manifest with `extensions`, so the
/// 0112 revert refuses while an installation's manifest has one and
/// changes nothing; once none does, it drops the two tables.
#[tokio::test]
async fn the_0112_revert_refuses_while_an_endpoint_plugin_is_installed() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let mut endpoint = installation("acme", "mcp", "0000000001");
    endpoint.manifest.extensions = vec![serde_json::from_value(serde_json::json!({
        "point": "endpoint",
        "path": "mcp",
        "operations": {
            "tools_list": {
                "match": { "method": "POST", "json": { "/method": "tools/list" } },
                "may": []
            }
        }
    }))
    .unwrap()];
    db.install(&endpoint).await.unwrap();
    db.install(&installation("acme", "argocd", "0000000002"))
        .await
        .unwrap();

    let table = |name: &'static str| {
        let pool = tdb.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT to_regclass($1)::text")
                .bind(name)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    let mut conn = tdb.pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT_0112).execute(&mut *conn).await;
    let err = refused.expect_err("the revert must refuse while an endpoint plugin is installed");
    assert!(
        err.to_string()
            .contains("uninstall it before reverting 0112"),
        "{err}"
    );
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);
    assert!(table("delegated_caller_handles").await.is_some());

    sqlx::query("UPDATE plugin_installations SET manifest = manifest - 'extensions'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT_0112).execute(&tdb.pool).await.unwrap();
    assert_eq!(table("delegated_caller_handles").await, None);
    assert_eq!(table("delegated_call_journal").await, None);
    tdb.cleanup().await;
}

const REVERT_0112: &str = include_str!("../../../rollback/0112_revert.sql");

fn frame_session(installation_id: &str, created_at: i64) -> scarab_plugin::PluginFrameSession {
    scarab_plugin::PluginFrameSession {
        installation_id: installation_id.into(),
        org: "acme".into(),
        run_id: "r1".into(),
        step: Some("deploy".into()),
        point: scarab_plugin::UiExtensionPoint::StepPanel,
        principal: "amy".into(),
        browser_session: "b".repeat(64),
        created_at,
        last_used_at: created_at,
        expires_at: created_at + scarab_plugin::FRAME_SESSION_MAX_LIFETIME_MS,
    }
}

/// A frame session reads back as stored, slides on use while live and not
/// after, and goes with the sweep once idle or past its lifetime, and with
/// its installation's uninstall.
#[tokio::test]
async fn a_frame_session_slides_on_use_and_is_swept_once_idle() {
    use scarab_plugin::{PluginFrameSessionStore, FRAME_SESSION_IDLE_MS};
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let s = frame_session("0000000001", 1_000);
    assert!(db.put_frame_session(&s, "t1", 8).await.unwrap());
    assert!(db
        .put_frame_session(&frame_session("0000000002", 1_000), "t2", 8)
        .await
        .unwrap());
    assert_eq!(db.frame_session("t1").await.unwrap(), Some(s.clone()));
    assert_eq!(db.frame_session("nope").await.unwrap(), None);

    let used = 1_000 + FRAME_SESSION_IDLE_MS - 1;
    assert!(db.touch_frame_session("t1", used).await.unwrap());
    assert_eq!(
        db.frame_session("t1").await.unwrap().unwrap().last_used_at,
        used
    );
    // t2 went idle: a use no longer revives it, and the sweep takes it.
    assert!(!db
        .touch_frame_session("t2", 1_000 + FRAME_SESSION_IDLE_MS)
        .await
        .unwrap());
    assert_eq!(
        db.delete_expired_frame_sessions(1_000 + FRAME_SESSION_IDLE_MS)
            .await
            .unwrap(),
        1
    );
    assert_eq!(db.frame_session("t2").await.unwrap(), None);
    assert!(db.frame_session("t1").await.unwrap().is_some());

    assert_eq!(
        db.delete_installation_frame_sessions("0000000001")
            .await
            .unwrap(),
        1
    );
    assert_eq!(db.frame_session("t1").await.unwrap(), None);
    tdb.cleanup().await;
}

/// One login session holds at most `max_live` live frame sessions of one
/// installation: a mint past it stores nothing, another installation and
/// another login session are counted apart, and one that went idle leaves
/// room again.
#[tokio::test]
async fn a_login_session_holds_a_bounded_number_of_live_frame_sessions_per_installation() {
    use scarab_plugin::{PluginFrameSessionStore, FRAME_SESSION_IDLE_MS};
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    for n in 0..3 {
        assert!(db
            .put_frame_session(&frame_session("0000000001", 1_000), &format!("t{n}"), 3)
            .await
            .unwrap());
    }
    assert!(!db
        .put_frame_session(&frame_session("0000000001", 1_000), "t3", 3)
        .await
        .unwrap());
    assert_eq!(db.frame_session("t3").await.unwrap(), None);
    // Another login session is counted apart.
    let other = scarab_plugin::PluginFrameSession {
        browser_session: "c".repeat(64),
        ..frame_session("0000000001", 1_000)
    };
    assert!(db.put_frame_session(&other, "t4", 3).await.unwrap());
    // Another installation of the same login session is counted apart.
    assert!(db
        .put_frame_session(&frame_session("0000000002", 1_000), "t6", 3)
        .await
        .unwrap());
    // Idle sessions do not count.
    let later = 1_000 + FRAME_SESSION_IDLE_MS;
    assert!(db
        .put_frame_session(&frame_session("0000000001", later), "t5", 3)
        .await
        .unwrap());
    tdb.cleanup().await;
}

/// The 0121 revert refuses while an installation's manifest, or a manifest
/// of its upgrade history, has `ui` (a server before it could not read
/// either), then drops the table once none does, and runs twice.
#[tokio::test]
async fn the_0121_revert_refuses_while_a_plugin_declares_ui() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let mut framed = installation("acme", "rollouts", "0000000001");
    framed
        .manifest
        .capabilities
        .push(PluginCapability::ContributeUi);
    framed.manifest.ui = vec![scarab_plugin::PluginUiContribution {
        point: scarab_plugin::UiExtensionPoint::StepPanel,
        tier: scarab_plugin::PluginUiTrustTier::Framed,
        entry: "step.html".into(),
        height: 300,
    }];
    db.install(&framed).await.unwrap();
    let table = || {
        let pool = tdb.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT to_regclass('plugin_frame_sessions')::text",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let mut conn = tdb.pool.acquire().await.unwrap();
    let refused = sqlx::raw_sql(REVERT_0121).execute(&mut *conn).await;
    let err = refused.expect_err("the revert must refuse while a plugin declares ui");
    assert!(
        err.to_string()
            .contains("uninstall it before reverting 0121"),
        "{err}"
    );
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);
    assert!(table().await.is_some());

    // An upgrade history row with `ui` refuses it too.
    let manifest_with_ui: serde_json::Value =
        sqlx::query_scalar("SELECT manifest FROM plugin_installations WHERE id = '0000000001'")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE plugin_installations SET manifest = manifest - 'ui'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO plugin_installation_versions
             (installation_id, image, manifest, manifest_sha256, approved_by, approved_at,
              replaced_by, replaced_at)
         VALUES ('0000000001', 'img', $1, $2, 'ada', 1, 'ada', 2)",
    )
    .bind(&manifest_with_ui)
    .bind("0".repeat(64))
    .execute(&tdb.pool)
    .await
    .unwrap();
    let mut conn = tdb.pool.acquire().await.unwrap();
    let err = sqlx::raw_sql(REVERT_0121)
        .execute(&mut *conn)
        .await
        .expect_err("the revert must refuse while a past manifest declares ui");
    assert!(
        err.to_string()
            .contains("uninstall it before reverting 0121"),
        "{err}"
    );
    sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
    drop(conn);
    assert!(table().await.is_some());
    sqlx::query("DELETE FROM plugin_installation_versions WHERE installation_id = '0000000001'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT_0121).execute(&tdb.pool).await.unwrap();
    sqlx::raw_sql(REVERT_0121)
        .execute(&tdb.pool)
        .await
        .expect("the revert runs twice");
    assert_eq!(table().await, None);
    tdb.cleanup().await;
}

const REVERT_0121: &str = include_str!("../../../rollback/0121_revert.sql");

/// `installation(org, name, id)` with a page and one link slot,
/// `dashboard`.
fn linked_installation(org: &str, name: &str, id: &str) -> PluginInstallation {
    let mut linked = installation(org, name, id);
    linked
        .manifest
        .capabilities
        .push(PluginCapability::ContributeUi);
    linked.manifest.ui = vec![scarab_plugin::PluginUiContribution {
        point: scarab_plugin::UiExtensionPoint::StepPanel,
        tier: scarab_plugin::PluginUiTrustTier::Framed,
        entry: "step.html".into(),
        height: 300,
    }];
    linked.manifest.links.insert(
        "dashboard".into(),
        scarab_plugin::LinkSlot {
            description: "The rollout".into(),
            prefill_from_connection: None,
            per_connection_of: None,
        },
    );
    linked
}

fn link_binding(installation_id: &str, slot: &str, base_url: &str) -> PluginLinkBinding {
    PluginLinkBinding {
        installation_id: installation_id.into(),
        slot: slot.into(),
        connection: "default".into(),
        base_url: base_url.into(),
        updated_by: "ada".into(),
        updated_at: 1,
    }
}

/// A link binding is stored only for a slot the installation's manifest
/// declares, read under the installation's lock: an undeclared slot and a
/// missing installation store nothing (`NotFound`), and an empty slot or a
/// base URL that is not http(s) is `Invalid`. A clear removes a row whether
/// or not its slot is still declared.
#[tokio::test]
async fn a_link_binding_is_stored_only_for_a_declared_slot() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&linked_installation("acme", "rollouts", "0000000001"))
        .await
        .unwrap();
    let id = "0000000001";
    db.put_link_binding(
        &link_binding(id, "dashboard", "https://argo.example"),
        &LinkSlotState::NeverSet,
    )
    .await
    .unwrap();
    assert_eq!(
        db.link_bindings(id).await.unwrap(),
        vec![link_binding(id, "dashboard", "https://argo.example")]
    );

    for (binding, why) in [
        (
            link_binding(id, "logs", "https://argo.example"),
            "undeclared slot",
        ),
        (
            link_binding("0000000009", "dashboard", "https://argo.example"),
            "no such installation",
        ),
    ] {
        let got = db
            .put_link_binding(&binding, &LinkSlotState::NeverSet)
            .await;
        assert!(
            matches!(got, Err(PluginStoreError::NotFound)),
            "{why}: {got:?}"
        );
    }
    for (binding, why) in [
        (link_binding(id, "", "https://argo.example"), "empty slot"),
        (link_binding(id, "dashboard", "ftp://argo.example"), "ftp"),
        (link_binding(id, "dashboard", "argo.example"), "no scheme"),
    ] {
        let got = db
            .put_link_binding(&binding, &LinkSlotState::NeverSet)
            .await;
        assert!(
            matches!(got, Err(PluginStoreError::Invalid(_))),
            "{why}: {got:?}"
        );
    }
    assert_eq!(db.link_bindings(id).await.unwrap().len(), 1);

    // A manifest without `links` declares no slot.
    db.install(&installation("acme", "plain", "0000000002"))
        .await
        .unwrap();
    let got = db
        .put_link_binding(
            &link_binding("0000000002", "dashboard", "https://argo.example"),
            &LinkSlotState::NeverSet,
        )
        .await;
    assert!(matches!(got, Err(PluginStoreError::NotFound)), "{got:?}");

    // A row whose slot is no longer declared is still cleared.
    sqlx::query(
        "INSERT INTO plugin_link_bindings
             (installation_id, slot, connection, base_url, updated_by, updated_at)
         VALUES ($1, 'logs', 'default', 'https://logs.example', 'ada', 1)",
    )
    .bind(id)
    .execute(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        db.delete_link_binding(id, "logs", "default").await.unwrap(),
        Some(link_binding(id, "logs", "https://logs.example"))
    );
    assert_eq!(
        db.delete_link_binding(id, "logs", "default").await.unwrap(),
        None
    );
    tdb.cleanup().await;
}

/// A set is written only over the slot as the caller read it: set, cleared
/// or never set, and its base URL. A stale read (a slot set, changed or
/// cleared since) is `Changed` and stores nothing. A clear keeps the slot's
/// last base URL, so the slot stands as cleared, not never set.
#[tokio::test]
async fn a_link_binding_is_written_only_over_the_slot_the_caller_read() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&linked_installation("acme", "rollouts", "0000000001"))
        .await
        .unwrap();
    let id = "0000000001";
    let a = link_binding(id, "dashboard", "https://a.example");
    let b = link_binding(id, "dashboard", "https://b.example");
    let set = |b: &PluginLinkBinding| LinkSlotState::Set(b.clone());
    let cleared = |url: &str| LinkSlotState::Cleared {
        last_base_url: url.into(),
    };
    let state = || async {
        db.link_slot_states(id)
            .await
            .unwrap()
            .remove(&("dashboard".to_string(), "default".to_string()))
            .unwrap_or(LinkSlotState::NeverSet)
    };
    assert_eq!(state().await, LinkSlotState::NeverSet);
    db.put_link_binding(&a, &LinkSlotState::NeverSet)
        .await
        .unwrap();
    assert_eq!(state().await, set(&a));

    // Read as never set, but set since; read with another URL; read as
    // cleared.
    for expected in [
        LinkSlotState::NeverSet,
        set(&b),
        cleared("https://a.example"),
    ] {
        let got = db.put_link_binding(&b, &expected).await;
        assert!(
            matches!(got, Err(PluginStoreError::Changed(_))),
            "{expected:?}: {got:?}"
        );
    }
    assert_eq!(db.link_bindings(id).await.unwrap(), vec![a.clone()]);

    // Read as it is: written. Who set it, and when, do not count.
    let read = LinkSlotState::Set(PluginLinkBinding {
        updated_by: "someone".into(),
        updated_at: 9,
        ..a.clone()
    });
    db.put_link_binding(&b, &read).await.unwrap();
    assert_eq!(db.link_bindings(id).await.unwrap(), vec![b.clone()]);

    // A clear keeps the last base URL: the slot stands as cleared.
    assert_eq!(
        db.delete_link_binding(id, "dashboard", "default")
            .await
            .unwrap(),
        Some(b.clone())
    );
    assert_eq!(db.link_bindings(id).await.unwrap(), vec![]);
    assert_eq!(state().await, cleared("https://b.example"));
    for expected in [LinkSlotState::NeverSet, set(&b)] {
        let got = db.put_link_binding(&a, &expected).await;
        assert!(
            matches!(got, Err(PluginStoreError::Changed(_))),
            "{expected:?}: {got:?}"
        );
    }
    db.put_link_binding(&a, &cleared("https://b.example"))
        .await
        .unwrap();
    assert_eq!(state().await, set(&a));

    // An uninstall takes the last base URLs with it.
    db.delete_link_binding(id, "dashboard", "default")
        .await
        .unwrap();
    assert!(db
        .uninstall("acme", "rollouts", "ada", 2, None)
        .await
        .unwrap()
        .is_some());
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM plugin_link_last_base_urls")
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
    assert_eq!(left, 0);
    tdb.cleanup().await;
}

/// The 0122 revert refuses while an installation's manifest, or a manifest
/// of its upgrade history, has `links` (a server before it could not read
/// either), then drops the bindings table once none does, and runs twice.
#[tokio::test]
async fn the_0122_revert_refuses_while_a_plugin_declares_links() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    db.install(&linked_installation("acme", "rollouts", "0000000001"))
        .await
        .unwrap();
    let table = || {
        let pool = tdb.pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>(
                "SELECT to_regclass('plugin_link_bindings')::text",
            )
            .fetch_one(&pool)
            .await
            .unwrap()
        }
    };
    let refuses_with = |why: &'static str, said: &'static str| {
        let pool = tdb.pool.clone();
        async move {
            let mut conn = pool.acquire().await.unwrap();
            let err = sqlx::raw_sql(REVERT_0122)
                .execute(&mut *conn)
                .await
                .expect_err(why);
            assert!(err.to_string().contains(said), "{why}: {err}");
            sqlx::raw_sql("ROLLBACK").execute(&mut *conn).await.unwrap();
        }
    };
    let refuses = |why: &'static str| refuses_with(why, "uninstall it before reverting 0122");

    // Newest first: 0123 keeps the links' last base URLs, and its revert
    // runs before this one.
    refuses_with(
        "the revert must refuse while 0123 is applied",
        "run 0123_revert.sql before reverting 0122",
    )
    .await;
    assert!(table().await.is_some());
    sqlx::raw_sql(REVERT_0124).execute(&tdb.pool).await.unwrap();
    sqlx::raw_sql(REVERT_0123).execute(&tdb.pool).await.unwrap();

    refuses("the revert must refuse while a plugin declares links").await;
    assert!(table().await.is_some());

    // An upgrade history row with `links` refuses it too.
    let manifest_with_links: serde_json::Value =
        sqlx::query_scalar("SELECT manifest FROM plugin_installations WHERE id = '0000000001'")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    sqlx::query("UPDATE plugin_installations SET manifest = manifest - 'links'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO plugin_installation_versions
             (installation_id, image, manifest, manifest_sha256, approved_by, approved_at,
              replaced_by, replaced_at)
         VALUES ('0000000001', 'img', $1, $2, 'ada', 1, 'ada', 2)",
    )
    .bind(&manifest_with_links)
    .bind("0".repeat(64))
    .execute(&tdb.pool)
    .await
    .unwrap();
    refuses("the revert must refuse while a past manifest declares links").await;
    assert!(table().await.is_some());

    sqlx::query("DELETE FROM plugin_installation_versions WHERE installation_id = '0000000001'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    sqlx::raw_sql(REVERT_0122).execute(&tdb.pool).await.unwrap();
    sqlx::raw_sql(REVERT_0122)
        .execute(&tdb.pool)
        .await
        .expect("the revert runs twice");
    assert_eq!(table().await, None);
    tdb.cleanup().await;
}

async fn last_base_urls(pool: &sqlx::PgPool) -> Option<Vec<(String, String, String)>> {
    let exists: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('plugin_link_last_base_urls')::text")
            .fetch_one(pool)
            .await
            .unwrap();
    exists?;
    Some(
        sqlx::query_as(
            "SELECT installation_id, slot, base_url FROM plugin_link_last_base_urls
              ORDER BY installation_id, slot",
        )
        .fetch_all(pool)
        .await
        .unwrap(),
    )
}

/// The revert drops the table and runs twice; a link bound while the
/// database is back at 0122 (as a 0.13.0 server binds it) gets its last base
/// URL when the migrator runs 0123 again, so a clear after the upgrade keeps
/// it.
#[tokio::test]
async fn migration_0123_remembers_the_links_bound_before_it_and_its_revert_runs_twice() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pool = tdb.pool.clone();
    let db = PostgresDb::with_pool(pool.clone());
    db.migrate().await.unwrap();
    assert_eq!(last_base_urls(&pool).await, Some(vec![]));
    sqlx::raw_sql(REVERT_0124).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT_0123).execute(&pool).await.unwrap();
    sqlx::raw_sql(REVERT_0123)
        .execute(&pool)
        .await
        .expect("the revert runs twice");
    assert_eq!(last_base_urls(&pool).await, None);
    let recorded: i64 =
        sqlx::query_scalar("SELECT count(*) FROM _sqlx_migrations WHERE version = 123")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(recorded, 0);

    for statement in [
        "INSERT INTO plugin_installation_names (org, name, installation_id, installed_at)
         VALUES ('acme', 'argocd', '0000000001', 0)",
        "INSERT INTO plugin_installations
             (org, name, id, plugin, image, manifest, manifest_sha256, state, approved_by,
              approved_at)
         VALUES ('acme', 'argocd', '0000000001', 'argocd', 'test@sha256:0', '{}', '0',
                 'enabled', 'ada', 0)",
        "INSERT INTO plugin_link_bindings (installation_id, slot, base_url, updated_by, updated_at)
         VALUES ('0000000001', 'dashboard', 'https://argo.example', 'ada', 1)",
    ] {
        sqlx::query(statement).execute(&pool).await.unwrap();
    }
    db.migrate().await.unwrap();
    assert_eq!(
        last_base_urls(&pool).await,
        Some(vec![(
            "0000000001".to_string(),
            "dashboard".to_string(),
            "https://argo.example".to_string(),
        )])
    );
    tdb.cleanup().await;
}

const REVERT_0122: &str = include_str!("../../../rollback/0122_revert.sql");
const REVERT_0123: &str = include_str!("../../../rollback/0123_revert.sql");
const REVERT_0124: &str = include_str!("../../../rollback/0124_revert.sql");

/// `linked_installation` with `argocd` holding several connections and the
/// link slot `dashboard` bound once per connection of it (ADR 0097 §11).
fn per_connection_installation(org: &str, name: &str, id: &str) -> PluginInstallation {
    let mut i = linked_installation(org, name, id);
    i.manifest.connections[0].multiple = true;
    i.manifest
        .links
        .get_mut("dashboard")
        .unwrap()
        .per_connection_of = Some("argocd".into());
    i
}

/// ADR 0097 §11: a link per connection is bound only for a connection that
/// is; removing the connection clears its link and forgets it, so a link
/// for a `qa` bound again asks for a step-up; an upgrade that takes
/// `per_connection_of` away is refused while a link of a name other than
/// `default` is bound. Kills: a link binding outliving its connection, a
/// new connection of the same name inheriting the old link's history, and
/// the upgrade guard missing.
#[tokio::test]
async fn removing_a_connection_clears_its_links_and_an_upgrade_cannot_strand_them() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let argo = per_connection_installation("acme", "argocd", "0000000001");
    db.install(&argo).await.unwrap();
    let id = "0000000001";
    let for_connection = |connection: &str, url: &str| PluginLinkBinding {
        connection: connection.into(),
        ..link_binding(id, "dashboard", url)
    };
    let bind = |connection: &str| PluginConnection {
        installation_id: id.into(),
        slot: "argocd".into(),
        name: connection.into(),
        base_url: format!("https://{connection}.argo.internal"),
        auth_scheme: PluginConnectionAuthScheme::Bearer,
        credential_ref: format!("pc-{connection}"),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 1,
        suspended: None,
    };

    // No connection `zz`: no link for it.
    let got = db
        .put_link_binding(
            &for_connection("zz", "https://zz.example"),
            &LinkSlotState::NeverSet,
        )
        .await;
    assert!(matches!(got, Err(PluginStoreError::NotFound)), "{got:?}");

    db.put_connection(&bind("qa")).await.unwrap();
    let qa = for_connection("qa", "https://qa.example");
    db.put_link_binding(&qa, &LinkSlotState::NeverSet)
        .await
        .unwrap();
    assert_eq!(db.link_bindings(id).await.unwrap(), vec![qa.clone()]);

    // Taking `per_connection_of` away strands `qa`'s link: refused.
    let mut plain = argo.manifest.clone();
    plain.links.get_mut("dashboard").unwrap().per_connection_of = None;
    let upgrade = PluginUpgrade {
        image: argo.image.clone(),
        manifest: plain,
        manifest_sha256: "1".repeat(64),
        source: format!("github.com/acme/argocd//manifest.json@{}", "2".repeat(40)),
        source_connection: None,
        approved_by: "bob".into(),
        approved_at: 9_000,
        step_up_ref: None,
    };
    let got = db
        .upgrade_installation("acme", "argocd", &UpgradeBase::of(&argo), &upgrade)
        .await;
    assert!(
        matches!(&got, Err(PluginStoreError::Conflict(m)) if m.contains("`qa`")),
        "{got:?}"
    );
    assert_eq!(db.link_bindings(id).await.unwrap(), vec![qa.clone()]);

    // Removing `qa` clears its link and forgets it.
    assert!(db
        .delete_connection(id, "argocd", "qa")
        .await
        .unwrap()
        .is_some());
    assert_eq!(db.link_bindings(id).await.unwrap(), vec![]);
    assert_eq!(
        db.link_slot_states(id)
            .await
            .unwrap()
            .remove(&("dashboard".to_string(), "qa".to_string())),
        None,
        "never set: a link for a new `qa` asks for a step-up"
    );
    // With no link of another name left, the upgrade goes through.
    assert!(db
        .upgrade_installation("acme", "argocd", &UpgradeBase::of(&argo), &upgrade)
        .await
        .unwrap()
        .is_some());
    tdb.cleanup().await;
}

/// Review re-check: an upgrade that drops a per-connection link slot with
/// its connection slot forgets the links of the connections that went,
/// last base URLs included, so a later manifest that declares both again
/// finds `(dashboard, qa)` never set and a link for a new `qa` asks for a
/// step-up. Kills: a dropped link slot's per-connection last base URLs kept.
#[tokio::test]
async fn an_upgrade_dropping_a_link_slot_with_its_connections_forgets_their_links() {
    let Some((tdb, db)) = migrated().await else {
        return;
    };
    let mut argo = per_connection_installation("acme", "argocd", "0000000001");
    argo.manifest.connections.push(ConnectionSlot {
        name: "github".into(),
        auth_schemes: vec!["bearer".into()],
        read_rules: vec![],
        multiple: false,
    });
    db.install(&argo).await.unwrap();
    let id = "0000000001";
    db.put_connection(&PluginConnection {
        installation_id: id.into(),
        slot: "argocd".into(),
        name: "qa".into(),
        base_url: "https://qa.argo.internal".into(),
        auth_scheme: PluginConnectionAuthScheme::Bearer,
        credential_ref: "pc-qa".into(),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 1,
        suspended: None,
    })
    .await
    .unwrap();
    db.put_link_binding(
        &PluginLinkBinding {
            connection: "qa".into(),
            ..link_binding(id, "dashboard", "https://qa.example")
        },
        &LinkSlotState::NeverSet,
    )
    .await
    .unwrap();

    let mut next = argo.manifest.clone();
    next.connections.retain(|s| s.name == "github");
    next.links.clear();
    let upgrade = PluginUpgrade {
        image: argo.image.clone(),
        manifest: next,
        manifest_sha256: "1".repeat(64),
        source: format!("github.com/acme/argocd//manifest.json@{}", "2".repeat(40)),
        source_connection: None,
        approved_by: "bob".into(),
        approved_at: 9_000,
        step_up_ref: None,
    };
    let upgraded = db
        .upgrade_installation("acme", "argocd", &UpgradeBase::of(&argo), &upgrade)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        upgraded.connection_credential_refs,
        vec!["pc-qa".to_string()]
    );
    assert_eq!(
        db.link_slot_states(id)
            .await
            .unwrap()
            .remove(&("dashboard".to_string(), "qa".to_string())),
        None,
        "never set: a link for a new `qa` asks for a step-up"
    );
    tdb.cleanup().await;
}
