//! Repairs of a repository created again on the forge (git-bug 38f1443),
//! through the API, on Postgres, against the stub Forgejo.
//!
//! Before, the only remedy for a Project whose repository was deleted and
//! created again was to disable and enable it, which a connection declared
//! in configuration refuses. Now the server stores a Diagnosis when the
//! forge answers another id for the name, and an org admin repairs it: the
//! new repository takes over the Project. A Repair is checked against the
//! forge first, and refused when the old repository still exists under
//! another name.

use super::*;
use scarab_server::repository_check::RepositoryCheck;

fn app() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

/// A connection with `acme/app` bound through it, recording id 11; then the
/// forge answers id 13 for the name and a webhook registration notes the
/// Diagnosis. Its id and facts.
async fn diagnosed(s: &Stack, stub: &Stub, base: &str) -> (String, String, Value) {
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 11);
    let conn = s.create("acme", base).await;
    s.bind(&conn, "acme", "app").await;
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 13);
    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/connections/{conn}/repos/acme/app/webhook"),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    let (st, b) = s.call("GET", "/v1/orgs/acme/diagnoses", None).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let list: Value = serde_json::from_str(&b).unwrap();
    let open = list["open"].as_array().unwrap();
    assert_eq!(open.len(), 1, "{b}");
    let id = open[0]["id"].as_str().unwrap().to_string();
    // The refusal names the Diagnosis to repair.
    let (_, refusal) = s
        .call(
            "POST",
            &format!("/v1/connections/{conn}/repos/acme/app/webhook"),
            None,
        )
        .await;
    assert!(refusal.contains(&id), "{refusal}");
    (conn, id, open[0]["facts"].clone())
}

async fn repair(s: &Stack, id: &str, expect: &Value) -> (StatusCode, Value) {
    let (st, b) = s
        .call(
            "POST",
            &format!("/v1/orgs/acme/diagnoses/{id}/repair"),
            Some(json!({ "expect": expect })),
        )
        .await;
    (st, serde_json::from_str(&b).unwrap_or(json!({ "raw": b })))
}

async fn repair_records(s: &Stack) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM org_security_events WHERE kind = 'repair.applied'")
        .fetch_one(&s.tdb.pool)
        .await
        .unwrap()
}

/// A Repair checked against the forge hands the Project to the new
/// repository, registers its webhook, and is recorded; the same Diagnosis
/// cannot be repaired twice. Kills: a Repair that changes no id; one that
/// leaves the new repository without a hook; one with no record.
#[tokio::test]
async fn a_repository_created_again_is_repaired_by_an_admin() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, id, facts) = diagnosed(&s, &stub, &base).await;
    assert_eq!(facts["recorded_id"], 11);
    assert_eq!(facts["new_id"], 13);
    assert_eq!(facts["new_owner_id"], OWNER_ID);

    let (st, b) = s
        .call("GET", &format!("/v1/orgs/acme/diagnoses/{id}"), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let detail: Value = serde_json::from_str(&b).unwrap();
    assert_eq!(detail["review"]["forge_answers_id"], 13, "{b}");
    assert!(detail["review"].get("blocked").is_none(), "{b}");

    let made_before = stub.lock().unwrap().made.len();
    let (st, done) = repair(&s, &id, &facts).await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["diagnosis"]["state"], "repaired");
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().forge_repo_id,
        Some(13)
    );
    assert_eq!(stub.lock().unwrap().made.len(), made_before + 1, "a hook");
    assert_eq!(repair_records(&s).await, 1);

    let (st, again) = repair(&s, &id, &facts).await;
    assert_eq!(st, StatusCode::CONFLICT, "{again}");
    assert_eq!(again["code"], "diagnosis_closed");
    assert_eq!(repair_records(&s).await, 1);
    s.tdb.cleanup().await;
}

/// The recorded repository still exists under another name: the name now
/// points at another repository, and the Repair would hand it the
/// Project's secrets. Refused, nothing changes. Kills: a Repair that reads
/// only the name.
#[tokio::test]
async fn a_repair_is_refused_when_the_old_repository_was_renamed_away() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, id, facts) = diagnosed(&s, &stub, &base).await;
    stub.lock()
        .unwrap()
        .repo_ids
        .insert("acme/app-old".into(), 11);
    let (st, refused) = repair(&s, &id, &facts).await;
    assert_eq!(st, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "repair_blocked");
    assert!(
        refused["message"]
            .as_str()
            .unwrap()
            .contains("acme/app-old"),
        "{refused}"
    );
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    assert_eq!(repair_records(&s).await, 0);
    s.tdb.cleanup().await;
}

/// The forge answers another id than the one reviewed (created again once
/// more): the Repair is refused as stale, and `expect` other than the
/// stored facts is refused too. Kills: applying facts the admin never saw.
#[tokio::test]
async fn a_repair_of_facts_that_changed_is_refused() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, id, facts) = diagnosed(&s, &stub, &base).await;
    let mut other = facts.clone();
    other["new_id"] = json!(14);
    let (st, refused) = repair(&s, &id, &other).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{refused}");

    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 14);
    let (st, refused) = repair(&s, &id, &facts).await;
    assert_eq!(st, StatusCode::CONFLICT, "{refused}");
    assert_eq!(refused["code"], "diagnosis_stale");
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    assert_eq!(repair_records(&s).await, 0);
    s.tdb.cleanup().await;
}

/// Another org's Diagnosis is not found, read or repaired through this one.
#[tokio::test]
async fn another_orgs_diagnosis_is_not_found() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, id, facts) = diagnosed(&s, &stub, &base).await;
    let (st, _) = s
        .call("GET", &format!("/v1/orgs/globex/diagnoses/{id}"), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    let (st, _) = s
        .call(
            "POST",
            &format!("/v1/orgs/globex/diagnoses/{id}/repair"),
            Some(json!({ "expect": facts })),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    s.tdb.cleanup().await;
}

/// The hourly check runs once per hour across replicas: a second replica's
/// pass in the same hour reads nothing. A pass opens the Diagnosis of a
/// repository created again, and closes it when the forge answers the
/// recorded id again.
#[tokio::test]
async fn the_repository_check_runs_once_an_hour_and_keeps_diagnoses_current() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 11);
    let conn = s.create("acme", &base).await;
    s.bind(&conn, "acme", "app").await;
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 13);
    let clock = Arc::new(FakeClock::new(10_000_000));
    let check = |clock: Arc<FakeClock>| RepositoryCheck {
        connections: s.pg.clone(),
        diagnoses: s.pg.clone(),
        adapters: s.registry.clone(),
        clock,
    };
    let first = check(clock.clone()).pass(false).await;
    assert!(first.ran);
    assert_eq!((first.read, first.recreated.len()), (1, 1), "{first:?}");
    let second = check(clock.clone()).pass(false).await;
    assert!(!second.ran, "{second:?}");
    assert_eq!(second.read, 0);

    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 11);
    clock.advance(scarab_server::repository_check::REPOSITORY_CHECK_EVERY_MS);
    let third = check(clock.clone()).pass(false).await;
    assert!(third.ran);
    let (_, b) = s.call("GET", "/v1/orgs/acme/diagnoses", None).await;
    let list: Value = serde_json::from_str(&b).unwrap();
    assert!(list["open"].as_array().unwrap().is_empty(), "{b}");
    s.tdb.cleanup().await;
}

/// `scarab-server admin repair apply`: the operator's Repair applies the
/// stored facts without the forge, never counts as an admin read, records
/// the host and reason, and is refused for a closed Diagnosis.
#[tokio::test]
async fn an_operator_repairs_from_the_command_line() {
    use scarab_server::repair::{apply, list, OperatorRepair};
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, id, _) = diagnosed(&s, &stub, &base).await;
    let listed = list(&s.pg, Some("acme"), false).await.unwrap();
    assert_eq!(
        listed.iter().map(|d| d.id.clone()).collect::<Vec<_>>(),
        vec![id.clone()]
    );
    let operator = scarab_server::step_up::admin::OperatorInfo {
        host: "ops-1".into(),
        os_user: "root".into(),
    };
    let done = apply(&s.pg, &id, Some("forge migration"), &operator, 5_000)
        .await
        .unwrap();
    assert!(matches!(done, OperatorRepair::Repaired(_)), "{done:?}");
    let bound = s.pg.resolve(&app()).await.unwrap().unwrap();
    assert_eq!(
        (bound.forge_repo_id, bound.forge_repo_id_by_admin),
        (Some(13), false)
    );
    let (caller, detail): (String, Value) = sqlx::query_as(
        "SELECT caller, detail FROM org_security_events WHERE kind = 'repair.applied'",
    )
    .fetch_one(&s.tdb.pool)
    .await
    .unwrap();
    assert_eq!(caller, "operator:repair");
    assert_eq!(detail["host"], "ops-1");
    assert_eq!(detail["reason"], "forge migration");

    let again = apply(&s.pg, &id, None, &operator, 6_000).await.unwrap();
    assert!(matches!(again, OperatorRepair::Refused(_)), "{again:?}");
    assert_eq!(repair_records(&s).await, 1);
    s.tdb.cleanup().await;
}

/// A Forgejo connection declared in configuration records the account its
/// org names (git-bug b8000e9), but only when that account owns a bound
/// repository whose recorded id the forge still answers: an org renamed
/// and its name taken by another account is not recorded. Before, such a
/// connection never recorded one, so no sign-in offboarded through it.
#[tokio::test]
async fn a_config_connection_records_the_account_that_owns_its_repositories() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 5);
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
    let check = RepositoryCheck {
        connections: s.pg.clone(),
        diagnoses: s.pg.clone(),
        adapters: s.registry.clone(),
        clock: Arc::new(FakeClock::new(10_000_000)),
    };
    let account = || async {
        s.pg.get_connection("forgejo-cfg")
            .await
            .unwrap()
            .unwrap()
            .account_id
    };

    // The name `acme` answers another account than the repository's owner.
    stub.lock().unwrap().org_id = Some(OWNER_ID + 2);
    let report = check.pass(true).await;
    assert!(report.accounts_recorded.is_empty(), "{report:?}");
    assert_eq!(account().await, None);

    stub.lock().unwrap().org_id = Some(OWNER_ID);
    let report = check.pass(true).await;
    assert_eq!(report.accounts_recorded, vec!["forgejo-cfg".to_string()]);
    assert_eq!(account().await, Some(OWNER_ID));
    s.tdb.cleanup().await;
}
