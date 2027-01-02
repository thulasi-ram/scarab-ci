//! ForgeConnection registry acceptance against real Postgres (ADR-0046):
//! connection CRUD, repo binding, and RepoRef → Project resolution — the seam
//! that answers *which forge, which base URL, which credentials* for a repo.
//!
//! Skips cleanly when SCARAB_TEST_DATABASE_URL is unset (see `common`).

use crate::common::migrated_db;
use scarab_db_postgres::PostgresDb;
use scarab_forge::{
    DeclaredConnection, DeclaredConnectionStore, DeclaredPlan, DeclaredRefusal, ForgeConnection,
    ForgeConnectionStore, ForgeIdRead, ForgeKind, NotApplied, OrgAssignView, RepoRef,
    WebhookSecretStore,
};

fn github_conn() -> ForgeConnection {
    ForgeConnection {
        id: "gh-acme".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "gh-acme-app-pem".into(),
        org: Some("acme".into()),
        installation_id: Some(41),
        account_id: None,
        account_login: None,
    }
}

fn forgejo_conn() -> ForgeConnection {
    ForgeConnection {
        id: "codeberg-acme".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://codeberg.org".into(),
        credential_ref: "codeberg-acme-token".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    }
}

fn repo(owner: &str, name: &str) -> RepoRef {
    RepoRef {
        owner: owner.into(),
        name: name.into(),
    }
}

#[tokio::test]
async fn registration_and_resolution_round_trip() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    // Register two connections — one per forge kind (the two-adapter reality
    // the registry exists for).
    db.put_connection(&github_conn()).await.unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();
    assert_eq!(
        db.list_connections().await.unwrap(),
        vec![forgejo_conn(), github_conn()], // ordered by id
    );
    assert_eq!(
        db.get_connection("gh-acme").await.unwrap(),
        Some(github_conn())
    );

    // Upsert: rotating the credential handle replaces in place.
    let mut rotated = github_conn();
    rotated.credential_ref = "gh-acme-app-pem-v2".into();
    db.put_connection(&rotated).await.unwrap();
    assert_eq!(
        db.get_connection("gh-acme").await.unwrap(),
        Some(rotated.clone())
    );

    // Bind repos to their governed Projects.
    db.bind_repo("gh-acme", &repo("acme", "web"), "acme", "web")
        .await
        .unwrap();
    db.bind_repo("gh-acme", &repo("acme", "api"), "acme", "api")
        .await
        .unwrap();
    db.bind_repo(
        "codeberg-acme",
        &repo("acme", "web-mirror"),
        "acme",
        "web-mirror",
    )
    .await
    .unwrap();
    assert_eq!(
        db.repos_of("gh-acme").await.unwrap(),
        vec![repo("acme", "api"), repo("acme", "web")],
    );
    // The count the connections list shows, counted without the list.
    assert_eq!(db.repo_count_of("gh-acme").await.unwrap(), 2);
    assert_eq!(db.repo_count_of("codeberg-acme").await.unwrap(), 1);

    // resolve: RepoRef → owning Project + serving connection (with the rotated
    // credential handle, never the secret bytes).
    let hit = db
        .resolve(&repo("acme", "web"))
        .await
        .unwrap()
        .expect("registered");
    assert_eq!(hit.org, "acme");
    assert_eq!(hit.project, "web");
    assert_eq!(hit.connection, rotated);
    let hit = db
        .resolve(&repo("acme", "web-mirror"))
        .await
        .unwrap()
        .expect("registered");
    assert_eq!(hit.connection.kind, ForgeKind::Forgejo);
    assert_eq!(hit.project, "web-mirror");

    // An unregistered repo resolves to None (its webhooks are dropped).
    assert!(db
        .resolve(&repo("stranger", "danger"))
        .await
        .unwrap()
        .is_none());

    // A repo does not move between two connections that both serve its org:
    // the second bind is refused and the repo stays where it was.
    let refused = db
        .bind_repo("codeberg-acme", &repo("acme", "api"), "acme", "api-moved")
        .await
        .unwrap_err();
    assert!(
        matches!(refused, scarab_forge::RegistryError::BoundElsewhere { .. }),
        "{refused:?}"
    );
    let kept = db.resolve(&repo("acme", "api")).await.unwrap().unwrap();
    assert_eq!(kept.connection.id, "gh-acme");
    assert_eq!(kept.project, "api");

    // Unbind is idempotent and removes resolution.
    db.unbind_repo("gh-acme", &repo("acme", "api"))
        .await
        .unwrap();
    db.unbind_repo("gh-acme", &repo("acme", "api"))
        .await
        .unwrap();
    assert!(db.resolve(&repo("acme", "api")).await.unwrap().is_none());

    // Deleting a connection cascades its bindings.
    db.delete_connection(
        "gh-acme",
        scarab_forge::ConnectionChange { by: "test", at: 0 },
    )
    .await
    .unwrap();
    assert!(db.get_connection("gh-acme").await.unwrap().is_none());
    assert!(db.resolve(&repo("acme", "web")).await.unwrap().is_none());
    assert!(db.repos_of("gh-acme").await.unwrap().is_empty());
    assert_eq!(db.repo_count_of("gh-acme").await.unwrap(), 0);

    tdb.cleanup().await;
}

/// The single-owner marker (ADR-0060 part D) against real Postgres. Ownership has
/// to be **durable** for the rule to work at all: it is the only way a second
/// boot can tell "the row I provisioned from config" (safe to overwrite) from "a
/// row a human created" (a collision that must refuse the boot).
#[tokio::test]
async fn connection_ownership_is_durable_and_defaults_to_the_database() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    // A connection created the pre-0060 way (API/UI, or the installation
    // webhook) is DB-owned — nothing becomes read-only by accident.
    db.put_connection(&github_conn()).await.unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();
    assert!(db.config_owned_connection_ids().await.unwrap().is_empty());

    // Boot provisioning claims one.
    let declared = declared("forgejo-cfg", "https://codeberg.org", &[]);
    let applied = db
        .apply_declared(std::slice::from_ref(&declared), &NoSecrets)
        .await;
    let applied = applied.unwrap().unwrap();
    assert_eq!(applied.plan.created, ["forgejo-cfg"]);
    assert_eq!(
        db.config_owned_connection_ids().await.unwrap(),
        vec!["forgejo-cfg".to_string()]
    );

    // An account refresh (`put_connection`) must not clear the claim:
    // otherwise the connection would flip to editable for the rest of the
    // process's life.
    db.put_connection(&declared.row()).await.unwrap();
    assert_eq!(
        db.config_owned_connection_ids().await.unwrap(),
        vec!["forgejo-cfg".to_string()]
    );

    // Releasing (config stopped declaring it) hands ownership back without
    // touching the connection itself.
    let applied = db.apply_declared(&[], &NoSecrets).await.unwrap().unwrap();
    assert_eq!(applied.plan.released, ["forgejo-cfg"]);
    assert!(db.config_owned_connection_ids().await.unwrap().is_empty());
    assert_eq!(
        db.get_connection("forgejo-cfg").await.unwrap(),
        Some(declared.row())
    );

    tdb.cleanup().await;
}

fn declared(id: &str, base_url: &str, repos: &[&str]) -> DeclaredConnection {
    DeclaredConnection {
        id: id.into(),
        kind: ForgeKind::Forgejo,
        base_url: base_url.into(),
        credential_ref: format!("{id}-token"),
        org: "acme".into(),
        installation_id: None,
        repos: repos.iter().map(|name| repo("acme", name)).collect(),
    }
}

/// A secret store in which there is nothing to delete.
struct NoSecrets;

#[async_trait::async_trait]
impl WebhookSecretStore for NoSecrets {
    async fn delete_webhook_secret(&self, _: &str) -> Result<(), String> {
        Ok(())
    }
}

/// A block that is refused asks for no delete.
struct NoDelete;

#[async_trait::async_trait]
impl WebhookSecretStore for NoDelete {
    async fn delete_webhook_secret(&self, connection: &str) -> Result<(), String> {
        panic!("the webhook secret of {connection} was deleted");
    }
}

/// Counts the deletes, and holds the first until another session waits for
/// a lock.
struct UntilAnotherWaits {
    pool: sqlx::PgPool,
    deletes: std::sync::atomic::AtomicUsize,
}

#[async_trait::async_trait]
impl WebhookSecretStore for UntilAnotherWaits {
    async fn delete_webhook_secret(&self, _: &str) -> Result<(), String> {
        let before = self
            .deletes
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        for _ in 0..500 {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock')",
            )
            .fetch_one(&self.pool)
            .await
            .unwrap();
            if waits || before > 0 {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Err("no other session came".into())
    }
}

/// Two servers start with a connection that moved to another host. The
/// second one waits for the first, which has replaced the webhook secret by
/// then, and does not delete the new one. A delete that fails leaves the old
/// URL, so the next start does it again. Mutation killed: the moved
/// connections read before the locks.
#[tokio::test]
async fn one_of_two_starting_servers_deletes_a_moved_connections_secret() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let at = |url: &str| [declared("cfg", url, &["app"])];
    db.apply_declared(&at("https://git.example.com"), &NoSecrets)
        .await
        .unwrap()
        .unwrap();
    let moved = at("https://git2.example.com");

    struct Down;
    #[async_trait::async_trait]
    impl WebhookSecretStore for Down {
        async fn delete_webhook_secret(&self, _: &str) -> Result<(), String> {
            Err("down".into())
        }
    }
    let down = db.apply_declared(&moved, &Down).await.unwrap();
    assert_eq!(
        down.unwrap_err(),
        NotApplied::OldSecret {
            id: "cfg".into(),
            message: "down".into()
        }
    );
    let cfg = db.get_connection("cfg").await.unwrap().unwrap();
    assert_eq!(cfg.base_url, "https://git.example.com");

    let secrets = UntilAnotherWaits {
        pool: tdb.pool.clone(),
        deletes: Default::default(),
    };
    let (one, two) = tokio::join!(
        db.apply_declared(&moved, &secrets),
        db.apply_declared(&moved, &secrets)
    );
    let mut rehosted = [one, two].map(|done| done.unwrap().unwrap().plan.rehosted.len());
    rehosted.sort_unstable();
    assert_eq!(rehosted, [0, 1]);
    assert_eq!(secrets.deletes.into_inner(), 1);
    tdb.cleanup().await;
}

/// git-bug 1231d53: a block is written whole or not at all. The first
/// connection of a refused block is not made, the one an earlier block made
/// is not moved or released, and the plan alone changes nothing. Mutation
/// killed: a commit before the refusal, or a write outside the transaction.
#[tokio::test]
async fn a_refused_connections_block_writes_nothing() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let app = repo("acme", "app");
    let cfg = declared("cfg", "https://git.example.com", &["app"]);
    let old = declared("old", "https://old.example.com", &[]);
    let done = db
        .apply_declared(&[cfg, old], &NoSecrets)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.bound, std::slice::from_ref(&app));
    db.record_repo_forge_id("cfg", &app, 7, ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();

    let moved = declared("cfg", "https://git2.example.com", &["app", "web"]);
    let block = [
        declared("new", "https://new.example.com", &["site"]),
        moved.clone(),
        declared("codeberg-acme", "https://codeberg.org", &[]),
    ];
    let collision = DeclaredRefusal::OwnershipCollision {
        id: "codeberg-acme".into(),
    };
    let plan = db.plan_declared(&block).await.unwrap();
    assert_eq!(
        plan,
        DeclaredPlan {
            refused: vec![collision.clone()],
            created: vec!["new".into()],
            rehosted: vec!["cfg".into()],
            released: vec!["old".into()],
        }
    );
    assert_eq!(
        db.apply_declared(&block, &NoDelete).await.unwrap(),
        Err(NotApplied::Refused(vec![collision]))
    );
    assert_eq!(db.get_connection("new").await.unwrap(), None);
    let cfg = db.resolve(&app).await.unwrap().unwrap();
    assert_eq!(cfg.connection.base_url, "https://git.example.com");
    assert_eq!(cfg.forge_repo_id, Some(7));
    assert_eq!(
        db.config_owned_connection_ids().await.unwrap(),
        ["cfg", "old"]
    );

    // Without the clash all of it is written, and the moved connection's
    // repository forgets the old host's id of it.
    let done = db
        .apply_declared(&block[..2], &NoSecrets)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(done.plan.rehosted, ["cfg"]);
    assert_eq!(done.bound.len(), 3);
    let cfg = db.resolve(&app).await.unwrap().unwrap();
    assert_eq!(cfg.connection.base_url, "https://git2.example.com");
    assert_eq!(cfg.forge_repo_id, None);
    assert_eq!(
        db.config_owned_connection_ids().await.unwrap(),
        ["cfg", "new"]
    );

    // A repository bound under another spelling, or through another
    // connection of the Org, is left as it is and the rest is written.
    let again = [
        declared("cfg", "https://git2.example.com", &["App", "api"]),
        declared("new", "https://new.example.com", &["web"]),
    ];
    let done = db
        .apply_declared(&again, &NoSecrets)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        done.refused_spellings,
        [("acme/App".into(), "acme/app".into())]
    );
    assert_eq!(done.declared_elsewhere, [("acme/web".into(), "cfg".into())]);
    assert_eq!(done.bound.len(), 1);
    assert_eq!(db.repos_of("cfg").await.unwrap().len(), 3);

    tdb.cleanup().await;
}

#[tokio::test]
async fn a_bind_never_moves_a_repo_across_orgs() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&github_conn()).await.unwrap();
    let globex = ForgeConnection {
        id: "gh-globex".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("globex".into()),
        installation_id: Some(42),
        account_id: None,
        account_login: None,
    };
    db.put_connection(&globex).await.unwrap();
    let legacy = ForgeConnection {
        id: "legacy".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://git.example".into(),
        credential_ref: "legacy-token".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    };
    db.put_connection(&legacy).await.unwrap();

    // An assigned connection binds only its own Org's repos.
    let err = db
        .bind_repo("gh-globex", &repo("acme", "web"), "acme", "web")
        .await
        .expect_err("globex's connection cannot bind an acme repo");
    assert!(
        matches!(err, scarab_forge::RegistryError::OrgMismatch { .. }),
        "{err:?}"
    );

    // A repo bound in acme stays there: an unassigned connection's re-bind
    // is refused, and the binding is unchanged.
    db.bind_repo("gh-acme", &repo("acme", "web"), "acme", "web")
        .await
        .unwrap();
    let err = db
        .bind_repo("legacy", &repo("acme", "web"), "acme", "web")
        .await
        .expect_err("a bind does not move a repo out of its org");
    assert!(
        matches!(err, scarab_forge::RegistryError::BoundElsewhere { ref connection, .. } if connection == "gh-acme"),
        "{err:?}"
    );
    assert_eq!(
        db.resolve(&repo("acme", "web"))
            .await
            .unwrap()
            .unwrap()
            .connection
            .id,
        "gh-acme"
    );

    // Off an unassigned connection, a repo moves.
    db.bind_repo("legacy", &repo("acme", "old"), "acme", "old")
        .await
        .unwrap();
    db.bind_repo("gh-acme", &repo("acme", "old"), "acme", "old")
        .await
        .unwrap();
    let moved = db.resolve(&repo("acme", "old")).await.unwrap().unwrap();
    assert_eq!(moved.connection.id, "gh-acme");
    assert_eq!(moved.connection.org.as_deref(), Some("acme"));
    assert_eq!(moved.connection.installation_id, Some(41));

    tdb.cleanup().await;
}

/// git-bug 19b0a45: the Org record. A connection's Org and a binding's Org
/// enter it, and it outlives the connection that brought it.
#[tokio::test]
async fn orgs_are_recorded_and_outlive_their_connections() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    assert!(db.list_orgs().await.unwrap().is_empty());

    db.put_connection(&github_conn()).await.unwrap();
    let legacy = ForgeConnection {
        id: "legacy".into(),
        kind: ForgeKind::Forgejo,
        base_url: "https://git.example".into(),
        credential_ref: "legacy-token".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    };
    db.put_connection(&legacy).await.unwrap();
    db.bind_repo("legacy", &repo("initech", "tps"), "initech", "tps")
        .await
        .unwrap();
    assert_eq!(
        db.list_orgs().await.unwrap(),
        vec!["acme".to_string(), "initech".to_string()]
    );

    db.delete_connection(
        "gh-acme",
        scarab_forge::ConnectionChange { by: "test", at: 0 },
    )
    .await
    .unwrap();
    db.delete_connection(
        "legacy",
        scarab_forge::ConnectionChange { by: "test", at: 0 },
    )
    .await
    .unwrap();
    assert_eq!(
        db.list_orgs().await.unwrap(),
        vec!["acme".to_string(), "initech".to_string()]
    );

    tdb.cleanup().await;
}

/// git-bug 19b0a45: a repo moves only off an unassigned connection. A
/// second connection of the same Org does not take it either: the admin
/// unbinds it where it is first. Re-binding through the connection that
/// holds it still updates the binding.
#[tokio::test]
async fn a_bind_never_moves_a_repo_off_a_connection_that_serves_an_org() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&github_conn()).await.unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();

    db.bind_repo("gh-acme", &repo("acme", "web"), "acme", "web")
        .await
        .unwrap();
    let err = db
        .bind_repo("codeberg-acme", &repo("acme", "web"), "acme", "web")
        .await
        .expect_err("a same-org connection does not take the repo");
    assert!(
        matches!(err, scarab_forge::RegistryError::BoundElsewhere { ref connection, .. } if connection == "gh-acme"),
        "{err:?}"
    );
    db.bind_repo("gh-acme", &repo("acme", "web"), "acme", "web-renamed")
        .await
        .unwrap();
    let held = db.resolve(&repo("acme", "web")).await.unwrap().unwrap();
    assert_eq!(held.connection.id, "gh-acme");
    assert_eq!(held.project, "web-renamed");

    tdb.cleanup().await;
}

/// Wait until a backend of this test's database is blocked on a lock, so a
/// step the test spawned is known to be waiting behind the transaction the
/// test holds open. The interleaving is constructed, not raced: the test
/// goes on only once the wait is seen.
async fn until_a_backend_waits(pool: &sqlx::PgPool) {
    for _ in 0..1000 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_locks l JOIN pg_stat_activity a ON a.pid = l.pid
              WHERE NOT l.granted AND a.datname = current_database()",
        )
        .fetch_one(pool)
        .await
        .unwrap();
        if waiting > 0 {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the spawned step never waited on a lock");
}

/// git-bug 19b0a45: a repo held by a connection of another Org (written
/// there by an old re-sync, or by a config whose `org:` changed) moves to
/// a connection of its owner's Org: the holder does not serve its owner, so
/// the repo is not that Org's to keep. Before, only an unassigned holder
/// let a repo go, and such a repo could not leave.
#[tokio::test]
async fn a_repo_held_by_another_orgs_connection_moves_to_its_owners() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&github_conn()).await.unwrap();
    let globex = ForgeConnection {
        id: "gh-globex".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "github-app".into(),
        org: Some("globex".into()),
        installation_id: Some(42),
        account_id: None,
        account_login: None,
    };
    db.put_connection(&globex).await.unwrap();
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('gh-acme', 'globex', 'site', 'globex', 'site')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();

    db.bind_repo("gh-globex", &repo("globex", "site"), "globex", "site")
        .await
        .unwrap();
    let moved = db.resolve(&repo("globex", "site")).await.unwrap().unwrap();
    assert_eq!(moved.connection.id, "gh-globex");

    tdb.cleanup().await;
}

/// git-bug 19b0a45: the re-home guard is the upsert's own `WHERE`. A bind
/// that reaches the write while another bind of the same repo is not yet
/// committed waits for it, and is then refused against the row as
/// committed. A check made before the write (it saw no row) would let the
/// second bind overwrite the first.
#[tokio::test]
async fn a_bind_waiting_on_an_uncommitted_bind_is_refused_once_it_commits() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&github_conn()).await.unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();

    // The first bind, written and not yet committed.
    let mut first = tdb.pool.begin().await.unwrap();
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('gh-acme', 'acme', 'race', 'acme', 'race')",
    )
    .execute(&mut *first)
    .await
    .unwrap();

    let second_db = PostgresDb::with_pool(tdb.pool.clone());
    let second = tokio::spawn(async move {
        second_db
            .bind_repo("codeberg-acme", &repo("acme", "race"), "acme", "race")
            .await
    });
    until_a_backend_waits(&tdb.pool).await;
    first.commit().await.unwrap();

    let err = second.await.unwrap().unwrap_err();
    assert!(
        matches!(&err, scarab_forge::RegistryError::BoundElsewhere { connection, .. } if connection == "gh-acme"),
        "{err:?}"
    );
    assert_eq!(
        db.resolve(&repo("acme", "race"))
            .await
            .unwrap()
            .unwrap()
            .connection
            .id,
        "gh-acme"
    );

    tdb.cleanup().await;
}

/// An unassigned GitHub connection, as the upgrade leaves one.
fn unassigned(id: &str, kind: ForgeKind, base_url: &str) -> ForgeConnection {
    ForgeConnection {
        id: id.into(),
        kind,
        base_url: base_url.into(),
        credential_ref: format!("{id}-credential"),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    }
}

/// Hold what an assign of `id` to `org` holds, and write it, without
/// committing: the Org's advisory lock and the connection row.
async fn assign_in_flight<'c>(
    pool: &sqlx::PgPool,
    id: &str,
    org: &str,
) -> sqlx::Transaction<'c, sqlx::Postgres> {
    let mut tx = pool.begin().await.unwrap();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(format!("scarab:org:{org}"))
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("SELECT 1 FROM forge_connections WHERE id = $1 FOR UPDATE")
        .bind(id)
        .execute(&mut *tx)
        .await
        .unwrap();
    sqlx::query("UPDATE forge_connections SET org = $2 WHERE id = $1")
        .bind(id)
        .bind(org)
        .execute(&mut *tx)
        .await
        .unwrap();
    tx
}

/// git-bug 19b0a45: a bind through a connection that is being assigned
/// waits for the assign, then is held to the Org it was given: a repo of
/// another owner is refused. Before the fix the bind read the connection
/// as unassigned outside its transaction and landed `globex/site` on a
/// connection that then served acme.
#[tokio::test]
async fn a_bind_through_a_connection_being_assigned_is_held_to_its_new_org() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&unassigned(
        "gh-new",
        ForgeKind::GitHub,
        "https://api.github.com",
    ))
    .await
    .unwrap();

    let assign = assign_in_flight(&tdb.pool, "gh-new", "acme").await;
    let bind_db = PostgresDb::with_pool(tdb.pool.clone());
    let bind = tokio::spawn(async move {
        bind_db
            .bind_repo("gh-new", &repo("globex", "site"), "globex", "site")
            .await
    });
    until_a_backend_waits(&tdb.pool).await;
    assign.commit().await.unwrap();

    let err = bind.await.unwrap().unwrap_err();
    assert!(
        matches!(&err, scarab_forge::RegistryError::OrgMismatch { connection_org, .. } if connection_org == "acme"),
        "{err:?}"
    );
    assert!(db.repos_of("gh-new").await.unwrap().is_empty());

    tdb.cleanup().await;
}

/// git-bug 19b0a45: two assigns to one Org run one after the other. While a
/// Forgejo connection is being assigned to `newco`, an assign of a GitHub
/// connection to `newco` waits, then sees the Forgejo connection serving it
/// and is refused by a rule that keeps an Org on one forge. The trait's
/// default (read, then write, holding nothing) would see `newco` unserved
/// and assign both.
#[tokio::test]
async fn two_assigns_to_one_org_are_decided_one_after_the_other() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&unassigned(
        "fj-new",
        ForgeKind::Forgejo,
        "https://codeberg.org",
    ))
    .await
    .unwrap();
    db.put_connection(&unassigned(
        "gh-new",
        ForgeKind::GitHub,
        "https://api.github.com",
    ))
    .await
    .unwrap();

    let first = assign_in_flight(&tdb.pool, "fj-new", "newco").await;
    let second_db = PostgresDb::with_pool(tdb.pool.clone());
    let second = tokio::spawn(async move {
        second_db
            .assign_connection_org(
                "gh-new",
                "newco",
                scarab_forge::ConnectionChange { by: "test", at: 0 },
                &|v: &OrgAssignView| {
                    v.servers
                        .iter()
                        .find(|c| c.kind != v.conn.kind)
                        .map(|c| format!("served by {}", c.id))
                },
            )
            .await
    });
    until_a_backend_waits(&tdb.pool).await;
    first.commit().await.unwrap();

    let outcome = second.await.unwrap().unwrap();
    assert_eq!(outcome, Err("served by fj-new".to_string()));
    assert_eq!(
        db.get_connection("gh-new").await.unwrap().unwrap().org,
        None
    );

    // With nothing in the way the same call assigns, and the Org is recorded.
    let outcome = db
        .assign_connection_org(
            "gh-new",
            "other",
            scarab_forge::ConnectionChange { by: "test", at: 0 },
            &|_: &OrgAssignView| None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.org.as_deref(), Some("other"));
    assert!(db.list_orgs().await.unwrap().contains(&"other".to_string()));

    tdb.cleanup().await;
}

/// git-bug 19b0a45: during a rolling upgrade a server built before the
/// `orgs` table binds repos without recording their Org. The Org list still
/// names it, so its admins are not refused on every connection route.
#[tokio::test]
async fn the_org_list_includes_orgs_only_a_binding_names() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();
    // What an old server writes: the binding, and no `orgs` row.
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('codeberg-acme', 'globex', 'site', 'globex', 'site')",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        db.list_orgs().await.unwrap(),
        vec!["acme".to_string(), "globex".to_string()]
    );

    tdb.cleanup().await;
}

/// git-bug bb8d644: the account login is stored, a writer that does not know
/// it (boot provisioning, the connection form) keeps it, and an installation
/// delivery replaces it while a delivery without an account id keeps the id.
#[tokio::test]
async fn the_account_login_is_kept_and_follows_a_rename() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();

    db.put_connection(&ForgeConnection {
        account_id: Some(7),
        account_login: Some("acme".into()),
        ..github_conn()
    })
    .await
    .unwrap();
    db.put_connection(&github_conn()).await.unwrap();
    let c = db.get_connection("gh-acme").await.unwrap().unwrap();
    assert_eq!(c.account_login.as_deref(), Some("acme"));
    assert_eq!(c.account_id, Some(7));

    db.set_connection_account("gh-acme", None, "acme-labs")
        .await
        .unwrap();
    let c = db.get_connection("gh-acme").await.unwrap().unwrap();
    assert_eq!(c.account_login.as_deref(), Some("acme-labs"));
    assert_eq!(c.account_id, Some(7), "a delivery without an id keeps it");
    assert_eq!(
        db.list_connections().await.unwrap()[0]
            .account_login
            .as_deref(),
        Some("acme-labs")
    );
}

/// A Forgejo connection serves the account its org names. Assigned to
/// another org, the old account's id and login go (both through an assign
/// and through a write that names the new org), so the new org's members
/// are not matched against the old org's id. A write that keeps the org
/// keeps them, and a GitHub connection keeps its installation's account
/// whatever its org.
#[tokio::test]
async fn a_forgejo_connection_assigned_to_another_org_drops_the_old_account() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let account = |c: &ForgeConnection| (c.account_id, c.account_login.clone());
    let acme = || (Some(500), Some("acme".to_string()));

    db.put_connection(&forgejo_conn()).await.unwrap();
    db.set_connection_account("codeberg-acme", Some(500), "acme")
        .await
        .unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();
    let c = db.get_connection("codeberg-acme").await.unwrap().unwrap();
    assert_eq!(account(&c), acme(), "the same org keeps it");

    let assigned = db
        .assign_connection_org(
            "codeberg-acme",
            "globex",
            scarab_forge::ConnectionChange { by: "test", at: 0 },
            &|_: &OrgAssignView| None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account(&assigned), (None, None));
    let c = db.get_connection("codeberg-acme").await.unwrap().unwrap();
    assert_eq!(account(&c), (None, None), "an assign drops it");

    db.set_connection_account("codeberg-acme", Some(600), "globex")
        .await
        .unwrap();
    db.put_connection(&forgejo_conn()).await.unwrap();
    let c = db.get_connection("codeberg-acme").await.unwrap().unwrap();
    assert_eq!(
        account(&c),
        (None, None),
        "a write naming another org drops it"
    );

    db.put_connection(&ForgeConnection {
        account_id: Some(7),
        account_login: Some("acme".into()),
        ..github_conn()
    })
    .await
    .unwrap();
    let assigned = db
        .assign_connection_org(
            "gh-acme",
            "globex",
            scarab_forge::ConnectionChange { by: "test", at: 0 },
            &|_: &OrgAssignView| None,
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(account(&assigned), (Some(7), Some("acme".to_string())));
    let c = db.get_connection("gh-acme").await.unwrap().unwrap();
    assert_eq!(account(&c), (Some(7), Some("acme".to_string())));
}

/// A bound repository, its connection, and its forge id with how it was
/// read.
type Seeded = (
    &'static str,
    &'static str,
    Option<(u64, scarab_forge::ForgeIdRead)>,
);

/// The repositories the account proof of a Forgejo connection may read
/// (git-bug b8000e9), the same from Postgres and the in-memory twin: only
/// this connection's, only those whose forge id an admin read, not those
/// marked unreachable, in `owner`, `name` order, at most `limit`.
#[tokio::test]
async fn admin_read_repo_ids_filters_orders_and_limits_as_the_in_memory_store() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let pg = PostgresDb::with_pool(tdb.pool.clone());
    pg.migrate().await.unwrap();
    let mem = scarab_testkit::InMemoryDb::new();
    let stores: [&dyn ForgeConnectionStore; 2] = [&pg, &mem];
    for db in stores {
        db.put_connection(&forgejo_conn()).await.unwrap();
        db.put_connection(&github_conn()).await.unwrap();
        // (repository, connection, forge id and how it was read)
        let seeded: [Seeded; 6] = [
            (
                "e",
                "codeberg-acme",
                Some((5, scarab_forge::ForgeIdRead::ByAdmin)),
            ),
            (
                "a",
                "codeberg-acme",
                Some((1, scarab_forge::ForgeIdRead::ByAdmin)),
            ),
            (
                "b",
                "codeberg-acme",
                Some((2, scarab_forge::ForgeIdRead::AtStart)),
            ),
            ("c", "codeberg-acme", None),
            (
                "d",
                "codeberg-acme",
                Some((4, scarab_forge::ForgeIdRead::ByAdmin)),
            ),
            (
                "g",
                "gh-acme",
                Some((7, scarab_forge::ForgeIdRead::ByAdmin)),
            ),
        ];
        for (name, conn, id) in seeded {
            db.bind_repo(conn, &repo("acme", name), "acme", name)
                .await
                .unwrap();
            if let Some((id, read)) = id {
                db.record_repo_forge_id(conn, &repo("acme", name), id, read)
                    .await
                    .unwrap();
            }
        }
        db.mark_repo_unreachable("codeberg-acme", &repo("acme", "d"), 1)
            .await
            .unwrap();
        assert_eq!(
            db.admin_read_repo_ids("codeberg-acme", 10).await.unwrap(),
            vec![(repo("acme", "a"), 1), (repo("acme", "e"), 5)],
        );
        assert_eq!(
            db.admin_read_repo_ids("codeberg-acme", 1).await.unwrap(),
            vec![(repo("acme", "a"), 1)],
        );
    }
    tdb.cleanup().await;
}

/// Kills: a stored forge id that cannot be one read as "none recorded", which
/// takes every delivery of the name and leaves the id out of a credential.
#[tokio::test]
async fn a_negative_forge_id_is_an_error_not_a_missing_one() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    db.put_connection(&github_conn()).await.unwrap();
    let web = repo("acme", "web");
    db.bind_repo("gh-acme", &web, "acme", "web").await.unwrap();
    sqlx::query("UPDATE forge_repos SET forge_repo_id = -1")
        .execute(&tdb.pool)
        .await
        .unwrap();
    let refused = db.resolve(&web).await.expect_err("not an id").to_string();
    assert!(refused.contains("`acme/web`"), "{refused}");
    tdb.cleanup().await;
}
