//! `GET /v1/access-review`: who has access to what.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::http::{header, StatusCode};
use scarab_server::config::SignInReads;
use serde_json::json;
use tower::ServiceExt;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

use super::*;

/// One of each kind of access in acme, and a role in globex. Ada's GitHub login
/// is a formula, and carl, acme's admin, has signed in once.
const ONE_OF_EACH: &str = "
    UPDATE principals SET handle = '=cmd()' WHERE id = 'ada';
    UPDATE principal_identities SET last_login_at = 86400000 WHERE principal_id = 'carl';
    INSERT INTO principals (id, handle, created_at, kind) VALUES
        ('bot', 'service:acme/bot', 0, 'service');
    INSERT INTO rbac_bindings (subject, org, project, role, origin, imported_via) VALUES
        ('carl', 'acme', '', 'admin', 'native', NULL),
        ('ada', 'acme', 'web', 'member', 'import', 'github'),
        ('bob', 'acme', '', NULL, 'native', NULL),
        ('ada', 'globex', '', 'viewer', 'native', NULL);
    INSERT INTO all_orgs_roles (principal_id, role, granted_by, granted_at) VALUES
        ('bob', 'viewer', 'root', 1);
    INSERT INTO org_environments (org, name, created_at, updated_at, updated_by, approvers) VALUES
        ('acme', 'prod', 0, 0, 'carl', '{ada,~g_00000000000000000000000000000001}');
    INSERT INTO environment_maintainers (environment_id, principal_id, granted_by, granted_at)
        SELECT id, 'carl', 'root', 0 FROM org_environments WHERE org = 'acme';
    INSERT INTO org_groups (id, org, name, created_by, created_at) VALUES
        ('~g_00000000000000000000000000000001', 'acme', 'deployers', 'carl', 0);
    INSERT INTO org_group_members (group_id, principal_id, added_by, added_at) VALUES
        ('~g_00000000000000000000000000000001', 'bob', 'carl', 0);
    INSERT INTO oauth_grants
        (id, org, installation_id, resource, client_id, client_host, principal_subject, operations,
         role, created_at, last_used_at, expires_at) VALUES
        ('g1', 'acme', '1', 'r', 'c', 'app.example.com', 'ada', '{run.read}', 'member', 0, 0,
         9000000000);
    INSERT INTO service_accounts (principal_id, org, name, contact, created_by, created_at) VALUES
        ('bot', 'acme', 'bot', 'carl', 'carl', 0);
    INSERT INTO service_account_roles (principal_id, role, given_by, given_at) VALUES
        ('bot', 'viewer', 'carl', 0);
    INSERT INTO api_tokens
        (id, token_hash, name, owner_subject, scope_org, role, expires_at, created_by, created_at,
         kind, revoked_at) VALUES
        ('bots', 'hash-of-bot', 'agent', 'bot', 'acme', 'viewer', 9000000000, 'carl', 0,
         'service', NULL),
        ('dead', 'hash-of-dead', 'dead', 'ada', 'acme', 'viewer', 9000000000, 'ada', 0,
         'issued', 5),
        ('late', 'hash-of-late', 'late', 'ada', 'acme', 'viewer', 5, 'ada', 0, 'issued', NULL);";

fn rows<'a>(review: &'a Value, kind: &str) -> Vec<&'a Value> {
    let rows = review["rows"].as_array().unwrap();
    rows.iter().filter(|r| r["kind"] == kind).collect()
}

/// Root reviews the whole install, and carl, acme's admin, his org.
/// Kills: a kind of access the review leaves out, or a revoked or expired
/// token it counts; a grant with no word of where it came from or who gave it;
/// one org's admin who reads another's roles, or the address of an owner;
/// a review that gives out a token's hash; a handle that runs in a
/// spreadsheet; one that anyone else reads; and a read that leaves no record.
#[tokio::test]
async fn a_review_has_a_row_for_each_grant_and_is_read_by_who_may() {
    let owners = ["root", "zoe@example.com"];
    let everyone = |st: AppState| st.with_sign_in_reads(SignInReads::Everyone);
    let Some(mut w) = world(&owners, everyone).await else {
        return;
    };
    w.run(ONE_OF_EACH).await;
    let token = w.token("carl", "acme", Role::Admin, DAY).await;

    let (st, all) = w.root("GET", "/v1/access-review", None).await;
    assert_eq!(st, StatusCode::OK, "{all}");
    let kinds: BTreeSet<&str> = all["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["kind"].as_str().unwrap())
        .collect();
    let every_kind = [
        "all_orgs_role",
        "api_token",
        "approver",
        "connected_app",
        "group_member",
        "install_owner",
        "maintainer",
        "org_role",
        "reads_without_role",
        "repository_role",
        "service_account_role",
        "service_account_token",
    ];
    assert_eq!(kinds.into_iter().collect::<Vec<_>>(), every_kind);
    assert_eq!(
        rows(&all, "org_role").len(),
        2,
        "no row for bob's revoked role"
    );
    assert_eq!(rows(&all, "api_token").len(), 1, "live ones only");
    let imported = rows(&all, "repository_role")[0];
    assert_eq!(imported["origin"], "import:github");
    let given = rows(&all, "all_orgs_role")[0];
    assert_eq!(
        (&given["handle"], &given["given_by"]),
        (&json!("bob"), &json!("root"))
    );
    let admin = rows(&all, "org_role")
        .into_iter()
        .find(|r| r["person_id"] == "carl")
        .unwrap();
    assert_eq!(admin["last_sign_in"], 86_400_000);
    let agent = rows(&all, "service_account_token")[0];
    assert_eq!(agent["contact"], "carl", "who answers for it");
    assert!(all.to_string().contains("zoe@example.com"));
    assert!(!all.to_string().contains("hash-of"), "{all}");

    let carl = w.session("carl").await;
    let of_acme = "/v1/access-review?org=acme";
    let (st, acme) = w.h.cookie("GET", of_acme, None, &carl).await;
    assert_eq!(st, StatusCode::OK, "{acme}");
    for hidden in ["globex", "zoe@example.com"] {
        assert!(!acme.to_string().contains(hidden), "{hidden}: {acme}");
    }
    assert!(acme.to_string().contains("(an email address)"));
    assert_eq!(
        w.h.bearer("GET", of_acme, None, &token).await.0,
        StatusCode::OK
    );

    let as_csv = "/v1/access-review?org=acme&format=csv";
    let csv = cookie_req("GET", as_csv, None, &carl);
    let resp = w.h.app.clone().oneshot(csv).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[header::CONTENT_TYPE],
        "text/csv; charset=utf-8"
    );
    assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    assert!(text.contains(",\"'=cmd()\","), "{text}");

    let bob = w.session("bob").await;
    for (who, uri) in [
        (&bob, of_acme),
        (&carl, "/v1/access-review?org=globex"),
        (&carl, "/v1/access-review"),
    ] {
        let (st, b) = w.h.cookie("GET", uri, None, who).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{uri}: {b}");
    }
    let (st, _) = w.h.bearer("GET", "/v1/access-review", None, &token).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    let read: Vec<(String, Option<String>)> =
        w.h.events("access_review.read")
            .await
            .into_iter()
            .map(|e| (e.subject, e.org))
            .collect();
    let (carl, acme) = ("carl".to_string(), Some("acme".to_string()));
    let of_carl = (carl, acme);
    let wanted = [
        ("root".to_string(), None),
        of_carl.clone(),
        of_carl.clone(),
        of_carl,
    ];
    assert_eq!(read, wanted);
    w.tdb.cleanup().await;
}

/// Counts the statements sqlx runs on this thread.
struct Statements(Arc<AtomicUsize>);

impl<S: tracing::Subscriber> Layer<S> for Statements {
    fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
        if event.metadata().target() == "sqlx::query" {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Kills: a review that asks the database once for each person or each role,
/// which a small Postgres feels in an install with many of them.
#[tokio::test]
async fn a_review_of_more_people_asks_no_more_queries() {
    let Some(mut w) = world(&["root"], |st| st).await else {
        return;
    };
    w.run(ONE_OF_EACH).await;
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(Statements(count.clone()));
    let _guard = tracing::subscriber::set_default(subscriber);

    let (st, _) = w.root("GET", "/v1/access-review", None).await;
    assert_eq!(st, StatusCode::OK);
    let few = count.swap(0, Ordering::SeqCst);
    assert!(few > 0, "the statements are counted");

    w.run(
        "INSERT INTO principals (id, handle, created_at, claimed_at)
             SELECT 'p' || n, 'person-' || n, 0, 1 FROM generate_series(1, 200) AS n;
         INSERT INTO rbac_bindings (subject, org, role)
             SELECT 'p' || n, 'org-' || n, 'member' FROM generate_series(1, 200) AS n;",
    )
    .await;
    count.store(0, Ordering::SeqCst);
    let (st, review) = w.root("GET", "/v1/access-review", None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(rows(&review, "org_role").len() > 200);
    let many = count.load(Ordering::SeqCst);
    assert!(many <= few, "{few} statements, then {many}");
    w.tdb.cleanup().await;
}

/// An install with more roles than one JSON answer takes: a role for a person
/// in each of many repositories.
/// Kills: a review made whole in memory, however long; a refusal that does not
/// say what to do; and a CSV that stops at the limit or at a batch, or whose end
/// does not say that it is whole.
#[tokio::test]
async fn a_review_too_long_for_json_is_whole_as_csv() {
    let Some(mut w) = world(&["root"], |st| st).await else {
        return;
    };
    w.run(
        "INSERT INTO rbac_bindings (subject, org, project, role)
             SELECT 'ada', 'acme', 'web-' || n, 'member' FROM generate_series(1, 50001) AS n;",
    )
    .await;
    let (st, b) = w.root("GET", "/v1/access-review", None).await;
    assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE, "{b}");
    assert_eq!(b["code"], "access_review_too_large");
    assert!(b.to_string().contains("format=csv"), "{b}");

    let csv = cookie_req("GET", "/v1/access-review?format=csv", None, &w.root);
    let resp = w.h.app.clone().oneshot(csv).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let text = String::from_utf8(bytes.to_vec()).unwrap();
    let repositories: BTreeSet<&str> = text
        .lines()
        .filter(|line| line.starts_with("\"repository_role\""))
        .map(|line| line.split(',').nth(7).unwrap())
        .collect();
    assert_eq!(repositories.len(), 50_001);
    // Without the heading and itself.
    let before = text.lines().count() - 2;
    let last = text.lines().last().unwrap();
    assert!(last.starts_with("\"end_of_review\""), "{last}");
    assert!(last.contains(&format!("\"{before}\"")), "{last}");
    w.tdb.cleanup().await;
}
