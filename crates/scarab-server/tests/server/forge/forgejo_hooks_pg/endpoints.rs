//! Which Forgejo endpoint takes a delivery, and the id it is recorded
//! under: a connection's own endpoint reaches only its repositories, the
//! shared one only repositories whose hook has not moved and only until it
//! closes, and no sender's id can take another delivery's key.

use super::*;

/// The audit's attack: the admin of one Forgejo host signs a push naming
/// another org's repository. With a secret per connection, a delivery
/// signed for connection A and naming a repository bound through B starts
/// nothing; B's own delivery runs; A's secret does not open B's endpoint;
/// and neither secret appears in any API response.
#[tokio::test]
async fn a_delivery_signed_for_one_connection_does_not_reach_another_connections_repo() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let a = s.create("acme", &base).await;
    let b = s.create("globex", &base).await;
    let bind_a = s.bind(&a, "acme", "app").await;
    let bind_b = s.bind(&b, "globex", "site").await;

    let site = hooks_of(&stub, "globex/site");
    assert_eq!(site.len(), 1, "{site:?}");
    assert_eq!(site[0].url, format!("{PUBLIC_URL}/webhooks/forgejo/{b}"));
    let secret_a = s.stored_secret(&a).await.expect("A has its own secret");
    let secret_b = s.stored_secret(&b).await.expect("B has its own secret");
    assert_ne!(secret_a, secret_b);
    assert_eq!(secret_b.len(), 64, "32 random bytes, hex-encoded");
    assert_eq!(site[0].secret.as_deref(), Some(secret_b.as_str()));
    assert_eq!(
        hooks_of(&stub, "acme/app")[0].secret.as_deref(),
        Some(secret_a.as_str())
    );

    // A's admin signs a push naming B's repository, on A's endpoint.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{a}"),
            secret_a.as_bytes(),
            "globex",
            "site",
            "forged-1",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");
    // ... on B's endpoint, with A's secret.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_a.as_bytes(),
            "globex",
            "site",
            "forged-2",
        ))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{body}");
    // ... on the shared endpoint, with the server-wide secret: B's hook was
    // made on its own endpoint, so the shared one does not take it.
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "globex",
            "site",
            "forged-3",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");
    // An unknown connection is answered as a bad signature.
    let (st, _) = s
        .send(push(
            "/webhooks/forgejo/forgejo-nope",
            secret_a.as_bytes(),
            "globex",
            "site",
            "forged-4",
        ))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(s.runs().await, 0, "no forged delivery started a Run");

    // B's own delivery runs.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_b.as_bytes(),
            "globex",
            "site",
            "real-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);

    // The secrets never leave.
    let (_, list) = s.call("GET", "/v1/connections", None).await;
    let (_, one) = s.call("GET", "/v1/connections?org=globex", None).await;
    for (what, raw) in [
        ("list", &list),
        ("list for globex", &one),
        ("bind a", &bind_a),
        ("bind b", &bind_b),
    ] {
        assert!(!raw.contains(&secret_a), "A's secret in {what}: {raw}");
        assert!(!raw.contains(&secret_b), "B's secret in {what}: {raw}");
    }
    s.tdb.cleanup().await;
}

/// A post to a connection's endpoint is unauthenticated until its signature
/// is checked, so it must cost little before that (review RT-L4). A post
/// with no signature, or one that is not 64 hex digits, reads no secret;
/// a burst of well-formed wrong signatures reads the connection's secret
/// once and then uses the copy the server keeps for a minute. A signed
/// delivery still runs.
#[tokio::test]
async fn unsigned_and_repeated_bad_posts_do_not_read_the_secret_each_time() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    s.hook_secret_reads.store(0, Ordering::SeqCst);

    let mut unsigned = push(&own, b"x", "acme", "app", "u-1");
    unsigned.headers_mut().remove("x-forgejo-signature");
    let (st, _) = s.send(unsigned).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let mut short = push(&own, b"x", "acme", "app", "u-2");
    short
        .headers_mut()
        .insert("x-forgejo-signature", "abc".parse().unwrap());
    let (st, _) = s.send(short).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(s.hook_secret_reads.load(Ordering::SeqCst), 0);

    for i in 0..20 {
        let (st, _) = s
            .send(push(&own, b"wrong", "acme", "app", &format!("bad-{i}")))
            .await;
        assert_eq!(st, StatusCode::UNAUTHORIZED);
    }
    assert_eq!(s.hook_secret_reads.load(Ordering::SeqCst), 1);

    let (st, body) = s
        .send(push(&own, secret.as_bytes(), "acme", "app", "real-1"))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    s.tdb.cleanup().await;
}

/// The shared endpoint closes seven days after migration 0125 ran (flow
/// audit M1, owner decision). Before, it takes a signed delivery for a
/// repository whose hook has not moved; after, the same delivery is
/// answered 410 naming the date, is recorded as finished, and starts no
/// Run, and the org page says the endpoint is closed. The connection's own
/// endpoint is not affected.
#[tokio::test]
async fn the_shared_endpoint_closes_seven_days_after_the_upgrade() {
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

    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "early-1",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);
    let (_, b) = s.call("GET", "/v1/orgs/acme/repos", None).await;
    let page: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(page["shared_webhook_open"], true, "{b}");
    let closes_at = page["shared_webhook_closes_at"].as_i64().expect("known");
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let week = 7 * 24 * 60 * 60 * 1000;
    assert!(
        (closes_at - (now_ms + week)).abs() < 10 * 60 * 1000,
        "a week from the migration: {closes_at} vs {now_ms}"
    );

    // Eight days later.
    sqlx::query(
        "UPDATE _sqlx_migrations SET installed_on = installed_on - interval '8 days'
         WHERE version = 125",
    )
    .execute(&s.tdb.pool)
    .await
    .unwrap();
    let (st, body) = s
        .send(push(
            "/webhooks/forgejo",
            SHARED_SECRET,
            "acme",
            "app",
            "late-1",
        ))
        .await;
    assert_eq!(st, StatusCode::GONE, "{body}");
    assert!(body.contains("/webhooks/forgejo closed on "), "{body}");
    assert!(body.contains("UTC"), "{body}");
    assert_eq!(s.runs().await, 1, "no Run after the cutoff");
    let recorded =
        s.pg.delivery_record(ForgeKind::Forgejo, "late-1")
            .await
            .unwrap()
            .expect("the refused delivery is recorded");
    assert!(recorded.finished, "{recorded:?}");
    // A wrong signature is still 401, and records nothing.
    let (st, _) = s
        .send(push("/webhooks/forgejo", b"wrong", "acme", "app", "late-2"))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert!(s
        .pg
        .delivery_record(ForgeKind::Forgejo, "late-2")
        .await
        .unwrap()
        .is_none());
    let (_, b) = s.call("GET", "/v1/orgs/acme/repos", None).await;
    let page: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(page["shared_webhook_open"], false, "{b}");

    // The connection's endpoint still takes the repository's deliveries
    // once its hook has moved.
    s.pg.set_repo_hook(&id, &app, RepoHook::Own).await.unwrap();
    let (st, body) = s
        .send(forgejo_event(
            &format!("/webhooks/forgejo/{id}"),
            secret.as_bytes(),
            "push",
            "own-1",
            &payload(json!({ "ref": "refs/heads/main", "after": "c0ffee9" })),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    s.tdb.cleanup().await;
}

/// A delivery on a connection's endpoint is recorded under an id scoped to
/// that connection (flow audit L28): a sender holding connection A's secret
/// who records, ahead of it, the id of a delivery B's Forgejo will send does
/// not have B's delivery answered as a duplicate.
#[tokio::test]
async fn a_delivery_id_recorded_on_one_connection_does_not_stop_anothers() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let a = s.create("acme", &base).await;
    let b = s.create("globex", &base).await;
    s.bind(&a, "acme", "app").await;
    s.bind(&b, "globex", "site").await;
    let secret_a = s.stored_secret(&a).await.unwrap();
    let secret_b = s.stored_secret(&b).await.unwrap();

    // A's secret, B's repository, the id B's next delivery will carry.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{a}"),
            secret_a.as_bytes(),
            "globex",
            "site",
            "next-uuid",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "repository not enabled", "{body}");

    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_b.as_bytes(),
            "globex",
            "site",
            "next-uuid",
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, 1);
    // A redelivery on B's endpoint is still a duplicate.
    let (st, body) = s
        .send(push(
            &format!("/webhooks/forgejo/{b}"),
            secret_b.as_bytes(),
            "globex",
            "site",
            "next-uuid",
        ))
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    assert_eq!(ignored(&body), "duplicate delivery", "{body}");
    s.tdb.cleanup().await;
}

/// Both Forgejo endpoints answer a delivery with no delivery id 400, and
/// one with no signature 401, before the signature is checked (flow audit
/// L24): the shared endpoint verified first and answered 401.
#[tokio::test]
async fn both_forgejo_endpoints_refuse_a_delivery_with_no_id_before_its_signature() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    let own = format!("/webhooks/forgejo/{id}");
    for uri in [own.as_str(), "/webhooks/forgejo"] {
        let mut no_id = push(uri, b"wrong", "acme", "app", "unused");
        no_id.headers_mut().remove("x-forgejo-delivery");
        let (st, body) = s.send(no_id).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {body}");
        let mut unsigned = push(uri, SHARED_SECRET, "acme", "app", "u-1");
        unsigned.headers_mut().remove("x-forgejo-signature");
        let (st, body) = s.send(unsigned).await;
        assert_eq!(st, StatusCode::UNAUTHORIZED, "{uri}: {body}");
    }
    s.tdb.cleanup().await;
}

/// The id a delivery is recorded under during a hook move is made by the
/// server, so a delivery id a sender chose may not take its form (review
/// A1): the signature covers only the body, and anyone holding any
/// connection's secret could send a signed no-op under another
/// connection's move id and mark it finished, so the real copies of that
/// event would be answered as duplicates. Such a delivery is refused 400
/// on both endpoints and under both headers, before it is recorded, and
/// the event it names still runs.
/// Kills: recording a header id in the move ids' namespace.
#[tokio::test]
async fn a_delivery_id_in_the_form_of_a_move_id_is_refused() {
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
    let forged = format!("hook-move:{id}:{}", "0".repeat(64));

    let body = tag("cccc001");
    for (uri, key) in [
        (own.as_str(), secret.as_bytes()),
        ("/webhooks/forgejo", SHARED_SECRET),
    ] {
        let (st, answer) = s
            .send(forgejo_event(uri, key, "push", &forged, &body))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {answer}");
        let mut gitea = forgejo_event(uri, key, "push", "unused", &body);
        gitea.headers_mut().remove("x-forgejo-delivery");
        gitea
            .headers_mut()
            .insert("x-gitea-delivery", forged.parse().unwrap());
        let (st, answer) = s.send(gitea).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri} (gitea): {answer}");
    }
    let (st, answer) = s
        .send(forgejo_event(
            &own,
            secret.as_bytes(),
            "push",
            "real-1",
            &body,
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    s.tdb.cleanup().await;
}

/// A connection's endpoint records a delivery as `{connection}:{id}`, so a
/// sender holding the shared secret could record, ahead of it, the id a
/// connection's delivery will be recorded under, by sending that text as
/// its own delivery id (pre-release review 0.14.0 C-12). A delivery id with
/// a `:` is refused 400 on every endpoint before it is recorded, and the
/// connection's own delivery under the same UUID then runs.
#[tokio::test]
async fn a_delivery_id_with_a_colon_is_refused() {
    let Some(s) = stack().await else { return };
    let (base, _stub) = stub_forgejo(&[]).await;
    let id = s.create("acme", &base).await;
    s.bind(&id, "acme", "app").await;
    let secret = s.stored_secret(&id).await.unwrap();
    let own = format!("/webhooks/forgejo/{id}");
    let uuid = "6d1c2a3e-0000-4000-8000-000000000001";
    let aliased = format!("{id}:{uuid}");
    let body = tag("dddd001");
    for (uri, key) in [
        ("/webhooks/forgejo", SHARED_SECRET),
        (own.as_str(), secret.as_bytes()),
    ] {
        let (st, answer) = s
            .send(forgejo_event(uri, key, "push", &aliased, &body))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{uri}: {answer}");
    }
    let (st, answer) = s
        .send(forgejo_event(&own, secret.as_bytes(), "push", uuid, &body))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{answer}");
    assert_eq!(s.runs().await, 1);
    s.tdb.cleanup().await;
}
