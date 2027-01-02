//! What a copy of the e2e release holds, made from a database dump and a copy
//! of the bucket. `deploy/kind/restore.sh` (`just test e2e restore`) makes the
//! copy and calls these tests by name, in this order:
//!
//! 1. [`before_the_dump`] and [`after_the_dump`], against the e2e release;
//! 2. [`the_copy_holds_what_the_dump_held`], against the copy, which schedules
//!    nothing (`role: api`) and has login on;
//! 3. [`every_access_of_the_copy_ended`], after `scarab-server admin end-access`
//!    in that copy;
//! 4. [`the_copy_goes_on`], against the copy, which schedules (`converged`)
//!    and has no login.
//!
//! Each runs in a process of its own. What the next one needs is in
//! `SCARAB_RESTORE_DIR`, a directory of this user alone: `kept.json`, and the
//! credentials in `token` and `session`, which are ended after the dump, and in
//! `token-kept` and `session-kept`, which are not. `SCARAB_E2E_URL` is the
//! release under test, and `SCARAB_E2E_DATABASE_URL` its database.

mod support;

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use reqwest::{Method, StatusCode};
use scarab_db_postgres::PostgresDb;
use scarab_forge::{ForgeConnectionStore as _, ForgeKind};
use scarab_identity::{
    ApiTokenStore, IdentityStore, LoginKind, Placeholder, Principal, ProviderIdentity, RbacStore,
    Role, RoleChange, RoleChangeOutcome, RoleChanger, Scope, Session, SessionStore, SignInVia,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest as _, Sha256};
use support::api_tokens::{api_token, now_ms, random_hex, secret, HOUR_MS};
use support::fixture_forge::fixture_repo;
use support::forgejo::{env, json_ok};
use support::*;

const ENVIRONMENT: &str = "restore";
const LIMIT: Duration = Duration::from_secs(300);

/// `make` leaves one of each thing a Run stores. Its file is random, so no
/// other Run has the same bytes. `use` reads that file and the secret, and
/// prints digests, as a log masks a secret's value.
const FINISHES: &str = r#"
on:
  manual: {}
environment: restore
steps:
  - id: make
    image: busybox:1.36
    security:
      run_as_user: 65532
    command:
      - sh
      - -ec
      - |
        mkdir -p /scarab/artifacts
        head -c 65536 /dev/urandom | base64 > /workspace/out.txt
        head -c 512 /dev/urandom | base64 > /scarab/artifacts/report.txt
        echo "made $(sha256sum < /workspace/out.txt | cut -c1-64)"
    artifacts: ["*.txt"]
  - id: use
    image: busybox:1.36
    needs: [make]
    security:
      run_as_user: 65532
    secrets: [RESTORE_SECRET]
    command:
      - sh
      - -ec
      - |
        echo "file $(sha256sum < /workspace/out.txt | cut -c1-64)"
        echo "secret $(sha256sum < /scarab/secrets/RESTORE_SECRET | cut -c1-64)"
"#;

const WAITS: &str = r#"
on:
  manual: {}
steps:
  - id: approve
    gate: manual
  - id: after
    image: busybox:1.36
    needs: [approve]
    security:
      run_as_user: 65532
    command: ["sh", "-c", "true"]
"#;

/// A Step that still runs at the dump. Its second try ends at once.
const RUNS: &str = r#"
on:
  manual: {}
steps:
  - id: long
    image: busybox:1.36
    security:
      run_as_user: 65532
    command: ["sh", "-c", "[ \"$SCARAB_ATTEMPT\" != a1 ] || sleep 300"]
"#;

#[derive(Serialize, Deserialize)]
struct Kept {
    org: String,
    /// The person, and the id of their token.
    person: String,
    token: String,
    /// The Run that had finished.
    finished: String,
    /// What it left: a path of the API, and the SHA-256 of what it answers.
    left: BTreeMap<String, String>,
    /// The lines `use` prints.
    used: String,
    /// The Runs with a Step running: one Step with a `retry:`, one without.
    retries: String,
    no_retry: String,
    /// The Run at a Gate.
    gated: String,
    /// The Run started after the dump.
    later: Option<String>,
    /// Started in the copy while it schedules nothing: one that is to go on,
    /// and one cancelled there.
    waits: Option<String>,
    cancelled: Option<String>,
}

fn dir() -> PathBuf {
    PathBuf::from(env("SCARAB_RESTORE_DIR"))
}

fn write(name: &str, text: &str) {
    std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(dir().join(name))
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .unwrap_or_else(|e| panic!("write {name}: {e}"));
}

fn read(name: &str) -> String {
    std::fs::read_to_string(dir().join(name)).unwrap_or_else(|e| panic!("read {name}: {e}"))
}

impl Kept {
    fn load() -> Self {
        serde_json::from_str(&read("kept.json")).expect("kept.json")
    }

    fn store(&self) {
        write("kept.json", &serde_json::to_string_pretty(self).unwrap());
    }
}

fn sha(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// A client that sends `credential`.
fn as_holder_of(credential: &str) -> reqwest::Client {
    let mut value: reqwest::header::HeaderValue = format!("Bearer {credential}").parse().unwrap();
    value.set_sensitive(true);
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .default_headers(
            [(reqwest::header::AUTHORIZATION, value)]
                .into_iter()
                .collect(),
        )
        .build()
        .expect("reqwest client")
}

async fn get(http: &reqwest::Client, path: &str) -> (StatusCode, Vec<u8>) {
    let answer = http.get(format!("{}{path}", base_url())).send().await;
    let answer = answer.unwrap_or_else(|e| panic!("GET {path}: {e}"));
    let status = answer.status();
    (status, answer.bytes().await.expect(path).to_vec())
}

async fn call(http: &reqwest::Client, method: Method, path: &str, body: Option<Value>) -> Value {
    let what = format!("{method} {path}");
    let mut request = http.request(method, format!("{}{path}", base_url()));
    if let Some(body) = &body {
        request = request.json(body);
    }
    let answer = request.send().await.expect(&what);
    let status = answer.status();
    let text = answer.text().await.unwrap_or_default();
    assert!(status.is_success(), "{what} failed ({status}): {text}");
    serde_json::from_str(&text).unwrap_or(Value::Null)
}

async fn db() -> PostgresDb {
    PostgresDb::connect(&database_url())
        .await
        .expect("connect to the release's Postgres")
}

/// A repository with the Pipelines, a secret of its own in the Environment,
/// and the digest of that secret.
async fn repository(http: &reqwest::Client, prefix: &str) -> (String, String, String) {
    let retries = format!("{RUNS}    retry: {{ max: 1 }}\n");
    let files = [
        (".scarab/finishes.yaml", FINISHES),
        (".scarab/waits.yaml", WAITS),
        (".scarab/retries.yaml", &retries),
        (".scarab/no-retry.yaml", RUNS),
    ];
    let (org, repo) = fixture_repo(http, &base_url(), prefix, &files).await;
    let environment = format!("/v1/orgs/{org}/environments/{ENVIRONMENT}");
    let about = json!({ "description": "for `just test e2e restore`" });
    call(http, Method::PUT, &environment, Some(about)).await;
    let all = json!({ "all_projects": true });
    call(
        http,
        Method::PUT,
        &format!("{environment}/eligibility"),
        Some(all),
    )
    .await;
    let value = random_hex();
    let secret = json!({
        "org": org, "repo": repo, "environment": ENVIRONMENT,
        "name": "RESTORE_SECRET", "value": value,
    });
    call(http, Method::POST, "/v1/secrets", Some(secret)).await;
    (org, repo, sha(value.as_bytes()))
}

/// A webhook secret for each Forgejo connection that has none. The API makes
/// one with the connection; the cases of this crate write theirs straight into
/// the database. A server makes a missing one at its start, so the copy would
/// store it under the wrong master key, where the right one cannot read it.
async fn webhook_secrets(http: &reqwest::Client, db: &PostgresDb) {
    let stored = call(http, Method::GET, "/v1/secrets?org=_forge", None).await;
    let stored = stored["names"].as_array().expect("the names of `_forge`");
    for connection in db.list_connections().await.expect("the connections") {
        let name = format!("{}-webhook-secret", connection.id);
        if connection.kind == ForgeKind::Forgejo && !stored.iter().any(|n| *n == name) {
            let secret = json!({ "org": "_forge", "name": name, "value": random_hex() });
            call(http, Method::POST, "/v1/secrets", Some(secret)).await;
        }
    }
}

async fn dispatch(http: &reqwest::Client, org: &str, repo: &str, pipeline: &str) -> String {
    let path = format!("/v1/repos/{org}/{repo}/dispatch");
    let body = json!({ "ref": "main", "pipeline": pipeline });
    let run = call(http, Method::POST, &path, Some(body)).await;
    let run = run["id"].as_str().expect("a Run's id").to_string();
    // The clean-up of restore.sh cancels what is in this file, also when the
    // pass stops before `kept.json` is written.
    std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(dir().join("runs"))
        .and_then(|mut file| writeln!(file, "{run}"))
        .expect("note the Run");
    run
}

/// A person who signs in as `restore:{name}`: their id and handle.
async fn person(db: &PostgresDb, name: &str) -> (String, String) {
    let identity = ProviderIdentity {
        provider: "restore".into(),
        external_id: name.into(),
        handle: name.into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let handle = format!("restore:{name}");
    let person = db
        .sign_in(&identity, &handle, Placeholder::Never, now_ms())
        .await
        .expect("the person");
    (person.id, handle)
}

/// A session of that person, as `scarab login` gets one: its id.
async fn session(db: &PostgresDb, (id, handle): &(String, String), roles: Vec<Role>) -> String {
    let session = Session {
        id: random_hex() + &random_hex(),
        principal: Principal {
            subject: id.clone(),
            handle: handle.clone(),
            display_name: None,
            roles,
        },
        expires_at: now_ms() + HOUR_MS,
        csrf_hash: String::new(),
        created_at: now_ms(),
        login_kind: LoginKind::Api,
    };
    SessionStore::put(db, &session, SignInVia::default())
        .await
        .expect("store the session");
    session.id
}

/// A Run of one short Step.
async fn hello(http: &reqwest::Client) -> String {
    let step = json!({
        "id": "hello", "image": "busybox:1.36", "security": { "run_as_user": 65532 },
        "command": ["sh", "-c", "true"],
    });
    create_inline_run(http, &base_url(), json!([step])).await
}

async fn succeeds(http: &reqwest::Client, run: &str) {
    let ended = wait_for_terminal(http, &base_url(), run, LIMIT).await;
    assert_eq!(ended.status, "succeeded", "{ended:?}");
}

async fn change_role(db: &PostgresDb, person: &str, org: &str, to: Option<Role>) {
    let change = RoleChange {
        subject: person.into(),
        scope: Scope::Org(org.into()),
        to,
        by: RoleChanger {
            subject: "e2e-restore".into(),
            global: Some(Role::Owner),
            ceiling: None,
            caller: "e2e-restore".into(),
        },
        at: now_ms(),
    };
    let outcome = db.change_role(&change).await.expect("change the role");
    assert_eq!(outcome, RoleChangeOutcome::Changed);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of `just test e2e restore`"]
async fn before_the_dump() {
    let (http, base) = (client(), base_url());
    let (org, repo, secret_digest) = repository(&http, "restore").await;
    webhook_secrets(&http, &db().await).await;

    let finished = dispatch(&http, &org, &repo, "finishes").await;
    let gated = dispatch(&http, &org, &repo, "waits").await;
    succeeds(&http, &finished).await;
    wait_for_run(&http, &base, &gated, LIMIT, "the Gate", |r| {
        r.status == "suspended"
    })
    .await;

    let of = format!("/v1/runs/{finished}");
    let mut left = BTreeMap::new();
    for path in [
        format!("{of}/steps/make/logs/raw"),
        format!("{of}/steps/use/logs/raw"),
        format!("{of}/artifacts/report.txt"),
        format!("{of}/steps/make/workspace/file?path=out.txt"),
    ] {
        let (status, bytes) = get(&http, &path).await;
        assert!(
            status == StatusCode::OK && !bytes.is_empty(),
            "{path}: {status}, {} bytes",
            bytes.len()
        );
        left.insert(path, sha(&bytes));
    }
    let file = &left[&format!("{of}/steps/make/workspace/file?path=out.txt")];
    let used = format!("file {file}\nsecret {secret_digest}\n");
    let (_, log) = get(&http, &format!("{of}/steps/use/logs/raw")).await;
    let log = String::from_utf8_lossy(&log);
    assert!(log.contains(&used), "the log of `use`: {log}");

    // The person has a role, a token and a session, all three to be ended
    // after the dump, and a token and a session that stay.
    let db = db().await;
    let someone = self::person(&db, &format!("restore-{}", random_hex())).await;
    let person = someone.0.clone();
    change_role(&db, &person, &org, Some(Role::Admin)).await;
    let mut tokens = Vec::new();
    for kept in ["", "-kept"] {
        let (token, plain) = (api_token(&person, &org, Role::Admin, "restore"), secret());
        ApiTokenStore::put(&db, &token, &token.stored_hash(&plain))
            .await
            .expect("store the token");
        write(&format!("token{kept}"), &plain);
        let session = session(&db, &someone, vec![]).await;
        write(&format!("session{kept}"), &session);
        tokens.push(token.id);
    }

    // Last, so that they still run at the dump.
    let retries = dispatch(&http, &org, &repo, "retries").await;
    let no_retry = dispatch(&http, &org, &repo, "no-retry").await;
    for run in [&retries, &no_retry] {
        wait_for_run(&http, &base, run, LIMIT, "a running Step", |r| {
            r.step("long").status == "running"
        })
        .await;
        let started = Instant::now();
        while pods_of_run(run).is_empty() {
            assert!(started.elapsed() < LIMIT, "Run {run} got no Pod");
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
    Kept {
        org,
        person,
        token: tokens.swap_remove(0),
        finished,
        left,
        used,
        retries,
        no_retry,
        gated,
        later: None,
        waits: None,
        cancelled: None,
    }
    .store();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of `just test e2e restore`"]
async fn after_the_dump() {
    let (http, base) = (client(), base_url());
    let mut kept = Kept::load();
    for run in [&kept.retries, &kept.no_retry] {
        let now = run_status(&http, &base, run).await;
        assert_eq!(
            now.step("long").status,
            "running",
            "Run {run} has to run until after the dump"
        );
    }

    // Before the bucket is copied, so the copy has objects the dump does not
    // know.
    let (org, repo, _) = repository(&http, "restore-later").await;
    let later = dispatch(&http, &org, &repo, "finishes").await;
    succeeds(&http, &later).await;
    kept.later = Some(later);
    kept.store();

    let db = db().await;
    assert!(ApiTokenStore::revoke(&db, &kept.token, now_ms(), None)
        .await
        .expect("revoke the token"));
    let session = read("session");
    SessionStore::delete(&db, &session, now_ms())
        .await
        .expect("end the session");
    assert!(SessionStore::get(&db, &session).await.unwrap().is_none());
    change_role(&db, &kept.person, &kept.org, None).await;

    for run in [&kept.retries, &kept.no_retry, &kept.gated] {
        call(&http, Method::POST, &format!("/v1/runs/{run}/cancel"), None).await;
    }
}

/// The three Runs that had not ended are where the dump has them.
async fn nothing_moved(http: &reqwest::Client, kept: &Kept) {
    for run in [&kept.retries, &kept.no_retry] {
        let now = run_status(http, &base_url(), run).await;
        let step = now.step("long");
        assert_eq!(
            (step.status.as_str(), step.attempts),
            ("running", 1),
            "{now:?}"
        );
    }
    let gated = run_status(http, &base_url(), &kept.gated).await;
    assert_eq!(gated.status, "suspended", "{gated:?}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of `just test e2e restore`"]
async fn the_copy_holds_what_the_dump_held() {
    let mut kept = Kept::load();
    let (nobody, _) = get(&client(), "/v1/me").await;
    assert_eq!(
        nobody,
        StatusCode::UNAUTHORIZED,
        "the copy has to want a login"
    );

    // The token carries its role only while its holder has it, so each read of
    // a Run also shows that the role is back.
    let http = as_holder_of(&read("token"));
    for (path, want) in &kept.left {
        let (status, bytes) = get(&http, path).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert_eq!(&sha(&bytes), want, "{path} has other bytes than before");
    }
    let session = as_holder_of(&read("session"));
    assert_eq!(
        get(&session, "/v1/me").await.0,
        StatusCode::OK,
        "the session"
    );

    // What an owner starts and cancels here. `restore:nobody` is in the
    // copy's `scarab.oauth.owners`, and an inline Run needs no forge.
    let db = db().await;
    let owner = person(&db, "nobody").await;
    let owner = as_holder_of(&self::session(&db, &owner, vec![Role::Owner]).await);
    // As an owner: anybody else gets 403 for a Run that is not there too.
    let later = kept.later.as_ref().expect("the Run after the dump");
    let (status, _) = get(&owner, &format!("/v1/runs/{later}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "the Run after the dump");
    let (waits, cancelled) = (hello(&owner).await, hello(&owner).await);
    let cancel = format!("/v1/runs/{cancelled}/cancel");
    call(&owner, Method::POST, &cancel, None).await;

    // Twice as long as a scheduler's claim lasts.
    let started = Instant::now();
    while started.elapsed() < Duration::from_secs(60) {
        nothing_moved(&http, &kept).await;
        let now = run_status(&owner, &base_url(), &waits).await;
        assert!(!is_terminal(&now.status), "{now:?}");
        assert_eq!(now.step("hello").attempts, 0, "{now:?}");
        let now = run_status(&owner, &base_url(), &cancelled).await;
        assert_eq!(now.status, "cancelled", "{now:?}");
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
    (kept.waits, kept.cancelled) = (Some(waits), Some(cancelled));
    kept.store();

    // That the reads above rested on the role: without it the token reads
    // nothing.
    let (path, _) = kept.left.first_key_value().expect("something to read");
    change_role(&db, &kept.person, &kept.org, None).await;
    let (status, _) = get(&http, path).await;
    assert!(
        status.is_client_error(),
        "{path} without the role: {status}"
    );
    change_role(&db, &kept.person, &kept.org, Some(Role::Admin)).await;
    assert_eq!(get(&http, path).await.0, StatusCode::OK, "{path}");
}

/// The release has no login, so what still works there is read in its database.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of `just test e2e restore`"]
async fn every_access_of_the_copy_ended() {
    let kept = Kept::load();
    let (path, _) = kept.left.first_key_value().expect("something to read");
    for (credential, path) in [
        ("token", path.as_str()),
        ("token-kept", path),
        ("session", "/v1/me"),
        ("session-kept", "/v1/me"),
    ] {
        let (status, _) = get(&as_holder_of(&read(credential)), path).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{credential} in the copy");
    }

    let release = PostgresDb::connect(&env("SCARAB_RESTORE_SOURCE_DATABASE_URL"))
        .await
        .expect("connect to the release's database");
    let session = SessionStore::get(&release, &read("session-kept")).await;
    assert!(session.unwrap().is_some(), "the session in the release");
    let plain = read("token-kept");
    let (full, restricted) = (
        scarab_identity::api_token_hash(&plain),
        scarab_identity::restricted_api_token_hash(&plain),
    );
    let token = release.by_hash(&full, &restricted).await.unwrap();
    assert!(
        token.is_some_and(|t| t.is_live(now_ms())),
        "the token in the release"
    );
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "a part of `just test e2e restore`"]
async fn the_copy_goes_on() {
    let (http, base) = (client(), base_url());
    let kept = Kept::load();
    let started = Instant::now();

    let retried = wait_for_terminal(&http, &base, &kept.retries, LIMIT).await;
    println!(
        "with `retry:`: {} after {:?}",
        retried.status,
        started.elapsed()
    );
    assert_eq!(retried.status, "succeeded", "{retried:?}");
    assert_eq!(retried.step("long").attempts, 2, "{retried:?}");
    let failed = wait_for_terminal(&http, &base, &kept.no_retry, LIMIT).await;
    println!(
        "without `retry:`: {} after {:?}",
        failed.status,
        started.elapsed()
    );
    assert_eq!(failed.step("long").status, "failed", "{failed:?}");
    assert_eq!(failed.step("long").attempts, 1, "{failed:?}");

    let run = format!("/v1/runs/{}", kept.gated);
    let gate = json_ok(http.get(format!("{base}{run}")).send().await.unwrap(), &run).await;
    let wait = gate["steps"]
        .as_array()
        .and_then(|steps| steps.iter().find(|s| s["id"] == "approve"))
        .and_then(|gate| gate["attempt_list"].as_array()?.last()?["id"].as_str())
        .unwrap_or_else(|| panic!("the Gate has no open wait: {gate:#}"));
    let approve = format!("{run}/gates/approve/approve");
    call(
        &http,
        Method::POST,
        &approve,
        Some(json!({ "attempt": wait })),
    )
    .await;
    succeeds(&http, &kept.gated).await;

    // `use` again: it needs the secret, and the file `make` left before the
    // dump.
    let of = format!("/v1/runs/{}/steps/use", kept.finished);
    call(&http, Method::POST, &format!("{of}/rerun"), None).await;
    let again = wait_for_run(&http, &base, &kept.finished, LIMIT, "the Rerun", |r| {
        is_terminal(&r.status) && r.step("use").attempts == 2
    })
    .await;
    assert_eq!(again.status, "succeeded", "{again:?}");
    let (_, log) = get(&http, &format!("{of}/logs/raw?attempt=a2")).await;
    let log = String::from_utf8_lossy(&log);
    assert!(log.contains(&kept.used), "the Rerun's log: {log}");

    // What was started and cancelled before the copy scheduled anything.
    succeeds(&http, kept.waits.as_ref().expect("the waiting Run")).await;
    let cancelled = kept.cancelled.as_ref().expect("the cancelled Run");
    let cancelled = run_status(&http, &base, cancelled).await;
    assert_eq!(cancelled.status, "cancelled", "{cancelled:?}");
    assert_eq!(cancelled.step("hello").attempts, 0, "{cancelled:?}");

    let new = hello(&http).await;
    succeeds(&http, &new).await;
}
