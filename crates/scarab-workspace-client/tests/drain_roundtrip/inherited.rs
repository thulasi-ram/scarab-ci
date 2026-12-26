//! The drain's inherited-path rule (ADR 0096 §4), at the binary grain: the
//! REAL `scarab-wsfetch drain` given `--inherited-path`, against the real
//! Depot router. Whatever the Step left at a file input's path, the published
//! root holds there what the Step inherited from its upstream roots, or
//! nothing. The composition (graft after the prune, no graft with `outputs:`,
//! the exit codes) lives in the binary, so these tests drive the binary and
//! read back the record the Depot accepted.

use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage::content::{FlatEntry, FlatManifest};
use scarab_storage::{Cas as _, TreeHash};
use scarab_workspace_client::{DrainErrorKind, DrainRecord};

use crate::harness::{far_future, Harness, SECRET};

const PATH: &str = "notes/release.md";

/// Ingest a directory built by `build` through the Browse client (an upstream
/// Step's snapshot, as far as this drain is concerned) and return its root.
async fn seed(h: &Harness, build: impl FnOnce(&Path)) -> String {
    let dir = tempfile::tempdir().unwrap();
    build(dir.path());
    h.browse_client()
        .ingest(dir.path().to_str().unwrap())
        .await
        .expect("seed ingest")
        .root
        .0
}

fn write(root: &Path, rel: &str, body: &[u8]) {
    let path = root.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, body).unwrap();
}

/// One run of the real binary: `drain --workspace <ws> <args>`, with a fence
/// token for `run-1/build/<attempt>` that claims `claimed` (the input roots,
/// so `/flat` of each is admitted). `env` is set on top; the two root envs
/// are removed first so only what a test names is there.
async fn drain(
    h: &Harness,
    attempt: &str,
    claimed: &[&str],
    ws: &Path,
    args: &[&str],
    env: &[(&str, &str)],
) -> std::process::Output {
    let claims = workspace_token::step_claims(
        Fence {
            run: "run-1".into(),
            step: "build".into(),
            attempt: attempt.into(),
        },
        far_future(),
        claimed.iter().map(|r| r.to_string()).collect(),
    );
    let token_dir = tempfile::tempdir().unwrap();
    let token_file = token_dir.path().join("token");
    std::fs::write(&token_file, workspace_token::mint(SECRET, &claims)).unwrap();
    let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_scarab-wsfetch"));
    cmd.arg("drain")
        .arg("--workspace")
        .arg(ws)
        .args(args)
        .env_remove("SCARAB_SNAPSHOT_ROOTS")
        .env_remove("SCARAB_RUN_LEVEL_ROOTS")
        .env("SCARAB_WORKSPACE_URL", &h.base)
        .env("SCARAB_WORKSPACE_TOKEN_FILE", &token_file)
        .env("SCARAB_WORKSPACE_STEP_TIMEOUT_SECS", "300");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = tokio::task::spawn_blocking(move || cmd.output().expect("spawn scarab-wsfetch"))
        .await
        .expect("join");
    drop(token_dir);
    out
}

fn report(out: &std::process::Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// The record the Depot accepted for `attempt`.
async fn record(h: &Harness, attempt: &str) -> Option<DrainRecord> {
    h.browse_client()
        .drain_record("run-1", "build", attempt)
        .await
        .expect("get drain record")
}

/// The published root of `attempt`'s accepted record, flattened.
async fn published(h: &Harness, attempt: &str) -> FlatManifest {
    let rec = record(h, attempt).await.expect("a record was posted");
    let root = rec.pruned_root.unwrap_or(rec.root);
    h.browse_client()
        .flat(&TreeHash(root))
        .await
        .expect("flat of the published root")
}

async fn flat(h: &Harness, root: &str) -> FlatManifest {
    h.browse_client()
        .flat(&TreeHash(root.to_string()))
        .await
        .expect("flat")
}

fn entry<'m>(m: &'m FlatManifest, path: &str) -> Option<&'m FlatEntry> {
    m.entries.iter().find(|e| e.path == path)
}

/// The bytes a person uploaded, as the Run-level root holds them.
const UPLOAD: &[u8] = b"uploaded by a person";

/// The Run-level root: the uploaded file at [`PATH`], as s5 will write it.
async fn upload_root(h: &Harness) -> String {
    seed(h, |p| write(p, PATH, UPLOAD)).await
}

/// A drain of `ws` with `--inherited-path PATH` (after `extra` args), its
/// input roots `upstream` then the Run-level root `upload` last, marked in
/// `SCARAB_RUN_LEVEL_ROOTS` the way the executor marks it.
async fn drain_flagged(
    h: &Harness,
    attempt: &str,
    upstream: &[&str],
    upload: &str,
    ws: &Path,
    extra: &[&str],
) -> std::process::Output {
    let mut claimed = upstream.to_vec();
    claimed.push(upload);
    let roots = claimed.join(",");
    let mark = format!(r#"[{{"index": {}, "path": "{PATH}"}}]"#, upstream.len());
    let mut args = extra.to_vec();
    args.extend(["--inherited-path", PATH]);
    drain(
        h,
        attempt,
        &claimed,
        ws,
        &args,
        &[
            ("SCARAB_SNAPSHOT_ROOTS", roots.as_str()),
            ("SCARAB_RUN_LEVEL_ROOTS", mark.as_str()),
        ],
    )
    .await
}

/// Roots `[A, B, R]`, R the Run-level root, A and B both hold the path and the
/// Step edited it: B's entry is published, with B's mode and mtime, and the
/// Depot accepts the record. The upstream roots here are fed in through the
/// Browse client, so their blobs are cache-only: the drain must copy the
/// grafted blob into its own packs, or the Depot refuses the record as
/// "drain state lost". With `[A, R]`, A's entry is published.
///
/// Mutations killed: first root wins; the Step's edit published; the blob
/// grafted with the Step's mode or mtime; a grafted blob left non-durable.
#[tokio::test(flavor = "multi_thread")]
async fn the_last_upstream_roots_entry_is_published_at_a_file_input_path() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let root_a = seed(&h, |p| write(p, PATH, b"from A")).await;
    let root_b = seed(&h, |p| {
        write(p, PATH, b"from B");
        let file = p.join(PATH);
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000))
            .unwrap();
    })
    .await;
    let root_r = upload_root(&h).await;
    let ws = tempfile::tempdir().unwrap();
    write(ws.path(), PATH, b"edited by the step");
    write(ws.path(), "src/main.rs", b"fn main() {}");

    let out = drain_flagged(&h, "a1", &[&root_a, &root_b], &root_r, ws.path(), &[]).await;
    assert!(out.status.success(), "{}", report(&out));
    let got = published(&h, "a1").await;
    let upstream_b = flat(&h, &root_b).await;
    let want = entry(&upstream_b, PATH).expect("B holds the path");
    let have = entry(&got, PATH).expect("the inherited entry is published");
    assert_eq!(
        (&have.blob, have.mode, have.mtime_ms),
        (&want.blob, want.mode, want.mtime_ms),
        "the last root's blob, mode and mtime"
    );
    assert!(
        entry(&got, "src/main.rs").is_some(),
        "the rest is published"
    );

    let out = drain_flagged(&h, "a2", &[&root_a], &root_r, ws.path(), &[]).await;
    assert!(out.status.success(), "{}", report(&out));
    let upstream_a = flat(&h, &root_a).await;
    assert_eq!(
        entry(&published(&h, "a2").await, PATH).map(|e| &e.blob),
        entry(&upstream_a, PATH).map(|e| &e.blob),
        "with one upstream root, that root's entry"
    );
}

/// No upstream root has the path: the published root has nothing there,
/// though the Step's volume does. The raw root still holds the Step's file.
///
/// Mutation killed: publishing the volume's file when nothing was inherited.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_published_at_a_file_input_path_no_upstream_root_has() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let root_a = seed(&h, |p| write(p, "src/lib.rs", b"// lib")).await;
    let root_r = upload_root(&h).await;
    let ws = tempfile::tempdir().unwrap();
    write(ws.path(), PATH, UPLOAD);
    write(ws.path(), "src/main.rs", b"fn main() {}");

    let out = drain_flagged(&h, "a1", &[&root_a], &root_r, ws.path(), &[]).await;
    assert!(out.status.success(), "{}", report(&out));
    let rec = record(&h, "a1").await.expect("record");
    assert!(rec.pruned_root.is_some(), "the graft narrows the publish");
    let got = published(&h, "a1").await;
    assert!(entry(&got, PATH).is_none(), "nothing at the path");
    assert!(entry(&got, "src/main.rs").is_some(), "siblings stay");
    assert!(
        entry(&flat(&h, &rec.root).await, PATH).is_some(),
        "the raw root keeps the Step's file"
    );
}

/// A tracked file upstream that the Step deleted, parent directory and all, is
/// published from upstream, with the parent recreated at its upstream mode.
/// This is the case `exclude_one` would get wrong: it removes the path.
///
/// Mutations killed: removal when an entry was inherited; the parent recreated
/// without its upstream mode.
#[tokio::test(flavor = "multi_thread")]
async fn a_tracked_file_the_step_deleted_is_published_from_upstream() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let root_a = seed(&h, |p| {
        write(p, PATH, b"tracked");
        std::fs::set_permissions(p.join("notes"), std::fs::Permissions::from_mode(0o750)).unwrap();
    })
    .await;
    let root_r = upload_root(&h).await;
    let ws = tempfile::tempdir().unwrap();
    write(ws.path(), "src/main.rs", b"fn main() {}");

    let out = drain_flagged(&h, "a1", &[&root_a], &root_r, ws.path(), &[]).await;
    assert!(out.status.success(), "{}", report(&out));
    let got = published(&h, "a1").await;
    let upstream = flat(&h, &root_a).await;
    assert_eq!(
        entry(&got, PATH).map(|e| &e.blob),
        entry(&upstream, PATH).map(|e| &e.blob),
        "the tracked file is published"
    );
    let dir_mode = |m: &FlatManifest| m.dirs.iter().find(|d| d.path == "notes").map(|d| d.mode);
    assert_eq!(dir_mode(&got), dir_mode(&upstream), "the parent's mode");
}

/// A root `SCARAB_RUN_LEVEL_ROOTS` marks is the file input itself: its
/// content never counts as inherited, so the upload never enters the Step's
/// snapshot, even placed before an upstream root. Without its mark, the drain
/// refuses to run: a flagged path must have one.
///
/// Mutations killed: the drain reading every `SCARAB_SNAPSHOT_ROOTS` entry as
/// upstream, which publishes the uploaded file into a Step snapshot; a
/// flagged path accepted without its mark.
#[tokio::test(flavor = "multi_thread")]
async fn a_run_level_root_never_counts_as_inherited() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let upload_blob = scarab_storage::sha256_hex(UPLOAD);
    let root_a = seed(&h, |p| write(p, "src/lib.rs", b"// lib")).await;
    let root_t = seed(&h, |p| write(p, PATH, b"tracked")).await;
    let root_r = upload_root(&h).await;
    let ws = tempfile::tempdir().unwrap();
    write(ws.path(), PATH, UPLOAD);

    // [A, R], R marked: nothing inherited, nothing published at the path.
    let out = drain_flagged(&h, "a1", &[&root_a], &root_r, ws.path(), &[]).await;
    assert!(out.status.success(), "{}", report(&out));
    let got = published(&h, "a1").await;
    assert!(
        got.entries.iter().all(|e| e.blob.0 != upload_blob),
        "the upload is nowhere in the published root"
    );

    // [R, T], R marked at index 0, before the upstream root: T's file.
    let roots = format!("{root_r},{root_t}");
    let mark = format!(r#"[{{"index": 0, "path": "{PATH}"}}]"#);
    let flag = ["--inherited-path", PATH];
    let out = drain(
        &h,
        "a2",
        &[&root_r, &root_t],
        ws.path(),
        &flag,
        &[
            ("SCARAB_SNAPSHOT_ROOTS", roots.as_str()),
            ("SCARAB_RUN_LEVEL_ROOTS", mark.as_str()),
        ],
    )
    .await;
    assert!(out.status.success(), "{}", report(&out));
    assert_eq!(
        entry(&published(&h, "a2").await, PATH).map(|e| e.blob.0.clone()),
        Some(scarab_storage::sha256_hex(b"tracked")),
    );

    // [T, R] unmarked: refused, nothing published.
    let roots = format!("{root_t},{root_r}");
    let out = drain(
        &h,
        "a3",
        &[&root_t, &root_r],
        ws.path(),
        &flag,
        &[
            ("SCARAB_SNAPSHOT_ROOTS", roots.as_str()),
            ("SCARAB_RUN_LEVEL_ROOTS", "[]"),
        ],
    )
    .await;
    assert_eq!(out.status.code(), Some(10), "{}", report(&out));
    assert!(record(&h, "a3").await.is_none(), "nothing is published");
}

/// With `outputs:` nothing is grafted: s1 refuses an output overlapping a
/// file input path, so the pruned root cannot hold one, and the flag changes
/// nothing. Without `outputs:`, a Step that replaced a parent directory of the
/// path with a file, where an entry was inherited, is an output contract
/// failure: exit 11 and an error record.
///
/// Mutations killed: a graft under `outputs:` (adds a path outside them); a
/// silent no-op where the inherited file cannot be placed.
#[tokio::test(flavor = "multi_thread")]
async fn outputs_turn_the_graft_off_and_a_file_over_a_parent_exits_11() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let root_a = seed(&h, |p| write(p, PATH, b"tracked")).await;
    let root_r = upload_root(&h).await;
    let ws = tempfile::tempdir().unwrap();
    write(ws.path(), PATH, b"edited by the step");
    write(ws.path(), "src/main.rs", b"fn main() {}");

    let with = drain_flagged(
        &h,
        "a1",
        &[&root_a],
        &root_r,
        ws.path(),
        &["--outputs", "src"],
    )
    .await;
    assert!(with.status.success(), "{}", report(&with));
    let without = drain(&h, "a2", &[&root_a], ws.path(), &["--outputs", "src"], &[]).await;
    assert!(without.status.success(), "{}", report(&without));
    let pruned = |r: Option<DrainRecord>| r.expect("record").pruned_root;
    assert_eq!(
        pruned(record(&h, "a1").await),
        pruned(record(&h, "a2").await),
        "the flag changes nothing under outputs:"
    );

    let ws = tempfile::tempdir().unwrap();
    write(ws.path(), "notes", b"a file where the directory was");
    let out = drain_flagged(&h, "a3", &[&root_a], &root_r, ws.path(), &[]).await;
    assert_eq!(out.status.code(), Some(11), "{}", report(&out));
    let rec = record(&h, "a3").await.expect("the error record is posted");
    let err = rec.error.expect("an error record");
    assert!(matches!(err.kind, DrainErrorKind::OutputContract));
    assert!(err.detail.contains("`notes`"), "{}", err.detail);
    assert!(
        rec.pruned_root.is_none(),
        "an error record publishes nothing"
    );
}

/// Skew fails closed, and nothing is published: the flag with
/// `SCARAB_SNAPSHOT_ROOTS` unset (publishing nothing at the path could remove
/// a tracked file), with `SCARAB_RUN_LEVEL_ROOTS` unset, malformed, marking an
/// index past the root list, or not marking the flagged path (the upload
/// could count as inherited), an unsafe path, and an unknown flag (an image
/// older than the executor driving it) all exit 10 before any record.
///
/// Mutations killed: an unset roots env read as "inherited nothing"; a
/// malformed or out-of-range mark read as "no marks"; a flagged path without
/// its mark accepted; the unknown-flag arm accepting a flag.
#[tokio::test(flavor = "multi_thread")]
async fn the_drain_fails_closed_on_skew() {
    let Some(h) = Harness::start().await else {
        return;
    };
    let root_a = seed(&h, |p| write(p, PATH, b"tracked")).await;
    let root_r = upload_root(&h).await;
    let ws = tempfile::tempdir().unwrap();
    write(ws.path(), PATH, UPLOAD);
    let flag = ["--inherited-path", PATH];
    let roots = format!("{root_a},{root_r}");
    let good_mark = format!(r#"[{{"index": 1, "path": "{PATH}"}}]"#);
    let past_end = format!(r#"[{{"index": 2, "path": "{PATH}"}}]"#);
    let other_path = r#"[{"index": 1, "path": "notes/other.md"}]"#;

    // (attempt, arguments, environment, what stderr says)
    type Args<'a> = &'a [&'a str];
    type Env<'a> = Vec<(&'a str, &'a str)>;
    let cases: [(&str, Args, Env, &str); 7] = [
        (
            "a1",
            &flag,
            vec![("SCARAB_RUN_LEVEL_ROOTS", good_mark.as_str())],
            "SCARAB_SNAPSHOT_ROOTS",
        ),
        (
            "a2",
            &flag,
            vec![("SCARAB_SNAPSHOT_ROOTS", roots.as_str())],
            "SCARAB_RUN_LEVEL_ROOTS",
        ),
        (
            "a3",
            &flag,
            vec![
                ("SCARAB_SNAPSHOT_ROOTS", roots.as_str()),
                ("SCARAB_RUN_LEVEL_ROOTS", "1:notes/release.md"),
            ],
            "SCARAB_RUN_LEVEL_ROOTS",
        ),
        (
            "a4",
            &flag,
            vec![
                ("SCARAB_SNAPSHOT_ROOTS", roots.as_str()),
                ("SCARAB_RUN_LEVEL_ROOTS", past_end.as_str()),
            ],
            "index 2 is past",
        ),
        (
            "a5",
            &flag,
            vec![
                ("SCARAB_SNAPSHOT_ROOTS", roots.as_str()),
                ("SCARAB_RUN_LEVEL_ROOTS", other_path),
            ],
            "has no mark",
        ),
        (
            "a6",
            &["--inherited-path", "../escape"],
            vec![
                ("SCARAB_SNAPSHOT_ROOTS", roots.as_str()),
                ("SCARAB_RUN_LEVEL_ROOTS", good_mark.as_str()),
            ],
            "..",
        ),
        ("a7", &["--bogus", "x"], vec![], "probable image/CP skew"),
    ];
    for (attempt, args, env, says) in cases {
        let out = drain(&h, attempt, &[&root_a, &root_r], ws.path(), args, &env).await;
        assert_eq!(out.status.code(), Some(10), "{attempt}: {}", report(&out));
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(says),
            "{attempt}: stderr must name {says:?}: {}",
            report(&out)
        );
        assert!(
            record(&h, attempt).await.is_none(),
            "{attempt}: nothing is published"
        );
    }
}
