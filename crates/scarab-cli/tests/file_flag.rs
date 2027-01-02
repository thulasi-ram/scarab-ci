//! `scarab run --param`/`--file` against a file input (ADR 0096 §8), as the
//! real `scarab` binary against the real server router in process: every
//! refusal the CLI can make on its own comes before any upload and any
//! dispatch. The one request allowed first is the interface read, from
//! which the CLI learns which inputs are files. A token that may only
//! dispatch still runs a pipeline with text parameters, as before file
//! inputs, and the server refuses a file input given as text.

use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use scarab_engine::stores::RunStore;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{
    ApiTokenStore, Binding, BindingOrigin, LoginKind, Principal, PrincipalToken,
    PrincipalTokenKind, Role, Scope, Session, SessionStore,
};
use scarab_server::state::UploadLimits;
use scarab_server::{router, AppState, LogService};
use scarab_storage::ObjectStore;
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeForge, InMemoryApiTokens, InMemoryDb, InMemoryObjectStore,
    InMemoryRbac, InMemorySessions, SeedRoles,
};

const T0: i64 = 1_000_000_000;
const DAY: i64 = 24 * 60 * 60 * 1000;
const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
/// A commit `main` does not point at: `--sha` names it.
const OTHER_SHA: &str = "abcdefabcdefabcdefabcdefabcdefabcdefabcd";
const TEXT: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: version, type: string }\nsteps: [{ id: read, image: busybox }]\n";
const RELEASE: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md, max_size: 4 }\n    - { name: version, type: string, required: false, default: \"1\" }\nsteps: [{ id: read, image: busybox }]\n";
const ROTATE: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: pw, secret: true }\n    - { name: creds, secret: true, format: json }\n    - { name: cert, type: file, secret: true }\n    - { name: region, type: string, required: false, default: eu }\nsteps: [{ id: rotate, image: busybox, secrets: [{ input: pw }, { input: creds }, { input: cert }] }]\n";

struct Server {
    base: String,
    db: Arc<InMemoryDb>,
    staging: Arc<InMemoryObjectStore>,
    forge: Arc<FakeForge>,
    tokens: Arc<InMemoryApiTokens>,
    token: String,
}

impl Server {
    /// An API token of wes's that may use only `operations`.
    async fn token_for(&self, operations: &[&str]) -> String {
        let plaintext = "scarab_pat_dispatchonly_0123456789abcdef0123456789abcdef".to_string();
        let record = PrincipalToken {
            id: "dispatchonly".into(),
            name: "ci-dispatch".into(),
            owner_subject: "wes".into(),
            scope: Scope::Org("acme".into()),
            role: Role::Member,
            expires_at: T0 + 30 * DAY,
            created_by: "wes".into(),
            created_at: T0,
            last_used_at: None,
            use_count: 0,
            revoked_at: None,
            kind: PrincipalTokenKind::Issued,
            operations: Some(operations.iter().map(|o| o.to_string()).collect()),
            audience: None,
            oauth_client: None,
        };
        self.tokens
            .put(&record, &record.stored_hash(&plaintext))
            .await
            .unwrap();
        plaintext
    }

    /// The bytes of every staged Upload.
    async fn staged(&self) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for o in self.staging.list_objects("").await.unwrap() {
            out.push(self.staging.get(&o.key).await.unwrap());
        }
        out
    }
}

/// The real router over the in-memory stores: `acme/web` bound, the forge
/// serving `.scarab/release.yaml`, uploads staged in memory, and wes a
/// Member of `acme` signed in for the CLI.
async fn serve() -> Server {
    let db = Arc::new(InMemoryDb::new());
    db.put_connection(&ForgeConnection {
        id: "gh".into(),
        kind: ForgeKind::GitHub,
        base_url: "https://api.github.com".into(),
        credential_ref: "gh-token".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: None,
        account_login: None,
    })
    .await
    .unwrap();
    db.bind_repo(
        "gh",
        &RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        },
        "acme",
        "web",
    )
    .await
    .unwrap();
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let sessions = Arc::new(InMemorySessions::new());
    let rbac = Arc::new(InMemoryRbac::new());
    let staging = Arc::new(InMemoryObjectStore::new());
    let tokens = Arc::new(InMemoryApiTokens::new());
    let forge = Arc::new(
        FakeForge::new()
            .with_file(".scarab/release.yaml", RELEASE)
            .with_file(".scarab/text.yaml", TEXT)
            .with_file(".scarab/rotate.yaml", ROTATE)
            .with_commit("refs/heads/main", SHA)
            .with_commit(OTHER_SHA, OTHER_SHA),
    );
    let st = AppState::new(db.clone(), Arc::new(FakeClock::new(T0)), logs)
        .with_auth(Arc::new(FakeAuthenticator::new()), sessions.clone())
        .with_rbac(rbac.clone())
        .with_forge_connections(db.clone())
        .with_api_tokens(tokens.clone())
        .with_forge(forge.clone())
        .with_sealer(Arc::new(scarab_secrets_postgres::KeySealer::new(
            scarab_secrets_postgres::MasterKeySet::new(vec![[7u8; 32]]).unwrap(),
        )))
        .with_artifact_store(staging.clone())
        .with_upload_limits(UploadLimits::default());
    rbac.grant(
        &Binding {
            subject: "wes".into(),
            scope: Scope::Org("acme".into()),
            role: Role::Member,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    let session = Session {
        id: "sess-wes-api".into(),
        principal: Principal {
            subject: "wes".into(),
            handle: String::new(),
            display_name: None,
            roles: vec![],
        },
        expires_at: T0 + DAY,
        csrf_hash: scarab_identity::csrf_hash("csrf-wes"),
        created_at: T0,
        login_kind: LoginKind::Api,
    };
    sessions
        .put(&session, scarab_identity::SignInVia::default())
        .await
        .unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(st);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        base: format!("http://{addr}"),
        db,
        staging,
        forge,
        tokens,
        token: session.id,
    }
}

/// A fresh directory for `test`, holding `five-bytes` (5 bytes), `a`
/// (1 byte), `abcd.md` (4 bytes) and the directory `sub`.
fn workdir(test: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "scarab-cli-file-flag-{test}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("five-bytes"), b"hello").unwrap();
    std::fs::write(dir.join("a"), b"a").unwrap();
    std::fs::write(dir.join("abcd.md"), b"abcd").unwrap();
    dir
}

/// `scarab run acme/web release --ref refs/heads/main <extra>` as wes, run
/// in `dir`.
async fn run(server: &Server, dir: &std::path::Path, extra: &[&str]) -> Output {
    run_as(server, &server.token, dir, "release", extra).await
}

/// `scarab run acme/web <pipeline> --ref refs/heads/main <extra>` with
/// `token`, run in `dir`.
async fn run_as(
    server: &Server,
    token: &str,
    dir: &std::path::Path,
    pipeline: &str,
    extra: &[&str],
) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args(["run", "acme/web", pipeline, "--ref", "refs/heads/main"])
        .args(extra)
        .args(["--server", &server.base, "--token", token])
        .env_remove("SCARAB_SERVER")
        .env_remove("SCARAB_TOKEN")
        .current_dir(dir)
        .stdin(Stdio::null());
    tokio::task::spawn_blocking(move || c.output().expect("run scarab"))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn file_flags_are_refused_before_any_upload_or_dispatch() {
    let server = serve().await;
    let dir = workdir("refused");
    let cases: [(&[&str], &str); 6] = [
        (
            &["--param", "notes=x"],
            "error: `notes` is a file input; give it with `--file notes=<path>` or \
             `--file notes=run:<run id>`\n",
        ),
        (
            &["--file", "nope=./a"],
            "error: the pipeline has no input `nope`\n",
        ),
        (
            &["--file", "version=./a"],
            "error: `version` is a `string` input; give it with `--param version=<value>`\n",
        ),
        (
            &["--file", "notes=./missing"],
            "error: `notes`: cannot read `./missing`: ",
        ),
        (
            &["--file", "notes=./five-bytes"],
            "error: `notes`: `./five-bytes` is 5 B, more than the 4 B this input takes\n",
        ),
        // A directory, a FIFO or a device is never read.
        (
            &["--file", "notes=./sub"],
            "error: `notes`: `./sub` is not a regular file\n",
        ),
    ];
    for (extra, want) in cases {
        let out = run(&server, &dir, extra).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{extra:?}: {stderr}");
        assert!(stderr.starts_with(want), "{extra:?}: {stderr}");
        assert!(
            out.stdout.is_empty(),
            "{extra:?}: stdout holds only a Run id"
        );
    }
    // Nothing was uploaded and no Run was created.
    assert_eq!(server.staging.len(), 0, "an Upload was staged");
    assert!(
        server.db.list_runs(100).await.unwrap().is_empty(),
        "a Run was created"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// The file is read once: the bytes staged are the bytes hashed, and the
/// line on stderr names them. With no Data Depot the dispatch then fails,
/// which this case does not look at.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_uploaded_as_read_and_its_digest_printed() {
    let server = serve().await;
    let dir = workdir("upload");
    let out = run(&server, &dir, &["--file", "notes=./abcd.md"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.starts_with(
            "uploaded notes: abcd.md, 4 B, sha256 \
             88d4266fd4e6338d13b845fcf289579d209c897823b9217da3e161936f031589\n"
        ),
        "{stderr}"
    );
    assert_eq!(server.staged().await, vec![b"abcd".to_vec()]);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--sha` reads the interface at that commit, not at `--ref`: with `main`
/// unreadable, the CLI still checks the file input at the named commit.
#[tokio::test(flavor = "multi_thread")]
async fn the_interface_is_read_at_the_named_commit() {
    let server = serve().await;
    server.forge.fail_latest_commit_for("refs/heads/main", true);
    let dir = workdir("sha");
    let out = run(&server, &dir, &["--sha", OTHER_SHA, "--param", "notes=x"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.starts_with("error: `notes` is a file input"),
        "{stderr}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A token that may only dispatch (`repo.dispatch`, no `repo.read`) cannot
/// read the interface. Without `--file` it dispatches as before, and the
/// server refuses a file input given as text before any Run row; `--file`
/// needs the read, and stops there.
#[tokio::test(flavor = "multi_thread")]
async fn a_dispatch_only_token_dispatches_text_parameters() {
    let server = serve().await;
    let token = server.token_for(&["repo.dispatch"]).await;
    let dir = workdir("dispatch-only");

    let out = run_as(&server, &token, &dir, "text", &["--param", "version=2"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert!(!out.stdout.is_empty(), "the Run id is printed");
    assert_eq!(server.db.list_runs(100).await.unwrap().len(), 1);

    let out = run_as(&server, &token, &dir, "release", &["--param", "notes=x"]).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("a file input takes"), "{stderr}");
    assert_eq!(
        server.db.list_runs(100).await.unwrap().len(),
        1,
        "no Run for the refusal"
    );

    let out = run_as(
        &server,
        &token,
        &dir,
        "release",
        &["--file", "notes=./abcd.md"],
    )
    .await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("`repo.read`"), "{stderr}");
    assert_eq!(server.staging.len(), 0, "nothing was staged");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A server busy with another file answers an upload 429 with
/// `Retry-After`: the CLI waits the one second it asks for and sends the
/// same bytes again. The server here is a stand-in, since the real one's
/// busy answer needs another upload held open.
#[tokio::test(flavor = "multi_thread")]
async fn a_busy_upload_is_tried_again_after_the_wait_the_server_asks_for() {
    use axum::http::{HeaderMap, StatusCode};
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let tries = Arc::new(AtomicUsize::new(0));
    let bodies = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
    let (t, b) = (tries.clone(), bodies.clone());
    let app = axum::Router::new()
        .route(
            "/v1/repos/acme/web/pipelines/release/interface",
            get(|| async {
                axum::Json(serde_json::json!({
                    "sha": SHA,
                    "manual": true,
                    "api": false,
                    "inputs": [{"name": "notes", "type": "file", "required": true, "path": "notes/release.md", "max_size": 4}]
                }))
            }),
        )
        .route(
            "/v1/repos/acme/web/uploads",
            post(move |body: axum::body::Bytes| {
                let (t, b) = (t.clone(), b.clone());
                async move {
                    b.lock().unwrap().push(body.to_vec());
                    let mut headers = HeaderMap::new();
                    if t.fetch_add(1, Ordering::SeqCst) == 0 {
                        headers.insert("retry-after", "1".parse().unwrap());
                        return (
                            StatusCode::TOO_MANY_REQUESTS,
                            headers,
                            "you have 1 files in progress on this server; wait for one to finish"
                                .to_string(),
                        );
                    }
                    let answer = serde_json::json!({
                        "id": "upl_1",
                        "filename": "abcd.md",
                        "size": 4,
                        "sha256": "88d4266fd4e6338d13b845fcf289579d209c897823b9217da3e161936f031589",
                    });
                    (StatusCode::CREATED, headers, answer.to_string())
                }
            }),
        )
        .route(
            "/v1/repos/acme/web/dispatch",
            post(|| async { (StatusCode::CREATED, axum::Json(serde_json::json!({"id": "run-1"}))) }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let dir = workdir("busy");
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args([
        "run",
        "acme/web",
        "release",
        "--file",
        "notes=./abcd.md",
        "--server",
        &base,
    ])
    .env_remove("SCARAB_SERVER")
    .env_remove("SCARAB_TOKEN")
    .current_dir(&dir)
    .stdin(Stdio::null());
    let out = tokio::task::spawn_blocking(move || c.output().expect("run scarab"))
        .await
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "run-1\n");
    assert!(
        stderr.contains("server busy with another file; retrying in 1s"),
        "{stderr}"
    );
    assert_eq!(tries.load(Ordering::SeqCst), 2);
    // The same bytes both times.
    assert_eq!(
        *bodies.lock().unwrap(),
        vec![b"abcd".to_vec(), b"abcd".to_vec()]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stand-in server whose interface names `max_size` for `notes`, and
/// whose upload route is `upload`; `/v1/elsewhere` counts what reaches it.
async fn stand_in(
    max_size: u64,
    upload: axum::routing::MethodRouter,
) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
    use axum::routing::{get, post};
    use std::sync::atomic::{AtomicUsize, Ordering};

    let elsewhere = Arc::new(AtomicUsize::new(0));
    let e = elsewhere.clone();
    let app = axum::Router::new()
        .route(
            "/v1/repos/acme/web/pipelines/release/interface",
            get(move || async move {
                axum::Json(serde_json::json!({
                    "sha": SHA,
                    "manual": true,
                    "api": false,
                    "inputs": [{"name": "notes", "type": "file", "required": true, "path": "notes/release.md", "max_size": max_size}]
                }))
            }),
        )
        .route("/v1/repos/acme/web/uploads", upload)
        .route(
            "/v1/elsewhere",
            post(move |_: axum::body::Bytes| {
                let e = e.clone();
                async move {
                    e.fetch_add(1, Ordering::SeqCst);
                    axum::http::StatusCode::CREATED
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, elsewhere)
}

/// `scarab run acme/web release --file <file>` against `base`, in `dir`.
async fn run_at(base: &str, dir: &std::path::Path, file: &str) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args([
        "run", "acme/web", "release", "--file", file, "--server", base,
    ])
    .env_remove("SCARAB_SERVER")
    .env_remove("SCARAB_TOKEN")
    .current_dir(dir)
    .stdin(Stdio::null());
    tokio::task::spawn_blocking(move || c.output().expect("run scarab"))
        .await
        .unwrap()
}

/// A server that names a `max_size` above the fixed 10 MiB ceiling does not
/// make the CLI read a larger file: it is refused before any upload (flow
/// audit 0.24.0 L5). The file is sparse, so the case writes no 10 MiB.
#[tokio::test(flavor = "multi_thread")]
async fn a_server_s_max_size_never_raises_the_ceiling() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let uploads = Arc::new(AtomicUsize::new(0));
    let u = uploads.clone();
    let upload = axum::routing::post(move |_: axum::body::Bytes| {
        let u = u.clone();
        async move {
            u.fetch_add(1, Ordering::SeqCst);
            axum::http::StatusCode::INTERNAL_SERVER_ERROR
        }
    });
    let (base, _) = stand_in(u64::MAX, upload).await;
    let dir = workdir("ceiling");
    let big = std::fs::File::create(dir.join("big")).unwrap();
    big.set_len(scarab_pipeline::FILE_PARAM_MAX_BYTES + 1)
        .unwrap();
    drop(big);

    let out = run_at(&base, &dir, "notes=./big").await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(2), "{stderr}");
    assert!(
        stderr.contains("more than the 10 MiB this input takes"),
        "{stderr}"
    );
    assert_eq!(uploads.load(Ordering::SeqCst), 0, "the file was sent");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An upload answered 307 is not sent again to where the answer points: the
/// CLI follows no redirect and fails on the status (flow audit 0.24.0 L6).
/// Kills: reqwest's default policy, which resends the file's bytes.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_is_never_resent_to_a_redirect() {
    let upload = axum::routing::post(|_: axum::body::Bytes| async {
        (
            axum::http::StatusCode::TEMPORARY_REDIRECT,
            [("location", "/v1/elsewhere")],
        )
    });
    let (base, elsewhere) = stand_in(4, upload).await;
    let dir = workdir("redirect");

    let out = run_at(&base, &dir, "notes=./abcd.md").await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{stderr}");
    assert_eq!(
        elsewhere.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the file's bytes followed the redirect"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// `--secret` reads a file or a variable and sends it whole, and every
/// refusal comes before a dispatch, without a word of a value.
/// Kills: a secret taken through `--param`; a value that is not JSON sent; a
/// value in a message; a line break of the file dropped.
#[tokio::test(flavor = "multi_thread")]
async fn a_secret_is_read_from_a_file_and_never_quoted() {
    let server = serve().await;
    let dir = workdir("secret");
    std::fs::write(dir.join("pw"), "hunter2\n").unwrap();
    std::fs::write(dir.join("bad.json"), "{\"password\": hunter2}").unwrap();
    std::fs::write(dir.join("creds.json"), "{\"password\": \"hunter2\"}").unwrap();
    let cases: [(&[&str], &str); 8] = [
        (
            &["--param", "pw=hunter2"],
            "error: `pw` is a secret input: give it with `--secret pw`",
        ),
        (
            &["--secret", "region=@pw"],
            "error: `region` is not a secret input\n",
        ),
        (
            &["--file", "cert=pw"],
            "error: `cert` is a secret input; give it with `--secret cert`",
        ),
        (
            &["--secret", "cert"],
            "error: `cert` is a secret file: give it with `--secret cert=@<path>`",
        ),
        (
            &["--secret", "pw"],
            "error: `pw`: there is no terminal to ask on",
        ),
        (
            &["--secret", "pw=@pw", "--secret", "creds=@bad.json"],
            "error: `creds`: the secret is not valid JSON (line 1, column 14)",
        ),
        (
            &["--secret", "pw=env:SCARAB_TEST_NOT_SET"],
            "error: `pw`: `SCARAB_TEST_NOT_SET` is not set\n",
        ),
        (
            &["--secret", "pw=hunter2"],
            "error: a secret is not given on the command line",
        ),
    ];
    for (extra, want) in cases {
        let out = run_as(&server, &server.token, &dir, "rotate", extra).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{extra:?}: {stderr}");
        assert!(stderr.contains(want), "{extra:?}: {stderr}");
        assert!(!stderr.contains("hunter2"), "{extra:?}: {stderr}");
    }
    assert!(server.db.list_runs(100).await.unwrap().is_empty());

    std::fs::write(dir.join("cert"), [0xff, 0]).unwrap();
    let given = ["pw=@pw", "creds=@creds.json", "cert=@cert"].map(|v| ["--secret", v]);
    let given = given.concat();
    let out = run_as(&server, &server.token, &dir, "rotate", &given).await;
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{stderr}");
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let kept = scarab_engine::ports::SecretInputStore::secret_inputs(
        server.db.as_ref(),
        &scarab_engine::RunId(id),
    )
    .await
    .unwrap();
    let shown: Vec<_> = kept.iter().map(|k| (&*k.name, &*k.shown)).collect();
    let want = [
        ("cert", "a file of 2 bytes"),
        ("creds", "23 characters"),
        ("pw", "8 characters"),
    ];
    assert_eq!(shown, want);
    let _ = std::fs::remove_dir_all(&dir);
}
