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
