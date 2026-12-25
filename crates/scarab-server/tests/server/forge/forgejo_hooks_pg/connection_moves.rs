//! A Project's move to another Forgejo connection of its Org (git-bug
//! ea2fa30), through the API and the operator's command, on Postgres,
//! against the stub Forgejo.
//!
//! Before, a Project could leave its connection only by being disabled and
//! enabled again, which drops nothing but refuses a connection declared in
//! configuration and loses the events between. Now an org admin asks for
//! the move, the server reads the repository through the new connection
//! and stores it as a Diagnosis, and the Repair puts the new connection's
//! webhook on the repository before the binding moves, then removes the
//! old one.

use super::*;
use scarab_project::repair::{DiagnosisFacts, DiagnosisStore, RepositoryRecreated};
use scarab_server::forge::connection_move::MovePorts;
use scarab_server::repository_check::{MoveProof, RepositoryCheck};
use scarab_server::step_up::admin::repair::{apply_move, OperatorMove};
use scarab_server::step_up::admin::OperatorInfo;

fn app() -> RepoRef {
    RepoRef {
        owner: "acme".into(),
        name: "app".into(),
    }
}

/// A = a connection of `acme` with `acme/app` bound through it, recording
/// id 11; B = another connection to the same Forgejo, made for `beta` and
/// assigned to `acme` by a global admin (an org admin's create refuses a
/// second connection to one host). Both serve account 7.
pub(super) async fn two_connections(s: &Stack, stub: &Stub, base: &str) -> (String, String) {
    {
        let mut st = stub.lock().unwrap();
        st.org_id = Some(OWNER_ID);
        st.repo_ids.insert("acme/app".into(), 11);
    }
    let a = s.create("acme", base).await;
    s.bind(&a, "acme", "app").await;
    let b = s.create("beta", base).await;
    let (st, body) = s
        .call(
            "PUT",
            &format!("/v1/connections/{b}/org"),
            Some(json!({ "org": "acme" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    for id in [&a, &b] {
        let conn = s.pg.get_connection(id).await.unwrap().unwrap();
        assert_eq!(conn.account_id, Some(OWNER_ID), "{id}");
    }
    (a, b)
}

async fn check(s: &Stack, to: &str) -> (StatusCode, Value) {
    let (st, b) = s
        .call(
            "POST",
            "/v1/orgs/acme/diagnoses/moves",
            Some(json!({ "owner": "acme", "name": "app", "to_connection_id": to })),
        )
        .await;
    (st, serde_json::from_str(&b).unwrap_or(json!({ "raw": b })))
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

/// Check a move to `to`; the Diagnosis's id and facts.
async fn checked(s: &Stack, to: &str) -> (String, Value) {
    let (st, v) = check(s, to).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let d = &v["diagnosis"];
    assert_eq!(d["state"], "open", "{v}");
    (d["id"].as_str().unwrap().to_string(), d["facts"].clone())
}

async fn records(s: &Stack) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM org_security_events WHERE kind = 'repair.applied'")
        .fetch_one(&s.tdb.pool)
        .await
        .unwrap()
}

/// The detail of each security event of `kind`, oldest first.
pub(super) async fn events(s: &Stack, kind: &str) -> Vec<Value> {
    sqlx::query_scalar("SELECT detail FROM org_security_events WHERE kind = $1 ORDER BY seq")
        .bind(kind)
        .fetch_all(&s.tdb.pool)
        .await
        .unwrap()
}

async fn diagnoses(s: &Stack) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM diagnoses")
        .fetch_one(&s.tdb.pool)
        .await
        .unwrap()
}

/// A push to `acme/app` carrying the forge id the Project records.
fn pushed() -> Value {
    let mut body = payload(json!({ "ref": "refs/heads/main", "after": "c0ffee1" }));
    body["repository"]["id"] = json!(11);
    body
}

fn endpoint(id: &str) -> String {
    format!("{PUBLIC_URL}/webhooks/forgejo/{id}")
}

/// The feature: a move checked through B and repaired by an admin. B's
/// hook is on the repository before the binding moves (the hook create is
/// held while the binding is read), so an event the forge sends in between
/// reaches a hook; after it only B's hook is left, an event on A's endpoint
/// starts nothing and one on B's starts a Run, and the move is recorded.
#[tokio::test]
async fn a_project_moves_to_another_forgejo_connection_with_its_hook() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    assert_eq!(
        (&facts["from_connection_id"], &facts["to_connection_id"]),
        (&json!(a), &json!(b)),
        "{facts}"
    );
    assert_eq!(facts["forge_repo_id"], 11);

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let arrived = Arc::new(tokio::sync::Notify::new());
    stub.lock().unwrap().post_gate = Some(PostGate {
        repo: "acme/app".into(),
        left: 1,
        barrier: barrier.clone(),
        arrived: arrived.clone(),
    });
    let (repaired, ()) = tokio::join!(repair(&s, &id, &facts), async {
        arrived.notified().await;
        let r = s.pg.resolve(&app()).await.unwrap().unwrap();
        assert_eq!(r.connection.id, a, "the binding waits for B's hook");
        barrier.wait().await;
    });
    let (st, done) = repaired;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["diagnosis"]["state"], "repaired");

    let r = s.pg.resolve(&app()).await.unwrap().unwrap();
    assert_eq!(
        (
            r.connection.id.as_str(),
            r.forge_repo_id,
            r.forge_repo_id_by_admin,
            r.hook,
            r.reach_unproven_from
        ),
        (b.as_str(), Some(11), true, Some(RepoHook::Own), None)
    );
    let hooks = hooks_of(&stub, "acme/app");
    assert_eq!(
        hooks.iter().map(|h| h.url.clone()).collect::<Vec<_>>(),
        vec![endpoint(&b)],
        "A's hook removed after the move"
    );
    let b_secret = s.stored_secret(&b).await.unwrap();
    assert_eq!(hooks[0].secret.as_deref(), Some(b_secret.as_str()));

    let a_secret = s.stored_secret(&a).await.unwrap();
    let before = s.runs().await;
    let _ = s
        .send(forgejo_event(
            &format!("/webhooks/forgejo/{a}"),
            a_secret.as_bytes(),
            "push",
            "d-a",
            &pushed(),
        ))
        .await;
    assert_eq!(s.runs().await, before, "A's endpoint no longer serves it");
    let (st, body) = s
        .send(forgejo_event(
            &format!("/webhooks/forgejo/{b}"),
            b_secret.as_bytes(),
            "push",
            "d-b",
            &pushed(),
        ))
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{body}");
    assert_eq!(s.runs().await, before + 1);
    assert_eq!(records(&s).await, 1);
    let asked = events(&s, "diagnosis.move_requested").await;
    assert_eq!(asked.len(), 1, "{asked:?}");
    assert_eq!(
        (&asked[0]["diagnosis"], &asked[0]["opened"]),
        (&json!(id), &json!(true))
    );
    s.tdb.cleanup().await;
}

/// B's hook cannot be put on the repository: the Repair is refused before
/// anything moves, and A's hook stays.
#[tokio::test]
async fn a_move_whose_new_hook_fails_moves_nothing() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    stub.lock().unwrap().refuse_hooks = true;
    let (st, v) = repair(&s, &id, &facts).await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("hook_failed")),
        "{v}"
    );
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        a
    );
    assert_eq!(
        hooks_of(&stub, "acme/app")
            .iter()
            .map(|h| h.url.clone())
            .collect::<Vec<_>>(),
        vec![endpoint(&a)]
    );
    assert_eq!(records(&s).await, 0);
    let refused = events(&s, "repair.refused").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        refused[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("hook_failed: "),
        "{refused:?}"
    );
    s.tdb.cleanup().await;
}

/// What the check refuses, storing nothing: through B the forge answers
/// another id, or another owner; the target is another Org's connection.
#[tokio::test]
async fn a_move_the_forge_does_not_confirm_is_not_stored() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;

    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 12);
    let (st, v) = check(&s, &b).await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("ids_differ")),
        "{v}"
    );
    assert!(v["message"].as_str().unwrap().contains("id 12"), "{v}");

    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 11);
    stub.lock().unwrap().owner_ids.insert("acme/app".into(), 8);
    let (st, v) = check(&s, &b).await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("owner_differs")),
        "{v}"
    );
    assert!(v["message"].as_str().unwrap().contains("account 8"), "{v}");
    stub.lock().unwrap().owner_ids.clear();

    let (other_base, _other) = stub_forgejo(&[]).await;
    let g = s.create("globex", &other_base).await;
    let (st, _) = check(&s, &g).await;
    assert_eq!(
        st,
        StatusCode::NOT_FOUND,
        "another Org's connection is not named"
    );

    assert_eq!(diagnoses(&s).await, 0);
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        a
    );
    s.tdb.cleanup().await;
}

/// Checked, then the forge answers another id through B before the
/// Repair: refused, nothing moved, no hook put, no record.
#[tokio::test]
async fn a_move_the_forge_stops_confirming_before_its_repair_is_refused() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 12);
    let made = stub.lock().unwrap().made.len();
    let (st, v) = repair(&s, &id, &facts).await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("ids_differ")),
        "{v}"
    );
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        a
    );
    assert_eq!(stub.lock().unwrap().made.len(), made, "no hook put");
    assert_eq!(records(&s).await, 0);
    s.tdb.cleanup().await;
}

/// An open Diagnosis of a repository created again under the Project's
/// name blocks the move's check: it is repaired or cleared first.
#[tokio::test]
async fn an_open_recreated_diagnosis_blocks_the_check() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    s.pg.note(
        &DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
            connection_id: a.clone(),
            owner: "acme".into(),
            name: "app".into(),
            recorded_id: 11,
            new_id: 12,
            new_owner_id: Some(OWNER_ID),
            new_owner_login: Some("acme".into()),
            new_created_at: None,
        }),
        1_000,
    )
    .await
    .unwrap();
    let (st, v) = check(&s, &b).await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("repair_blocked")),
        "{v}"
    );
    assert_eq!(diagnoses(&s).await, 1, "only the recreated one");
    s.tdb.cleanup().await;
}

/// One opened after the move was checked blocks its Repair, and the
/// refusal is recorded.
#[tokio::test]
async fn an_open_recreated_diagnosis_blocks_the_repair() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    s.pg.note(
        &DiagnosisFacts::RepositoryRecreated(RepositoryRecreated {
            connection_id: a.clone(),
            owner: "acme".into(),
            name: "app".into(),
            recorded_id: 11,
            new_id: 12,
            new_owner_id: Some(OWNER_ID),
            new_owner_login: Some("acme".into()),
            new_created_at: None,
        }),
        1_000,
    )
    .await
    .unwrap();
    let (st, v) = repair(&s, &id, &facts).await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("repair_blocked")),
        "{v}"
    );
    let refused = events(&s, "repair.refused").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        refused[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("repair_blocked: "),
        "{refused:?}"
    );
    s.tdb.cleanup().await;
}

/// The admin confirms the facts shown: an `expect` without the target, or
/// of the other kind, is refused and nothing moves.
#[tokio::test]
async fn a_move_repair_must_name_the_facts_shown() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    let mut partial = facts.clone();
    partial.as_object_mut().unwrap().remove("to_connection_id");
    let (st, v) = repair(&s, &id, &partial).await;
    assert!(
        st.is_client_error() && st != StatusCode::CONFLICT,
        "{st} {v}"
    );
    let other_kind = json!({
        "kind": "repository_recreated", "connection_id": a, "owner": "acme",
        "name": "app", "recorded_id": 11, "new_id": 11,
    });
    let (st, v) = repair(&s, &id, &other_kind).await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        a
    );
    assert_eq!(records(&s).await, 0);
    s.tdb.cleanup().await;
}

fn operator() -> OperatorInfo {
    OperatorInfo {
        host: "ops-1".into(),
        os_user: "root".into(),
    }
}

fn ports(s: &Stack) -> MovePorts<'_> {
    MovePorts {
        connections: s.pg.as_ref(),
        github_apps: Some(s.pg.as_ref()),
        adapters: Some(s.registry.as_ref()),
        secrets: Some(s.secrets.as_ref()),
        public_url: PUBLIC_URL,
    }
}

/// The operator's move reads the forge as the admin's does: B's hook is
/// put, A's removed, the id is not marked; again → refused.
#[tokio::test]
async fn an_operator_moves_a_project_reading_the_forge() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, b) = two_connections(&s, &stub, &base).await;
    let (id, _) = checked(&s, &b).await;
    let done = apply_move(
        &s.pg,
        &id,
        Some("new token"),
        Some(ports(&s)),
        &operator(),
        5_000,
    )
    .await
    .unwrap();
    assert!(
        matches!(
            &done,
            OperatorMove::Moved {
                confirmed_on_forge: true,
                ..
            }
        ),
        "{done:?}"
    );
    let r = s.pg.resolve(&app()).await.unwrap().unwrap();
    assert_eq!(
        (
            r.connection.id.as_str(),
            r.forge_repo_id_by_admin,
            r.reach_unproven_from
        ),
        (b.as_str(), true, None),
        "read through B at a person's request"
    );
    assert_eq!(
        hooks_of(&stub, "acme/app")
            .iter()
            .map(|h| h.url.clone())
            .collect::<Vec<_>>(),
        vec![endpoint(&b)]
    );
    let again = apply_move(&s.pg, &id, None, Some(ports(&s)), &operator(), 6_000)
        .await
        .unwrap();
    assert!(matches!(again, OperatorMove::Refused(_)), "{again:?}");
    assert_eq!(records(&s).await, 1);
    s.tdb.cleanup().await;
}

/// `--forge-unchecked`: the move is applied without the forge, and the
/// binding is marked; no hook is put. Reading the id again does not clear
/// the mark; the hourly check's proof does: it puts B's hook, removes A's,
/// and clears it.
#[tokio::test]
async fn an_unchecked_move_stays_marked_until_the_hourly_check_proves_it() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, _) = checked(&s, &b).await;
    let made = stub.lock().unwrap().made.len();
    let done = apply_move(&s.pg, &id, Some("forge down"), None, &operator(), 5_000)
        .await
        .unwrap();
    assert!(
        matches!(
            &done,
            OperatorMove::Moved {
                confirmed_on_forge: false,
                ..
            }
        ),
        "{done:?}"
    );
    assert_eq!(
        stub.lock().unwrap().made.len(),
        made,
        "the forge was not called"
    );
    let r = s.pg.resolve(&app()).await.unwrap().unwrap();
    assert_eq!(
        (
            r.connection.id.as_str(),
            r.forge_repo_id,
            r.forge_repo_id_by_admin,
            r.reach_unproven_from.as_deref()
        ),
        (b.as_str(), Some(11), false, Some(a.as_str()))
    );
    let detail: Value =
        sqlx::query_scalar("SELECT detail FROM org_security_events WHERE kind = 'repair.applied'")
            .fetch_one(&s.tdb.pool)
            .await
            .unwrap();
    assert_eq!(
        (&detail["forge_unchecked"], &detail["reach_unproven"]),
        (&json!(true), &json!(true))
    );
    let (_, page) = s.call("GET", "/v1/orgs/acme/repos", None).await;
    assert!(
        page.contains(&format!("\"reach_unproven_from\":\"{a}\"")),
        "{page}"
    );

    // An id read through B (the admin's Register webhook reads it too) is
    // no proof of reach.
    s.pg.record_repo_forge_id(&b, &app(), 11, scarab_forge::ForgeIdRead::ByAdmin)
        .await
        .unwrap();
    assert!(s
        .pg
        .resolve(&app())
        .await
        .unwrap()
        .unwrap()
        .reach_unproven_from
        .is_some());

    // Each pass an hour after the last, so it claims the check's lease.
    let hourly = |at: i64| RepositoryCheck {
        connections: s.pg.clone(),
        diagnoses: s.pg.clone(),
        leases: s.pg.clone(),
        adapters: s.registry.clone(),
        clock: Arc::new(FakeClock::new(at)),
        moves: Some(MoveProof {
            secrets: s.secrets.clone(),
            public_url: PUBLIC_URL.into(),
        }),
    };

    // The name answers another repository through B (deleted and created
    // again): no proof of the recorded one, and no hook is put for it.
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 12);
    let report = hourly(10000000).pass(false).await;
    assert!(report.reach_proven.is_empty(), "{report:?}");
    assert_eq!(stub.lock().unwrap().made.len(), made, "no hook put");
    assert_eq!(
        s.pg.resolve(&app())
            .await
            .unwrap()
            .unwrap()
            .reach_unproven_from
            .as_deref(),
        Some(a.as_str())
    );
    stub.lock().unwrap().repo_ids.insert("acme/app".into(), 11);

    // B's account is not known: the owner the forge answers proves nothing.
    let account = |id: Option<i64>| {
        sqlx::query("UPDATE forge_connections SET account_id = $2 WHERE id = $1")
            .bind(b.clone())
            .bind(id)
            .execute(&s.tdb.pool)
    };
    account(None).await.unwrap();
    let report = hourly(17200000).pass(false).await;
    assert!(report.reach_proven.is_empty(), "{report:?}");
    assert_eq!(stub.lock().unwrap().made.len(), made, "no hook put");
    account(Some(OWNER_ID as i64)).await.unwrap();

    let report = hourly(24400000).pass(false).await;
    assert_eq!(
        report.reach_proven,
        vec!["acme/app".to_string()],
        "{report:?}"
    );
    let r = s.pg.resolve(&app()).await.unwrap().unwrap();
    assert_eq!((r.reach_unproven_from, r.hook), (None, Some(RepoHook::Own)));
    assert_eq!(
        hooks_of(&stub, "acme/app")
            .iter()
            .map(|h| h.url.clone())
            .collect::<Vec<_>>(),
        vec![endpoint(&b)]
    );
    s.tdb.cleanup().await;
}

/// The command refuses what does not fit the Diagnosis's kind (exit 2),
/// and a move it cannot read the forge for (exit 3), changing nothing:
/// here the server's configuration does not resolve.
#[tokio::test]
async fn the_command_refuses_a_move_it_cannot_confirm() {
    use clap::Parser;
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, _) = checked(&s, &b).await;
    let url = s.tdb.url();
    let run = |extra: &[&str]| {
        let mut args = vec!["scarab-server", "--database-url", url.as_str()];
        args.extend(["admin", "repair", "apply", id.as_str()]);
        args.extend(extra);
        scarab_server::config::Cli::try_parse_from(args).unwrap()
    };
    let code = |cli: scarab_server::config::Cli| async move {
        let Some(scarab_server::config::ServerCommand::Admin {
            command: scarab_server::config::AdminCommand::Repair { command },
        }) = &cli.command
        else {
            unreachable!()
        };
        scarab_server::step_up::admin::repair::run(&cli, command).await
    };
    assert_eq!(code(run(&["--owner-unchecked"])).await, 2);
    assert_eq!(code(run(&[])).await, 3);
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        a
    );
    assert_eq!(records(&s).await, 0);
    s.tdb.cleanup().await;
}

/// A connection declared in configuration moves to another one: allowed,
/// the review says to edit the configuration, and the next start warns of
/// the declared repository bound elsewhere and leaves it there (before, the
/// start refused).
#[tokio::test]
async fn a_project_moves_off_a_connection_declared_in_configuration() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    {
        let mut st = stub.lock().unwrap();
        st.org_id = Some(OWNER_ID);
        st.repo_ids.insert("acme/app".into(), 11);
    }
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
    let specs = config_specs(&base, &["acme/app"]);
    scarab_server::forge::connections_config::provision(s.pg.as_ref(), s.secrets.as_ref(), &specs)
        .await
        .unwrap();
    s.move_hooks_report().await;
    s.pg.set_connection_account("forgejo-cfg", Some(OWNER_ID), "acme")
        .await
        .unwrap();
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().forge_repo_id,
        Some(11)
    );
    let b = s.create("beta", &base).await;
    let (st, body) = s
        .call(
            "PUT",
            &format!("/v1/connections/{b}/org"),
            Some(json!({ "org": "acme" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");

    let (st, v) = check(&s, &b).await;
    assert_eq!(st, StatusCode::CREATED, "{v}");
    let notes = v["review"]["notes"].to_string();
    assert!(notes.contains("forgejo-cfg"), "{notes}");
    let id = v["diagnosis"]["id"].as_str().unwrap().to_string();
    let (st, done) = repair(&s, &id, &v["diagnosis"]["facts"]).await;
    assert_eq!(st, StatusCode::OK, "{done}");
    let applied = events(&s, "repair.applied").await;
    assert_eq!(
        (
            &applied[0]["from_managed_by_config"],
            &applied[0]["to_managed_by_config"]
        ),
        (&json!(true), &json!(false)),
        "{applied:?}"
    );

    let again = scarab_server::forge::connections_config::provision(
        s.pg.as_ref(),
        s.secrets.as_ref(),
        &specs,
    )
    .await
    .expect("the start goes on");
    assert_eq!(
        again.declared_elsewhere,
        vec![("acme/app".to_string(), b.clone())]
    );
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        b
    );
    s.tdb.cleanup().await;
}

/// The move A -> B is still open when the Project is disabled on A and
/// enabled on B, which puts B's hook on the repository. Its Repair is
/// refused before anything is put on the forge, and B's hook, the
/// Project's only live one, stays.
#[tokio::test]
async fn a_stale_move_leaves_the_hook_of_a_project_bound_through_the_target() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    s.pg.unbind_repo(&a, &app()).await.unwrap();
    s.bind(&b, "acme", "app").await;
    assert!(hooks_of(&stub, "acme/app")
        .iter()
        .any(|h| h.url == endpoint(&b)));
    let made = stub.lock().unwrap().made.len();

    let (st, v) = repair(&s, &id, &facts).await;
    assert_eq!(
        (st, &v["code"]),
        (StatusCode::CONFLICT, &json!("diagnosis_stale")),
        "{v}"
    );
    assert_eq!(stub.lock().unwrap().made.len(), made, "no hook put");
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        b
    );
    assert!(
        hooks_of(&stub, "acme/app")
            .iter()
            .any(|h| h.url == endpoint(&b)),
        "B's hook stays"
    );
    // The answer says the move was closed, and it is; the refusal is
    // recorded.
    let state: String = sqlx::query_scalar("SELECT state FROM diagnoses WHERE id = $1")
        .bind(&id)
        .fetch_one(&s.tdb.pool)
        .await
        .unwrap();
    assert_eq!(state, "cleared");
    let refused = events(&s, "repair.refused").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        refused[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("diagnosis_stale: "),
        "{refused:?}"
    );
    assert_eq!(refused[0]["hook_put"], json!(false), "{refused:?}");
    s.tdb.cleanup().await;
}

/// The operator's command refuses the stale move too, closes it and
/// records the refusal.
#[tokio::test]
async fn the_command_closes_a_stale_move_it_refuses() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, _) = checked(&s, &b).await;
    s.pg.unbind_repo(&a, &app()).await.unwrap();
    s.bind(&b, "acme", "app").await;
    let done = apply_move(&s.pg, &id, None, Some(ports(&s)), &operator(), 5_000)
        .await
        .unwrap();
    assert!(matches!(done, OperatorMove::Refused(_)), "{done:?}");
    let d = s.pg.get(&id).await.unwrap().unwrap();
    assert_eq!(d.state.to_string(), "cleared", "{d:?}");
    let refused = events(&s, "repair.refused").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert!(
        refused[0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("diagnosis_stale: "),
        "{refused:?}"
    );
    s.tdb.cleanup().await;
}

/// Two Repairs of one move at once (two admins, or a retry): both put B's
/// hook (held until both have asked), one applies, the other is refused.
/// The refused one leaves B's hook, which the Project is bound through
/// now, and its refusal is recorded with the hook kept.
#[tokio::test]
async fn two_repairs_of_one_move_leave_the_new_hook() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    stub.lock().unwrap().post_gate = Some(PostGate {
        repo: "acme/app".into(),
        left: 2,
        barrier: Arc::new(tokio::sync::Barrier::new(2)),
        arrived: Arc::new(tokio::sync::Notify::new()),
    });
    let (one, two) = tokio::join!(repair(&s, &id, &facts), repair(&s, &id, &facts));
    let mut statuses = [one.0, two.0];
    statuses.sort();
    assert_eq!(
        statuses,
        [StatusCode::OK, StatusCode::CONFLICT],
        "{} {}",
        one.1,
        two.1
    );
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        b
    );
    assert_eq!(
        hooks_of(&stub, "acme/app")
            .iter()
            .map(|h| h.url.clone())
            .collect::<Vec<_>>(),
        vec![endpoint(&b)],
        "B's hook stays, A's is removed"
    );
    assert_eq!(records(&s).await, 1);
    let refused = events(&s, "repair.refused").await;
    assert_eq!(refused.len(), 1, "{refused:?}");
    assert_eq!(
        (&refused[0]["hook_put"], &refused[0]["hook_withdrawn"]),
        (&json!(true), &json!(false)),
        "{refused:?}"
    );
    s.tdb.cleanup().await;
}

/// The production store, answering an error after a Repair committed (the
/// connection lost at COMMIT).
struct LostAfterCommit(Arc<scarab_db_postgres::PostgresDb>);

#[async_trait::async_trait]
impl DiagnosisStore for LostAfterCommit {
    async fn note(
        &self,
        facts: &DiagnosisFacts,
        at: i64,
    ) -> Result<scarab_project::repair::Noted, scarab_project::repair::RepairError> {
        self.0.note(facts, at).await
    }
    async fn observe(
        &self,
        o: &scarab_project::repair::Observation,
        at: i64,
    ) -> Result<Option<String>, scarab_project::repair::RepairError> {
        self.0.observe(o, at).await
    }
    async fn sweep(
        &self,
        at: i64,
    ) -> Result<
        Vec<(String, scarab_project::repair::ClearedBecause)>,
        scarab_project::repair::RepairError,
    > {
        self.0.sweep(at).await
    }
    async fn open_recreated_for(
        &self,
        repo: &RepoRef,
    ) -> Result<Option<scarab_project::repair::Diagnosis>, scarab_project::repair::RepairError>
    {
        self.0.open_recreated_for(repo).await
    }
    async fn get(
        &self,
        id: &str,
    ) -> Result<Option<scarab_project::repair::Diagnosis>, scarab_project::repair::RepairError>
    {
        DiagnosisStore::get(self.0.as_ref(), id).await
    }
    async fn list(
        &self,
        org: Option<&str>,
        closed_limit: u32,
    ) -> Result<Vec<scarab_project::repair::Diagnosis>, scarab_project::repair::RepairError> {
        DiagnosisStore::list(self.0.as_ref(), org, closed_limit).await
    }
    async fn apply(
        &self,
        id: &str,
        how: &scarab_project::repair::RepairHow,
        event: &scarab_identity::SecurityEvent,
        at: i64,
    ) -> Result<
        Result<scarab_project::repair::Diagnosis, scarab_project::repair::RepairRefused>,
        scarab_project::repair::RepairError,
    > {
        self.0.apply(id, how, event, at).await?.map_err(|r| {
            panic!("the Repair was to commit: {r:?}");
        })?;
        Err(scarab_project::repair::RepairError(
            "connection lost after COMMIT".into(),
        ))
    }
}

/// The store answers an error though the Repair committed: the Project is
/// bound through B, and B's hook stays.
#[tokio::test]
async fn a_repair_whose_store_errs_after_the_commit_leaves_the_new_hook() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, b) = two_connections(&s, &stub, &base).await;
    let (id, facts) = checked(&s, &b).await;
    let app_ = s.app_with(Arc::new(LostAfterCommit(s.pg.clone())));
    let req = Request::builder()
        .method("POST")
        .uri(format!("/v1/orgs/acme/diagnoses/{id}/repair"))
        .header("content-type", "application/json")
        .body(Body::from(json!({ "expect": facts }).to_string()))
        .unwrap();
    let resp = app_.oneshot(req).await.unwrap();
    assert!(resp.status().is_server_error(), "{}", resp.status());
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        b
    );
    assert!(
        hooks_of(&stub, "acme/app")
            .iter()
            .any(|h| h.url == endpoint(&b)),
        "B's hook stays"
    );
    s.tdb.cleanup().await;
}

/// A move left a day unapplied expires at its Repair too, not only at the
/// hourly sweep: the operator's `--forge-unchecked` with no server running
/// is refused and closes it.
#[tokio::test]
async fn a_move_a_day_old_is_refused_at_its_repair() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, _) = checked(&s, &b).await;
    let day = 24 * 60 * 60 * 1000;
    let done = apply_move(&s.pg, &id, Some("late"), None, &operator(), 1_000 + day + 1)
        .await
        .unwrap();
    assert!(
        matches!(&done, OperatorMove::Refused(why) if why.contains("expired")),
        "{done:?}"
    );
    let d = DiagnosisStore::get(s.pg.as_ref(), &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        d.cleared_because,
        Some(scarab_project::repair::ClearedBecause::Expired)
    );
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        a
    );
    assert_eq!(records(&s).await, 0);
    s.tdb.cleanup().await;
}

/// A second check of the move is the same Diagnosis (200); a move to
/// another connection replaces it (201). Each is recorded with who asked,
/// and the replacement names the move it replaced.
#[tokio::test]
async fn each_check_is_recorded_with_the_move_it_replaces() {
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (_, b) = two_connections(&s, &stub, &base).await;
    let (first, _) = checked(&s, &b).await;
    let (st, v) = check(&s, &b).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["diagnosis"]["id"], json!(first));
    let c = s.create("gamma", &base).await;
    let (st, body) = s
        .call(
            "PUT",
            &format!("/v1/connections/{c}/org"),
            Some(json!({ "org": "acme" })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{body}");
    let (second, _) = checked(&s, &c).await;
    assert_ne!(first, second);
    let asked = events(&s, "diagnosis.move_requested").await;
    assert_eq!(
        asked
            .iter()
            .map(|e| (
                e["diagnosis"].clone(),
                e["opened"].clone(),
                e["replaced"].clone()
            ))
            .collect::<Vec<_>>(),
        vec![
            (json!(first), json!(true), Value::Null),
            (json!(first), json!(false), Value::Null),
            (json!(second), json!(true), json!(first)),
        ]
    );
    let callers: Vec<String> = sqlx::query_scalar(
        "SELECT caller FROM org_security_events WHERE kind = 'diagnosis.move_requested'",
    )
    .fetch_all(&s.tdb.pool)
    .await
    .unwrap();
    assert!(callers.iter().all(|c| !c.is_empty()), "{callers:?}");
    s.tdb.cleanup().await;
}

/// The operator's command reads the forge with the server's configuration
/// from its environment. Without `SCARAB_PUBLIC_URL` the URL is loopback:
/// the command refuses (exit 3) and puts no hook; with the server's URL it
/// moves the Project.
#[tokio::test]
async fn the_command_refuses_a_loopback_public_url() {
    use clap::Parser;
    let Some(s) = stack().await else { return };
    let (base, stub) = stub_forgejo(&[]).await;
    let (a, b) = two_connections(&s, &stub, &base).await;
    let (id, _) = checked(&s, &b).await;
    // The command reads the wall clock; the API checked the move on the
    // stack's fake one. Seen now, so it has not expired.
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    sqlx::query("UPDATE diagnoses SET last_seen_at = $1")
        .bind(now)
        .execute(&s.tdb.pool)
        .await
        .unwrap();
    let objects = tempfile::tempdir().unwrap();
    let url = s.tdb.url();
    let run = |public_url: Option<&'static str>| {
        let objects = objects.path().to_str().unwrap().to_string();
        let (url, id) = (url.clone(), id.clone());
        async move {
            let cli = scarab_server::config::Cli::try_parse_from([
                "scarab-server",
                "--database-url",
                url.as_str(),
                "--object-dir",
                objects.as_str(),
                "admin",
                "repair",
                "apply",
                id.as_str(),
            ])
            .unwrap();
            let Some(scarab_server::config::ServerCommand::Admin {
                command: scarab_server::config::AdminCommand::Repair { command },
            }) = &cli.command
            else {
                unreachable!()
            };
            let env = move |key: &str| match key {
                "SCARAB_DEV_INSECURE" => Some("1".to_string()),
                "SCARAB_MASTER_KEY" => {
                    Some("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=".to_string())
                }
                "SCARAB_PUBLIC_URL" => public_url.map(str::to_string),
                _ => None,
            };
            scarab_server::step_up::admin::repair::run_in(&cli, command, &env).await
        }
    };
    let made = stub.lock().unwrap().made.len();
    assert_eq!(run(None).await, 3);
    assert_eq!(stub.lock().unwrap().made.len(), made, "no hook put");
    assert_eq!(
        s.pg.resolve(&app()).await.unwrap().unwrap().connection.id,
        a
    );
    assert_eq!(run(Some(PUBLIC_URL)).await, 0);
    assert_eq!(
        hooks_of(&stub, "acme/app")
            .iter()
            .map(|h| h.url.clone())
            .collect::<Vec<_>>(),
        vec![endpoint(&b)]
    );
    s.tdb.cleanup().await;
}
