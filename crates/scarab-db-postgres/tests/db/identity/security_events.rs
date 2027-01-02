//! ADR-0073 §7: the OrgSecurityEventLog against *real* Postgres — append-only
//! in the schema itself, and the three views (Org, own, install-wide) — and
//! the changes whose store writes the event with them. Skips cleanly when
//! `SCARAB_TEST_DATABASE_URL` is unset.

use std::fmt::Debug;
use std::time::Duration;

use crate::common::migrated_db;
use scarab_db_postgres::event_log::EventLog;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    api_token_hash, security_event_kind as kind, ApiToken, ApiTokenStore, Binding, BindingOrigin,
    ChangeRecord, ForkRunApproval, ForkRunApprovalStore, IdentityStore, LeakCheckLimits,
    LeakCheckLimitsStore, MemberGroup, MemberGroupError, MemberGroupStore, OAuthGrant, OAuthStore,
    OrgSecurityEventLog, Passkey, PasskeyStore, Placeholder, PrincipalTokenKind, ProviderIdentity,
    Role, Scope, SecurityEvent, SecurityEventFilter,
};
use scarab_plugin::{
    ConnectionSlot, ConnectionSuspension, InstallationState, PluginCapability, PluginConnection,
    PluginConnectionAuthScheme, PluginInstallation, PluginManifest, PluginStore, RequestRule,
    RuntimeStatus, DEFAULT_CONNECTION,
};
use scarab_policy::library::{
    content_hash, LibraryStore, LibraryVersion, LibraryYank, NewInstallation, Replaces, TrustGrant,
    TrustedSource,
};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentMaintainer,
    EnvironmentMaintainerStore, EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules,
    MaintainerGrant, OrgEnvironmentError,
};
use scarab_testkit::SeedRoles;

fn event(id: &str, org: Option<&str>, kind: &str, subject: &str) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: id.into(),
        org: org.map(str::to_string),
        at: 1_000,
        kind: kind.into(),
        subject: subject.into(),
        caller: "session:cookie".into(),
        op: Some("secret.put".into()),
        target: Some("org acme".into()),
        confirmation_id: Some("conf-1".into()),
        request_id: None,
        passkey_id: Some("pk-1".into()),
        session_hash: Some("sess-h".into()),
        detail: serde_json::json!({"status": 201}),
    }
}

fn ids(events: &[SecurityEvent]) -> Vec<&str> {
    events.iter().map(|e| e.id.as_str()).collect()
}

fn filter() -> SecurityEventFilter {
    SecurityEventFilter {
        limit: 100,
        ..Default::default()
    }
}

#[tokio::test]
async fn the_log_refuses_every_update_and_delete() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let e = event("e1", Some("acme"), kind::STEP_UP_CONFIRMED, "amy");
    let seq = db.append(&e).await.unwrap();
    let got = OrgSecurityEventLog::list(&db, &filter()).await.unwrap();
    assert_eq!(got, vec![SecurityEvent { seq, ..e }], "round-trips whole");

    for statement in [
        "UPDATE org_security_events SET kind = 'nothing.happened'",
        "UPDATE org_security_events SET detail = '{}' WHERE id = 'e1'",
        "DELETE FROM org_security_events WHERE id = 'e1'",
        "DELETE FROM org_security_events",
    ] {
        let err = sqlx::query(statement)
            .execute(&tdb.pool)
            .await
            .expect_err(statement);
        assert!(
            err.to_string().contains("append-only"),
            "{statement}: {err}"
        );
    }
    assert_eq!(
        OrgSecurityEventLog::list(&db, &filter()).await.unwrap()[0].kind,
        kind::STEP_UP_CONFIRMED,
        "nothing changed"
    );

    // An id is appended once.
    assert!(db
        .append(&event("e1", None, kind::STEP_UP_REFUSED, "amy"))
        .await
        .is_err());

    tdb.cleanup().await;
}

/// The Org log is the Org's own events plus Org-less events (passkeys,
/// confirmations) about its current members — never another Org's, never a
/// stranger's, never a revoked member's.
#[tokio::test]
async fn an_org_sees_its_events_and_its_members_passkey_events_only() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let bind = |subject: &str, scope: Scope| Binding {
        subject: subject.into(),
        scope,
        role: Role::Member,
    };
    // amy: member of acme. erin: a Project binding in acme. bob: globex only.
    // dave: was in acme, revoked (a tombstone).
    db.grant(
        &bind("amy", Scope::Org("acme".into())),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    db.grant(
        &bind(
            "erin",
            Scope::Project {
                org: "acme".into(),
                name: "web".into(),
            },
        ),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    db.grant(
        &bind("bob", Scope::Org("globex".into())),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    db.grant(
        &bind("dave", Scope::Org("acme".into())),
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    SeedRoles::revoke(&db, "dave", &Scope::Org("acme".into()))
        .await
        .unwrap();

    for e in [
        event("acme-op", Some("acme"), kind::OP_AUTHORISED, "amy"),
        event("globex-op", Some("globex"), kind::OP_AUTHORISED, "bob"),
        event("amy-enrolled", None, kind::PASSKEY_ENROLLED, "amy"),
        event("erin-confirmed", None, kind::STEP_UP_CONFIRMED, "erin"),
        event("bob-enrolled", None, kind::PASSKEY_ENROLLED, "bob"),
        event("cat-enrolled", None, kind::PASSKEY_ENROLLED, "cat"),
        event("dave-enrolled", None, kind::PASSKEY_ENROLLED, "dave"),
        // An acme event about a non-member is still acme's.
        event("acme-refused", Some("acme"), kind::STEP_UP_REFUSED, "cat"),
        // An Org-less OPERATION about a member is no Org's: only the
        // confirmation and passkey kinds follow a member into an Org's log.
        event("amy-orgless-op", None, kind::OP_AUTHORISED, "amy"),
    ] {
        db.append(&e).await.unwrap();
    }

    let acme = OrgSecurityEventLog::list(
        &db,
        &SecurityEventFilter {
            org: Some("acme".into()),
            ..filter()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ids(&acme),
        vec!["acme-refused", "erin-confirmed", "amy-enrolled", "acme-op"],
        "newest first"
    );

    let globex = OrgSecurityEventLog::list(
        &db,
        &SecurityEventFilter {
            org: Some("globex".into()),
            ..filter()
        },
    )
    .await
    .unwrap();
    assert_eq!(ids(&globex), vec!["bob-enrolled", "globex-op"]);

    // The own log: everything about one subject, Org or not.
    let amy = OrgSecurityEventLog::list(
        &db,
        &SecurityEventFilter {
            subject: Some("amy".into()),
            ..filter()
        },
    )
    .await
    .unwrap();
    assert_eq!(ids(&amy), vec!["amy-orgless-op", "amy-enrolled", "acme-op"]);

    // Install-wide: all of it.
    assert_eq!(
        OrgSecurityEventLog::list(&db, &filter())
            .await
            .unwrap()
            .len(),
        9
    );

    // Kinds, keyset pagination and the limit narrow any view.
    let enrolled = OrgSecurityEventLog::list(
        &db,
        &SecurityEventFilter {
            kinds: vec![kind::PASSKEY_ENROLLED.into()],
            ..filter()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        ids(&enrolled),
        vec![
            "dave-enrolled",
            "cat-enrolled",
            "bob-enrolled",
            "amy-enrolled"
        ]
    );
    let page = OrgSecurityEventLog::list(
        &db,
        &SecurityEventFilter {
            org: Some("acme".into()),
            before_seq: Some(acme[1].seq),
            limit: 1,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(ids(&page), vec!["amy-enrolled"]);

    tdb.cleanup().await;
}

/// The time range is `[from_at, to_at)`; `target_contains` ignores case and,
/// in an Org view, never matches an Org-less event (its target is redacted
/// there). Keyset pages over a filter neither repeat nor skip a row.
#[tokio::test]
async fn the_time_range_and_target_filters_narrow_every_page() {
    let Some(tdb) = migrated_db().await else {
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.grant(
        &Binding {
            subject: "amy".into(),
            scope: Scope::Org("acme".into()),
            role: Role::Member,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();

    let at = |id: &str, org: Option<&str>, kind: &str, at: i64, target: &str| SecurityEvent {
        at,
        target: Some(target.into()),
        ..event(id, org, kind, "amy")
    };
    for e in [
        at("t1", Some("acme"), kind::OP_AUTHORISED, 1_000, "acme/web/A"),
        at("t2", Some("acme"), kind::OP_AUTHORISED, 2_000, "acme/api/B"),
        at(
            "t3",
            None,
            kind::STEP_UP_CONFIRMED,
            3_000,
            "acme/web/HIDDEN",
        ),
        at(
            "t4",
            Some("globex"),
            kind::OP_AUTHORISED,
            3_500,
            "acme/web/C",
        ),
        at("t5", Some("acme"), kind::OP_AUTHORISED, 4_000, "ACME/WEB/D"),
        at("t6", Some("acme"), kind::OP_AUTHORISED, 5_000, "acme/web/E"),
    ] {
        db.append(&e).await.unwrap();
    }
    let acme = |f: SecurityEventFilter| SecurityEventFilter {
        org: Some("acme".into()),
        ..f
    };
    let dbr = &db;
    let list =
        |f: SecurityEventFilter| async move { OrgSecurityEventLog::list(dbr, &f).await.unwrap() };

    let ranged = list(acme(SecurityEventFilter {
        from_at: Some(2_000),
        to_at: Some(5_000),
        ..filter()
    }))
    .await;
    assert_eq!(
        ids(&ranged),
        vec!["t5", "t3", "t2"],
        "from inclusive, to exclusive"
    );

    let web = list(acme(SecurityEventFilter {
        target_contains: Some("Web".into()),
        ..filter()
    }))
    .await;
    assert_eq!(
        ids(&web),
        vec!["t6", "t5", "t1"],
        "case-insensitive; not the Org-less t3, not globex's t4"
    );
    // Install-wide there is no redaction: the Org-less event matches.
    let everywhere = list(SecurityEventFilter {
        target_contains: Some("hidden".into()),
        ..filter()
    })
    .await;
    assert_eq!(ids(&everywhere), vec!["t3"]);

    // Page the filtered Org view one row at a time.
    let mut seen = Vec::new();
    let mut before = None;
    loop {
        let page = list(acme(SecurityEventFilter {
            target_contains: Some("web".into()),
            before_seq: before,
            limit: 1,
            ..Default::default()
        }))
        .await;
        let Some(last) = page.last() else { break };
        before = Some(last.seq);
        seen.extend(page.iter().map(|e| e.id.clone()));
    }
    assert_eq!(seen, vec!["t6", "t5", "t1"]);

    tdb.cleanup().await;
}

// ---------------------------------------------------------------------------
// Changes whose store writes the event with them.
// ---------------------------------------------------------------------------

/// Changes that stand without their event, in the order [`run`] can make them
/// in one database: an uninstall after the changes to the plugin.
const KEPT_WITHOUT_EVENT: [&str; 15] = [
    "token.revoke",
    "oauth.grant.revoke",
    "oauth.loopback_redirects.off",
    "fork_run_approval.tighten",
    "passkey.remove",
    "plugin.kill",
    "plugin_connection.suspend",
    "plugin.uninstall",
    "library.yank",
    "library.remove",
    "library.untrust",
    "privilege_grant.delete",
    "baseline.tighten",
    "maintainer.revoke",
    "group_member.remove",
];

/// Changes that are not made unless their event is.
const REFUSED_WITHOUT_EVENT: [&str; 4] = [
    "oauth.loopback_redirects.on",
    "plugin.enable",
    "plugin_connection.resume",
    "baseline.loosen",
];

const INSTALLATION: &str = "0000000001";
const LIBRARY: &str = "kind: library\nsteps: [{id: a, image: busybox}]\n";
const SOURCE: &str = "github.com/acme/libs//deploy.yaml";
const GROUP: &str = "~g_00000000000000000000000000000001";

fn strict() -> EnvironmentProtectionRules {
    EnvironmentProtectionRules {
        require_reason: true,
        ..Default::default()
    }
}

fn text(e: impl Debug) -> String {
    format!("{e:?}")
}

/// A database with one of each thing [`run`] changes, and the person who
/// maintains `prod` and is in the group.
async fn world() -> Option<(crate::common::TestDb, PostgresDb, String)> {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    let bob = ProviderIdentity {
        provider: "github".into(),
        external_id: "12".into(),
        handle: "bob".into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let bob = db
        .sign_in(&bob, "github:bob", Placeholder::Never, 1)
        .await
        .unwrap()
        .id;
    let member = Binding {
        subject: bob.clone(),
        scope: Scope::Org("acme".into()),
        role: Role::Viewer,
    };
    SeedRoles::grant(&db, &member, BindingOrigin::Native)
        .await
        .unwrap();

    let token = ApiToken {
        id: "t1".into(),
        name: "ci".into(),
        owner_subject: "amy".into(),
        scope: Scope::Org("acme".into()),
        role: Role::Member,
        expires_at: 10_000,
        created_by: "amy".into(),
        created_at: 1_000,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    };
    ApiTokenStore::put(&db, &token, &api_token_hash("scarab_pat_ci"))
        .await
        .unwrap();
    for (id, loopback) in [("g-https", false), ("g-loopback", true)] {
        let grant = OAuthGrant {
            id: id.into(),
            org: "acme".into(),
            installation_id: "0000000009".into(),
            endpoint_path: Some("mcp".into()),
            resource: "https://ci.example.com/mcp".into(),
            client_id: "https://claude.ai/client".into(),
            client_host: "claude.ai".into(),
            principal_subject: "amy".into(),
            operations: vec!["run.read".into()],
            role: Role::Member,
            created_at: 100,
            last_used_at: 100,
            expires_at: 1_000_000,
            generation: 0,
            rotated_at: None,
            access_token_id: None,
            retried: false,
            revoked_at: None,
            revoked_reason: None,
            loopback_redirect: Some(loopback),
        };
        assert!(db.put_oauth_grant(&grant).await.unwrap());
    }
    let passkey = Passkey {
        id: "pk1".into(),
        principal: "amy".into(),
        credential_id: b"cred-1".to_vec(),
        public_key_cose: vec![0xa5, 1, 2],
        alg: -7,
        sign_count: 0,
        label: "laptop".into(),
        transports: vec![],
        aaguid: None,
        backup_eligible: false,
        backup_state: false,
        created_at: 100,
        created_session_hash: "sess-enroll".into(),
        last_used_at: None,
        clone_suspected_at: None,
        user_handle: None,
    };
    PasskeyStore::insert(&db, &passkey).await.unwrap();

    PluginStore::install(&db, &installation()).await.unwrap();
    db.put_connection(&PluginConnection {
        installation_id: INSTALLATION.into(),
        slot: "argocd".into(),
        name: DEFAULT_CONNECTION.into(),
        base_url: "https://argocd.example.com".into(),
        auth_scheme: PluginConnectionAuthScheme::Bearer,
        credential_ref: "pc-1".into(),
        ca_pem: None,
        updated_by: "amy".into(),
        updated_at: 2_000,
        suspended: None,
    })
    .await
    .unwrap();

    let version = LibraryVersion {
        repository_id: None,
        org: "acme".into(),
        content_hash: content_hash(LIBRARY),
        content: LIBRARY.into(),
        source: format!("{SOURCE}@aaaa"),
        name: "acme::libs::deploy".into(),
        fetched_by: "amy".into(),
        fetched_at: 1_000,
        requested_ref: None,
        resolved_commit: "aaaa".into(),
    };
    db.put_version(&version).await.unwrap();
    let new = NewInstallation {
        org: "acme".into(),
        name: "acme::libs::deploy".into(),
        content_hash: content_hash(LIBRARY),
        installed_by: "amy".into(),
        installed_at: 1_000,
        step_up_ref: None,
        requested_ref: None,
        resolved_commit: String::new(),
    };
    LibraryStore::install(&db, &new, &Replaces::Nothing)
        .await
        .unwrap();
    for grant in [TrustGrant::ForgeCredentials, TrustGrant::BuildSandbox] {
        db.trust_source(&TrustedSource {
            repository_id: None,
            org: "acme".into(),
            source: SOURCE.into(),
            grant,
            trusted_by: "amy".into(),
            trusted_at: 1_000,
            step_up_ref: None,
        })
        .await
        .unwrap();
    }

    sqlx::query(
        "INSERT INTO org_environments (id, org, name, created_at, updated_at, updated_by)
         VALUES ($1, 'acme', 'prod', 1, 1, 'seed')",
    )
    .bind(scarab_testkit::environment_id_for("acme", "prod").as_str())
    .execute(&tdb.pool)
    .await
    .unwrap();
    let grant = EnvironmentProjectPrivilegeGrant {
        org: "acme".into(),
        environment: "prod".into(),
        project: "web".into(),
        privileged_images: vec![],
        permit_k8s_overlay: true,
    };
    let change = EnvironmentGovernanceChange::ProjectPrivilegeGrant {
        grant: &grant,
        expected: None,
    };
    db.change_environment_governance(change, "amy", 1_000, None)
        .await
        .unwrap();
    let maintainer = EnvironmentMaintainer {
        principal: bob.clone(),
        granted_by: "amy".into(),
        granted_at: 1_000,
    };
    let seeded = |id: &str| event(id, Some("acme"), "test.seeded", "amy");
    assert_eq!(
        db.grant_maintainer("acme", "prod", &maintainer, &seeded("s1"))
            .await
            .unwrap(),
        MaintainerGrant::Granted
    );
    let group = MemberGroup {
        id: GROUP.into(),
        org: "acme".into(),
        name: "release".into(),
        created_by: "amy".into(),
        created_at: 1,
        members: Vec::new(),
    };
    db.create_group(&group, &seeded("s2")).await.unwrap();
    let people = [bob.clone()];
    db.add_group_members("acme", GROUP, &people, "amy", 5, &seeded("s3"))
        .await
        .unwrap();
    Some((tdb, db, bob))
}

fn installation() -> PluginInstallation {
    PluginInstallation {
        id: INSTALLATION.into(),
        org: "acme".into(),
        name: "argocd".into(),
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
        },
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
        approved_at: 1_000,
        killed_by: None,
        killed_at: None,
        storage: None,
    }
}

/// Make the change `op` with `record`. `Ok(false)`: it changed nothing, for
/// what it asks for is so already.
async fn run(
    db: &PostgresDb,
    bob: &str,
    op: &str,
    record: Option<&ChangeRecord>,
) -> Result<bool, String> {
    let loopback = |allowed: bool| async move {
        db.set_loopback_redirects("acme", allowed, !allowed, "amy", 2_000, record)
            .await
            .map(|set| set.changed)
            .map_err(text)
    };
    let plugin = |state: InstallationState| async move {
        let state_now = || async {
            let sql = "SELECT state FROM plugin_installations WHERE id = $1";
            let stored: String = sqlx::query_scalar(sql)
                .bind(INSTALLATION)
                .fetch_one(db.pool_for_tests())
                .await
                .unwrap();
            stored
        };
        let before = state_now().await;
        db.set_installation_state("acme", "argocd", state, "amy", 2_000, record)
            .await
            .map_err(text)?;
        Ok::<bool, String>(before != state_now().await)
    };
    let connection = |suspended: Option<ConnectionSuspension>| async move {
        let before = db
            .connection(INSTALLATION, "argocd", DEFAULT_CONNECTION)
            .await
            .unwrap();
        let after = db
            .set_connection_suspended(
                INSTALLATION,
                "argocd",
                DEFAULT_CONNECTION,
                suspended.as_ref(),
                record,
            )
            .await
            .map_err(text)?;
        Ok::<bool, String>(before != after)
    };
    let baseline = |from: EnvironmentProtectionRules, to: EnvironmentProtectionRules| async move {
        let change = EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &to,
            expected: Some(&from),
        };
        match db
            .change_environment_governance(change, "amy", 2_000, record)
            .await
        {
            Ok(_) => Ok(true),
            Err(OrgEnvironmentError::Conflict(_)) => Ok(false),
            Err(e) => Err(text(e)),
        }
    };
    // These take their event whatever comes of it.
    let unrecorded = event("unrecorded", Some("acme"), kind::OP_COMPLETED, "amy");
    let own = record.map_or(&unrecorded, |r| &r.event);
    match op {
        "token.revoke" => ApiTokenStore::revoke(db, "t1", 2_000, record)
            .await
            .map_err(text),
        "oauth.grant.revoke" => db
            .revoke_oauth_grant("g-https", "disconnected", 2_000, record)
            .await
            .map(|gone| gone.is_some())
            .map_err(text),
        "oauth.loopback_redirects.off" => loopback(false).await,
        "oauth.loopback_redirects.on" => loopback(true).await,
        "fork_run_approval.tighten" => {
            let (from, to) = (ForkRunApproval::AgentStarted, ForkRunApproval::All);
            db.put_fork_run_approval("acme", from, to, "amy", 2_000, record)
                .await
                .map_err(text)
        }
        "passkey.remove" => PasskeyStore::remove(db, "amy", "pk1", record)
            .await
            .map_err(text),
        "plugin.kill" => plugin(InstallationState::Killed).await,
        "plugin.enable" => plugin(InstallationState::Enabled).await,
        "plugin_connection.suspend" => {
            connection(Some(ConnectionSuspension {
                by: "amy".into(),
                at: 2_000,
            }))
            .await
        }
        "plugin_connection.resume" => connection(None).await,
        "plugin.uninstall" => db
            .uninstall("acme", "argocd", "amy", 2_000, record)
            .await
            .map(|gone| gone.is_some())
            .map_err(text),
        "library.yank" => {
            let before = db.yanks("acme").await.unwrap().len();
            let yank = LibraryYank {
                org: "acme".into(),
                content_hash: content_hash(LIBRARY),
                reason: "broken".into(),
                yanked_by: "amy".into(),
                yanked_at: 2_000,
            };
            db.yank(&yank, record).await.map_err(text)?;
            Ok(db.yanks("acme").await.unwrap().len() > before)
        }
        "library.remove" => {
            let installed = LibraryStore::installation(db, "acme", "acme::libs::deploy")
                .await
                .unwrap();
            let id = installed.map_or("gone".to_string(), |i| i.id);
            LibraryStore::remove(db, "acme", &id, record)
                .await
                .map(|gone| gone.is_some())
                .map_err(text)
        }
        "library.untrust" => {
            let grants = [TrustGrant::ForgeCredentials, TrustGrant::BuildSandbox];
            db.untrust_source("acme", SOURCE, &grants, record)
                .await
                .map(|gone| !gone.is_empty())
                .map_err(text)
        }
        "privilege_grant.delete" => db
            .delete_environment_project_privilege_grant("acme", "prod", "web", record)
            .await
            .map_err(text),
        "baseline.tighten" => baseline(Default::default(), strict()).await,
        "baseline.loosen" => baseline(strict(), Default::default()).await,
        "maintainer.revoke" => db
            .revoke_maintainer("acme", "prod", bob, own)
            .await
            .map_err(text),
        "group_member.remove" => db
            .remove_group_member("acme", GROUP, bob, own)
            .await
            .map_err(text),
        "group.delete" => match db.delete_group("acme", GROUP, own).await {
            Ok(()) => Ok(true),
            Err(MemberGroupError::NotFound) => Ok(false),
            Err(e) => Err(text(e)),
        },
        other => panic!("no change `{other}`"),
    }
}

/// The event of the change `op`, `id`.
fn change_of(op: &str, id: &str) -> SecurityEvent {
    SecurityEvent {
        op: Some(op.into()),
        detail: serde_json::json!({}),
        ..event(id, Some("acme"), kind::OP_COMPLETED, "amy")
    }
}

/// Every event of the change `op`, oldest first.
async fn events_of(db: &PostgresDb, op: &str) -> Vec<SecurityEvent> {
    let mut all = OrgSecurityEventLog::list(db, &filter()).await.unwrap();
    all.retain(|e| e.op.as_deref() == Some(op));
    all.reverse();
    all
}

/// A change its store records leaves one event, with what the store alone
/// knows in its detail, and the same change again, which changes nothing,
/// leaves none. Kills: an event written before the check that there is
/// something to change; one left out of a store's transaction; an untrust
/// that writes one for each grant.
#[tokio::test]
async fn a_change_and_its_event_are_written_once() {
    let Some((tdb, db, bob)) = world().await else {
        return;
    };
    // The leak limits' store writes what it is given: the handler finds that
    // they do not change.
    let limits = LeakCheckLimits {
        per_hour: 1,
        per_day: 2,
    };
    let record = ChangeRecord::best_effort(change_of("leak_checks.limits", "limits"));
    db.put_leak_check_limits("acme", limits, "amy", 2_000, Some(&record))
        .await
        .unwrap();

    for op in KEPT_WITHOUT_EVENT.into_iter().chain(["group.delete"]) {
        for (id, changes) in [("first", true), ("again", false)] {
            let record = ChangeRecord::best_effort(change_of(op, &format!("{op}-{id}")));
            let changed = run(&db, &bob, op, Some(&record)).await.expect(op);
            assert_eq!(changed, changes, "{op}, {id}");
            let events = events_of(&db, op).await;
            assert_eq!(ids(&events), [format!("{op}-first")], "{op}, {id}");
        }
    }

    for (op, detail) in [
        (
            "leak_checks.limits",
            serde_json::json!({ "old": LeakCheckLimits::default().as_detail() }),
        ),
        (
            "oauth.loopback_redirects.off",
            serde_json::json!({ "grants_revoked": 1 }),
        ),
        (
            "library.remove",
            serde_json::json!({ "library": "acme::libs::deploy" }),
        ),
        (
            "library.untrust",
            serde_json::json!({ "grants_removed": ["forge_credentials", "build_sandbox"] }),
        ),
    ] {
        assert_eq!(events_of(&db, op).await[0].detail, detail, "{op}");
    }
    tdb.cleanup().await;
}

/// A log that takes no event: a change that takes something away is made all
/// the same, and one that gives something back is not, its row left as it
/// was. Kills: the savepoint gone, so that a failed append undoes a revoke or
/// a kill; a loosening made without its event; an event lost and not counted, or
/// one counted although its change was refused.
#[tokio::test]
async fn a_log_that_refuses_an_event_keeps_a_tightening_and_refuses_a_loosening() {
    let Some((tdb, db, bob)) = world().await else {
        return;
    };
    for op in [
        "oauth.loopback_redirects.off",
        "plugin.kill",
        "plugin_connection.suspend",
        "baseline.tighten",
    ] {
        assert!(run(&db, &bob, op, None).await.expect(op), "{op}");
    }
    for statement in [
        "CREATE FUNCTION test_refuse_event() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN RAISE EXCEPTION 'injected: the log takes nothing'; END $$",
        "CREATE TRIGGER test_refuse_event BEFORE INSERT ON org_security_events
         FOR EACH ROW EXECUTE FUNCTION test_refuse_event()",
    ] {
        sqlx::query(statement).execute(&tdb.pool).await.unwrap();
    }

    let lost = EventLog::Security.lost();
    for op in REFUSED_WITHOUT_EVENT {
        let record = ChangeRecord::required(change_of(op, op));
        let refused = run(&db, &bob, op, Some(&record)).await.expect_err(op);
        assert!(refused.contains("injected"), "{op}: {refused}");
        // There is still something to change, so nothing was.
        assert!(run(&db, &bob, op, None).await.expect(op), "{op}");
    }
    assert_eq!(
        EventLog::Security.lost(),
        lost,
        "a refused change loses none"
    );
    for (n, op) in (1..).zip(KEPT_WITHOUT_EVENT.into_iter().chain(["group.delete"])) {
        let record = ChangeRecord::best_effort(change_of(op, op));
        assert!(run(&db, &bob, op, Some(&record)).await.expect(op), "{op}");
        assert_eq!(EventLog::Security.lost(), lost + n, "{op}");
        assert!(!run(&db, &bob, op, None).await.expect(op), "{op} is made");
        assert!(events_of(&db, op).await.is_empty(), "{op}");
    }
    tdb.cleanup().await;
}

/// The connection dies at the append, as in a failover: the revoke answers with
/// an error, nothing is revoked, and no event is counted as lost.
/// Kills: the count, and the log's "a change is made", before the rollback to
/// the savepoint is known to have worked.
#[tokio::test]
async fn a_change_that_dies_with_its_connection_counts_no_lost_event() {
    let Some((tdb, db, bob)) = world().await else {
        return;
    };
    for statement in [
        "CREATE FUNCTION test_die_at_event() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); RETURN NEW; END $$",
        "CREATE TRIGGER test_die_at_event BEFORE INSERT ON org_security_events
         FOR EACH ROW EXECUTE FUNCTION test_die_at_event()",
    ] {
        sqlx::query(statement).execute(&tdb.pool).await.unwrap();
    }
    let lost = EventLog::Security.lost();
    let record = ChangeRecord::best_effort(change_of("token.revoke", "revoke"));
    let died = run(&db, &bob, "token.revoke", Some(&record)).await;
    assert!(died.is_err(), "{died:?}");
    assert_eq!(EventLog::Security.lost(), lost, "nothing was revoked");
    // It was not: this one revokes it.
    assert!(run(&db, &bob, "token.revoke", None).await.unwrap());
    tdb.cleanup().await;
}

/// While another session holds the log, a revoke answers without its event,
/// and an append of the guard's fails instead of holding a connection.
/// Kills: an append with no lock timeout.
#[tokio::test]
async fn a_locked_log_holds_up_neither_a_revoke_nor_an_append() {
    let Some((tdb, db, bob)) = world().await else {
        return;
    };
    let mut holder = tdb.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE org_security_events IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *holder)
        .await
        .unwrap();

    let record = ChangeRecord::best_effort(change_of("token.revoke", "revoke"));
    let guards = change_of("secret.delete", "append");
    let both = async {
        tokio::join!(
            run(&db, &bob, "token.revoke", Some(&record)),
            db.append(&guards)
        )
    };
    let (revoked, appended) = tokio::time::timeout(Duration::from_secs(30), both)
        .await
        .expect("both answer while the log is held");
    assert_eq!(revoked, Ok(true));
    assert!(appended.is_err(), "{appended:?}");

    holder.rollback().await.unwrap();
    assert!(!run(&db, &bob, "token.revoke", None).await.unwrap());
    for op in ["token.revoke", "secret.delete"] {
        assert!(events_of(&db, op).await.is_empty(), "{op}");
    }
    tdb.cleanup().await;
}
