//! Enabling a repository, registering its hook again, re-syncing and
//! creating a connection: where the hook ends up, which secret signs it,
//! and which bindings the registry refuses.

use super::*;

/// Register webhook (`POST …/repos/{owner}/{name}/webhook`) makes the hook
/// again with the connection's current secret, and a re-sync of the
/// connection moves a hook still on the shared endpoint.
#[tokio::test]
async fn registering_again_and_a_resync_put_the_hook_on_the_connections_endpoint() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[("acme", "app"), ("acme", "lib")]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let first = hooks_of(&stub, "acme/app");
    assert_eq!(first.len(), 1);

    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{id}/repos/acme/app/webhook"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(!b.contains(&secret), "{b}");
    let again = hooks_of(&stub, "acme/app");
    assert_eq!(again.len(), 1, "{again:?}");
    assert_ne!(again[0].id, first[0].id, "made again");
    assert_eq!(again[0].secret.as_deref(), Some(secret.as_str()));

    // `acme/lib` was enabled by an older server: hook on the shared
    // endpoint, marked so.
    let lib = RepoRef {
        owner: "acme".into(),
        name: "lib".into(),
    };
    s.pg.bind_repo(&id, &lib, "acme", "lib").await.unwrap();
    s.pg.set_repo_hook(&id, &lib, RepoHook::Shared)
        .await
        .unwrap();
    {
        let mut st = stub.lock().unwrap();
        st.hooks.insert(
            "acme/lib".into(),
            vec![StubHook {
                id: 500,
                url: format!("{PUBLIC_URL}/webhooks/forgejo"),
                secret: Some("shared-forgejo-secret".into()),
            }],
        );
    }
    let (st, b) = s
        .call("POST", &format!("/v1/connections/{id}/resync"), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let hooks = hooks_of(&stub, "acme/lib");
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0].url, format!("{PUBLIC_URL}/webhooks/forgejo/{id}"));
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    let recorded = s.pg.repo_hooks(&id).await.unwrap();
    assert!(
        recorded.iter().all(|(_, h)| *h == Some(RepoHook::Own)),
        "{recorded:?}"
    );
    s.tdb.cleanup().await;
}

/// Kills: a webhook that Forgejo took and Scarab could not record, with no
/// word in the security event log on who made it, because the answer is 400.
#[tokio::test]
async fn a_hook_made_but_not_recorded_is_in_the_security_event_log() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[("acme", "app")]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let first = hooks_of(&stub, "acme/app");
    for sql in [
        "CREATE FUNCTION refuse_hook() RETURNS trigger LANGUAGE plpgsql AS
         $$ BEGIN RAISE EXCEPTION 'no hook is recorded'; END $$",
        "CREATE TRIGGER refuse_hook BEFORE UPDATE OF hook ON forge_repos
         FOR EACH ROW EXECUTE FUNCTION refuse_hook()",
    ] {
        sqlx::query(sql).execute(&s.tdb.pool).await.unwrap();
    }

    let uri = format!("/v1/connections/{id}/repos/acme/app/webhook");
    let (st, b) = s.call("POST", &uri, None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    let made = hooks_of(&stub, "acme/app");
    assert_ne!(made[0].id, first[0].id, "Forgejo made it");
    let details: Vec<Value> = sqlx::query_scalar(
        "SELECT detail FROM org_security_events
         WHERE kind = 'op.completed' AND op = 'connection.webhook_register'",
    )
    .fetch_all(&s.tdb.pool)
    .await
    .unwrap();
    assert_eq!(details, [json!({ "status": 400 })]);
    s.tdb.cleanup().await;
}

/// A Project is one repository whatever the case of its name (flow audit
/// B16), so a bind of a second spelling of a bound repository is a 409
/// naming the bound one (review RT-L5). It made a second Project that shared
/// the first one's overlays and Policies. The same spelling again is a
/// re-bind and still answers 200.
#[tokio::test]
async fn binding_a_second_spelling_of_a_bound_repository_is_a_409() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "Web-API").await;

    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{id}/repos"),
            Some(json!({ "owner": "acme", "name": "web-api" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.contains("Web-API"), "{b}");
    let bound = s.pg.repos_of(&id).await.unwrap();
    assert_eq!(bound.len(), 1, "{bound:?}");
    assert_eq!(bound[0].name, "Web-API");

    s.bind(&id, "acme", "Web-API").await;

    // The store refuses it too, so the paths that skip the handler's check
    // (configuration at boot, a re-sync) cannot bind it (flow audit L29).
    let err =
        s.pg.bind_repo(
            &id,
            &RepoRef {
                owner: "acme".into(),
                name: "WEB-api".into(),
            },
            "acme",
            "WEB-api",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, scarab_forge::RegistryError::SpelledOtherwise { .. }),
        "{err}"
    );
    assert_eq!(s.pg.repos_of(&id).await.unwrap().len(), 1);
    s.tdb.cleanup().await;
}

fn bound_spelling(
    repo: &str,
    connection: &str,
    managed_by_config: bool,
) -> scarab_server::forge::connections_config::BoundSpelling {
    scarab_server::forge::connections_config::BoundSpelling {
        repo: repo.into(),
        connection: connection.into(),
        managed_by_config,
    }
}

/// Two spellings of one repository bound on a connection made in Settings
/// are listed by the start too, each row with its connection and whether
/// configuration manages it, so the warning can say how to remove each
/// (pre-release verification 0.14.0 N5). Before, the start listed a pair
/// only when the config declared one of its spellings, and nothing when no
/// connection was declared.
#[tokio::test]
async fn two_spellings_on_a_connection_made_in_settings_are_listed_at_the_start() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    for name in ["app", "App"] {
        sqlx::query(
            "INSERT INTO forge_repos (connection_id, owner, name, org, project)
             VALUES ($1, 'acme', $2, 'acme', $2)",
        )
        .bind(&id)
        .bind(name)
        .execute(&s.tdb.pool)
        .await
        .unwrap();
    }
    let done =
        scarab_server::forge::connections_config::provision(s.pg.as_ref(), s.secrets.as_ref(), &[])
            .await
            .unwrap();
    assert_eq!(
        done.twice_bound,
        vec![vec![
            bound_spelling("acme/App", &id, false),
            bound_spelling("acme/app", &id, false),
        ]]
    );
    s.tdb.cleanup().await;
}

/// Two spellings of one repository bound before 0.14.0 refused a second
/// one (a repository renamed `web` -> `Web` on the forge and in the config,
/// which never unbinds) stopped 0.14.0 from starting: provisioning binds
/// every declared repository at each start, and the store refused even the
/// row that already existed (pre-release review 0.14.0 C-2). Now a binding
/// that exists is bound again whatever other spelling there is, the start
/// names both rows, and a new second spelling in the config is left
/// unbound and named instead of stopping the start.
#[tokio::test]
async fn two_spellings_bound_before_the_upgrade_do_not_stop_the_start() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    scarab_server::forge::connections_config::provision(
        s.pg.as_ref(),
        s.secrets.as_ref(),
        &config_specs(&base, &["acme/web"]),
    )
    .await
    .unwrap();
    // What a 0.13 server left: the second spelling beside the first.
    sqlx::query(
        "INSERT INTO forge_repos (connection_id, owner, name, org, project)
         VALUES ('forgejo-cfg', 'acme', 'Web', 'acme', 'Web')",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();

    for declared in [&["acme/Web"][..], &["acme/web", "acme/Web"][..]] {
        let done = scarab_server::forge::connections_config::provision(
            s.pg.as_ref(),
            s.secrets.as_ref(),
            &config_specs(&base, declared),
        )
        .await
        .unwrap_or_else(|e| panic!("{declared:?}: {e}"));
        assert!(done.refused_spellings.is_empty(), "{done:?}");
        assert_eq!(
            done.twice_bound,
            vec![vec![
                bound_spelling("acme/Web", "forgejo-cfg", true),
                bound_spelling("acme/web", "forgejo-cfg", true),
            ]],
            "{done:?}"
        );
    }

    // A third spelling the config adds is a new second spelling: left
    // unbound, and named.
    let done = scarab_server::forge::connections_config::provision(
        s.pg.as_ref(),
        s.secrets.as_ref(),
        &config_specs(&base, &["acme/WEB"]),
    )
    .await
    .unwrap();
    assert_eq!(done.refused_spellings.len(), 1, "{done:?}");
    assert_eq!(done.refused_spellings[0].0, "acme/WEB");
    let mut bound: Vec<String> =
        s.pg.repos_of("forgejo-cfg")
            .await
            .unwrap()
            .into_iter()
            .map(|r| r.name)
            .collect();
    bound.sort();
    assert_eq!(bound, vec!["Web".to_string(), "web".to_string()]);
    s.tdb.cleanup().await;
}

/// Orgs are named exactly (`Acme` is another Org than `acme`), so a
/// repository of one is not a second spelling of the other's
/// (pre-release review 0.14.0 C-3). The check read every Org's bindings: it
/// refused `Acme/web` because `acme/web` was enabled, naming the other
/// tenant's repository in the refusal, and two binds into the two Orgs took
/// different locks.
#[tokio::test]
async fn a_repository_of_another_org_is_not_a_second_spelling() {
    let Some(s) = stack().await else { return };
    for (id, org) in [("fj-lower", "acme"), ("fj-upper", "Acme")] {
        s.pg.put_connection(&ForgeConnection {
            id: id.into(),
            kind: ForgeKind::Forgejo,
            base_url: format!("https://{id}.test"),
            credential_ref: format!("{id}-credential"),
            org: Some(org.into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        let repo = RepoRef {
            owner: org.into(),
            name: "web".into(),
        };
        s.pg.bind_repo(id, &repo, org, "web")
            .await
            .unwrap_or_else(|e| panic!("{org}/web: {e}"));
    }
    assert_eq!(s.pg.repos_of("fj-upper").await.unwrap().len(), 1);
    s.tdb.cleanup().await;
}

/// The forge requests the UI sends, from the fixture its suite checks the
/// client against (`ui/scarab-web-ui/src/fixtures/forge-requests.json`,
/// flow audit L31): each is sent in order, with the content type it names,
/// and answers the status it names. A case this test does not know fails it.
#[tokio::test]
async fn forge_requests_contract() {
    const CONTRACT: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../ui/scarab-web-ui/src/fixtures/forge-requests.json"
    ));
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[("acme", "app")]).await;
    let contract: Value = serde_json::from_str(CONTRACT).unwrap();
    let mut connection = String::new();
    for case in contract["cases"].as_array().unwrap() {
        let name = case["name"].as_str().unwrap();
        let fill = |v: &str| {
            v.replace("{connection}", &connection)
                .replace("{forgejo}", &base)
        };
        let path = fill(case["path"].as_str().unwrap());
        let mut req = Request::builder()
            .method(case["method"].as_str().unwrap())
            .uri(&path);
        if let Some(t) = case["content_type"].as_str() {
            req = req.header("content-type", t);
        }
        let req = match &case["body"] {
            Value::Null => req.body(Body::empty()).unwrap(),
            body => req.body(Body::from(fill(&body.to_string()))).unwrap(),
        };
        let (st, body) = s.send(req).await;
        assert_eq!(
            st.as_u16() as u64,
            case["status"].as_u64().unwrap(),
            "{name}: {path}: {body}"
        );
        match name {
            "create connection" => {
                let v: Value = serde_json::from_str(&body).unwrap();
                connection = v["id"].as_str().unwrap().to_string();
            }
            "list connections" | "list repositories" | "disable" | "remove connection" => {}
            "enable" | "register webhook" => {
                let v: Value = serde_json::from_str(&body).unwrap();
                assert_eq!(v["webhook_registered"], true, "{name}: {body}");
            }
            other => panic!("no expectation for the fixture's case `{other}`"),
        }
    }
    s.tdb.cleanup().await;
}

/// Enabling a repository that moves off another Forgejo connection (a
/// legacy unassigned one) replaces that connection's hook, as a re-sync's
/// move does (pre-release review 0.14.0 C-7). The bind registered the new
/// hook with nothing to replace, so the repository kept a hook posting to
/// the old connection's endpoint, answered "repository not enabled" with a
/// warning for every event.
#[tokio::test]
async fn enabling_a_repository_moved_off_another_connection_replaces_its_hook() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[("acme", "app")]).await;
    s.pg.put_connection(&ForgeConnection {
        id: "forgejo-old".into(),
        kind: ForgeKind::Forgejo,
        base_url: base.clone(),
        credential_ref: "forgejo-old-credential".into(),
        org: None,
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.bind_repo("forgejo-old", &app, "acme", "app")
        .await
        .unwrap();
    s.pg.set_repo_hook("forgejo-old", &app, RepoHook::Own)
        .await
        .unwrap();
    stub.lock().unwrap().hooks.insert(
        "acme/app".into(),
        vec![StubHook {
            id: 700,
            url: format!("{PUBLIC_URL}/webhooks/forgejo/forgejo-old"),
            secret: Some("old-connections-secret".into()),
        }],
    );

    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let urls: Vec<String> = hooks_of(&stub, "acme/app")
        .into_iter()
        .map(|h| h.url)
        .collect();
    assert_eq!(urls, vec![format!("{PUBLIC_URL}/webhooks/forgejo/{id}")]);
    s.tdb.cleanup().await;
}

/// Two registrations of a repository whose connection has no webhook secret
/// yet (one from before), at once: both read it as absent and each makes
/// one. The first value stored is the one both sign their hook with, so the
/// hook that stays carries the stored secret, whichever registration made
/// it.
/// Kills: a write that replaces a value another registration stored and
/// signed a hook with (that hook, if it is the one kept, fails every
/// delivery with 401 while the repository is marked moved).
#[tokio::test]
async fn two_first_registrations_sign_their_hooks_with_the_secret_that_is_stored() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let id = connection_from_before(&s, &base).await;
    assert!(s.stored_secret(id).await.is_none());
    s.secret_race.armed.store(true, Ordering::SeqCst);

    let uri = format!("/v1/connections/{id}/repos/acme/app/webhook");
    let ((st_a, a), (st_b, b)) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        tokio::join!(s.call("POST", &uri, None), s.call("POST", &uri, None))
    })
    .await
    .expect("both registrations end");
    assert_eq!((st_a, st_b), (StatusCode::OK, StatusCode::OK), "{a} {b}");

    let secret = s.stored_secret(id).await.unwrap();
    let made = stub.lock().unwrap().made.clone();
    assert_eq!(made.len(), 2, "{made:?}");
    for hook in &made {
        assert_eq!(hook.secret.as_deref(), Some(secret.as_str()), "{made:?}");
    }
    let hooks = hooks_of(&stub, "acme/app");
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    s.tdb.cleanup().await;
}

/// A connection whose stored webhook secret is empty has none (a
/// zero-length HMAC key is no secret), so registering a hook stores a new
/// one in its place and signs the hook with it.
/// Kills: a first write that does nothing over the empty value
/// (registration then reads back no secret and fails, and no hook is
/// made).
#[tokio::test]
async fn registering_a_hook_replaces_an_empty_stored_webhook_secret() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let id = connection_from_before(&s, &base).await;
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: format!("{id}-webhook-secret"),
                value: Vec::new(),
            },
        )
        .await
        .unwrap();

    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{id}/repos/acme/app/webhook"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");

    let secret = s.stored_secret(id).await.unwrap();
    assert!(!secret.is_empty());
    let hooks = hooks_of(&stub, "acme/app");
    assert_eq!(hooks.len(), 1, "{hooks:?}");
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    s.tdb.cleanup().await;
}

/// Creates of one Forgejo for one Org that run at once leave one
/// connection: the checks made before the write read no lock, so each
/// create is assigned to the Org under its lock and the others are refused
/// with what they wrote removed (flow audit 0.14.0 L32). Before the fix
/// several answered 201 and the Org had a connection for each.
#[tokio::test]
async fn creates_of_one_forgejo_at_once_leave_one_connection() {
    let Some(s) = stack().await else { return };
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    let before = s.secrets.list_scoped(&scope).await.unwrap();
    let create = || {
        let req = Request::builder()
            .method("POST")
            .uri("/v1/connections")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({
                    "kind": "forgejo",
                    "org": "acme",
                    "base_url": "https://git.race.test",
                    "credential": "tok",
                })
                .to_string(),
            ))
            .unwrap();
        let app = s.app.clone();
        tokio::spawn(async move { app.oneshot(req).await.unwrap().status() })
    };
    let tries: Vec<_> = (0..8).map(|_| create()).collect();
    let mut statuses = Vec::new();
    for t in tries {
        statuses.push(t.await.unwrap());
    }
    let created = statuses
        .iter()
        .filter(|s| **s == StatusCode::CREATED)
        .count();
    assert_eq!(created, 1, "{statuses:?}");
    assert!(
        statuses
            .iter()
            .all(|s| *s == StatusCode::CREATED || *s == StatusCode::CONFLICT),
        "{statuses:?}"
    );
    let left: Vec<_> =
        s.pg.list_connections()
            .await
            .unwrap()
            .into_iter()
            .filter(|c| c.base_url == "https://git.race.test")
            .collect();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].org.as_deref(), Some("acme"));
    let mut added: Vec<_> = s
        .secrets
        .list_scoped(&scope)
        .await
        .unwrap()
        .into_iter()
        .filter(|k| !before.contains(k))
        .collect();
    added.sort();
    let id = &left[0].id;
    assert_eq!(
        added,
        vec![format!("{id}-credential"), format!("{id}-webhook-secret")]
    );
}
