//! `scarab run --param`/`--file` against a file input (ADR 0096 §8), as the
//! real `scarab` binary against the real server router in process: every
//! refusal the CLI can make on its own comes before any upload and any
//! dispatch. The one request allowed first is the interface read, from
//! which the CLI learns which inputs are files.

use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use scarab_engine::stores::RunStore;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind, RepoRef};
use scarab_identity::{
    Binding, BindingOrigin, LoginKind, Principal, RbacStore, Role, Scope, Session, SessionStore,
};
use scarab_server::state::UploadLimits;
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeAuthenticator, FakeClock, FakeForge, InMemoryDb, InMemoryObjectStore, InMemoryRbac,
    InMemorySessions,
};

const T0: i64 = 1_000_000_000;
const DAY: i64 = 24 * 60 * 60 * 1000;
const SHA: &str = "1234567890abcdef1234567890abcdef12345678";
const RELEASE: &str = "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: notes, type: file, path: notes/release.md, max_size: 4 }\n    - { name: version, type: string, required: false, default: \"1\" }\nsteps: [{ id: read, image: busybox }]\n";

struct Server {
    base: String,
    db: Arc<InMemoryDb>,
    staging: Arc<InMemoryObjectStore>,
    token: String,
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
    let forge = FakeForge::new()
        .with_file(".scarab/release.yaml", RELEASE)
        .with_commit("refs/heads/main", SHA);
    let st = AppState::new(db.clone(), Arc::new(FakeClock::new(T0)), logs)
        .with_auth(Arc::new(FakeAuthenticator::new()), sessions.clone())
        .with_rbac(rbac.clone())
        .with_forge_connections(db.clone())
        .with_forge(Arc::new(forge))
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
    sessions.put(&session).await.unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = router(st);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Server {
        base: format!("http://{addr}"),
        db,
        staging,
        token: session.id,
    }
}

/// A fresh directory holding `five-bytes` (5 bytes) and `a` (1 byte).
fn workdir() -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("scarab-cli-file-flag-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("five-bytes"), b"hello").unwrap();
    std::fs::write(dir.join("a"), b"a").unwrap();
    dir
}

/// `scarab run acme/web release --ref refs/heads/main <extra>`, run in `dir`.
async fn run(server: &Server, dir: &std::path::Path, extra: &[&str]) -> Output {
    let mut c = Command::new(env!("CARGO_BIN_EXE_scarab"));
    c.args(["run", "acme/web", "release", "--ref", "refs/heads/main"])
        .args(extra)
        .args(["--server", &server.base, "--token", &server.token])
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
    let dir = workdir();
    let cases: [(&[&str], &str); 5] = [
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
    ];
    for (extra, want) in cases {
        let out = run(&server, &dir, extra).await;
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "{extra:?}: {stderr}");
        assert!(stderr.starts_with(want), "{extra:?}: {stderr}");
        assert!(out.stdout.is_empty(), "{extra:?}: stdout holds only a Run id");
    }
    // Nothing was uploaded and no Run was created.
    assert_eq!(server.staging.len(), 0, "an Upload was staged");
    assert!(
        server.db.list_runs(100).await.unwrap().is_empty(),
        "a Run was created"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
