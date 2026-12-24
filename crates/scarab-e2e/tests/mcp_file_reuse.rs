//! LIVE: the published MCP plugin starts a Run with another Run's file
//! (ADR 0096 §7, git-bug 184f790), on the release `deploy/kind/signed-in.sh`
//! has switched to login. The plugin's own tests answer its calls from a
//! stand-in, so only this sees core's PluginApi let the call through or refuse
//! it on what the installed manifest gives `trigger_run`.
//!
//! - `trigger_run` with `run:<id>` for the file input of the same Pipeline
//!   starts a Run whose file downloads with the source's bytes;
//! - the same call, by the same person with a token of the same operations,
//!   through an installation whose `trigger_run` lacks `run.read` is refused
//!   with 403 and starts nothing.
//!
//! The person and their two kinds of token go into the release's Postgres
//! through its stores: how an app gets a token by consent is the server's own
//! tests' matter.

mod support;

use std::io::Read as _;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    ApiTokenStore, IdentityStore, OAuthGrant, OAuthStore, Placeholder, PrincipalToken,
    PrincipalTokenKind, ProviderIdentity, RbacStore, Role, RoleChange, RoleChangeOutcome,
    RoleChanger, Scope, API_TOKEN_PREFIX, OAUTH_ACCESS_TOKEN_PREFIX,
};
use support::forgejo::{env, json_ok, run_ids};
use support::*;

const HOUR_MS: i64 = 60 * 60 * 1000;
/// What `trigger_run` may do in the published manifest: granted to both
/// tokens, so the two calls differ in the installation alone.
const OPERATIONS: [&str; 3] = ["repo.read", "repo.dispatch", "run.read"];

fn now_ms() -> i64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.expect("clock").as_millis() as i64
}

/// 32 hex characters no one can guess: the tokens work until they expire.
fn random_hex() -> String {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .expect("read /dev/urandom");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The person of this case, a member of `org`: the same one every run.
async fn member(db: &PostgresDb, org: &str) -> String {
    let identity = ProviderIdentity {
        provider: "forgejo".into(),
        external_id: "e2e-mcp-file-reuse".into(),
        handle: "e2e-mcp-file-reuse".into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let person = db
        .sign_in(
            &identity,
            "forgejo:e2e-mcp-file-reuse",
            Placeholder::Never,
            now_ms(),
        )
        .await
        .expect("the person")
        .id;
    let change = RoleChange {
        subject: person.clone(),
        scope: Scope::Org(org.into()),
        to: Some(Role::Member),
        by: RoleChanger {
            subject: "e2e".into(),
            global: Some(Role::Owner),
            ceiling: None,
            caller: "e2e".into(),
        },
        at: now_ms(),
    };
    let outcome = db.change_role(&change).await.expect("make them a member");
    assert_eq!(outcome, RoleChangeOutcome::Changed);
    person
}

/// An API token of `person`, as they would mint one for themselves.
fn token_of(person: &str, org: &str) -> PrincipalToken {
    let now = now_ms();
    PrincipalToken {
        id: format!("e2e-{}", random_hex()),
        name: "e2e: mcp_file_reuse".into(),
        owner_subject: person.into(),
        scope: Scope::Org(org.into()),
        role: Role::Member,
        expires_at: now + HOUR_MS,
        created_by: person.into(),
        created_at: now,
        last_used_at: None,
        use_count: 0,
        revoked_at: None,
        kind: PrincipalTokenKind::Issued,
        operations: None,
        audience: None,
        oauth_client: None,
    }
}

/// An installation's `mcp` endpoint and a token `person` granted an app for
/// it.
struct Endpoint {
    path: String,
    token: String,
}

impl Endpoint {
    async fn granted(db: &PostgresDb, person: &str, org: &str, installation: &str) -> Self {
        let path = format!("/v1/orgs/{org}/plugin-installations/{installation}/endpoints/mcp");
        // The URL the server knows itself by, not the one this test calls.
        let public_url = env("SCARAB_E2E_PUBLIC_URL");
        let resource = format!("{}{path}", public_url.trim_end_matches('/'));
        let client = "https://app.invalid/client.json".to_string();
        let operations: Vec<String> = OPERATIONS.map(String::from).to_vec();
        let token = PrincipalToken {
            kind: PrincipalTokenKind::Oauth,
            operations: Some(operations.clone()),
            audience: Some(resource.clone()),
            oauth_client: Some(client.clone()),
            ..token_of(person, org)
        };
        let grant = OAuthGrant {
            id: format!("e2e-{}", random_hex()),
            org: org.into(),
            installation_id: installation.into(),
            endpoint_path: Some("mcp".into()),
            resource,
            client_id: client,
            client_host: "app.invalid".into(),
            principal_subject: person.into(),
            operations,
            role: token.role,
            created_at: token.created_at,
            last_used_at: token.created_at,
            expires_at: token.expires_at,
            generation: 0,
            rotated_at: None,
            access_token_id: Some(token.id.clone()),
            retried: false,
            revoked_at: None,
            revoked_reason: None,
            loopback_redirect: Some(false),
        };
        assert!(db.put_oauth_grant(&grant).await.expect("store the grant"));
        let secret = format!("{OAUTH_ACCESS_TOKEN_PREFIX}{}", random_hex());
        db.put_oauth_access_token(&token, &token.stored_hash(&secret), &grant.id)
            .await
            .expect("store the access token");
        Self {
            path,
            token: secret,
        }
    }

    /// `tools/call trigger_run` for `notes` with `source`'s file; the tool's
    /// result.
    async fn trigger_run(&self, org: &str, repo: &str, source: &str) -> serde_json::Value {
        let answer = json_ok(
            client()
                .post(format!("{}{}", base_url(), self.path))
                .bearer_auth(&self.token)
                .json(&serde_json::json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": { "name": "trigger_run", "arguments": {
                        "org": org, "repo": repo, "pipeline": "notes", "ref": "main",
                        "params": { "notes": format!("run:{source}") },
                    }},
                }))
                .send()
                .await
                .expect("POST the plugin's endpoint"),
            "tools/call trigger_run",
        )
        .await;
        answer["result"].clone()
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs the release with login on; run `just test e2e signed-in`"]
async fn trigger_run_reuses_a_runs_file_only_where_the_manifest_gives_it_run_read() {
    let (org, repo) = (env("SCARAB_E2E_UI_ORG"), env("SCARAB_E2E_UI_REPO"));
    let base = env("SCARAB_E2E_URL");
    let db = PostgresDb::connect(&env("SCARAB_E2E_DATABASE_URL"))
        .await
        .expect("connect to the release's Postgres");

    let person = member(&db, &org).await;
    let token = token_of(&person, &org);
    let secret = format!("{API_TOKEN_PREFIX}{}", random_hex());
    ApiTokenStore::put(&db, &token, &token.stored_hash(&secret))
        .await
        .expect("store the API token");
    let bearer = format!("Bearer {secret}").parse().expect("a header value");
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .default_headers(
            [(reqwest::header::AUTHORIZATION, bearer)]
                .into_iter()
                .collect(),
        )
        .build()
        .expect("reqwest client");

    // The source Run, started by the person with a file of their own.
    let bytes = format!("notes {}", random_hex());
    let upload = json_ok(
        http.post(format!(
            "{base}/v1/repos/{org}/{repo}/uploads?filename=notes.md"
        ))
        .header("content-type", "application/octet-stream")
        .body(bytes.clone())
        .send()
        .await
        .expect("POST uploads"),
        "upload",
    )
    .await;
    let created = json_ok(
        http.post(format!("{base}/v1/repos/{org}/{repo}/dispatch"))
            .json(&serde_json::json!({
                "ref": "main", "pipeline": "notes",
                "params": { "notes": { "upload": upload["id"] } },
            }))
            .send()
            .await
            .expect("POST dispatch"),
        "dispatch the source Run",
    )
    .await;
    let source = created["id"].as_str().expect("run id").to_string();
    let before = run_ids(&http, &base, &org, &repo).await;
    assert!(before.contains(&source), "the source Run is listed");

    // Refused first: a Run it started would then be the only new one.
    let narrow = env("SCARAB_E2E_MCP_INSTALLATION_WITHOUT_RUN_READ");
    let refused = Endpoint::granted(&db, &person, &org, &narrow)
        .await
        .trigger_run(&org, &repo, &source)
        .await;
    assert_eq!(refused["isError"], true, "{refused:#}");
    let text = refused["content"][0]["text"].as_str().unwrap_or_default();
    assert!(text.contains("refused (403)"), "{refused:#}");
    assert_eq!(run_ids(&http, &base, &org, &repo).await, before);

    let full = env("SCARAB_E2E_MCP_INSTALLATION");
    let started = Endpoint::granted(&db, &person, &org, &full)
        .await
        .trigger_run(&org, &repo, &source)
        .await;
    assert_eq!(started["isError"], false, "{started:#}");
    let after = run_ids(&http, &base, &org, &repo).await;
    let new: Vec<&String> = after.difference(&before).collect();
    let [run] = new.as_slice() else {
        panic!("trigger_run starts one Run, not {new:?}: {started:#}");
    };
    let file = http
        .get(format!("{base}/v1/runs/{run}/params/notes/file"))
        .send()
        .await
        .expect("GET the new Run's file");
    assert_eq!(file.status().as_u16(), 200, "GET the new Run's file");
    assert_eq!(file.text().await.expect("the file"), bytes);

    // Both Runs end, so no Step Pod outlives the pass.
    for id in [source.as_str(), run.as_str()] {
        let rs = wait_for_terminal(&http, &base, id, Duration::from_secs(180)).await;
        assert_eq!(rs.status, "succeeded", "run {id}");
    }
}
