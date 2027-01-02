//! The data `just test api` (deploy/kind/api-test.sh) tests the API on: a Run
//! with one of everything a Run leaves, one that waits at a Gate, an
//! Environment, a secret, a Policy and a group, and the people who call it,
//! each with a token. Without it a request made from `openapi.json` stops at
//! 404 and tests little.
//!
//! It is a test only because the harness and the stores it needs are here. It
//! runs while the release schedules Runs and has no login.
//!
//! It writes to `SCARAB_API_SEED_DIR`: `seed.json`, which names all of it, and
//! `tokens/<who>`. The tokens go into the release's Postgres through its
//! stores, as nobody signs in here. They outlive the longest run.

mod support;

use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::Path;
use std::time::Duration;

use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    ApiTokenStore, IdentityStore, Placeholder, PrincipalToken, ProviderIdentity, RbacStore, Role,
    RoleChange, RoleChangeOutcome, RoleChanger, Scope,
};
use serde_json::{json, Value};
use support::api_tokens::{api_token, now_ms, secret, HOUR_MS};
use support::forgejo::{env, json_ok};
use support::*;

/// The gate of the Pipeline `gate` (deploy/kind/forgejo.sh).
const GATE: &str = "approve";
const ENVIRONMENT: &str = "verify-ui";
/// In the name or the text of all that the other org has, and nowhere else: an
/// answer with it tells a caller something of an org they have no role in.
const OTHER_MARK: &str = "of-the-other-org";

/// A person whose role is `role` in `org`.
async fn person(db: &PostgresDb, who: &str, org: &str, role: Role) -> String {
    let identity = ProviderIdentity {
        provider: "api".into(),
        external_id: who.into(),
        handle: who.into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let id = db
        .sign_in(
            &identity,
            &format!("api:{who}"),
            Placeholder::Never,
            now_ms(),
        )
        .await
        .expect("the person")
        .id;
    let change = RoleChange {
        subject: id.clone(),
        scope: Scope::Org(org.into()),
        to: Some(role),
        by: RoleChanger {
            subject: "api-seed".into(),
            global: Some(Role::Owner),
            ceiling: None,
            caller: "api-seed".into(),
        },
        at: now_ms(),
    };
    let outcome = db.change_role(&change).await.expect("give the role");
    assert_eq!(outcome, RoleChangeOutcome::Changed);
    id
}

/// Stores `token` and writes what its holder sends to `dir/<name>`.
async fn hand_out(db: &PostgresDb, dir: &Path, name: &str, token: &PrincipalToken) {
    let secret = secret();
    ApiTokenStore::put(db, token, &token.stored_hash(&secret))
        .await
        .expect("store the token");
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(name))
        .and_then(|mut file| file.write_all(secret.as_bytes()))
        .expect("write the token");
}

struct Api {
    http: reqwest::Client,
    base: String,
}

impl Api {
    async fn send(&self, method: reqwest::Method, path: &str, body: Option<Value>) -> Value {
        let mut request = self
            .http
            .request(method.clone(), format!("{}{path}", self.base));
        if let Some(body) = &body {
            request = request.json(body);
        }
        let what = format!("{method} {path}");
        let response = request.send().await.expect(&what);
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Value::Null;
        }
        json_ok(response, &what).await
    }

    async fn get(&self, path: &str) -> Value {
        self.send(reqwest::Method::GET, path, None).await
    }

    async fn post(&self, path: &str, body: Value) -> Value {
        self.send(reqwest::Method::POST, path, Some(body)).await
    }

    async fn put(&self, path: &str, body: Value) -> Value {
        self.send(reqwest::Method::PUT, path, Some(body)).await
    }

    /// The open wait of `run`'s gate, which an answer to it has to name.
    async fn open_wait(&self, run: &str, limit: Duration) -> String {
        wait_for_run(&self.http, &self.base, run, limit, "the gate", |r| {
            r.status == "suspended"
        })
        .await;
        let waiting = self.get(&format!("/v1/runs/{run}")).await;
        waiting["steps"]
            .as_array()
            .and_then(|steps| steps.iter().find(|s| s["id"] == GATE))
            .and_then(|gate| gate["attempt_list"].as_array()?.last())
            .map(id_of)
            .expect("the gate's open wait")
    }
}

fn id_of(made: &Value) -> String {
    made["id"]
        .as_str()
        .unwrap_or_else(|| panic!("no id: {made:#}"))
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "fills the database of the api mode; run `just test api`"]
async fn seed_the_api_mode() {
    let (org, other_org) = (env("SCARAB_E2E_UI_ORG"), "api-b".to_string());
    let repo = env("SCARAB_E2E_UI_REPO");
    let dir = std::path::PathBuf::from(env("SCARAB_API_SEED_DIR"));
    let api = Api {
        http: client(),
        base: env("SCARAB_E2E_URL"),
    };

    // libs.sh made the connection, and installed a library through it.
    let connection = api.get("/v1/connections").await;
    let connection = connection
        .as_array()
        .and_then(|all| all.iter().find(|c| c["org"] == org.as_str()))
        .map(id_of)
        .expect("the org's connection");
    api.post(
        &format!("/v1/connections/{connection}/repos"),
        json!({ "owner": org, "name": repo, "register_webhook": false }),
    )
    .await;
    let libraries = api.get(&format!("/v1/orgs/{org}/libraries")).await;
    let library = &libraries["installations"][0];
    let library_hash = library["content_hash"].as_str().expect("its hash");

    for (org, text) in [(&org, "for `just test api`"), (&other_org, OTHER_MARK)] {
        let environment = format!("/v1/orgs/{org}/environments/{ENVIRONMENT}");
        api.put(&environment, json!({ "description": text })).await;
        api.put(
            &format!("{environment}/eligibility"),
            json!({ "all_projects": true }),
        )
        .await;
    }
    let secret_name = "API_SEED";
    api.post(
        "/v1/secrets",
        json!({ "org": org, "name": secret_name, "value": "not-a-secret" }),
    )
    .await;
    api.post(
        "/v1/secrets",
        json!({ "org": other_org, "name": OTHER_MARK.replace('-', "_").to_uppercase(), "value": "not-a-secret" }),
    )
    .await;
    let policy = |name: &str| {
        json!({ "policy": {
            "name": name, "checkpoint": "step.admit", "mode": "audit",
            "rules": [{ "when": "step.image == 'nothing'", "effect": "deny", "message": "no" }],
        }})
    };
    let other_policies = format!("/v1/orgs/{other_org}/policies");
    api.post(&other_policies, policy(OTHER_MARK)).await;
    let policies = format!("/v1/orgs/{org}/policies");
    let project_policies = format!("/v1/orgs/{org}/projects/{repo}/policies");
    // A project takes typed settings only, no rules.
    let typed = json!({ "policy": {
        "name": "api-seed", "checkpoint": "run.create", "mode": "audit",
        "setting": { "libraries_blocked": { "sources": ["example.com/*"] } },
    }});
    let project_policy = api.post(&project_policies, typed).await;
    let policy = api.post(&policies, policy("api-seed")).await;
    let of_project = format!("/v1/orgs/{org}/environments/{ENVIRONMENT}/projects/{repo}");
    api.put(
        &format!("{of_project}/overlay"),
        json!({ "require_reason": true }),
    )
    .await;
    api.put(
        &format!("{of_project}/privilege-grant"),
        json!({ "permit_k8s_overlay": true }),
    )
    .await;
    let cloud_identity = api
        .post(
            &format!("/v1/orgs/{org}/cloud-identities"),
            json!({ "name": "api-seed", "form": "token", "audience": "api-seed" }),
        )
        .await;
    let group = api
        .post(
            &format!("/v1/orgs/{org}/groups"),
            json!({ "name": "api-seed" }),
        )
        .await;

    let dispatch = format!("/v1/repos/{org}/{repo}/dispatch");
    let start = |pipeline: &'static str| {
        api.post(&dispatch, json!({ "ref": "main", "pipeline": pipeline }))
    };
    let run = id_of(&start("report").await);
    // One Gate to approve, and one to reject.
    let gate_run = id_of(&start("gate").await);
    let reject_run = id_of(&start("gate").await);
    let limit = Duration::from_secs(300);
    let ended = wait_for_terminal(&api.http, &api.base, &run, limit).await;
    assert_eq!(ended.status, "succeeded", "{ended:?}");
    let gate_attempt = api.open_wait(&gate_run, limit).await;
    let reject_attempt = api.open_wait(&reject_run, limit).await;

    let db = PostgresDb::connect(&env("SCARAB_E2E_DATABASE_URL"))
        .await
        .expect("connect to the release's Postgres");
    let tokens = dir.join("tokens");
    std::fs::create_dir(&tokens).expect("make the directory of the tokens");
    let reader = person(&db, "reader", &org, Role::Viewer).await;
    let admin = person(&db, "admin", &org, Role::Admin).await;
    let members = format!("/v1/orgs/{org}/groups/{}/members", id_of(&group));
    api.post(&members, json!({ "members": [reader] })).await;
    for (name, who, role) in [
        ("reader", &reader, Role::Viewer),
        ("admin", &admin, Role::Admin),
    ] {
        let token = PrincipalToken {
            expires_at: now_ms() + 3 * HOUR_MS,
            ..api_token(who, &org, role, "api-seed")
        };
        hand_out(&db, &tokens, name, &token).await;
    }
    // Both the Admin's: a token that should be dead and is not, reaches far.
    let dead = || api_token(&admin, &org, Role::Admin, "api-seed");
    let expired = PrincipalToken {
        created_at: now_ms() - 2 * HOUR_MS,
        expires_at: now_ms() - HOUR_MS,
        ..dead()
    };
    hand_out(&db, &tokens, "expired", &expired).await;
    let revoked = dead();
    hand_out(&db, &tokens, "revoked", &revoked).await;
    ApiTokenStore::revoke(&db, &revoked.id, now_ms(), None)
        .await
        .expect("revoke the token");

    let seed = json!({
        "org": org, "other_org": other_org, "other_mark": OTHER_MARK, "repo": repo, "environment": ENVIRONMENT,
        "connection": connection, "library": id_of(library), "library_hash": library_hash, "secret": secret_name,
        "policy": id_of(&policy), "group": id_of(&group), "person": reader,
        "pipeline": "report", "ref": "main",
        "run": run, "step": "make", "file": "out.txt", "artifact": "report.txt",
        "gate_run": gate_run, "gate": GATE, "gate_attempt": gate_attempt,
        "reject_run": reject_run, "reject_attempt": reject_attempt,
        "project_policy": id_of(&project_policy), "cloud_identity": id_of(&cloud_identity),
        "new_group": "api-seed-made",
    });
    std::fs::write(dir.join("seed.json"), format!("{seed:#}\n")).expect("write seed.json");
}
