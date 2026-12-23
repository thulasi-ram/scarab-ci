//! `scarab-server config check` (ADR-0101 §5) on a real Postgres: what it
//! prints, what it fails on, and that it only reads.

use scarab_db_postgres::PostgresDb;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_server::config::{connections_from_env, org_settings_from_env};
use scarab_server::forge::connections_config::{keep, provision, ProvisionError};
use scarab_server::serve::boot::apply_org_settings;
use scarab_server::serve::config_check::{check, Checked, Database};
use scarab_testkit::FakeSecrets;

use crate::common::{fresh_db, fresh_pg};

const NOW: i64 = 1_800_000_000_000;

/// The two blocks as the hook Job of an upgrade gets them.
struct Values {
    org_settings: String,
    connections: String,
}

impl Values {
    /// acme's Environments, a YAML flow list, and no connection.
    fn environments(list: &str) -> Self {
        Self {
            org_settings: format!("org_settings: [{{org: acme, environments: [{list}]}}]"),
            connections: String::new(),
        }
    }

    fn env(&self, key: &str) -> Option<String> {
        match key {
            "SCARAB_ORG_SETTINGS" => Some(self.org_settings.clone()),
            "SCARAB_CONNECTIONS" => Some(self.connections.clone()),
            _ => None,
        }
    }

    async fn check(&self, url: Option<&str>) -> Checked {
        self.check_as(url, false).await
    }

    /// As `helm upgrade` runs it when `must_compare`.
    async fn check_as(&self, url: Option<&str>, must_compare: bool) -> Checked {
        let database = Database {
            url,
            reach: std::time::Duration::from_secs(2),
            must_compare,
        };
        check(&|k: &str| self.env(k), &database, NOW).await
    }

    /// What the server's start does with the same values.
    async fn start(&self, db: &PostgresDb) -> Result<(), String> {
        let env = |k: &str| match k {
            "FORGEJO_TOKEN" => Some("token".to_string()),
            k => self.env(k),
        };
        let connections = connections_from_env(&env).unwrap();
        match &connections {
            Some(declared) => provision(db, &FakeSecrets::new(), declared).await,
            None => keep(db).await,
        }
        .map_err(|e: ProvisionError| e.to_string())?;
        let settings = org_settings_from_env(&env).unwrap();
        apply_org_settings(db, settings.as_ref(), "0.28.0", None, NOW).await
    }
}

const PROD: &str = "{name: prod, approvers: [], protection: {allowed_refs: []}}";

fn prod(more: &str) -> String {
    format!("{{name: prod, approvers: [], protection: {{allowed_refs: []}}, {more}}}")
}

fn says(lines: &[String], part: &str) -> bool {
    lines.iter().any(|l| l.contains(part))
}

/// An upgrade's life: the first values, a clash with the UI, a take-over, an
/// edit made while an older version ran, a release. The check and the start
/// agree on each. Mutations killed: a clash that passes; an outside edit
/// that passes; the connections left out of the check.
#[tokio::test]
async fn the_check_says_what_the_start_does() {
    let Some((tdb, db)) = fresh_pg().await else {
        return;
    };
    let url = tdb.url();
    let url = Some(url.as_str());
    let first = Values {
        org_settings: format!(
            "org_settings: [{{org: acme, environments: [{PROD}], project_policies: [{{project: \
             web, policies: [{{name: argo-may-run, checkpoint: run.create, setting: \
             {{plugins_allowed: {{installations: [argo]}}}}}}]}}]}}]"
        ),
        connections: "connections: [{id: forgejo-main, kind: forgejo, base_url: \
                      'https://git.example.com', credential: {env: FORGEJO_TOKEN}, repos: \
                      [acme/web]}]"
            .into(),
    };
    let got = first.check(url).await;
    assert_eq!(got.failures, [""; 0], "{got:?}");
    for part in [
        "1 Environment, 1 Policy and 1 forge connection",
        "Forge connection `forgejo-main` is created",
        "acme: Environment `prod` is created",
        "acme: Policy `argo-may-run` of project `web` is created",
    ] {
        assert!(says(&got.notes, part), "{part}: {got:?}");
    }
    // The connection's repository makes the org and the project.
    assert!(!says(&got.notes, "does not exist"), "{got:?}");
    assert!(!says(&got.notes, "has no project"), "{got:?}");
    first.start(&db).await.unwrap();
    let got = first.check(url).await;
    assert!(says(&got.notes, "are as the configuration says"), "{got:?}");

    // The UI has `live`, and a connection of the id the values take.
    sqlx::query(
        "INSERT INTO org_environments (id, org, name, created_at, updated_at, updated_by)
         VALUES ('en' || repeat('l', 24), 'acme', 'live', 1, 1, 'amy')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    db.put_connection(&ForgeConnection {
        id: "by-hand".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://git.example.com".into(),
        credential_ref: "x".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let live = "{name: live, approvers: [], protection: {allowed_refs: []}}";
    let mut clash = Values::environments(&format!("{PROD}, {live}"));
    clash.connections = "connections: [{id: by-hand, kind: forgejo, org: acme, base_url: \
                         'https://git.example.com', credential: {env: FORGEJO_TOKEN}}]"
        .into();
    let got = clash.check(url).await;
    assert_eq!(got.failures.len(), 2, "{got:?}");
    assert!(says(&got.failures, "`by-hand`"), "{got:?}");
    assert!(
        says(&got.failures, "Environment `live` exists in the UI"),
        "{got:?}"
    );
    assert!(
        got.failures.iter().all(|l| !l.contains('\n')),
        "one line each: {got:?}"
    );
    clash.start(&db).await.unwrap_err();

    // Handed over.
    let live = live.replace("name: live", "name: live, take_over: true");
    let live = live.replace("approvers: []", "approvers: [{kind: group, name: release}]");
    let both = Values::environments(&format!("{PROD}, {live}"));
    let got = both.check(url).await;
    assert_eq!(got.failures, [""; 0], "{got:?}");
    assert!(
        says(&got.notes, "Environment `live` is taken over"),
        "{got:?}"
    );
    // These values have no list of connections, so the one from before stays.
    let connections_kept = "They are: forgejo-main";
    assert!(says(&got.notes, connections_kept), "{got:?}");
    both.start(&db).await.unwrap();
    let owned = db.config_owned_connection_ids().await.unwrap();
    assert_eq!(owned, ["forgejo-main"]);
    let mut none = Values::environments(&format!("{PROD}, {live}"));
    none.connections = "connections: []".into();
    let got = none.check(url).await;
    assert!(!says(&got.notes, connections_kept), "{got:?}");
    assert!(
        says(&got.notes, "`forgejo-main` is no longer in the config"),
        "{got:?}"
    );

    // A server of an older version let someone edit it; the start would undo
    // that, so the check fails until the entry accepts it.
    sqlx::query("UPDATE org_environments SET description = 'by hand' WHERE name = 'prod'")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let got = both.check(url).await;
    assert_eq!(got.failures.len(), 1, "{got:?}");
    assert!(says(&got.failures, "`prod` was changed since"), "{got:?}");
    let accepted = Values::environments(&prod("take_over: true"));
    let got = accepted.check(url).await;
    assert_eq!(got.failures, [""; 0], "{got:?}");
    assert!(says(&got.notes, "`prod` was changed since"), "{got:?}");
    assert!(
        says(
            &got.notes,
            "Environment `live` is no longer in the configuration"
        ),
        "{got:?}"
    );
    // Nothing finds its group once the chart's record is gone.
    assert!(
        says(
            &got.notes,
            "Environment `live` keeps the approver `release` (group)"
        ),
        "{got:?}"
    );
    tdb.cleanup().await;
}

/// No variable is not an empty list: a server or a check without org
/// settings changes nothing and says what is left, a file without the list
/// refuses, and only an empty list hands the items back.
#[tokio::test]
async fn only_an_empty_list_releases() {
    let Some((tdb, db)) = fresh_pg().await else {
        return;
    };
    let url = tdb.url();
    let url = Some(url.as_str());
    let text = |org_settings: &str| Values {
        org_settings: org_settings.into(),
        connections: String::new(),
    };
    let owned = || async {
        let items = scarab_org_settings::ChartItemStore::chart_items(&*db, "acme").await;
        items.unwrap().len()
    };
    let got = text("").check(url).await;
    assert!(!says(&got.notes, "is set"), "nothing to say yet: {got:?}");
    Values::environments(PROD).start(&db).await.unwrap();

    let got = text("").check(url).await;
    assert_eq!(got.failures, [""; 0], "{got:?}");
    assert!(
        says(&got.notes, "They are: acme: Environment `prod`"),
        "{got:?}"
    );
    text("").start(&db).await.unwrap();
    assert_eq!(owned().await, 1);

    for bad in ["# no list\n", "org_settings:"] {
        let got = text(bad).check(url).await;
        assert_eq!(got.failures.len(), 1, "{bad:?}: {got:?}");
        assert!(org_settings_from_env(&|k: &str| text(bad).env(k)).is_err());
    }

    let empty = text("org_settings: []");
    let got = empty.check(url).await;
    assert!(
        says(&got.notes, "`prod` is no longer in the configuration"),
        "{got:?}"
    );
    empty.start(&db).await.unwrap();
    assert_eq!(owned().await, 0);
    tdb.cleanup().await;
}

/// The check runs beside the old servers: it finishes while one of them
/// holds every lock an apply takes, and in a database that refuses writes.
#[tokio::test]
async fn the_check_waits_for_no_lock_and_writes_nothing() {
    let Some((tdb, db)) = fresh_pg().await else {
        return;
    };
    Values::environments(PROD).start(&db).await.unwrap();
    let mut holder = tdb.pool.begin().await.unwrap();
    for sql in [
        "SELECT pg_advisory_xact_lock(hashtextextended('scarab:chart-items', 0))",
        "SELECT 1 FROM org_environments FOR UPDATE",
        "LOCK TABLE forge_connections IN SHARE ROW EXCLUSIVE MODE",
    ] {
        sqlx::query(sql).execute(&mut *holder).await.unwrap();
    }
    sqlx::query("DO $$ BEGIN EXECUTE format('ALTER DATABASE %I SET default_transaction_read_only = on', current_database()); END $$")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let url = tdb.url();
    let changed = Values::environments(&prod("description: new"));
    let got = tokio::time::timeout(
        std::time::Duration::from_secs(15),
        changed.check(Some(&url)),
    )
    .await
    .expect("the check waited for a lock");
    assert_eq!(got.failures, [""; 0], "{got:?}");
    assert!(says(&got.notes, "Environment `prod` changes"), "{got:?}");
    holder.rollback().await.unwrap();
    tdb.cleanup().await;
}

/// Argo CD runs the check before the first install too, so with nothing to
/// compare it reads the values only, says so, and passes. `helm upgrade`
/// deletes the log of a check that passed, so there it fails and says what to
/// do. Values that do not read fail all the same. A database of the version
/// before the chart's tables is compared, one that is too old is not, and one
/// of a newer Scarab refuses.
#[tokio::test]
async fn without_a_database_to_compare_only_the_values_are_read() {
    let Some(tdb) = fresh_db().await else {
        return;
    };
    let url = tdb.url();
    let values = Values::environments(PROD);
    let unreachable = "postgres://scarab@127.0.0.1:1/scarab?sslmode=disable";
    let (before, name) = url.rsplit_once('/').unwrap();
    let no_database = format!("{before}/{}_gone", name.split('?').next().unwrap());
    for (case, at, act) in [
        ("no URL", None, "secrets.databaseUrl"),
        ("an empty URL", Some(""), "secrets.databaseUrl"),
        (
            "no server",
            Some(unreachable),
            "app.kubernetes.io/name: scarab-config-check",
        ),
        ("no such database", Some(&*no_database), "the database name"),
        ("no Scarab tables", Some(url.as_str()), ""),
    ] {
        let got = values.check(at).await;
        assert_eq!(got.failures, [""; 0], "{case}: {got:?}");
        let must = values.check_as(at, true).await;
        if act.is_empty() {
            assert!(says(&got.notes, "no Scarab tables yet"), "{case}: {got:?}");
            assert_eq!(must.failures, [""; 0], "{case}: {must:?}");
        } else {
            assert!(says(&got.notes, "NOT COMPARED"), "{case}: {got:?}");
            assert_eq!(must.failures.len(), 1, "{case}: {must:?}");
            for part in [act, "configCheck.enabled: false"] {
                assert!(says(&must.failures, part), "{case}: {part}: {must:?}");
            }
        }
        let bad = Values::environments("{name: prod, approver: []}")
            .check(at)
            .await;
        assert_eq!(bad.failures.len(), 1, "{case}: {bad:?}");
    }
    let tables: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.tables WHERE table_schema = 'public'",
    )
    .fetch_one(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(tables, 0, "the check migrated the database");
    let got = values.check(Some("not a url")).await;
    assert_eq!(got.failures.len(), 1, "{got:?}");

    PostgresDb::with_pool(tdb.pool.clone())
        .migrate()
        .await
        .unwrap();
    for sql in [
        "DROP TABLE chart_items",
        "DROP TABLE chart_applies",
        "INSERT INTO org_environments (id, org, name, created_at, updated_at, updated_by)
         VALUES ('en' || repeat('p', 24), 'acme', 'prod', 1, 1, 'amy')",
    ] {
        sqlx::query(sql).execute(&tdb.pool).await.unwrap();
    }
    let got = values.check(Some(&url)).await;
    assert!(says(&got.failures, "exists in the UI"), "{got:?}");

    let sql = |sql: &'static str| async { sqlx::query(sql).execute(&tdb.pool).await.unwrap() };
    sql("ALTER TABLE policies RENAME COLUMN source_hash TO not_yet").await;
    let got = values.check(Some(&url)).await;
    assert!(says(&got.notes, "too old to compare"), "{got:?}");
    let got = values.check_as(Some(&url), true).await;
    assert!(
        says(&got.failures, "without `scarab.orgSettings` first"),
        "{got:?}"
    );
    sql(
        "INSERT INTO _sqlx_migrations (version, description, success, checksum, execution_time)
         VALUES (9999, 'later', true, '', 0)",
    )
    .await;
    let got = values.check(Some(&url)).await;
    assert!(says(&got.failures, "migration 9999"), "{got:?}");
    tdb.cleanup().await;
}

/// The word of `SCARAB_DEPOT_EXPIRY` is read as the start reads it, with no
/// database.
#[tokio::test]
async fn the_check_refuses_a_wrong_depot_expiry() {
    let database = Database {
        url: None,
        reach: std::time::Duration::ZERO,
        must_compare: false,
    };
    for (word, refused) in [("report", 0), ("of", 1)] {
        let env = |k: &str| (k == "SCARAB_DEPOT_EXPIRY").then(|| word.to_string());
        let got = check(&env, &database, NOW).await;
        assert_eq!(got.failures.len(), refused, "{word}: {got:?}");
        assert_eq!(says(&got.failures, "SCARAB_DEPOT_EXPIRY"), refused == 1);
    }
}
