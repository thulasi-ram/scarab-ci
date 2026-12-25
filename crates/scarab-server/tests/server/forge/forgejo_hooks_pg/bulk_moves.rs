//! The moves of every Project of a connection at once (git-bug cab52ae),
//! through the API, on Postgres, against the stub Forgejo: each Project is
//! checked and moved on its own, only the confirmed ones move, and what the
//! forge did not answer is never reported as checked.
//!
//! That the passkey covers the exact list is `auth/step_up/always_ask.rs`.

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
    assert_eq!(bound_through(&s, "app").await, a);

    let (_, done) = repair(&s, body).await;
    assert_eq!(outcomes(&done), ["app moved -"], "{done}");
    assert_eq!(bound_through(&s, "app").await, b);
    assert_eq!(bound_through(&s, "later").await, a);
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
