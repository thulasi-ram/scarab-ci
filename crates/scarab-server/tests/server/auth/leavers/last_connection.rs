//! An org whose last forge connection goes (git-bug 22a5941): nobody checks
//! any more who is in its forge account, so what the forge gave ends with it.

use axum::http::StatusCode;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::RbacStore;
use serde_json::{json, Value};

use super::*;

const FORGE: &str = "https://git.example.com";

fn connection(id: &str, org: &str) -> ForgeConnection {
    ForgeConnection {
        id: id.into(),
        kind: ForgeKind::Forgejo,
        base_url: FORGE.into(),
        credential_ref: format!("{id}-credential"),
        org: Some(org.into()),
        installation_id: None,
        account_id: Some(500),
        account_login: Some(org.into()),
    }
}

/// In acme the forge gave ada a role in two repositories and carl one in
/// `web`; an admin gave ada one in `docs`, and bob Admin. Ada has a token and
/// approves `prod`, and is in its group.
const ACME: &str = "
    INSERT INTO rbac_bindings (subject, org, project, role, origin, imported_via) VALUES
        ('ada', 'acme', 'web', 'member', 'import', 'default'),
        ('ada', 'acme', 'api', 'admin', 'import', 'default'),
        ('carl', 'acme', 'web', 'viewer', 'import', 'default'),
        ('ada', 'globex', 'web', 'member', 'import', 'default'),
        ('ada', 'acme', 'docs', 'viewer', 'native', NULL),
        ('bob', 'acme', '', 'admin', 'native', NULL);
    INSERT INTO org_environments (org, name, created_at, updated_at, updated_by, approvers) VALUES
        ('acme', 'prod', 0, 0, 'bob', '{ada}');
    INSERT INTO org_groups (id, org, name, created_by, created_at) VALUES
        ('~g_00000000000000000000000000000001', 'acme', 'deployers', 'bob', 0);
    INSERT INTO org_group_members (group_id, principal_id, added_by, added_at) VALUES
        ('~g_00000000000000000000000000000001', 'ada', 'bob', 0);";

impl World {
    async fn strings(&self, sql: &str) -> Vec<String> {
        sqlx::query_scalar(sql)
            .fetch_all(&self.tdb.pool)
            .await
            .unwrap()
    }

    /// `GET /v1/orgs/acme/forge-roles`, as root.
    async fn forge_roles(&self) -> Value {
        let uri = "/v1/orgs/acme/forge-roles";
        let (st, b) = self.h.cookie("GET", uri, None, &self.root).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        b
    }

    /// `org`'s live roles: who, where, which.
    async fn roles(&self, org: &str) -> Vec<String> {
        self.strings(&format!(
            "SELECT subject || '@' || project || ':' || role FROM rbac_bindings
              WHERE org = '{org}' AND role IS NOT NULL ORDER BY 1"
        ))
        .await
    }
}

/// The server with a login provider on [`FORGE`], and acme served by `one` and
/// `two`, globex by `other`.
async fn two_orgs() -> Option<World> {
    let w = world(&["root"], |st| {
        let login = scarab_server::config::OAuthConfig {
            forge_url: Some(FORGE.into()),
            ..oauth_config(&["root"])
        };
        let login = scarab_server::oauth::OAuthAuthenticator::new(login);
        st.with_oauth_login(Arc::new(login))
    })
    .await?;
    for (id, org) in [("one", "acme"), ("two", "acme"), ("other", "globex")] {
        w.pg.put_connection(&connection(id, org)).await.unwrap();
    }
    w.run(ACME).await;
    Some(w)
}

/// Kills: roles that outlive the connection that checked them; ones that end
/// while another connection still does, or in another org, or that an admin
/// gave; an end the log cannot record; a token, an approver or a group member
/// gone for good with a role a re-sync gives back; a token that works without
/// the role; a count other than what happens; and one statement for each role,
/// with the org's locks held.
#[tokio::test]
async fn the_last_connection_takes_what_the_forge_gave_with_it() {
    let Some(mut w) = two_orgs().await else {
        return;
    };
    let token = w.token("carl", "acme", Role::Viewer, DAY).await;
    let all = w.roles("acme").await;
    assert_eq!(all.len(), 5);

    let (st, b) = w.root("DELETE", "/v1/connections/one", None).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    assert_eq!(w.roles("acme").await, all, "`two` still checks them");
    let counted = json!({
        "people": 2, "including_you": false, "admins_kept": 0, "only_connection": "two", "unchecked": null,
    });
    assert_eq!(w.forge_roles().await, counted);
    let web_runs = "/v1/repos/acme/web/refused-runs";
    assert_eq!(
        w.h.bearer("GET", web_runs, None, &token).await.0,
        StatusCode::OK
    );

    w.run(
        "ALTER TABLE org_security_events ADD CONSTRAINT unwritable
            CHECK (kind <> 'forge_role.ended') NOT VALID",
    )
    .await;
    let (st, b) = w.root("DELETE", "/v1/connections/two", None).await;
    assert!(st.is_server_error(), "{st} {b}");
    assert_eq!(w.roles("acme").await, all);
    assert!(w.pg.get_connection("two").await.unwrap().is_some());
    w.run("ALTER TABLE org_security_events DROP CONSTRAINT unwritable")
        .await;

    w.run(
        "CREATE TABLE role_statements (n bigint);
         CREATE FUNCTION count_role_statement() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
             INSERT INTO role_statements
                 SELECT count(*) FROM written WHERE kind LIKE 'forge_role.%' HAVING count(*) > 0;
             RETURN NULL; END $$;
         CREATE TRIGGER count_role_statement AFTER INSERT ON org_security_events
             REFERENCING NEW TABLE AS written
             FOR EACH STATEMENT EXECUTE FUNCTION count_role_statement()",
    )
    .await;
    let (st, b) = w.root("DELETE", "/v1/connections/two", None).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let statements = w.strings("SELECT n::text FROM role_statements").await;
    assert_eq!(statements, ["3"], "one statement for the three roles");
    assert_eq!(w.roles("acme").await, ["ada@docs:viewer", "bob@:admin"]);
    assert_eq!(w.roles("globex").await, ["ada@web:member"]);
    let ended = w
        .strings(
            "SELECT org || ' ' || subject || ' ' || target || ' ' || (detail ->> 'role') || ' '
                    || (detail ->> 'connection') || ' ' || (detail ->> 'removed_by')
               FROM org_security_events WHERE kind LIKE 'forge_role.%' ORDER BY 1",
        )
        .await;
    let wanted = [
        "acme ada acme/api admin two root",
        "acme ada acme/web member two root",
        "acme carl acme/web viewer two root",
    ];
    assert_eq!(ended, wanted);

    let named = w
        .strings(
            "SELECT 'approver ' || unnest(approvers) FROM org_environments
             UNION ALL SELECT 'group ' || principal_id FROM org_group_members ORDER BY 1",
        )
        .await;
    assert_eq!(named, ["approver ada", "group ada"]);
    let refused = w.h.bearer("GET", web_runs, None, &token).await.0;
    assert_eq!(refused, StatusCode::FORBIDDEN);

    w.pg.put_connection(&connection("new", "acme"))
        .await
        .unwrap();
    let web = Scope::Project {
        org: "acme".into(),
        name: "web".into(),
    };
    w.pg.import_seeds(&web, "default", &[("carl".into(), Role::Viewer)], true)
        .await
        .unwrap();
    assert_eq!(
        w.h.bearer("GET", web_runs, None, &token).await.0,
        StatusCode::OK
    );
}

/// Root gives acme's only connection to an org that is new.
/// Kills: an assignment that leaves acme's roles with nobody to check them.
#[tokio::test]
async fn a_connection_given_to_another_org_ends_the_first_ones_roles() {
    let Some(mut w) = two_orgs().await else {
        return;
    };
    let to = Some(json!({ "org": "initech" }));
    for id in ["one", "two"] {
        let uri = format!("/v1/connections/{id}/org");
        let (st, b) = w.root("PUT", &uri, to.clone()).await;
        assert_eq!(st, StatusCode::OK, "{b}");
        let left = if id == "one" { 5 } else { 2 };
        assert_eq!(w.roles("acme").await.len(), left, "after {id}");
    }
}

/// The only admin of acme who can do anything is one an older server imported:
/// dora was made an admin by hand, and nobody ever signed in as her.
/// Kills: a placeholder that counts as an admin, so that nobody is left; a removal that leaves acme with nobody to administer it; and one that
/// keeps such an admin without a word, or keeps their repository roles too.
#[tokio::test]
async fn an_orgs_only_admin_stays_and_the_members_page_says_so() {
    let Some(mut w) = two_orgs().await else {
        return;
    };
    w.run(
        "UPDATE rbac_bindings SET origin = 'import', imported_via = 'default'
          WHERE subject = 'bob';
         INSERT INTO principals (id, handle, created_at) VALUES ('dora', 'dora', 0);
         INSERT INTO rbac_bindings (subject, org, project, role, origin)
         VALUES ('dora', 'acme', '', 'admin', 'native')",
    )
    .await;
    for id in ["one", "two"] {
        let (st, b) = w
            .root("DELETE", &format!("/v1/connections/{id}"), None)
            .await;
        assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    }
    assert_eq!(
        w.roles("acme").await,
        ["ada@docs:viewer", "bob@:admin", "dora@:admin"]
    );
    let kept = "SELECT subject FROM org_security_events WHERE kind = 'forge_role.kept'";
    assert_eq!(w.strings(kept).await, ["bob"]);
    let now = w.h.now().await;
    let counted = json!({
        "people": 0, "including_you": false, "admins_kept": 1, "only_connection": null,
        "unchecked": { "people": 1, "reason": "no_connection", "since": now },
    });
    assert_eq!(w.forge_roles().await, counted);
}

/// Acme's connections are there, and the forge stopped answering.
/// Kills: a connection that does not work taking roles away, or doing so
/// without a word; a provider whose forge the org has left that looks checked.
#[tokio::test]
async fn a_connection_that_does_not_work_takes_nothing_and_says_since_when() {
    let Some(w) = two_orgs().await else {
        return;
    };
    w.pg.note_members_checked("acme", Some(7)).await.unwrap();
    w.pg.note_members_checked("acme", Some(9)).await.unwrap();
    let unchecked = |b: Value| b["unchecked"].clone();
    let no_answer = json!({ "people": 2, "reason": "no_answer", "since": 7 });
    assert_eq!(unchecked(w.forge_roles().await), no_answer);
    assert_eq!(w.roles("acme").await.len(), 5);

    w.pg.note_members_checked("acme", None).await.unwrap();
    assert_eq!(unchecked(w.forge_roles().await), Value::Null);
    w.run("UPDATE rbac_bindings SET imported_via = 'old' WHERE subject = 'carl'")
        .await;
    let elsewhere = json!({ "people": 1, "reason": "other_forge", "since": null });
    assert_eq!(unchecked(w.forge_roles().await), elsewhere);
    w.run(
        "INSERT INTO rbac_bindings (subject, org, project, role, origin, imported_via)
         VALUES ('root', 'acme', 'web', 'viewer', 'import', 'default')",
    )
    .await;
    assert_eq!(w.forge_roles().await["including_you"], json!(true));
}
