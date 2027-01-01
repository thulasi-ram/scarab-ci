//! `GET /v1/orgs/{org}/repository-differences`, through the real router on real
//! Postgres. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::http::{header, StatusCode};
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityId, CloudIdentityName, CloudIdentityService,
    CloudIdentityStore,
};
use scarab_db_postgres::PostgresDb;
use scarab_identity::{Role, Scope};
use scarab_secrets::{Secret, SecretError, SecretProvider, SecretScope};
use scarab_secrets_postgres::PostgresSecrets;
use scarab_testkit::FakeSecrets;
use serde_json::{json, Value};
use tower::ServiceExt;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

use crate::common::{fresh_pg, seed_principal, TestDb};
use crate::step_up_harness::*;

const URI: &str = "/v1/orgs/acme/repository-differences";

/// acme has web, api and lab, and old, which is not enabled; globex has web.
/// prod takes web and api, staging every repository.
const ORGS: &str = r#"
    INSERT INTO forge_connections (id, kind, base_url, credential_ref) VALUES
        ('gh', 'github', 'https://api.github.com', 'k');
    INSERT INTO forge_repos (connection_id, owner, name, org, project) VALUES
        ('gh', 'acme', 'Web', 'acme', 'Web'), ('gh', 'acme', 'api', 'acme', 'api'),
        ('gh', 'acme', 'lab', 'acme', 'lab'), ('gh', 'globex', 'web', 'globex', 'web');
    INSERT INTO org_environments
        (org, name, created_at, updated_at, updated_by, approvers, wait_timer_s, allowed_refs,
         eligible_all_projects) VALUES
        ('acme', 'prod', 1000, 0, 'amy', '{amy}', 0, '{refs/heads/main}', false),
        ('acme', 'staging', 1000, 0, 'amy', '{}', 0, '{}', true),
        ('globex', 'prod', 1000, 0, 'amy', '{}', 0, '{}', true);
    INSERT INTO environment_project_eligibility (org, environment, project_pattern) VALUES
        ('acme', 'prod', 'web'), ('acme', 'prod', 'api'), ('acme', 'prod', 'old');
    INSERT INTO environment_project_overlays
        (org, environment, project, approvers, allowed_refs, wait_timer_s, require_reason,
         updated_at, updated_by) VALUES
        ('acme', 'prod', 'web', '{bob}', '{}', 0, false, 5000, 'bob'),
        ('acme', 'prod', 'api', '{amy}', '{refs/heads/main}', 0, false, 5000, 'bob'),
        ('acme', 'staging', 'api', '{}', '{}', 3600, false, 5000, 'bob'),
        ('acme', 'staging', 'web', '{}', '{}', 0, true, 5000, 'bob'),
        ('acme', 'prod', 'lab', '{bob}', '{}', 0, false, 5000, 'bob'),
        ('globex', 'prod', 'web', '{bob}', '{}', 0, false, 5000, 'bob');
    INSERT INTO environment_project_privilege_grants
        (org, environment, project, privileged_images, permit_k8s_overlay, updated_at, updated_by)
        VALUES
        ('acme', 'prod', 'web', '[{"image_digest":"sha256:aa","privileged":true}]', false,
         5000, 'amy'),
        ('acme', 'staging', 'api', '[{"image_digest":"sha256:aa"}]', false, 5000, 'amy'),
        ('acme', 'prod', 'old', '[]', true, 5000, 'amy');
"#;

/// A live Policy whose first version made it what it is, and whose second
/// changed its message only.
fn policy(id: &str, project: Option<&str>, mode: &str, except: &str, what: &str) -> String {
    let project = project.map_or("NULL".into(), |p| format!("'{p}'"));
    let body = |message: &str| {
        let what = what.replace("MESSAGE", message);
        format!(
            r#"{{"name": "{id}", "checkpoint": "run.create", "mode": "{mode}",
                 "match": {{"projects": [], "except_projects": [{except}], "environments": [],
                            "trigger_kinds": []}}, {what}}}"#
        )
    };
    format!(
        "INSERT INTO policies
             (id, org, project, name, checkpoint, version, body, content_hash, created_at, updated_at)
             VALUES ('{id}', 'acme', {project}, '{id}', 'run.create', 2, '{two}', 'h', 2000, 9000);
         INSERT INTO policy_versions
             (policy_id, version, body, content_hash, author, reason, at) VALUES
             ('{id}', 1, '{one}', 'g', 'amy', 'new', 2000),
             ('{id}', 2, '{two}', 'h', 'bob', 'words', 9000);",
        one = body("first"),
        two = body("second"),
    )
}

const RULES: &str = r#""rules": [{"when": "true", "effect": "deny", "message": "MESSAGE"}]"#;

fn policies() -> String {
    let plugins = r#""setting": {"plugins_allowed": {"installations": ["argocd"]}}"#;
    let blocked = r#""setting": {"libraries_blocked": {"sources": ["github.com/x/*"]}}"#;
    [
        policy("signed", None, "enforce", r#""WEB", "old", "OLD""#, RULES),
        policy("chosen", None, "enforce", "", RULES)
            .replace(r#""projects": []"#, r#""projects": ["WEB", "l*"]"#),
        policy("watched", None, "audit", r#""web""#, RULES),
        policy("plugins", None, "enforce", r#""a*""#, plugins),
        policy("narrow", Some("api"), "enforce", "", blocked),
        policy("noted", Some("api"), "audit", "", blocked),
    ]
    .concat()
}

fn org_at(environment: Option<&str>) -> SecretScope {
    let org = "acme".to_string();
    match environment {
        None => SecretScope::Org { org },
        Some(e) => SecretScope::OrgEnvironment {
            org,
            environment: e.into(),
        },
    }
}

fn repo_at(project: &str, environment: Option<&str>) -> SecretScope {
    let (org, project) = ("acme".to_string(), project.to_string());
    match environment {
        None => SecretScope::Repo { org, repo: project },
        Some(e) => SecretScope::EnvironmentProject {
            org,
            project,
            environment: e.into(),
        },
    }
}

/// A secret's value, which no answer may hold.
const VALUE: &str = "value-nobody-reads";

async fn secrets() -> Arc<FakeSecrets> {
    let store = Arc::new(FakeSecrets::new());
    for (scope, key) in [
        (org_at(None), "NPM"),
        (org_at(Some("prod")), "DB"),
        (repo_at("web", None), "NPM"),
        (repo_at("web", None), "ONLY_WEB"),
        (repo_at("web", Some("prod")), "DB"),
        (repo_at("api", Some("prod")), "NPM"),
        (repo_at("lab", Some("prod")), "DB"),
        (repo_at("lab", Some("gone")), "NPM"),
        (repo_at("old", None), "=NPM"),
    ] {
        let secret = Secret {
            key: key.into(),
            value: VALUE.into(),
        };
        store.put(&scope, secret).await.unwrap();
    }
    store
}

fn identity(seed: u8, name: &str, scope: SecretScope, before_approval: bool) -> CloudIdentity {
    let (form, audience) = (CloudIdentityForm::Token, Some("sts.example".into()));
    CloudIdentity {
        id: CloudIdentityId::from_random_bytes([seed; 24]),
        scope,
        name: CloudIdentityName::parse(name).unwrap(),
        service: CloudIdentityService::new(form, audience, None, None).unwrap(),
        usable_before_approval: before_approval,
        only_library: None,
        created_at: 3000,
        updated_at: 3000,
        created_by: "amy".into(),
    }
}

struct World {
    h: Harness,
    pg: Arc<PostgresDb>,
    tdb: TestDb,
    amy: Sess,
}

/// amy is acme's Admin. Bob is its Reader, and carl has a role in acme/web
/// alone.
async fn world(secrets: Arc<dyn SecretProvider>) -> Option<World> {
    world_on(|_| secrets).await
}

/// [`world`], with the secret store that `secrets` makes of its database.
async fn world_on(secrets: impl FnOnce(&TestDb) -> Arc<dyn SecretProvider>) -> Option<World> {
    let Some((tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    let secrets = secrets(&tdb);
    for (i, who) in ["amy", "bob", "carl"].iter().enumerate() {
        seed_principal(&pg, "default", &(i + 1).to_string(), who).await;
    }
    let store = pg.clone();
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        st.with_secrets(secrets)
            .with_identities(store.clone())
            .with_security_events(store.clone())
            .with_forge_connections(store.clone())
            .with_org_environments(store.clone())
            .with_environment_governance(store.clone())
            .with_cloud_identities(store.clone())
            .with_member_groups(store.clone())
            .with_repository_settings(store)
    });
    let acme = Scope::Org("acme".into());
    h.grant("amy", acme.clone(), Role::Admin).await;
    h.grant("bob", acme, Role::Viewer).await;
    let web = Scope::Project {
        org: "acme".into(),
        name: "Web".into(),
    };
    h.grant("carl", web, Role::Admin).await;
    let amy = h.browser_session(scoped("amy")).await;
    Some(World { h, pg, tdb, amy })
}

impl World {
    async fn run(&self, sql: &str) {
        sqlx::raw_sql(sql).execute(&self.tdb.pool).await.unwrap();
    }

    async fn define(&self, identities: impl IntoIterator<Item = CloudIdentity>) {
        for i in identities {
            assert!(self.pg.insert_cloud_identity(&i).await.unwrap());
        }
    }

    async fn amy(&self, query: &str) -> Value {
        let uri = format!("{URI}{query}");
        let (st, b) = self.h.cookie("GET", &uri, None, &self.amy).await;
        assert_eq!(st, StatusCode::OK, "{query}: {b}");
        b
    }

    /// amy's CSV.
    async fn csv(&self, query: &str) -> (StatusCode, String) {
        let uri = format!("{URI}?format=csv{query}");
        let request = cookie_req("GET", &uri, None, &self.amy);
        let resp = self.h.app.clone().oneshot(request).await.unwrap();
        let status = resp.status();
        if status == StatusCode::OK {
            assert_eq!(resp.headers()[header::CACHE_CONTROL], "no-store");
        }
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, String::from_utf8(bytes.to_vec()).unwrap())
    }
}

/// `verdict repository kind name@environment` of each row, in order.
fn lines(answer: &Value) -> Vec<String> {
    let rows = answer["rows"].as_array().unwrap();
    rows.iter()
        .map(|r| {
            let text = |k: &str| r[k].as_str().unwrap_or_default();
            format!(
                "{} {} {} {}@{}",
                text("verdict"),
                text("repository"),
                text("kind"),
                text("name"),
                text("environment")
            )
        })
        .collect()
}

fn row<'a>(answer: &'a Value, line: &str) -> &'a Value {
    let at = lines(answer).iter().position(|l| l == line);
    &answer["rows"][at.unwrap_or_else(|| panic!("no {line}: {:#?}", lines(answer)))]
}

fn identities() -> [CloudIdentity; 6] {
    [
        identity(1, "deploy", org_at(Some("prod")), false),
        identity(2, "deploy", repo_at("web", Some("prod")), true),
        identity(3, "plan", org_at(Some("prod")), true),
        identity(4, "plan", repo_at("api", Some("prod")), false),
        identity(5, "deploy", repo_at("api", Some("prod")), false),
        identity(6, "cache", repo_at("api", None), false),
    ]
}

/// Every kind of difference, in the right direction.
/// Kills: an exception from a deny Policy that is called stricter, or one from
/// the list that opens plugins called weaker; a Policy whose `projects` names
/// other repositories that goes unsaid; a name written twice that is two rows; an overlay that repeats the
/// rules, a wait without approvers or an audit Policy told as a difference; a
/// grant that gives nothing told as one; a value in front of the org's default
/// that is missed; a setting for an Environment the repository may not use told
/// as if it held; a name matched by its case; what a repository that is not
/// enabled set, mixed with the others; and another org's repository.
#[tokio::test]
async fn each_kind_of_difference_has_its_direction() {
    let Some(w) = world(secrets().await).await else {
        return;
    };
    w.run(ORGS).await;
    w.run(&policies()).await;
    w.define(identities()).await;

    let answer = w.amy("").await;
    let wanted = [
        "weaker api policy_exception chosen@",
        "weaker Web privilege_grant prod@prod",
        "weaker Web policy_exception signed@",
        "weaker Web cloud_identity deploy@prod",
        "different api cloud_identity deploy@prod",
        "different api secret NPM@prod",
        "different Web secret DB@prod",
        "different Web secret NPM@",
        "stricter api policy_exception plugins@",
        "stricter api policy narrow@",
        "stricter api cloud_identity plan@prod",
        "stricter Web environment_rules prod@prod",
        "stricter Web environment_rules staging@staging",
    ];
    assert_eq!(lines(&answer), wanted);
    let summary = &answer["summary"];
    assert_eq!(
        (&summary["repositories"], &summary["differing"]),
        (&json!(3), &json!(2))
    );
    // `lab` has settings of its own alone, and is not one to filter by.
    assert_eq!(answer["repositories"], json!(["Web", "api"]));
    assert_eq!(
        (
            &summary["weaker"],
            &summary["different"],
            &summary["stricter"]
        ),
        (&json!(4), &json!(4), &json!(5))
    );

    let own: BTreeSet<String> = lines(&w.amy("?verdict=own").await).into_iter().collect();
    let wanted = [
        "own Web policy_exception watched@",
        "own Web secret ONLY_WEB@",
        "own api cloud_identity cache@",
        "own api environment_rules prod@prod",
        "own api environment_rules staging@staging",
        "own api policy noted@",
        "own lab environment_rules prod@prod",
        "own lab secret DB@prod",
        "own lab secret NPM@gone",
    ];
    assert_eq!(own, wanted.map(String::from).into());

    assert_eq!(
        answer["left"],
        json!([{"repository": "old", "settings": 3}])
    );
    let left = lines(&w.amy("?state=left").await);
    let wanted = [
        "weaker old privilege_grant prod@prod",
        "weaker old policy_exception signed@",
        "own old secret =NPM@",
    ];
    assert_eq!(left, wanted);

    let of_web = lines(&w.amy("?repository=WEB&kind=secret").await);
    assert_eq!(of_web.len(), 2, "{of_web:?}");
    assert!(!answer.to_string().contains("globex"));
    w.tdb.cleanup().await;
}

/// Kills: the names of secrets and cloud identities shown to a Reader, on the
/// page, in its counts or in the CSV, or left out without a word; somebody with
/// a role in one repository who reads what all of them set; a secret's value
/// anywhere; and an export that leaves no record.
#[tokio::test]
async fn names_are_for_an_admin_and_the_list_is_for_who_reads_the_org() {
    let Some(w) = world(secrets().await).await else {
        return;
    };
    w.run(ORGS).await;
    w.define(identities()).await;
    let bob = w.h.browser_session(scoped("bob")).await;
    let carl = w.h.browser_session(scoped("carl")).await;

    for query in ["", "?limit=0", "?format=csv"] {
        let uri = format!("{URI}{query}");
        let (st, b) = w.h.cookie("GET", &uri, None, &carl).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{query}: {b}");
    }
    let (st, page) = w.h.cookie("GET", URI, None, &bob).await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(
        (&page["secrets"], &page["cloud_identities"]),
        (&json!("admin_only"), &json!("admin_only"))
    );
    assert!(!lines(&page).is_empty());
    assert!(page["summary"]["by_kind"].get("secret").is_none(), "{page}");
    let uri = format!("{URI}?format=csv");
    let (st, csv) = w.h.cookie("GET", &uri, None, &bob).await;
    assert_eq!(st, StatusCode::OK);
    let csv = csv.as_str().unwrap();
    for left_out in ["secrets", "cloud identities"] {
        let row = format!("\"not_shown\",\"{left_out}\"");
        assert!(csv.contains(&row), "{csv}");
    }
    for hidden in ["ONLY_WEB", "deploy", "cache"] {
        assert!(!page.to_string().contains(hidden), "{hidden}: {page}");
        assert!(!csv.contains(hidden), "{hidden}: {csv}");
    }

    let (_, of_amy) = w.csv("").await;
    for text in [of_amy, w.amy("?include_own=true").await.to_string()] {
        assert!(text.contains("ONLY_WEB"), "{text}");
        assert!(!text.contains(VALUE), "{text}");
    }
    let read = w.h.events("repository_differences.read").await;
    let who: Vec<(&str, Option<&str>)> = read
        .iter()
        .map(|e| (e.subject.as_str(), e.org.as_deref()))
        .collect();
    assert_eq!(who, [("bob", Some("acme")), ("amy", Some("acme"))]);
    w.tdb.cleanup().await;
}

/// Kills: a CSV that a spreadsheet runs; one that leaves out the settings with
/// no effect or of repositories that are not enabled; an end row with another
/// count than the file has, or none; a filter that is ignored, so that a part
/// is taken for all; and a page that drops or repeats a row at its edge.
#[tokio::test]
async fn the_file_is_whole_and_pages_meet() {
    let Some(w) = world(secrets().await).await else {
        return;
    };
    w.run(ORGS).await;
    w.run(&policies()).await;

    let (st, csv) = w.csv("").await;
    assert_eq!(st, StatusCode::OK, "{csv}");
    assert!(csv.contains(r#""secret","'=NPM","old","no""#), "{csv}");
    let all = w.amy("?include_own=true").await["rows"]
        .as_array()
        .unwrap()
        .len();
    let left = w.amy("?state=left").await["rows"].as_array().unwrap().len();
    // With the heading and the end row.
    assert_eq!(csv.lines().count(), all + left + 2);
    let end = format!("\"end_of_differences\",\"{}\",", all + left);
    assert!(csv.lines().last().unwrap().starts_with(&end), "{csv}");

    let (_, of_lab) = w.csv("&repository=LAB").await;
    assert_eq!(of_lab.lines().count(), 3 + 2, "{of_lab}");
    let (st, b) = w.csv("&verdict=weaker").await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    let mut paged = Vec::new();
    let mut next = String::new();
    loop {
        let page = w.amy(&format!("?include_own=true&limit=4{next}")).await;
        paged.extend(lines(&page));
        match page["next_cursor"].as_str() {
            Some(cursor) => next = format!("&cursor={cursor}"),
            None => break,
        }
    }
    assert_eq!(paged, lines(&w.amy("?include_own=true").await));
    w.tdb.cleanup().await;
}

/// One successful `op` of `who` at `at`, recorded as the guard does.
fn event(at: i64, op: &str, who: &str, target: &str, detail: Value) -> String {
    format!(
        "INSERT INTO org_security_events (id, org, at, kind, subject, caller, op, target, detail)
             VALUES ('e{at}', 'acme', {at}, 'op.completed', '{who}', 'cookie', '{op}', '{target}',
                     '{detail}');"
    )
}

/// Who changed what last is told only where it is certain.
/// Kills: a refused write taken for the change; an event from before the scope
/// was kept whose target two secrets share, or another secret's that differs by
/// case; one of an Environment that was made again; an edit of an org Policy's rules
/// taken for the exception; an edit of a repository's own rules that names who
/// made the Policy; an identity's maker named for somebody else's
/// change; and a time without a person that gets one.
#[tokio::test]
async fn the_last_change_is_told_only_where_it_is_certain() {
    let Some(w) = world(secrets().await).await else {
        return;
    };
    w.run(ORGS).await;
    w.run(&policies()).await;
    w.run(&policy("quiet", Some("api"), "enforce", "", RULES))
        .await;
    w.define(identities()).await;
    let ok = || json!({ "status": 204 });
    let scoped = |scope: &str| json!({ "status": 204, "secret_scope": scope });
    let put = "secret.put";
    w.run(
        &[
            // Of an earlier prod: this one was made at 1000.
            event(900, put, "bob", "acme/web/prod/DB", ok()),
            event(7000, put, "amy", "acme/api/prod/NPM", ok()),
            event(7001, put, "bob", "acme/api/prod/npm", ok()),
            event(
                7002,
                put,
                "bob",
                "acme/api/prod/NPM",
                json!({ "status": 403 }),
            ),
            // The repository's, then the org's for an Environment named web.
            event(7100, put, "amy", "acme/web/NPM", scoped("repo:acme/web")),
            event(7101, put, "bob", "acme/web/NPM", scoped("orgenv:acme/web")),
            // From before the scope was kept: whose it is cannot be told,
            // since an Environment of the name was deleted.
            event(7200, put, "bob", "acme/web/ONLY_WEB", ok()),
            event(7201, "environment.delete", "amy", "acme/web", ok()),
        ]
        .concat(),
    )
    .await;
    w.run(
        "UPDATE cloud_identities SET updated_at = 8000 WHERE name = 'plan';
         UPDATE cloud_identities SET updated_at = 8000 WHERE name = 'deploy' AND usable_before_approval;",
    )
    .await;
    let plan = CloudIdentityId::from_random_bytes([4; 24]);
    let target = format!("acme/{plan}");
    w.run(&event(8001, "cloud_identity.update", "bob", &target, ok()))
        .await;

    let answer = w.amy("?include_own=true").await;
    let change = |line: &str| {
        let r = row(&answer, line);
        (r["changed_at"].as_i64(), r["changed_by"].as_str())
    };
    for (line, at, by) in [
        ("different Web secret DB@prod", None, None),
        ("different api secret NPM@prod", Some(7000), Some("amy")),
        ("different Web secret NPM@", Some(7100), Some("amy")),
        ("own Web secret ONLY_WEB@", None, None),
        (
            "weaker Web policy_exception signed@",
            Some(2000),
            Some("amy"),
        ),
        ("stricter api policy quiet@", Some(9000), Some("bob")),
        ("stricter api policy narrow@", Some(2000), Some("amy")),
        (
            "stricter Web environment_rules prod@prod",
            Some(5000),
            Some("bob"),
        ),
        (
            "different api cloud_identity deploy@prod",
            Some(3000),
            Some("amy"),
        ),
        (
            "stricter api cloud_identity plan@prod",
            Some(8000),
            Some("bob"),
        ),
        ("weaker Web cloud_identity deploy@prod", Some(8000), None),
    ] {
        assert_eq!(change(line), (at, by), "{line}");
    }
    w.tdb.cleanup().await;
}

/// A store whose names cannot be listed.
struct NoNames(FakeSecrets);

#[async_trait::async_trait]
impl SecretProvider for NoNames {
    async fn get(&self, scope: &SecretScope, key: &str) -> Result<Secret, SecretError> {
        self.0.get(scope, key).await
    }
    async fn put(&self, scope: &SecretScope, secret: Secret) -> Result<(), SecretError> {
        self.0.put(scope, secret).await
    }
    async fn put_if_absent(&self, scope: &SecretScope, s: Secret) -> Result<bool, SecretError> {
        self.0.put_if_absent(scope, s).await
    }
    async fn list_scoped(&self, scope: &SecretScope) -> Result<Vec<String>, SecretError> {
        self.0.list_scoped(scope).await
    }
    async fn delete(&self, scope: &SecretScope, key: &str) -> Result<(), SecretError> {
        self.0.delete(scope, key).await
    }
}

/// Kills: secrets that could not be read shown as none, and a file without them
/// that an auditor takes for all there is.
#[tokio::test]
async fn names_that_could_not_be_read_are_not_taken_for_none() {
    let Some(w) = world(Arc::new(NoNames(FakeSecrets::new()))).await else {
        return;
    };
    w.run(ORGS).await;
    let page = w.amy("").await;
    assert_eq!(page["secrets"], "failed");
    assert!(!lines(&page).is_empty());
    let (st, b) = w.csv("").await;
    assert_eq!(st, StatusCode::SERVICE_UNAVAILABLE, "{b}");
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

/// Kills: a query for each repository, or for each secret in the log or in its
/// store, which a small Postgres feels in an org with many.
#[tokio::test]
async fn fifty_repositories_ask_one_more_query_than_one() {
    let store = |tdb: &TestDb| -> Arc<dyn SecretProvider> {
        Arc::new(PostgresSecrets::with_master(tdb.pool.clone(), [7u8; 32]))
    };
    let Some(w) = world_on(store).await else {
        return;
    };
    let names = PostgresSecrets::with_master(w.tdb.pool.clone(), [7u8; 32]);
    names.migrate().await.unwrap();
    w.run(
        "INSERT INTO forge_connections (id, kind, base_url, credential_ref) VALUES
             ('gh', 'github', 'https://api.github.com', 'k');
         INSERT INTO org_environments
             (org, name, created_at, updated_at, updated_by, eligible_all_projects) VALUES
             ('acme', 'prod', 0, 0, 'amy', true);",
    )
    .await;
    // Only the names are read, so what stands for a value need not open.
    let secrets = |scope: &str, from: i32, to: i32| {
        format!(
            "INSERT INTO secrets (scope, key, ciphertext, value_nonce, wrapped_key, key_nonce)
                 SELECT {scope}, 'K' || k, '', '', '', ''
                   FROM generate_series({from}, {to}) n, generate_series(1, 11) k;"
        )
    };
    let add = |from: i32, to: i32| {
        format!(
            "INSERT INTO forge_repos (connection_id, owner, name, org, project)
                 SELECT 'gh', 'acme', 'r' || n, 'acme', 'r' || n FROM generate_series({from}, {to}) n;
             INSERT INTO environment_project_overlays
                 (org, environment, project, approvers, updated_at, updated_by)
                 SELECT 'acme', 'prod', 'r' || n, ARRAY['bob'], 1, 'amy'
                   FROM generate_series({from}, {to}) n;
             {}",
            secrets("'repo:acme/r' || n", from, to)
        )
    };
    w.run(&secrets("'org:acme'", 1, 1)).await;
    w.run(&add(1, 1)).await;
    let count = Arc::new(AtomicUsize::new(0));
    let subscriber = tracing_subscriber::registry().with(Statements(count.clone()));
    let _guard = tracing::subscriber::set_default(subscriber);

    assert_eq!(lines(&w.amy("?limit=1000").await).len(), 12);
    let one = count.swap(0, Ordering::SeqCst);
    assert!(one > 0, "the statements are counted");

    w.run(&add(2, 50)).await;
    count.store(0, Ordering::SeqCst);
    assert_eq!(lines(&w.amy("?limit=1000").await).len(), 600);
    let fifty = count.load(Ordering::SeqCst);
    // The log is asked for 500 at a time, and 550 of these rows need it.
    assert!(fifty <= one + 1, "{one} statements, then {fifty}");
    w.tdb.cleanup().await;
}

/// Kills: a misspelt org that answers a whole file with nothing in it, which an
/// auditor keeps as "nothing differs"; one typed in another case that reads
/// another org's rows, or none; an export recorded under an org there is not;
/// and a 404 that tells somebody with no role which orgs there are.
#[tokio::test]
async fn an_org_there_is_not_is_no_empty_list() {
    let Some(w) = world(secrets().await).await else {
        return;
    };
    w.run(ORGS).await;
    let root = w.h.browser_session(owner("root")).await;
    let ask = |org: &str, query: &str| {
        let uri = format!("/v1/orgs/{org}/repository-differences{query}");
        let (h, root) = (&w.h, &root);
        async move { h.cookie("GET", &uri, None, root).await }
    };
    for query in ["", "?limit=0", "?format=csv"] {
        let (st, b) = ask("acmee", query).await;
        assert_eq!(st, StatusCode::NOT_FOUND, "{query}: {b}");
        assert!(b.to_string().contains("no org `acmee`"), "{b}");
    }
    assert!(w.h.events("repository_differences.read").await.is_empty());

    let (st, page) = ask("ACME", "").await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert_eq!(lines(&page), lines(&ask("acme", "").await.1));
    assert!(!lines(&page).is_empty());
    let (st, _) = ask("Acme", "?format=csv").await;
    assert_eq!(st, StatusCode::OK);
    let read = w.h.events("repository_differences.read").await;
    assert_eq!(read[0].org.as_deref(), Some("acme"));

    let carl = w.h.browser_session(scoped("carl")).await;
    for org in ["acmee", "globex"] {
        let uri = format!("/v1/orgs/{org}/repository-differences");
        let (st, b) = w.h.cookie("GET", &uri, None, &carl).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{org}: {b}");
    }
    w.tdb.cleanup().await;
}

/// Kills: a repository's admin who is asked for a passkey for a value that only
/// an org admin sets, and refused after it; one of another repository who is
/// told that the org has the key; and a value that is theirs let through
/// without the passkey.
#[tokio::test]
async fn a_repository_admin_is_refused_the_orgs_secret_before_a_passkey() {
    let Some(w) = world(secrets().await).await else {
        return;
    };
    w.run(ORGS).await;
    let carl = w.h.browser_session(scoped("carl")).await;
    let ask = |method: &'static str, repo: &str, name: &str| {
        let query = format!("?org=acme&repo={repo}&environment=prod&name={name}");
        let body = json!({
            "org": "acme", "repo": repo, "environment": "prod", "name": name, "value": "v"
        });
        let (h, carl) = (&w.h, &carl);
        async move {
            let (uri, body) = match method {
                "POST" => ("/v1/secrets".to_string(), Some(body)),
                _ => (format!("/v1/secrets{query}"), None),
            };
            h.cookie(method, &uri, body, carl).await
        }
    };
    for method in ["POST", "DELETE"] {
        let (st, b) = ask(method, "WEB", "DB").await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{method}: {b}");
        assert!(b.to_string().contains("only an org admin"), "{method}: {b}");
        for (repo, name) in [("web", "MINE"), ("api", "DB")] {
            let (st, b) = ask(method, repo, name).await;
            assert!(is_step_up(st, &b), "{method} {repo} {name}: {b}");
        }
    }
    w.tdb.cleanup().await;
}
