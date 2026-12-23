//! The server's startup move of hooks off the shared endpoint, and the two
//! copies of an event Forgejo sends while a repository has a hook on both
//! endpoints: each event starts one Run.

use scarab_forge::DeclaredConnectionStore;

use super::*;

/// A connection from before (no secret of its own, its repository's hook
/// on the shared endpoint, marked `shared` as migration 0125 marks it): the
/// shared endpoint takes its deliveries until the startup move, which
/// replaces the hook with one on the connection's endpoint and its own
/// secret; afterwards the shared endpoint refuses the repository. A second
/// start changes nothing, and a connection whose Forgejo cannot be reached
/// keeps its hook on the shared endpoint.
#[tokio::test]
async fn the_start_moves_a_shared_hook_and_the_shared_endpoint_then_refuses_it() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    let down = RepoRef {
        owner: "globex".into(),
        name: "site".into(),
    };
    for (id, org, url, repo) in [
        ("forgejo-old", "acme", base.as_str(), &app),
        // Nothing listens on port 9 here.
        ("forgejo-down", "globex", "http://127.0.0.1:9", &down),
    ] {
        s.pg.put_connection(&ForgeConnection {
            id: id.into(),
            kind: ForgeKind::Forgejo,
            base_url: url.into(),
            credential_ref: format!("{id}-credential"),
            org: Some(org.into()),
            installation_id: None,
            account_id: None,
            account_login: None,
        })
        .await
        .unwrap();
        s.secrets
            .put(
                &SecretScope::Org {
                    org: FORGE_CREDENTIALS_ORG.into(),
                },
                Secret {
                    key: format!("{id}-credential"),
                    value: b"tok".to_vec(),
                },
            )
            .await
            .unwrap();
        s.pg.bind_repo(id, repo, org, &repo.name).await.unwrap();
        s.pg.set_repo_hook(id, repo, RepoHook::Shared)
            .await
            .unwrap();
    }
    stub.lock().unwrap().hooks.insert(
        "acme/app".into(),
        vec![StubHook {
            id: 900,
            url: format!("{PUBLIC_URL}/webhooks/forgejo"),
            secret: Some("shared-forgejo-secret".into()),
        }],
    );
    stub.lock().unwrap().next_id = 901;

    // Before the move the shared endpoint takes it.
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "old-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);

    // Enabled by an older server during the rollout: no hook recorded,
    // and the move leaves it alone (its connection is not config-owned).
    let unhooked = RepoRef {
        owner: "acme".into(),
        name: "lib".into(),
    };
    s.pg.bind_repo("forgejo-old", &unhooked, "acme", "lib")
        .await
        .unwrap();

    let report = s.move_hooks_report().await;
    // What the start's warning lists (review RT-L2): only the one it could
    // not move, and the one with no hook (flow audit L22).
    assert_eq!(
        report.not_moved,
        BTreeMap::from([("forgejo-down".to_string(), vec![down.clone()])])
    );
    assert_eq!(
        report.no_hook,
        BTreeMap::from([("forgejo-old".to_string(), vec![unhooked.clone()])])
    );
    // The org's repositories page says where each hook posts, and that the
    // shared endpoint is open (flow audit M1, L22).
    for (org, repo, want) in [
        ("acme", "app", "own"),
        ("acme", "lib", "missing"),
        ("globex", "site", "shared"),
    ] {
        let (st, b) = s.call("GET", &format!("/v1/orgs/{org}/repos"), None).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let page: Value = serde_json::from_str(&b).unwrap();
        assert_eq!(page["shared_webhook_open"], true, "{b}");
        let row = page["repos"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == repo)
            .unwrap_or_else(|| panic!("{b}"))
            .clone();
        assert_eq!(row["webhook"], want, "{row}");
        assert_eq!(row["managed_by_config"], false, "{row}");
    }

    let secret = s
        .stored_secret("forgejo-old")
        .await
        .expect("made at the move");
    let hooks = hooks_of(&stub, "acme/app");
    assert_eq!(hooks.len(), 1, "the shared hook is gone: {hooks:?}");
    assert_eq!(
        hooks[0].url,
        format!("{PUBLIC_URL}/webhooks/forgejo/forgejo-old")
    );
    assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
    let recorded = s.pg.repo_hooks("forgejo-old").await.unwrap();
    assert_eq!(
        recorded,
        vec![(app.clone(), Some(RepoHook::Own)), (unhooked.clone(), None)]
    );
    // The move records when it moved the hook, which opens the hour its
    // endpoint takes the move's id.
    let moved = s.pg.resolve(&app).await.unwrap().unwrap();
    assert!(
        moved.hook_moved_age_ms.is_some(),
        "the move is timed: {moved:?}"
    );
    // The unreachable one stays where it was, and is tried next start.
    let recorded = s.pg.repo_hooks("forgejo-down").await.unwrap();
    assert_eq!(recorded, vec![(down.clone(), Some(RepoHook::Shared))]);

    // The shared endpoint now refuses the moved repository ...
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "old-2",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");
    assert_eq!(s.runs().await, 1);
    // ... and still takes the one whose hook did not move.
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "globex",
            "site",
            "old-3",
        ))
        .await;
    assert_ne!(ignored(&body), "repository not enabled", "{st} {body}");
    // The connection's endpoint takes the moved one: a later push (the
    // same payload within the hour would be a late copy of `old-1`).
    let (st, body) = s
        .send(forgejo_event(
            "/webhooks/forgejo/forgejo-old",
            secret.as_bytes(),
            "push",
            "new-1",
            &payload(json!({ "ref": "refs/heads/main", "after": "c0ffee2" })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");

    // A second start moves nothing.
    let made = stub.lock().unwrap().next_id;
    s.move_hooks().await;
    assert_eq!(stub.lock().unwrap().next_id, made, "no hook made again");
    s.tdb.cleanup().await;
}

/// A replica that starts while another holds the move's lease waits for
/// it, then runs the pass and reports the hooks left on the shared
/// endpoint, so each start warns (flow audit L23). Before, it returned at
/// once and warned of nothing.
#[tokio::test]
async fn a_replica_that_waits_for_the_lease_still_reports_hooks_left_on_the_shared_endpoint() {
    let Some(s) = stack().await else { return };
    let site = RepoRef {
        owner: "globex".into(),
        name: "site".into(),
    };
    s.pg.put_connection(&ForgeConnection {
        id: "forgejo-down".into(),
        kind: ForgeKind::Forgejo,
        // Nothing listens on port 9 here.
        base_url: "http://127.0.0.1:9".into(),
        credential_ref: "forgejo-down-credential".into(),
        org: Some("globex".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    s.pg.bind_repo("forgejo-down", &site, "globex", "site")
        .await
        .unwrap();
    s.pg.set_repo_hook("forgejo-down", &site, RepoHook::Shared)
        .await
        .unwrap();

    // Another replica is moving the hooks.
    s.pg.lease(HOOK_MOVE_LEASE, "replica-x", 60_000)
        .await
        .unwrap();
    let waiting = spawn_hook_move(HookMove {
        db: s.pg.clone(),
        connections: s.pg.clone(),
        secrets: s.secrets.clone(),
        adapters: s.registry.clone(),
        public_url: PUBLIC_URL.into(),
        owner: "replica-b".into(),
        shared_secret_set: true,
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(!waiting.is_finished(), "it waits for the lease");

    s.pg.release_lease(HOOK_MOVE_LEASE, "replica-x")
        .await
        .unwrap();
    let report = tokio::time::timeout(std::time::Duration::from_secs(30), waiting)
        .await
        .expect("it runs once the lease is free")
        .unwrap();
    assert!(report.led, "{report:?}");
    assert_eq!(
        report.not_moved,
        BTreeMap::from([("forgejo-down".to_string(), vec![site])])
    );
    s.tdb.cleanup().await;
}

/// A mover that loses its lease in the middle of a repository's move, and
/// the replica that takes the lease over and moves the same repository
/// (review A1). Both make a hook on the connection's endpoint before either
/// deletes one, as the stub holds the creates until both arrive. Each
/// repository ends with one hook, on the connection's endpoint, signed with
/// the stored secret, and marked moved; no repository is left without a
/// hook, and the hook that stays is never deleted. The old hook may be
/// deleted by both, and the second delete is answered 404.
/// Kills: a registration that keeps the hook it made and deletes only the
/// ones it listed before making it (two hooks on the connection's endpoint,
/// so every event is delivered twice and, once marked moved, starts two
/// Runs), and one that deletes every other hook at its URL (each racer
/// deletes the other's, leaving none).
#[tokio::test]
async fn a_mover_that_loses_its_lease_mid_move_and_its_successor_leave_one_hook_per_repo() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let id = "forgejo-old";
    s.pg.put_connection(&ForgeConnection {
        id: id.into(),
        kind: ForgeKind::Forgejo,
        base_url: base.clone(),
        credential_ref: format!("{id}-credential"),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    s.secrets
        .put(
            &SecretScope::Org {
                org: FORGE_CREDENTIALS_ORG.into(),
            },
            Secret {
                key: format!("{id}-credential"),
                value: b"tok".to_vec(),
            },
        )
        .await
        .unwrap();
    let repos = ["app", "lib"].map(|name| RepoRef {
        owner: "acme".into(),
        name: name.into(),
    });
    for (i, repo) in repos.iter().enumerate() {
        s.pg.bind_repo(id, repo, "acme", &repo.name).await.unwrap();
        s.pg.set_repo_hook(id, repo, RepoHook::Shared)
            .await
            .unwrap();
        stub.lock().unwrap().hooks.insert(
            format!("acme/{}", repo.name),
            vec![StubHook {
                id: 900 + i as u64,
                url: format!("{PUBLIC_URL}/webhooks/forgejo"),
                secret: Some("shared-forgejo-secret".into()),
            }],
        );
    }
    let arrived = Arc::new(tokio::sync::Notify::new());
    {
        let mut st = stub.lock().unwrap();
        st.next_id = 910;
        st.post_gate = Some(PostGate {
            repo: "acme/app".into(),
            left: 2,
            barrier: Arc::new(tokio::sync::Barrier::new(2)),
            arrived: arrived.clone(),
        });
    }
    let mover = |owner: &str| {
        spawn_hook_move(HookMove {
            db: s.pg.clone(),
            connections: s.pg.clone(),
            secrets: s.secrets.clone(),
            adapters: s.registry.clone(),
            public_url: PUBLIC_URL.into(),
            owner: owner.into(),
            shared_secret_set: true,
        })
    };

    // A lists `acme/app`'s hooks and is held making its own; its lease
    // lapses there, and B takes it over and moves the same repositories.
    let a = mover("replica-a");
    tokio::time::timeout(std::time::Duration::from_secs(10), arrived.notified())
        .await
        .expect("A reaches the create");
    s.pg.release_lease(HOOK_MOVE_LEASE, "replica-a")
        .await
        .unwrap();
    let b = mover("replica-b");
    let (a, b) = tokio::time::timeout(std::time::Duration::from_secs(30), async {
        (a.await.unwrap(), b.await.unwrap())
    })
    .await
    .expect("both movers end");
    assert!(a.led && b.led, "{a:?} {b:?}");

    let log = stub.lock().unwrap().log.clone();
    let app_log: Vec<&String> = log.iter().filter(|l| l.contains("acme/app")).collect();
    let posts: Vec<usize> = (0..app_log.len())
        .filter(|&i| app_log[i].starts_with("POST"))
        .collect();
    let first_delete = app_log.iter().position(|l| l.starts_with("DELETE"));
    assert!(
        posts.len() == 2 && first_delete.is_some_and(|d| posts[1] < d),
        "both made a hook before either deleted one: {log:?}"
    );

    let secret = s.stored_secret(id).await.unwrap();
    for repo in &repos {
        let name = format!("acme/{}", repo.name);
        let hooks = hooks_of(&stub, &name);
        assert_eq!(hooks.len(), 1, "{name}: {hooks:?}; {log:?}");
        assert_eq!(hooks[0].url, format!("{PUBLIC_URL}/webhooks/forgejo/{id}"));
        assert_eq!(hooks[0].secret.as_deref(), Some(secret.as_str()));
        let kept = format!("DELETE {name} {} ", hooks[0].id);
        assert!(
            !log.iter().any(|l| l.starts_with(&kept)),
            "{name}: the hook that stays was never deleted: {log:?}"
        );
    }
    let recorded = s.pg.repo_hooks(id).await.unwrap();
    assert_eq!(
        recorded,
        repos
            .iter()
            .map(|r| (r.clone(), Some(RepoHook::Own)))
            .collect::<Vec<_>>()
    );
    s.tdb.cleanup().await;
}

/// The move makes the new hook before it deletes the old one, so a push in
/// between is sent to both, with two delivery ids (review A1). While the
/// repository is still marked `shared`, the second copy is answered as a
/// duplicate and starts no Run. A copy the connection's endpoint takes only
/// after the repository is marked moved is a duplicate too, for an hour
/// after the first copy arrived; after that a push with the same payload
/// is a push of its own and runs.
/// Kills: using the delivery id once the repository is marked moved (the
/// late copy starts a second Run), and a match with no bound (the later
/// push is swallowed).
#[tokio::test]
async fn a_push_sent_to_both_hooks_during_the_move_starts_one_run() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    // Mid-move: the hook on the connection's endpoint is made, the old one
    // is not deleted yet, and the repository is still marked shared.
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    let own = format!("/webhooks/forgejo/{id}");

    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "old-hook-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    let (st, body) = s
        .send(push(&own, secret.as_bytes(), "acme", "app", "new-hook-1"))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "duplicate delivery", "{body}");
    assert_eq!(s.runs().await, 1);

    // The move finishes; the connection's endpoint takes a copy of the
    // push only now.
    s.pg.set_repo_hook(&id, &app, RepoHook::Own).await.unwrap();
    let (st, body) = s
        .send(push(
            &own,
            secret.as_bytes(),
            "acme",
            "app",
            "new-hook-late",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "duplicate delivery", "{body}");
    assert_eq!(s.runs().await, 1);

    // Two hours on, the same payload is another push.
    sqlx::query(
        "UPDATE webhook_deliveries SET at = at - 2 * 60 * 60 * 1000
         WHERE starts_with(id, 'hook-move:')",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, body) = s
        .send(push(&own, secret.as_bytes(), "acme", "app", "new-hook-2"))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 2);
    s.tdb.cleanup().await;
}

/// Every event kind a Forgejo delivery can start a Run from, sent to both
/// hooks during the move (review A1): each pair of copies starts one Run,
/// and a second event of the same kind that differs in what identifies it
/// (the pull request at a new head, the tag at a new commit, another
/// release, another comment with the same text) starts its own.
/// Kills: a key per kind that leaves a kind out (its copy starts a second
/// Run), and a key built from the normalized event (a tag carries no
/// commit and a comment no id there, so the second event is taken for a
/// copy).
#[tokio::test]
async fn every_event_sent_to_both_hooks_during_the_move_starts_one_run() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    let own = format!("/webhooks/forgejo/{id}");

    let events = [
        (
            "pull_request",
            pull_request("opened", "aaaa001", "2026-12-06T10:00:00Z"),
            pull_request("synchronized", "aaaa002", "2026-12-06T10:05:00Z"),
        ),
        ("push", tag("bbbb001"), tag("bbbb002")),
        ("release", release(41), release(42)),
        ("issue_comment", comment(51), comment(52)),
    ];
    let mut runs = 0;
    for (i, (event, first, second)) in events.iter().enumerate() {
        let (st, body) = s
            .send(forgejo_event(
                "/webhooks/forgejo",
                SHARED_SECRET,
                event,
                &format!("old-hook-{i}"),
                first,
            ))
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{event}: {body}");
        runs += 1;
        let (st, body) = s
            .send(forgejo_event(
                &own,
                secret.as_bytes(),
                event,
                &format!("new-hook-{i}"),
                first,
            ))
            .await;
        assert_eq!(st, StatusCode::OK, "{event}: {body}");
        assert_eq!(ignored(&body), "duplicate delivery", "{event}: {body}");
        assert_eq!(s.runs().await, runs, "{event}: one Run for both copies");

        let (st, body) = s
            .send(forgejo_event(
                &own,
                secret.as_bytes(),
                event,
                &format!("new-hook-{i}-next"),
                second,
            ))
            .await;
        assert_eq!(st, StatusCode::ACCEPTED, "{event}: {body}");
        runs += 1;
        assert_eq!(s.runs().await, runs, "{event}: the next event runs");
    }
    s.tdb.cleanup().await;
}

/// While a repository stays marked `shared` (a move that keeps failing),
/// a payload is matched to the first copy only for an hour after that copy
/// arrived, as on the connection's endpoint after the move: past it, a
/// push with the same payload (a replay from Forgejo, a tag pushed again at
/// the same commit) runs.
/// Kills: a move id with no bound on the shared side (the later push is
/// answered as a duplicate for as long as deliveries are kept).
#[tokio::test]
async fn a_move_id_is_matched_for_an_hour_while_the_repo_stays_shared() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    let body = tag("dddd001");
    let (st, answer) = s
        .send(forgejo_event(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "push",
            "old-1",
            &body,
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    let (st, answer) = s
        .send(forgejo_event(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "push",
            "old-2",
            &body,
        ))
        .await;
    assert_eq!(ignored(&answer), "duplicate delivery", "{st} {answer}");
    assert_eq!(s.runs().await, 1);

    sqlx::query(
        "UPDATE webhook_deliveries SET at = at - 2 * 60 * 60 * 1000
         WHERE starts_with(id, 'hook-move:')",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, answer) = s
        .send(forgejo_event(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "push",
            "old-3",
            &body,
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(s.runs().await, 2);
    s.tdb.cleanup().await;
}

/// For an hour after a repository is marked moved, a delivery on its
/// connection's endpoint takes the move's id even when none is recorded
/// under it yet, so a copy that reached the endpoint after the mark and one
/// that read the repository as not moved before it meet on one id. Past
/// the hour, a delivery with no copy recorded takes its own id.
/// Kills: a store that does not record when the hook moved, or does not
/// read it back (the second copy here starts a second Run); a window that
/// never closes (the later pair is taken for one event).
#[tokio::test]
async fn a_repo_marked_moved_within_the_hour_takes_the_moves_id_on_its_endpoint() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    s.pg.set_repo_hook(&id, &app, RepoHook::Shared)
        .await
        .unwrap();
    s.pg.set_repo_hook(&id, &app, RepoHook::Own).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    let send = |delivery: &'static str, body: Value| {
        let (s, own, secret) = (&s, &own, &secret);
        async move {
            s.send(forgejo_event(
                own,
                secret.as_bytes(),
                "push",
                delivery,
                &body,
            ))
            .await
        }
    };

    let (st, answer) = send("new-1", tag("eeee001")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    let (st, answer) = send("new-2", tag("eeee001")).await;
    assert_eq!(ignored(&answer), "duplicate delivery", "{st} {answer}");
    assert_eq!(s.runs().await, 1);

    sqlx::query(
        "UPDATE forge_repos SET hook_moved_at = hook_moved_at - 2 * 60 * 60 * 1000
         WHERE connection_id = $1",
    )
    .bind(&id)
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, answer) = send("new-3", tag("eeee002")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    let (st, answer) = send("new-4", tag("eeee002")).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(s.runs().await, 3);
    s.tdb.cleanup().await;
}

/// A config-declared connection's repositories can be registered again only
/// by the server's start, so a start registers again one recorded on the
/// connection's endpoint whose hook is no longer on the repository (deleted
/// in Forgejo, or `SCARAB_PUBLIC_URL` changed), and leaves one whose hook
/// is there alone (pre-release review 0.14.0 C-6). Before, a hook recorded
/// `own` was never looked at again, and no action short of SQL brought it
/// back.
#[tokio::test]
async fn a_start_registers_a_config_connections_missing_hook_again() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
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
    scarab_server::forge::connections_config::provision(
        s.pg.as_ref(),
        s.secrets.as_ref(),
        &config_specs(&base, &["acme/app"]),
    )
    .await
    .unwrap();
    s.move_hooks_report().await;
    let own = format!("{PUBLIC_URL}/webhooks/forgejo/forgejo-cfg");
    let urls = |stub: &Stub| -> Vec<String> {
        hooks_of(stub, "acme/app")
            .into_iter()
            .map(|h| h.url)
            .collect()
    };
    assert_eq!(urls(&stub), vec![own.clone()]);
    let app = RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    };
    assert_eq!(
        s.pg.repo_hooks("forgejo-cfg").await.unwrap(),
        vec![(app.clone(), Some(RepoHook::Own))]
    );

    // The hook is there: the next start makes none.
    let made = stub.lock().unwrap().made.len();
    s.move_hooks_report().await;
    assert_eq!(stub.lock().unwrap().made.len(), made);

    // Deleted in Forgejo: the next start registers it again.
    stub.lock().unwrap().hooks.remove("acme/app");
    s.move_hooks_report().await;
    assert_eq!(urls(&stub), vec![own]);
    s.tdb.cleanup().await;
}

/// Deletes a webhook secret while the block that moves its connection is
/// applied, says so, and holds the block until another session waits for a
/// lock of it.
struct DeletesThenHolds<'a> {
    s: &'a Stack,
    deleted: &'a tokio::sync::Notify,
}

#[async_trait::async_trait]
impl scarab_forge::WebhookSecretStore for DeletesThenHolds<'_> {
    async fn delete_webhook_secret(&self, connection: &str) -> Result<(), String> {
        let scope = SecretScope::Org {
            org: FORGE_CREDENTIALS_ORG.into(),
        };
        let key = format!("{connection}-webhook-secret");
        self.s.secrets.delete(&scope, &key).await.unwrap();
        self.deleted.notify_one();
        for _ in 0..500 {
            let waits: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock')",
            )
            .fetch_one(&self.s.tdb.pool)
            .await
            .unwrap();
            if waits {
                return Ok(());
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Err("no other session came".into())
    }
}

/// A server that serves registers a hook while another one starts and moves
/// the connection to another host, between the delete of the old webhook
/// secret and the commit. The secret it makes is given to the old host, so
/// it does not stay: the new host's hooks are signed with one the old host
/// never saw. The gate holds the serving server at its read of the secret,
/// past its writes to the repository's row, which would wait for the block.
/// Mutation killed: the URL not read again, or read without waiting for the
/// commit.
#[tokio::test]
async fn a_secret_made_while_the_connection_moves_does_not_reach_the_new_host() {
    let Some(s) = stack().await else {
        return;
    };
    let (old, old_stub) = stub_forgejo(&[]).await;
    let (new, new_stub) = stub_forgejo(&[]).await;
    for stub in [&old_stub, &new_stub] {
        let mut st = stub.lock().unwrap();
        st.repo_ids.insert("acme/app".into(), 41);
    }
    let credential = Secret {
        key: "forgejo-cfg".into(),
        value: b"tok".to_vec(),
    };
    let scope = SecretScope::Org {
        org: FORGE_CREDENTIALS_ORG.into(),
    };
    s.secrets.put(&scope, credential).await.unwrap();
    let block = |base: &str| -> Vec<scarab_forge::DeclaredConnection> {
        config_specs(base, &["acme/app"])
            .iter()
            .map(scarab_server::forge::connections_config::declared_connection)
            .collect()
    };
    // The first read is the one that finds the secret there is.
    let gate = Arc::new(ReadGate {
        at: 2,
        reached: Default::default(),
        go: Default::default(),
    });
    let gated = Arc::new(CountingSecrets {
        inner: s.secrets.clone(),
        hook_secret_reads: Default::default(),
        race: Default::default(),
        gate: Some(gate.clone()),
    });
    let at_start = DeletesThenHolds {
        s: &s,
        deleted: &gate.go,
    };
    let first = s.pg.apply_declared(&block(&old), &at_start).await;
    first.unwrap().unwrap();
    s.move_hooks_report().await;
    let before = s.stored_secret("forgejo-cfg").await.unwrap();
    // Gone on the forge, so the next hook move registers it again.
    old_stub.lock().unwrap().hooks.clear();

    let (moved, ()) = tokio::join!(
        async {
            gate.reached.notified().await;
            s.pg.apply_declared(&block(&new), &at_start).await
        },
        async {
            s.move_hooks_with(gated).await;
        }
    );
    assert_eq!(moved.unwrap().unwrap().plan.rehosted, ["forgejo-cfg"]);
    let given = hooks_of(&old_stub, "acme/app");
    assert_eq!(given.len(), 1, "the window was reached");
    let given = given[0].secret.clone().unwrap();
    assert_ne!(given, before);
    assert_eq!(s.stored_secret("forgejo-cfg").await, None);

    s.move_hooks_report().await;
    let on_new = hooks_of(&new_stub, "acme/app");
    assert_eq!(on_new.len(), 1);
    let signed_with = on_new[0].secret.clone();
    assert_eq!(signed_with, s.stored_secret("forgejo-cfg").await);
    assert_ne!(signed_with, Some(given));
    s.tdb.cleanup().await;
}
