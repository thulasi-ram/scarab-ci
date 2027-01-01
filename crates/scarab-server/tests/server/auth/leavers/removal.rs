//! Removing a person, and letting them back in.

use axum::http::StatusCode;
use scarab_identity::{IdentityStore, RbacStore, Role, Scope};
use serde_json::{json, Value};

use super::*;

/// Ada owns acme alone and holds roles in globex and on all orgs, with a token
/// in each. With bob she approves acme's `prod`, maintains it and is in its
/// group; she alone approves globex's `live`. Carl owns globex.
const ADA_EVERYWHERE: &str = "
    INSERT INTO rbac_bindings (subject, org, project, role) VALUES
        ('ada', 'acme', '', 'owner'), ('ada', 'globex', 'web', 'member'),
        ('carl', 'globex', '', 'owner'), ('bob', 'acme', '', 'member');
    INSERT INTO all_orgs_roles (principal_id, role, granted_by, granted_at) VALUES
        ('ada', 'admin', 'root', 1);
    INSERT INTO org_environments (org, name, created_at, updated_at, updated_by, approvers) VALUES
        ('acme', 'prod', 0, 0, 'ada', '{ada,bob}'), ('globex', 'live', 0, 0, 'ada', '{ada}');
    INSERT INTO environment_maintainers (environment_id, principal_id, granted_by, granted_at)
        SELECT id, 'ada', 'ada', 0 FROM org_environments WHERE org = 'acme';
    INSERT INTO org_groups (id, org, name, created_by, created_at) VALUES
        ('~g_00000000000000000000000000000001', 'acme', 'deployers', 'ada', 0);
    INSERT INTO org_group_members (group_id, principal_id, added_by, added_at) VALUES
        ('~g_00000000000000000000000000000001', 'ada', 'ada', 0);";

/// The kinds of the events written about `ada`'s access, by org.
const RECORDED: &str = "SELECT kind || '@' || COALESCE(org, '-') FROM org_security_events
     WHERE kind LIKE 'person.%' OR kind LIKE 'left_org.%'";

impl World {
    async fn recorded(&self) -> Vec<String> {
        let mut kinds: Vec<String> = sqlx::query_scalar(RECORDED)
            .fetch_all(&self.tdb.pool)
            .await
            .unwrap();
        kinds.sort();
        kinds
    }

    /// Ada signs in from the command line.
    async fn ada_signs_in(&self) -> (StatusCode, Value) {
        let login = json!({ "credential": "ada-code" });
        let request = axum::http::Request::post("/v1/auth/login")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(login.to_string()))
            .unwrap();
        self.h.send(request).await
    }
}

/// Root removes ada, asks again, and lets her back in.
/// Kills: a removal without a passkey; one that leaves her signed in, a token
/// at work or a place on a list of either org; one that opens `live` to
/// everybody by taking its last approver off; an answer that hides what stays;
/// a second request that writes the events again; a sign-in of hers that works,
/// or that is refused without a record; and a restore that gives back what she
/// had.
#[tokio::test]
async fn an_owner_removes_a_person_everywhere_and_restores_them() {
    let Some(mut w) = world(&["root"], |st| st).await else {
        return;
    };
    let ada = w.session("ada").await;
    w.run("INSERT INTO rbac_bindings (subject, org, role) VALUES ('ada', 'initech', 'viewer')")
        .await;
    let token = w.token("ada", "initech", Role::Viewer, DAY).await;
    w.run(ADA_EVERYWHERE).await;
    let uri = "/v1/principals/ada/access";

    let (st, held) = w.h.cookie("GET", uri, None, &w.root).await;
    assert_eq!(st, StatusCode::OK, "{held}");
    assert_eq!((&held["sessions"], &held["tokens"]), (&json!(1), &json!(1)));
    assert_eq!(held["roles"].as_array().unwrap().len(), 3);
    assert_eq!(held["all_orgs_role"], "admin");
    assert_eq!(held["only_owner_of"], json!(["acme"]));
    assert_eq!(held["cannot_remove"], Value::Null);

    let (st, b) = w.h.cookie("DELETE", uri, None, &w.root).await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        w.h.cookie("GET", "/v1/me", None, &ada).await.0,
        StatusCode::OK
    );

    let done = w.remove("ada").await;
    for (what, count) in [("sessions", 1), ("tokens", 1), ("roles", 4)] {
        assert_eq!(done[what], count, "{what}: {done}");
    }
    let kept = json!([{
        "org": "globex", "place": "approver", "name": "live", "only_one": true, "kept": true,
    }]);
    assert_eq!(done["named_in"], kept);
    let gone = StatusCode::UNAUTHORIZED;
    assert_eq!(w.h.cookie("GET", "/v1/me", None, &ada).await.0, gone);
    assert_eq!(w.h.bearer("GET", "/v1/me", None, &token).await.0, gone);

    let events = [
        "left_org.access_removed@acme",
        "left_org.access_removed@globex",
        "left_org.access_removed@initech",
        "left_org.approver_kept@globex",
        "left_org.approver_removed@acme",
        "left_org.environment_maintainer_removed@acme",
        "left_org.group_member_removed@acme",
        "person.removed@-",
    ];
    assert_eq!(w.recorded().await, events);
    let again = w.remove("ada").await;
    assert_eq!((&again["roles"], &again["named_in"]), (&json!(0), &kept));
    assert_eq!(w.recorded().await, events);

    let (st, b) = w.ada_signs_in().await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(b.to_string().contains("Ask an Owner"), "{b}");
    let refused: Vec<(String, Option<String>)> =
        sqlx::query_as("SELECT kind, reason FROM sign_ins WHERE kind = 'refused'")
            .fetch_all(&w.tdb.pool)
            .await
            .unwrap();
    assert_eq!(refused, [("refused".into(), Some("access_removed".into()))]);

    let (st, list) = w.h.cookie("GET", "/v1/removed-people", None, &w.root).await;
    assert_eq!(st, StatusCode::OK, "{list}");
    assert_eq!(list[0]["person"]["id"], "ada");
    assert_eq!(list[0]["removed_by"]["id"], "root");
    assert_eq!(list[0]["named_in"], kept);

    let restore = "/v1/principals/ada/access/restore";
    let (st, b) = w.h.cookie("POST", restore, None, &w.root).await;
    assert_step_up(st, &b, "action");
    assert_eq!(
        w.root("POST", restore, None).await.0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(w.root("POST", restore, None).await.0, StatusCode::CONFLICT);
    let (st, b) = w.ada_signs_in().await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let back = b["session"].as_str().unwrap();
    let (_, me) = w.h.bearer("GET", "/v1/me", None, back).await;
    assert_eq!(me["no_role"], true, "{me}");
    assert_eq!(w.h.bearer("GET", "/v1/me", None, &token).await.0, gone);
    w.tdb.cleanup().await;
}

/// The step that takes ada off acme's lists fails after her access ended, as
/// when the server stops there.
/// Kills: a failed clean-up that leaves her with access, or that the page does
/// not show; and one that asking again does not finish.
#[tokio::test]
async fn a_removal_that_stopped_half_way_is_shown_and_finished_by_asking_again() {
    let Some(mut w) = world(&["root"], |st| st).await else {
        return;
    };
    let ada = w.session("ada").await;
    w.run(ADA_EVERYWHERE).await;
    w.run(
        "CREATE FUNCTION refuse_event() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'down'; END $$;
         CREATE TRIGGER refuse_event BEFORE INSERT ON org_security_events FOR EACH ROW
             WHEN (NEW.kind LIKE 'left_org.%' AND NEW.kind <> 'left_org.access_removed')
             EXECUTE FUNCTION refuse_event();",
    )
    .await;
    let unfinished = |answer: &Value| -> Vec<String> {
        let mut places: Vec<String> = answer["named_in"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|n| n["kept"] == false)
            .map(|n| {
                format!(
                    "{}/{}",
                    n["org"].as_str().unwrap(),
                    n["place"].as_str().unwrap()
                )
            })
            .collect();
        places.sort();
        places
    };
    let todo = [
        "acme/approver",
        "acme/group_member",
        "acme/maintainer",
        "globex/approver",
    ];
    assert_eq!(unfinished(&w.remove("ada").await), todo);
    let (st, _) = w.h.cookie("GET", "/v1/me", None, &ada).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (_, list) = w.h.cookie("GET", "/v1/removed-people", None, &w.root).await;
    assert_eq!(unfinished(&list[0]), todo);

    w.run("DROP TRIGGER refuse_event ON org_security_events")
        .await;
    let done = w.remove("ada").await;
    assert!(unfinished(&done).is_empty());
    assert_eq!(done["finished"], true, "{done}");
    w.tdb.cleanup().await;
}

/// Ada linked an older account of hers, and root removes her by its id.
/// Kills: a removal that ends the old account only, and is said to be done.
#[tokio::test]
async fn a_removal_by_a_folded_accounts_id_removes_the_person() {
    let Some(mut w) = world(&["root"], |st| st).await else {
        return;
    };
    let ada = w.session("ada").await;
    let old = "p_0000000000000000000000000000000c";
    w.run(&format!(
        "INSERT INTO principals (id, handle, created_at, claimed_at, merged_into)
             VALUES ('{old}', 'okta:ada', 0, 1, 'ada')"
    ))
    .await;
    assert_eq!(w.remove(old).await["finished"], true);
    let (st, _) = w.h.cookie("GET", "/v1/me", None, &ada).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    let (_, list) = w.h.cookie("GET", "/v1/removed-people", None, &w.root).await;
    assert_eq!(list[0]["person"]["id"], "ada", "{list}");
    w.tdb.cleanup().await;
}

/// The lists that name ada cannot be read once her access has ended.
/// Kills: an answer that says the removal failed when she is already out; and
/// one that says it is all done.
#[tokio::test]
async fn a_removal_whose_lists_cannot_be_read_is_done_and_not_finished() {
    let Some(mut w) = world(&["root"], |st| st).await else {
        return;
    };
    let ada = w.session("ada").await;
    w.run(ADA_EVERYWHERE).await;
    w.run(
        "CREATE FUNCTION hide_a_list() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN ALTER TABLE environment_maintainers RENAME TO hidden; RETURN NEW; END $$;
         CREATE TRIGGER hide_a_list BEFORE INSERT ON org_security_events FOR EACH ROW
             WHEN (NEW.kind = 'person.removed') EXECUTE FUNCTION hide_a_list();",
    )
    .await;
    let done = w.remove("ada").await;
    assert_eq!(done["finished"], false, "{done}");
    assert_eq!(done["named_in"], json!([]));
    let (st, _) = w.h.cookie("GET", "/v1/me", None, &ada).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);

    w.run(
        "DROP TRIGGER hide_a_list ON org_security_events;
         ALTER TABLE hidden RENAME TO environment_maintainers",
    )
    .await;
    assert_eq!(w.remove("ada").await["finished"], true);
    w.tdb.cleanup().await;
}

/// The owners list names root, carl by handle, dina by the verified address of
/// her account, and the old name of eric, whose two accounts are one person.
/// Kills: an owner who removes the last owner, or a person the list lets back
/// in at their next sign-in, and is told it is done; and a removal by an org's
/// owner, by an API token, or of a service account.
#[tokio::test]
async fn who_cannot_be_removed_and_who_cannot_remove() {
    let owners = ["root", "carl", "dina@example.com", "eric-old"];
    let Some(mut w) = world(&owners, |st| st).await else {
        return;
    };
    w.run(
        "INSERT INTO principals (id, handle, created_at, claimed_at, merged_into, kind) VALUES
             ('dina', 'dina', 0, 1, NULL, 'person'), ('eric', 'eric', 0, 1, NULL, 'person'),
             ('old', 'eric-old', 0, 1, 'eric', 'person'),
             ('p_0000000000000000000000000000000b', 'service:acme/bot', 0, NULL, NULL, 'service');
         INSERT INTO principal_identities
             (provider, external_id, principal_id, handle, email, email_verified, linked_at)
             VALUES ('default', '50', 'dina', 'dina', 'Dina@example.com', TRUE, 0);
         INSERT INTO rbac_bindings (subject, org, role) VALUES ('bob', 'acme', 'owner')",
    )
    .await;
    for (who, said) in [
        ("carl", "owners list"),
        ("dina", "owners list"),
        ("eric", "owners list"),
        ("root", "your own"),
    ] {
        let uri = format!("/v1/principals/{who}/access");
        let (st, b) = w.root("DELETE", &uri, None).await;
        assert_eq!(st, StatusCode::CONFLICT, "{who}: {b}");
        assert!(b.to_string().contains(said), "{who}: {b}");
        let (_, held) = w.h.cookie("GET", &uri, None, &w.root).await;
        let why = held["cannot_remove"].to_string();
        assert!(why.contains(said), "{who}: {held}");
    }
    let bot = "/v1/principals/p_0000000000000000000000000000000b/access";
    for method in ["GET", "DELETE"] {
        let (st, b) = w.root(method, bot, None).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{method}: {b}");
        assert!(b.to_string().contains("is a service account"), "{b}");
    }
    let (st, _) = w.root("DELETE", "/v1/principals/nobody/access", None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    w.run("INSERT INTO rbac_bindings (subject, org, role) VALUES ('root', 'acme', 'owner')")
        .await;
    let token = w.token("root", "acme", Role::Owner, DAY).await;
    let bob = w.session("bob").await;
    for (method, uri) in [
        ("GET", "/v1/principals/ada/access"),
        ("DELETE", "/v1/principals/ada/access"),
        ("POST", "/v1/principals/ada/access/restore"),
        ("GET", "/v1/removed-people"),
    ] {
        let (st, b) = w.h.cookie(method, uri, None, &bob).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "bob, {method} {uri}: {b}");
        assert!(!is_step_up(st, &b), "bob is asked for a passkey: {b}");
        let (st, b) = w.h.bearer(method, uri, None, &token).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "a token, {method} {uri}: {b}");
    }
    assert!(w
        .pg
        .principal("ada")
        .await
        .unwrap()
        .unwrap()
        .removed_at
        .is_none());
    w.tdb.cleanup().await;
}

/// Kills: an admin who gives ada a role, a place among approvers or
/// maintainers, a group or a service account to answer for after she was
/// removed; and an approver list that cannot be saved because it still holds
/// her as its last approver.
#[tokio::test]
async fn nobody_can_name_a_removed_person_anywhere() {
    let Some(mut w) = world(&["root"], |st| st).await else {
        return;
    };
    w.run(ADA_EVERYWHERE).await;
    w.remove("ada").await;
    w.run("INSERT INTO rbac_bindings (subject, org, role) VALUES ('root', 'acme', 'owner')")
        .await;
    w.h.open_window(&w.root, &mut w.key).await;
    let group = "/v1/orgs/acme/groups/~g_00000000000000000000000000000001/members";
    for (method, uri, body) in [
        (
            "PUT",
            "/v1/orgs/acme/bindings",
            json!({ "subject": "ada", "role": "viewer" }),
        ),
        (
            "PUT",
            "/v1/orgs/acme/environments/prod/protection",
            json!({ "approvers": ["bob", "ada"] }),
        ),
        ("POST", group, json!({ "members": ["ada"] })),
        (
            "POST",
            "/v1/orgs/acme/environments/prod/maintainers",
            json!({ "person": "ada" }),
        ),
        (
            "POST",
            "/v1/orgs/acme/service-accounts",
            json!({ "name": "bot", "contact": "ada" }),
        ),
        ("PUT", "/v1/all-orgs-roles/ada", json!({ "role": "viewer" })),
    ] {
        let (st, b) = w.root(method, uri, Some(body)).await;
        assert_eq!(st, StatusCode::CONFLICT, "{method} {uri}: {b}");
        assert!(b.to_string().contains("removed"), "{method} {uri}: {b}");
    }
    let acme = Scope::Org("acme".into());
    assert_eq!(w.pg.role_of("ada", &acme).await.unwrap(), None::<Role>);

    let list = json!({ "approvers": ["ada", "bob"] });
    let live = "/v1/orgs/globex/environments/live/protection";
    let (st, b) = w.root("PUT", live, Some(list)).await;
    assert!(st.is_success(), "she is on it already: {st} {b}");
    w.tdb.cleanup().await;
}
