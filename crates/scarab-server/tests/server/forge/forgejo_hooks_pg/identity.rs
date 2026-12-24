//! Which repository on the forge a Project is (flow audit B11): the id the
//! forge answers for an enabled repository's name is recorded, read with the
//! connection's credential, and a delivery naming the repository with
//! another id (one deleted and created again under the name) starts
//! nothing. A binding with no id recorded takes deliveries as before.

use super::*;

/// A push to `acme/app` whose `repository.id` is `id` (none when `None`).
fn push_with_id(id: Option<u64>) -> Value {
    let mut body = payload(json!({ "ref": "refs/heads/main", "after": "c0ffee1" }));
    if let Some(id) = id {
        body["repository"]["id"] = json!(id);
    }
    body
}

/// Enabling records the id the forge answers; a push from that repository
/// runs, and one from a repository created again under the name (another
/// id), or one that carries no id, starts nothing and is finished, so a
/// redelivery is a duplicate. Before, the re-created repository's push ran
/// as the Project with its secrets and grants.
#[tokio::test]
async fn a_push_from_a_repository_created_again_under_the_name_starts_nothing() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 11);
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    assert_eq!(
        s.pg.resolve(&app).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    let secret = s.stored_secret(&id).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");

    let (st, answer) = s
        .send(forgejo_event(
            &own,
            secret.as_bytes(),
            "push",
            "same-1",
            &push_with_id(Some(11)),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(s.runs().await, 1);

    for (delivery, body) in [
        ("again-1", push_with_id(Some(12))),
        ("none-1", push_with_id(None)),
    ] {
        let (st, answer) = s
            .send(forgejo_event(
                &own,
                secret.as_bytes(),
                "push",
                delivery,
                &body,
            ))
            .await;
        assert_eq!(st, StatusCode::OK, "{delivery}: {answer}");
        assert_eq!(
            ignored(&answer),
            "repository created again on the forge",
            "{delivery}: {answer}"
        );
        let (_, again) = s
            .send(forgejo_event(
                &own,
                secret.as_bytes(),
                "push",
                delivery,
                &body,
            ))
            .await;
        assert_eq!(ignored(&again), "duplicate delivery", "{delivery}: {again}");
    }
    assert_eq!(s.runs().await, 1);
    s.tdb.cleanup().await;
}

/// A binding with no id recorded (enabled before ids were, or the forge
/// could not be read then) takes a push whatever id it carries, as before;
/// a re-sync then reads the id from the forge, and a push with another id
/// starts nothing from then on. Registering the hook again for a
/// repository the forge now answers another id for is refused, and the id
/// recorded stays.
#[tokio::test]
async fn a_binding_with_no_id_takes_pushes_until_a_resync_reads_it() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[("acme", "app")]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    assert_eq!(
        s.pg.resolve(&app).await.unwrap().unwrap().forge_repo_id,
        None
    );
    let secret = s.stored_secret(&id).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    let (st, answer) = s
        .send(forgejo_event(
            &own,
            secret.as_bytes(),
            "push",
            "before-1",
            &push_with_id(Some(12)),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");

    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 11);
    let (st, b) = s
        .call("POST", &format!("/v1/connections/{id}/resync"), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        s.pg.resolve(&app).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    let (st, answer) = s
        .send(forgejo_event(
            &own,
            secret.as_bytes(),
            "push",
            "after-1",
            &push_with_id(Some(12)),
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{answer}");
    assert_eq!(s.runs().await, 1);

    // Deleted and created again: the forge answers a new id for the name.
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 13);
    let made_before = stub.lock().unwrap().made.len();
    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{id}/repos/acme/app/webhook"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.contains("created again"), "{b}");
    assert_eq!(stub.lock().unwrap().made.len(), made_before, "no hook made");
    assert_eq!(
        s.pg.resolve(&app).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    s.tdb.cleanup().await;
}

/// A config-declared GitHub connection's repositories are never enabled or
/// re-synced through the API, and GitHub hooks are the App's, so no hook
/// registration reads their ids either: the server's start reads them, with
/// the connection's credential. One the forge does not answer for keeps no
/// id (and takes deliveries as before) and does not stop the others. Before,
/// such a binding never had an id, so a repository created again under its
/// name ran as the Project.
#[tokio::test]
async fn a_start_reads_the_ids_of_a_config_github_connections_repositories() {
    let Some(s) = stack().await else { return };
    // The stub answers `GET /repos/{owner}/{name}` under `/api/v1` as
    // GitHub's API does at its base URL (GitHub Enterprise's is `/api/v3`).
    let (base, stub) = stub_forgejo(&[]).await;
    let base = format!("{base}/api/v1");
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 21);
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: "github-cfg".into(),
                value: b"tok".to_vec(),
            },
        )
        .await
        .unwrap();
    let block = format!(
        "connections:\n  - id: github-cfg\n    kind: github\n    org: acme\n    base_url: {base}\n    \
         credential:\n      env: GH_TOKEN\n    repos:\n      - acme/app\n      - acme/gone\n"
    );
    let specs = scarab_server::config::connections_from_env(&move |k: &str| match k {
        "SCARAB_CONNECTIONS" => Some(block.clone()),
        "GH_TOKEN" => Some("tok".to_string()),
        _ => None,
    })
    .expect("the block is valid")
    .expect("the block has a list");
    scarab_server::forge::connections_config::provision(s.pg.as_ref(), s.secrets.as_ref(), &specs)
        .await
        .unwrap();
    let repo = |name: &str| RepoRef {
        owner: "acme".into(),
        name: name.into(),
    };
    let id_of = |name: &'static str| {
        let pg = s.pg.clone();
        async move {
            pg.resolve(&repo(name))
                .await
                .unwrap()
                .unwrap()
                .forge_repo_id
        }
    };
    assert_eq!(id_of("app").await, None);

    s.move_hooks_report().await;
    assert_eq!(id_of("app").await, Some(21));
    assert_eq!(id_of("gone").await, None);
    s.tdb.cleanup().await;
}

/// A config-declared connection moved to another Forgejo instance (its
/// repositories migrated there, so they have new ids) forgets what it
/// recorded from the old one: each repository's forge id and hook, and the
/// connection's account id and login. The next start reads the new ids and
/// registers the hooks on the new host. Before, the old ids stayed, so the
/// start took each repository for one created again: no hook was made,
/// every delivery was ignored, and disable and enable (the remedy the log
/// names) is refused for a config-owned connection.
#[tokio::test]
async fn a_config_connection_moved_to_another_instance_forgets_the_old_ids() {
    let Some(s) = stack().await else { return };
    let (old, old_stub) = stub_forgejo(&[]).await;
    old_stub
        .lock()
        .unwrap()
        .repo_ids
        .insert("acme/app".into(), 5);
    let (new, new_stub) = stub_forgejo(&[]).await;
    new_stub
        .lock()
        .unwrap()
        .repo_ids
        .insert("acme/app".into(), 6);
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: "forgejo-cfg".into(),
                value: b"tok".to_vec(),
            },
        )
        .await
        .unwrap();
    let provision = |base: String| {
        let s = &s;
        async move {
            scarab_server::forge::connections_config::provision(
                s.pg.as_ref(),
                s.secrets.as_ref(),
                &config_specs(&base, &["acme/app"]),
            )
            .await
            .unwrap();
        }
    };
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    provision(old.clone()).await;
    s.move_hooks_report().await;
    assert_eq!(
        s.pg.resolve(&app).await.unwrap().unwrap().forge_repo_id,
        Some(5)
    );
    // The account the connection's org names on the old host.
    let mut conn = s.pg.get_connection("forgejo-cfg").await.unwrap().unwrap();
    conn.account_id = Some(41);
    conn.account_login = Some("acme".into());
    s.pg.put_connection(&conn).await.unwrap();

    provision(new.clone()).await;
    let conn = s.pg.get_connection("forgejo-cfg").await.unwrap().unwrap();
    assert_eq!((conn.account_id, conn.account_login), (None, None));
    assert_eq!(
        s.pg.resolve(&app).await.unwrap().unwrap().forge_repo_id,
        None
    );

    s.move_hooks_report().await;
    assert_eq!(
        s.pg.resolve(&app).await.unwrap().unwrap().forge_repo_id,
        Some(6)
    );
    assert_eq!(
        hooks_of(&new_stub, "acme/app")
            .into_iter()
            .map(|h| h.url)
            .collect::<Vec<_>>(),
        vec![format!("{PUBLIC_URL}/webhooks/forgejo/forgejo-cfg")]
    );
    s.tdb.cleanup().await;
}
