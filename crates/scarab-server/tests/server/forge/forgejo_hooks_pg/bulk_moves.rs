//! The moves of every Project of a connection at once (git-bug cab52ae),
//! through the API, on Postgres, against the stub Forgejo: each Project is
//! checked and moved on its own, only the confirmed ones move, and what the
//! forge did not answer is never reported as checked.
//!
//! That the passkey covers the exact list is `auth/step_up/always_ask.rs`.

use std::time::Duration;

use super::connection_moves::{events, two_connections};
use super::*;
use scarab_project::repair::{DiagnosisFacts, DiagnosisStore, Noted, RepositoryRecreated};

/// Bind `acme/{name}`, of forge id `id`, through `conn`.
async fn add(s: &Stack, stub: &Stub, conn: &str, name: &str, id: u64) {
    let full = format!("acme/{name}");
    stub.lock().unwrap().repo_ids.insert(full, id);
    s.bind(conn, "acme", name).await;
}

async fn post(s: &Stack, uri: &str, body: Value) -> (StatusCode, Value) {
    let (st, b) = s.call("POST", uri, Some(body)).await;
    (st, serde_json::from_str(&b).unwrap_or(json!({ "raw": b })))
}

async fn check(s: &Stack, from: &str, to: &str, after: Option<&str>) -> (StatusCode, Value) {
    let mut body = json!({ "from_connection_id": from, "to_connection_id": to });
    if let Some(after) = after {
        body["after"] = json!(after);
    }
    post(s, "/v1/orgs/acme/diagnoses/bulk-moves", body).await
}

/// The Repair of the `ready` Projects of the check `checked`.
fn confirmed(from: &str, to: &str, checked: &Value) -> Value {
    let projects: Vec<Value> = checked["results"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|r| r["outcome"] == "ready")
        .map(|r| {
            json!({
                "diagnosis_id": r["diagnosis"]["id"],
                "owner": r["owner"],
                "name": r["name"],
                "forge_repo_id": r["diagnosis"]["facts"]["forge_repo_id"],
            })
        })
        .collect();
    json!({
        "from_connection_id": from,
        "to_connection_id": to,
        "account_id": OWNER_ID,
        "projects": projects,
    })
}

async fn repair(s: &Stack, body: Value) -> (StatusCode, Value) {
    post(s, "/v1/orgs/acme/diagnoses/bulk-moves/repair", body).await
}

/// `name outcome code` of each result, in order.
fn outcomes(answer: &Value) -> Vec<String> {
    answer["results"]
        .as_array()
        .unwrap_or_else(|| panic!("no results: {answer}"))
        .iter()
        .map(|r| {
            let said = |key: &str| r[key].as_str().unwrap_or("-").to_string();
            format!("{} {} {}", said("name"), said("outcome"), said("code"))
        })
        .collect()
}

/// The connection `acme/{name}` is bound through.
async fn bound_through(s: &Stack, name: &str) -> String {
    let repo = RepoRef {
        owner: "acme".into(),
        name: name.into(),
    };
    s.pg.resolve(&repo).await.unwrap().unwrap().connection.id
}

/// One Project the check refuses, and one whose repository changed after
/// it, stay where they are, and the others move, each with its own record.
/// Sending the same Repair again moves nothing twice.
#[tokio::test]
async fn a_refused_project_stops_no_other() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    add(&s, &stub, &a, "b", 12).await;
    add(&s, &stub, &a, "c", 13).await;
    add(&s, &stub, &a, "d", 14).await;
    stub.lock().unwrap().owner_ids.insert("acme/b".into(), 8);

    let (st, checked) = check(&s, &a, &b, None).await;
    assert_eq!(st, StatusCode::OK, "{checked}");
    assert_eq!(
        outcomes(&checked),
        [
            "app ready -",
            "b refused owner_differs",
            "c ready -",
            "d ready -"
        ]
    );
    assert_eq!(checked["total"], 4);
    assert_eq!(checked["resume_after"], Value::Null, "{checked}");

    stub.lock().unwrap().repo_ids.insert("acme/c".into(), 99);
    let body = confirmed(&a, &b, &checked);
    let (st, done) = repair(&s, body.clone()).await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(
        outcomes(&done),
        ["app moved -", "c refused ids_differ", "d moved -"]
    );
    for (name, conn) in [("app", &b), ("b", &a), ("c", &a), ("d", &b)] {
        assert_eq!(&bound_through(&s, name).await, conn, "{name}");
    }
    assert_eq!(events(&s, "repair.applied").await.len(), 2);

    let (_, again) = repair(&s, body).await;
    assert_eq!(
        outcomes(&again),
        [
            "app refused diagnosis_closed",
            "c refused ids_differ",
            "d refused diagnosis_closed"
        ]
    );
    assert_eq!(events(&s, "repair.applied").await.len(), 2);
    s.tdb.cleanup().await;
}

/// The client goes away while the forge is making the new webhook. Kills: a
/// move the server's shutdown does not wait for, which then ends between the
/// repository's webhook and its binding.
#[tokio::test]
async fn a_shutdown_waits_for_moves_whose_client_went_away() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (_, checked) = check(&s, &a, &b, None).await;
    let opens = Arc::new(tokio::sync::Barrier::new(2));
    let arrived = Arc::new(tokio::sync::Notify::new());
    stub.lock().unwrap().post_gate = Some(PostGate {
        repo: "acme/app".into(),
        left: 1,
        barrier: opens.clone(),
        arrived: arrived.clone(),
    });
    let mut dropped = Box::pin(repair(&s, confirmed(&a, &b, &checked)));
    tokio::select! {
        (_, v) = &mut dropped => panic!("answered before the webhook was made: {v}"),
        _ = arrived.notified() => {}
    }
    drop(dropped);

    let running = scarab_server::drain_request_tasks(&s.state, Duration::ZERO).await;
    assert_eq!(running, 1);
    opens.wait().await;
    let running = scarab_server::drain_request_tasks(&s.state, Duration::from_secs(10)).await;
    assert_eq!(running, 0);
    assert_eq!(bound_through(&s, "app").await, b);
    s.tdb.cleanup().await;
}

/// Only what was confirmed moves: a Project bound after the check stays,
/// and one whose Diagnosis says another repository id than the confirmed
/// one, or a move to another connection, is refused.
#[tokio::test]
async fn only_the_confirmed_facts_move() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (_, checked) = check(&s, &a, &b, None).await;
    add(&s, &stub, &a, "later", 15).await;
    let body = confirmed(&a, &b, &checked);

    let mut other_id = body.clone();
    other_id["projects"][0]["forge_repo_id"] = json!(12);
    let mut other_way = body.clone();
    other_way["from_connection_id"] = json!(b);
    other_way["to_connection_id"] = json!(a);
    for wrong in [other_id, other_way] {
        let (_, v) = repair(&s, wrong).await;
        assert_eq!(outcomes(&v), ["app refused not_confirmed"], "{v}");
    }
    // One connection named twice: neither request does anything.
    let mut to_itself = body.clone();
    to_itself["to_connection_id"] = json!(a);
    for (st, v) in [check(&s, &a, &a, None).await, repair(&s, to_itself).await] {
        assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
        assert!(v.to_string().contains("name one connection"), "{v}");
    }
    assert_eq!(bound_through(&s, "app").await, a);

    let (_, done) = repair(&s, body).await;
    assert_eq!(outcomes(&done), ["app moved -"], "{done}");
    assert_eq!(bound_through(&s, "app").await, b);
    assert_eq!(bound_through(&s, "later").await, a);
    s.tdb.cleanup().await;
}

/// 22 Projects, two more than one check covers: the second check goes on
/// where the first stopped, and none is skipped or checked twice. Then two
/// admins confirm all 22 at once (both have put the new webhook on `app`
/// before either moves it): each Project moves once, with one record, and
/// the other Repair is told so.
/// Kills: a page that starts at or past the last name; a Repair that decides
/// a Diagnosis is open and does not check it again as it commits.
#[tokio::test]
async fn a_long_list_is_checked_in_pages_and_moves_once() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let mut names = vec!["app".to_string()];
    for n in 1..22 {
        let name = format!("p{n:02}");
        add(&s, &stub, &a, &name, 100 + n).await;
        names.push(name);
    }

    let (_, mut checked) = check(&s, &a, &b, None).await;
    assert_eq!(checked["total"], 22, "{checked}");
    assert_eq!(checked["resume_after"], names[19].as_str(), "{checked}");
    let (_, rest) = check(&s, &a, &b, checked["resume_after"].as_str()).await;
    assert_eq!(rest["total"], 22, "{rest}");
    assert_eq!(rest["resume_after"], Value::Null, "{rest}");
    let more = rest["results"].as_array().unwrap().clone();
    checked["results"].as_array_mut().unwrap().extend(more);
    let ready: Vec<String> = names.iter().map(|n| format!("{n} ready -")).collect();
    assert_eq!(outcomes(&checked), ready);

    stub.lock().unwrap().post_gate = Some(PostGate {
        repo: "acme/app".into(),
        left: 2,
        barrier: Arc::new(tokio::sync::Barrier::new(2)),
        arrived: Arc::new(tokio::sync::Notify::new()),
    });
    let body = confirmed(&a, &b, &checked);
    let ((_, one), (_, two)) = tokio::join!(repair(&s, body.clone()), repair(&s, body));
    for (i, name) in names.iter().enumerate() {
        let outcome = |v: &Value| v["results"][i]["outcome"].as_str().unwrap().to_string();
        let mut both = [outcome(&one), outcome(&two)];
        both.sort();
        assert_eq!(both, ["moved", "refused"], "{name}: {one} {two}");
        assert_eq!(bound_through(&s, name).await, b, "{name}");
    }
    assert_eq!(events(&s, "repair.applied").await.len(), names.len());
    s.tdb.cleanup().await;
}

/// An Org has one check at a time: of two at once, one is refused. The lock
/// on `diagnoses` holds the other until then. Checking the same Projects
/// again when it has ended adds nothing to the Org's log.
#[tokio::test]
async fn an_org_has_one_check_at_a_time_and_a_repeated_one_records_nothing() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    add(&s, &stub, &a, "b", 12).await;

    let mut held = s.tdb.pool.begin().await.unwrap();
    sqlx::query("LOCK TABLE diagnoses IN ACCESS EXCLUSIVE MODE")
        .execute(&mut *held)
        .await
        .unwrap();
    let both = futures::future::select(
        Box::pin(check(&s, &a, &b, None)),
        Box::pin(check(&s, &a, &b, None)),
    );
    let ((st, refused), other) = tokio::time::timeout(std::time::Duration::from_secs(10), both)
        .await
        .expect("one of the two is refused while the other runs")
        .factor_first();
    assert_eq!(st, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "check_running", "{refused}");
    held.rollback().await.unwrap();
    let (st, first) = other.await;
    assert_eq!(st, StatusCode::OK, "{first}");
    assert_eq!(outcomes(&first), ["app ready -", "b ready -"]);
    assert_eq!(events(&s, "diagnosis.move_requested").await.len(), 2);

    let (st, again) = check(&s, &a, &b, None).await;
    assert_eq!(st, StatusCode::OK, "{again}");
    assert_eq!(outcomes(&again), ["app ready -", "b ready -"]);
    assert_eq!(events(&s, "diagnosis.move_requested").await.len(), 2);
    s.tdb.cleanup().await;
}

/// Another Org's connection and Diagnosis answer as ones that do not
/// exist.
#[tokio::test]
async fn another_orgs_ids_are_not_disclosed() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (_, checked) = check(&s, &a, &b, None).await;
    let theirs = s.create("beta", &base).await;
    stub.lock().unwrap().repo_ids.insert("beta/web".into(), 21);
    s.bind(&theirs, "beta", "web").await;
    let noted =
        s.pg.note(
            &DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
                connection_id: theirs.clone(),
                owner: "beta".into(),
                name: "web".into(),
                recorded_id: 21,
                new_id: 22,
                new_owner_id: Some(OWNER_ID),
                new_owner_login: Some("beta".into()),
                new_created_at: None,
            }),
            1_000,
        )
        .await
        .unwrap();
    let Noted::Opened(their_diagnosis) = noted else {
        panic!("not opened: {noted:?}");
    };

    let nowhere = check(&s, "forgejo-nowhere", &b, None).await;
    assert_eq!(nowhere.0, StatusCode::NOT_FOUND);
    assert_eq!(check(&s, &theirs, &b, None).await, nowhere);
    assert_eq!(check(&s, &a, &theirs, None).await, nowhere);

    let mut refusals = Vec::new();
    for id in [their_diagnosis.as_str(), "dg_nowhere"] {
        let mut body = confirmed(&a, &b, &checked);
        body["projects"][0]["diagnosis_id"] = json!(id);
        let (_, v) = repair(&s, body).await;
        assert_eq!(outcomes(&v), ["app refused not_found"], "{v}");
        refusals.push(v["results"][0]["message"].clone());
    }
    assert_eq!(refusals[0], refusals[1]);
    s.tdb.cleanup().await;
}

/// A rate limit stops the check and the Repair: what was not read is
/// `not_checked` or `not_applied`, and going on from there finishes both.
#[tokio::test]
async fn a_rate_limit_leaves_the_rest_not_checked_and_not_applied() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    for (name, id) in [("b", 12), ("c", 13), ("d", 14), ("e", 15), ("f", 16)] {
        add(&s, &stub, &a, name, id).await;
    }

    // Five at once: `app` to `e` are asked together, `f` never is.
    stub.lock().unwrap().limited.insert("acme/c".into());
    let (_, checked) = check(&s, &a, &b, None).await;
    assert_eq!(
        outcomes(&checked),
        [
            "app ready -",
            "b ready -",
            "c not_checked forge_unread",
            "d ready -",
            "e ready -",
            "f not_checked -"
        ],
        "{checked}"
    );
    assert!(checked["stopped"].is_string(), "{checked}");
    assert_eq!(checked["resume_after"], "b");

    stub.lock().unwrap().limited.clear();
    let (_, rest) = check(&s, &a, &b, Some("b")).await;
    assert_eq!(
        outcomes(&rest),
        ["c ready -", "d ready -", "e ready -", "f ready -"]
    );
    assert_eq!(rest["stopped"], Value::Null, "{rest}");
    assert_eq!(rest["total"], 6);

    let (_, all) = check(&s, &a, &b, None).await;
    let body = confirmed(&a, &b, &all);
    stub.lock().unwrap().limited.insert("acme/c".into());
    let (_, done) = repair(&s, body.clone()).await;
    assert_eq!(
        outcomes(&done),
        [
            "app moved -",
            "b moved -",
            "c not_applied forge_unread",
            "d moved -",
            "e moved -",
            "f not_applied -"
        ],
        "{done}"
    );
    assert!(done["stopped"].is_string(), "{done}");
    assert_eq!(bound_through(&s, "f").await, a);

    stub.lock().unwrap().limited.clear();
    let (_, again) = repair(&s, body).await;
    let again = outcomes(&again);
    assert_eq!(again[2], "c moved -");
    assert_eq!(again[5], "f moved -");
    s.tdb.cleanup().await;
}
