//! Stored content is shared within an Org only (git-bug 0543d7c): what a fence
//! may stand on and be told about, and the marks that say whose a warm file is.

use std::collections::BTreeSet;
use std::ffi::CString;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use axum::http::StatusCode;
use serde_json::json;

use scarab_executor_k8s::workspace_token::{self, Fence};
use scarab_storage::{BlobHash, TreeEntry, TreeHash, TreeTarget};
use scarab_storage_s3::pack::PackMemberKind;

use crate::depot::workspaced::drain::read_drain_record;
use crate::depot::workspaced::have::{durable_present_sql, DurableFor};
use crate::depot::workspaced::*;
use crate::depot::workspaced::{fence_key, hash_hex, warm_blob_path};

use crate::depot::workspaced::tests::drain::drain_record_body;
use crate::depot::workspaced::tests::{call_on, put_on, DepotHarness, TestPg};

const CACHE_ONLY: Option<&str> = Some("cache-only");
/// A fenced PUT without a label is durable.
const DURABLE: Option<&str> = None;

/// A tree and its address.
pub(super) struct Tree {
    pub(super) hash: String,
    pub(super) bytes: Vec<u8>,
}

impl Tree {
    pub(super) fn of(entries: Vec<TreeEntry>) -> Self {
        let (hash, bytes) = scarab_storage::canonical_tree(entries).expect("canonical tree");
        Self {
            hash: hash.0,
            bytes,
        }
    }

    /// One file per blob.
    pub(super) fn of_blobs(blobs: &[String]) -> Self {
        let file = |(i, hash): (usize, &String)| {
            TreeEntry::new(format!("f{i:02}"), TreeTarget::Blob(BlobHash(hash.clone())))
        };
        Self::of(blobs.iter().enumerate().map(file).collect())
    }

    /// One directory, `sub`.
    pub(super) fn over(sub: &Tree) -> Self {
        Self::of(vec![TreeEntry::new(
            "dir",
            TreeTarget::Tree(TreeHash(sub.hash.clone())),
        )])
    }
}

/// One Step's drain: it PUTs, asks `/have` and posts its record.
pub(super) struct Drain<'h> {
    h: &'h DepotHarness,
    pub(super) fence: Fence,
    token: String,
}

impl<'h> Drain<'h> {
    pub(super) fn of(h: &'h DepotHarness, run: &str, step: &str) -> Self {
        Self {
            h,
            fence: Fence {
                run: run.into(),
                step: step.into(),
                attempt: "a1".into(),
            },
            token: h.step_token(run, step, "a1"),
        }
    }

    /// PUT a blob. The status says whether the Depot told it the blob was here.
    pub(super) async fn blob(&self, bytes: &[u8], label: Option<&str>) -> StatusCode {
        let uri = format!("/v1/cas/blobs/{}", hash_hex(bytes));
        self.put(&uri, bytes, label).await
    }

    pub(super) async fn tree(&self, tree: &Tree, label: Option<&str>) -> StatusCode {
        let uri = format!("/v1/cas/trees/{}", tree.hash);
        self.put(&uri, &tree.bytes, label).await
    }

    async fn put(&self, uri: &str, bytes: &[u8], label: Option<&str>) -> StatusCode {
        let (status, body) = put_on(&self.h.state, &self.token, uri, bytes.to_vec(), label).await;
        assert!(status.is_success(), "PUT {uri}: {status} {body}");
        status
    }

    pub(super) async fn have(&self, blobs: &[&str], trees: &[&str]) -> String {
        have_as(self.h, &self.token, blobs, trees).await
    }

    /// Is the Step told that this blob is in the warm tier?
    async fn told_warm(&self, hash: &str) -> bool {
        let answer: serde_json::Value =
            serde_json::from_str(&self.have(&[hash], &[]).await).expect("have body");
        answer["missing_warm"] == json!([])
    }

    pub(super) async fn post(&self, root: &Tree) -> (StatusCode, String) {
        self.post_on(&self.h.state, root).await
    }

    /// [`Self::post`] to the replica `state` is.
    pub(super) async fn post_on(
        &self,
        state: &WorkspaceState,
        root: &Tree,
    ) -> (StatusCode, String) {
        let record = drain_record_body(&root.hash);
        call_on(state, &self.token, "POST", "/v1/drains", Some(record)).await
    }

    pub(super) async fn post_body(&self, record: serde_json::Value) -> (StatusCode, String) {
        call_on(
            &self.h.state,
            &self.token,
            "POST",
            "/v1/drains",
            Some(record),
        )
        .await
    }

    /// Publish `root`, all of which was PUT: its packs are committed after.
    pub(super) async fn publish(&self, root: &Tree) {
        let (status, body) = self.post(root).await;
        assert_eq!(status, StatusCode::OK, "publish: {body}");
    }
}

async fn have_as(h: &DepotHarness, token: &str, blobs: &[&str], trees: &[&str]) -> String {
    let asked = json!({ "blobs": blobs, "trees": trees });
    let (status, body) = h.call_as(token, "POST", "/v1/cas/have", Some(asked)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

/// The token of a Step of `run` that requires the harness's parent snapshot
/// and may restore the Cache rooted at `cache`.
pub(super) fn restore_token(h: &DepotHarness, run: &str, attempt: &str, cache: &Tree) -> String {
    let fence = Fence {
        run: run.into(),
        step: "restore".into(),
        attempt: attempt.into(),
    };
    let claims = workspace_token::step_claims(fence, i64::MAX / 2, vec![h.parent.root.0.clone()])
        .with_cache_roots(vec![cache.hash.clone()]);
    workspace_token::mint(b"export-secret", &claims)
}

// --- marks, read without the code under test ------------------------------

/// The harness, on a warm volume that keeps extended attributes. Without them
/// every blob is "missing", so a test for a foreign one would pass and prove
/// nothing: fail, never skip.
pub(super) async fn marked_harness() -> Option<DepotHarness> {
    let h = DepotHarness::start().await?;
    let probe = h.state.warm_dir.join("xattr-probe");
    std::fs::write(&probe, b"").expect("write the probe");
    let path = CString::new(probe.as_os_str().as_bytes()).expect("no NUL");
    let name = c"user.scarab.probe".as_ptr();
    // SAFETY: both strings are NUL-terminated, and an empty value is not read.
    #[cfg(not(target_os = "macos"))]
    let set = unsafe { libc::setxattr(path.as_ptr(), name, std::ptr::null(), 0, 0) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let set = unsafe { libc::setxattr(path.as_ptr(), name, std::ptr::null(), 0, 0, 0) };
    assert!(
        set == 0 && marks_on(&probe).len() == 1,
        "{} keeps no extended attributes (`user.*`), which this test needs: point TMPDIR at \
         ext4, xfs or APFS",
        h.state.warm_dir.display()
    );
    std::fs::remove_file(&probe).expect("remove the probe");
    Some(h)
}

/// The Org marks on a warm file.
fn marks_on(path: &Path) -> BTreeSet<String> {
    let at = CString::new(path.as_os_str().as_bytes()).expect("no NUL");
    let mut buf = vec![0u8; 64 * 1024];
    let to = buf.as_mut_ptr().cast::<libc::c_char>();
    // SAFETY: `at` is NUL-terminated, and at most `buf.len()` bytes are written.
    #[cfg(not(target_os = "macos"))]
    let len = unsafe { libc::listxattr(at.as_ptr(), to, buf.len()) };
    // SAFETY: as above.
    #[cfg(target_os = "macos")]
    let len = unsafe { libc::listxattr(at.as_ptr(), to, buf.len(), 0) };
    let Ok(len) = usize::try_from(len) else {
        let e = io::Error::last_os_error();
        panic!("list the attributes of {}: {e}", path.display());
    };
    buf[..len]
        .split(|b| *b == 0)
        .map(|name| String::from_utf8_lossy(name).into_owned())
        .filter(|name| name.starts_with("user.scarab."))
        .collect()
}

/// Leave the file and drop its marks, as an eviction and a read back from the
/// pack do. A new file, not a copy: macOS copies the attributes too.
pub(super) fn strip_marks(path: &Path) {
    let bytes = std::fs::read(path).expect("read the warm file");
    std::fs::remove_file(path).expect("remove the warm file");
    std::fs::write(path, bytes).expect("write it again");
    assert_eq!(marks_on(path), BTreeSet::new(), "no marks left");
}

// --- what a drain may stand on ---------------------------------------------

/// What happens to the owner's packs after its drain.
enum Then {
    Nothing,
    /// The Org is written on the owner's Run only now.
    OrgStamped,
    /// The packs are from before the scope existed.
    ScopeNull,
    /// The same, and the fence's record is gone, so it may drain again.
    ScopeNullRecordGone,
}

/// Whose committed packs satisfy a drain, asked both ways: `/have`, which
/// decides what the client uploads, and the record's gate. The browse token is
/// the control: the blob IS durable in every row, so "missing" is the scope's
/// answer. A refused drain succeeds once it sends the blob itself.
///
/// Mutations killed: any committed pack satisfies the gate, or `/have`
/// (git-bug 0543d7c); a NULL scope that matches; an asker without an Org that
/// matches the owner without one; dropping `run:` from the scopes of a Run
/// that has an Org; dropping the fence's own packs; a stored scope that is
/// spelled otherwise than migration 0154 spells it.
#[tokio::test]
async fn a_drain_stands_on_packs_of_its_own_org_only() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    for (run, org) in [
        ("acme-1", Some("acme")),
        ("acme-2", Some("acme")),
        ("globex-1", Some("globex")),
        ("none-1", None),
        ("none-2", None),
        ("late", None),
    ] {
        h.run_of(run, org).await;
    }

    // Owner, its packs' scope, what happens then, asker (`None`: the owner's
    // own fence), and whether the asker may stand on the blob.
    #[rustfmt::skip]
    let rows = [
        ("another Run of the Org", "acme-1", "org:acme", Then::Nothing, Some("acme-2"), true),
        ("another Org", "acme-1", "org:acme", Then::Nothing, Some("globex-1"), false),
        ("an asker without an Org", "acme-1", "org:acme", Then::Nothing, Some("none-1"), false),
        ("no Org, the same Run", "none-1", "run:none-1", Then::Nothing, Some("none-1"), true),
        ("no Org, another Run", "none-1", "run:none-1", Then::Nothing, Some("none-2"), false),
        ("stored before the Org was known", "late", "run:late", Then::OrgStamped, Some("late"), true),
        ("no scope, the same Org", "acme-1", "org:acme", Then::ScopeNull, Some("acme-2"), false),
        ("no scope, the own fence", "acme-1", "org:acme", Then::ScopeNullRecordGone, None, true),
    ];
    for (i, (case, owner, scope, then, asker, present)) in rows.into_iter().enumerate() {
        let bytes = format!("stored by the owner of row {i}").into_bytes();
        let blob = hash_hex(&bytes);
        let tree = Tree::of_blobs(std::slice::from_ref(&blob));
        let owner = Drain::of(&h, owner, &format!("own-{i}"));
        owner.blob(&bytes, DURABLE).await;
        owner.tree(&tree, DURABLE).await;
        owner.publish(&tree).await;

        let key = fence_key(&owner.fence);
        let scopes: Vec<Option<String>> = sqlx::query_scalar(
            "SELECT DISTINCT dedup_scope FROM depot_packs WHERE fence_key = $1 AND committed",
        )
        .bind(&key)
        .fetch_all(&h.state.db)
        .await
        .expect("read the stored scopes");
        assert_eq!(scopes, [Some(scope.to_string())], "{case}: stored scope");
        let (sql, of) = match then {
            Then::Nothing => ("SELECT $1", &key),
            Then::OrgStamped => (
                "UPDATE runs SET tenant_org = 'acme' WHERE id = $1",
                &owner.fence.run,
            ),
            Then::ScopeNull => (
                "UPDATE depot_packs SET dedup_scope = NULL WHERE fence_key = $1",
                &key,
            ),
            Then::ScopeNullRecordGone => (
                "WITH gone AS (DELETE FROM depot_drain_records WHERE fence_key = $1) \
                 UPDATE depot_packs SET dedup_scope = NULL WHERE fence_key = $1",
                &key,
            ),
        };
        sqlx::query(sql)
            .bind(of)
            .execute(&h.state.db)
            .await
            .expect("arrange the row");

        let asker = match asker {
            Some(run) => Drain::of(&h, run, &format!("ask-{i}")),
            None => owner,
        };
        asker.tree(&tree, DURABLE).await;
        let missing = |body: &str| {
            let answer: serde_json::Value = serde_json::from_str(body).expect("have body");
            answer["missing_blobs"].clone()
        };
        let told = missing(&asker.have(&[&blob], &[]).await);
        let expected = if present { json!([]) } else { json!([blob]) };
        assert_eq!(told, expected, "{case}: /have");
        let browse = missing(&have_as(&h, &h.token, &[&blob], &[]).await);
        assert_eq!(browse, json!([]), "{case}: the blob is durable");

        let (status, body) = asker.post(&tree).await;
        if present {
            assert_eq!(status, StatusCode::OK, "{case}: {body}");
            continue;
        }
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{case}: {body}");
        assert!(
            body.contains(DRAIN_STATE_INCOMPLETE_CODE) && body.contains(&blob),
            "{case}: {body}"
        );
        let record = read_drain_record(&h.state, &asker.fence).await;
        assert!(
            record.expect("read the record").is_none(),
            "{case}: a record"
        );
        asker.blob(&bytes, DURABLE).await;
        asker.publish(&tree).await;
    }
}

/// A Step learns nothing of another Org's content: `/have`, the drain's
/// refusal and the PUT answer alike whether another Org has the blob in a
/// pack, has it in the warm tier, or nobody has it. The owner's own answer is
/// the control that the blob is there to be seen. A PUT of it keeps the
/// owner's mark. A Run without an Org is never told that a blob is here, and
/// marks none.
///
/// Mutations killed: a warm answer for any file that is here; a 200 for a
/// first PUT of content another Org has (I6); a tree reported as present to a
/// fence; a refusal in words of its own for a blob that is here; a write that
/// drops the other Orgs' marks; a `run:` mark for a Run without an Org (I7).
#[tokio::test]
async fn another_orgs_content_answers_like_content_nobody_has() {
    let Some(h) = marked_harness().await else {
        return;
    };
    h.run_of("acme-1", Some("acme")).await;
    h.run_of("globex-1", Some("globex")).await;
    h.run_of("none-1", None).await;

    let mut answers = Vec::new();
    for held in ["in a pack", "in the warm tier", "nowhere"] {
        let bytes = format!("held {held}").into_bytes();
        let blob = hash_hex(&bytes);
        let tree = Tree::of_blobs(std::slice::from_ref(&blob));
        let owner = Drain::of(&h, "acme-1", held);
        match held {
            "in a pack" => {
                owner.blob(&bytes, DURABLE).await;
                owner.tree(&tree, DURABLE).await;
                owner.publish(&tree).await;
            }
            "in the warm tier" => {
                owner.blob(&bytes, CACHE_ONLY).await;
                owner.tree(&tree, CACHE_ONLY).await;
            }
            _ => {}
        }
        let owned = held != "nowhere";
        assert_eq!(owner.told_warm(&blob).await, owned, "{held}: the owner");

        let other = Drain::of(&h, "globex-1", held);
        let have = other.have(&[&blob], &[&tree.hash]).await;
        other.tree(&tree, DURABLE).await;
        let (status, refusal) = other.post(&tree).await;
        let plain = |text: String| text.replace(&blob, "<blob>").replace(&tree.hash, "<tree>");
        answers.push((
            plain(have),
            status,
            plain(refusal),
            other.blob(&bytes, CACHE_ONLY).await,
            other.blob(&bytes, CACHE_ONLY).await,
        ));

        // No Org: always 201, and the others' marks are as they were.
        let path = warm_blob_path(&h.state, &blob);
        let marks = marks_on(&path);
        let orgless = Drain::of(&h, "none-1", held);
        for _ in 0..2 {
            let status = orgless.blob(&bytes, CACHE_ONLY).await;
            assert_eq!(status, StatusCode::CREATED, "{held}: without an Org");
        }
        assert!(!orgless.told_warm(&blob).await, "{held}: without an Org");
        assert_eq!(marks_on(&path), marks, "{held}: marks after its PUTs");
        assert!(other.told_warm(&blob).await, "{held}: the Org that PUT it");
        assert_eq!(
            owner.told_warm(&blob).await,
            owned,
            "{held}: the owner after"
        );
    }
    let nobody = answers.pop().expect("three answers");
    assert_eq!(nobody.1, StatusCode::UNPROCESSABLE_ENTITY, "{nobody:?}");
    assert_eq!(
        (nobody.3, nobody.4),
        (StatusCode::CREATED, StatusCode::OK),
        "the first PUT stores, the second is told so"
    );
    assert_eq!(answers, [nobody.clone(), nobody]);
}

// --- marks ------------------------------------------------------------------

/// A file keeps at most 32 marks, and the last Org to PUT it has one, so an
/// Org is told of its own content however many others have it. The marks that
/// go are the oldest, so no Org is the one that always loses its own.
///
/// Mutations killed: no cap (40 names, then a full attribute block and a 500);
/// the other Orgs' marks put back before the PUT's own, which then has no
/// room; the marks to keep taken in the order the volume lists them; a mark put
/// back with the time of the PUT that puts it back.
#[tokio::test]
async fn a_file_keeps_the_newest_32_marks() {
    let Some(h) = marked_harness().await else {
        return;
    };
    let bytes = b"the same file in 40 Orgs";
    let blob = hash_hex(bytes);
    let path = warm_blob_path(&h.state, &blob);
    for n in 0..40 {
        h.run_of(&format!("run-{n}"), Some(&format!("org-{n}")))
            .await;
    }
    for (puts, n) in (0..40).chain([0]).enumerate() {
        let drain = Drain::of(&h, &format!("run-{n}"), "build");
        drain.blob(bytes, CACHE_ONLY).await;
        assert!(drain.told_warm(&blob).await, "org-{n} after its PUT");
        assert_eq!(marks_on(&path).len(), (puts + 1).min(32), "PUT {puts}");
    }
    // Org 0 stored it first, lost its mark, and stored it again at the end.
    for n in 0..40 {
        let drain = Drain::of(&h, &format!("run-{n}"), "build");
        let newest = n == 0 || n >= 9;
        assert_eq!(drain.told_warm(&blob).await, newest, "org-{n} at the end");
    }
}

/// A blob that is here without the Org's mark gets it back from `/have` when
/// the Org has it in a pack, so a later Cache restore does not need the index:
/// the restore is a hit after every pack row is gone. Another Org's `/have`
/// sets no mark.
///
/// Mutations killed: no repair (the restore is a 404); a repair for a blob
/// that some committed pack holds, whoever's it is (I1).
#[tokio::test]
async fn have_puts_back_the_mark_of_a_blob_its_org_has_in_a_pack() {
    let Some(h) = marked_harness().await else {
        return;
    };
    for (run, org) in [
        ("acme-1", "acme"),
        ("acme-2", "acme"),
        ("globex-1", "globex"),
    ] {
        h.run_of(run, Some(org)).await;
    }
    let bytes = b"in the workspace and in the Cache";
    let blob = hash_hex(bytes);
    let published = Tree::of_blobs(std::slice::from_ref(&blob));
    let cache = Tree::over(&published);
    let save = Drain::of(&h, "acme-1", "save");
    save.blob(bytes, DURABLE).await;
    save.tree(&published, DURABLE).await;
    save.tree(&cache, CACHE_ONLY).await;
    save.publish(&published).await;

    let path = warm_blob_path(&h.state, &blob);
    strip_marks(&path);
    let stranger = Drain::of(&h, "globex-1", "ask");
    assert!(!stranger.told_warm(&blob).await);
    assert_eq!(marks_on(&path), BTreeSet::new(), "another Org's question");
    let asker = Drain::of(&h, "acme-2", "ask");
    assert!(asker.told_warm(&blob).await);
    assert_eq!(marks_on(&path).len(), 1, "the Org's own question");

    sqlx::raw_sql("DELETE FROM depot_pack_members; DELETE FROM depot_packs")
        .execute(&h.state.db)
        .await
        .expect("empty the pack index");
    let token = restore_token(&h, "acme-2", "a1", &cache);
    let uri = format!("/v1/cas/trees/{}/flat", cache.hash);
    let (status, body) = h.call_as(&token, "GET", &uri, None).await;
    assert_eq!(status, StatusCode::OK, "the restore is a hit: {body}");
    assert!(body.contains(&blob), "{body}");
}

/// `/have` probes each address once and still answers each one that was sent,
/// as it was sent and as often: the client looks its own spelling up in the
/// answer.
///
/// Mutation killed: answering from the deduplicated probes, which drops the
/// repeated and the tagged spelling, so the client skips an upload.
#[tokio::test]
async fn have_answers_every_spelling_and_repeat_it_was_sent() {
    let Some(h) = marked_harness().await else {
        return;
    };
    h.run_of("acme-1", Some("acme")).await;
    let bytes = b"here and durable";
    let blob = hash_hex(bytes);
    let tree = Tree::of_blobs(std::slice::from_ref(&blob));
    let drain = Drain::of(&h, "acme-1", "build");
    drain.blob(bytes, DURABLE).await;
    drain.tree(&tree, DURABLE).await;
    drain.publish(&tree).await;

    let absent = hash_hex(b"nobody has this");
    let tagged = format!("sha256:{absent}");
    let sent = [
        absent.as_str(),
        blob.as_str(),
        tagged.as_str(),
        blob.as_str(),
        absent.as_str(),
    ];
    for (who, token) in [("a fence", &drain.token), ("browse", &h.token)] {
        let answer: serde_json::Value =
            serde_json::from_str(&have_as(&h, token, &sent, &[]).await).expect("have body");
        let missing = json!([absent, tagged, absent]);
        assert_eq!(answer["missing_blobs"], missing, "{who}: durable");
        assert_eq!(answer["missing_warm"], missing, "{who}: warm");
    }
}

/// A PUT of a file the Org has here leaves the file alone, marks and all, and
/// counts as a use of it. A file that is not as long as the body was cut short
/// by a crash, and is written again, with every Org's mark.
///
/// Mutations killed: a write on every PUT (a new inode, and a moment without
/// marks); a skipped write that leaves the old mtime, so the sweep takes the
/// file first; a skip that does not look at the length.
#[tokio::test]
async fn a_put_of_the_orgs_own_file_writes_only_a_damaged_one() {
    let Some(h) = marked_harness().await else {
        return;
    };
    h.run_of("acme-1", Some("acme")).await;
    h.run_of("globex-1", Some("globex")).await;
    let bytes = b"saved again and again";
    let path = warm_blob_path(&h.state, &hash_hex(bytes));
    let drain = Drain::of(&h, "acme-1", "build");
    drain.blob(bytes, CACHE_ONLY).await;
    Drain::of(&h, "globex-1", "build")
        .blob(bytes, CACHE_ONLY)
        .await;
    let marks = marks_on(&path);
    assert_eq!(marks.len(), 2, "both Orgs' marks");
    let long_ago = filetime::FileTime::from_unix_time(1_000_000_000, 0);
    filetime::set_file_mtime(&path, long_ago).expect("set the mtime");
    let inode = std::fs::metadata(&path).expect("stat").ino();

    assert_eq!(drain.blob(bytes, CACHE_ONLY).await, StatusCode::OK);
    let meta = std::fs::metadata(&path).expect("stat");
    assert_eq!(meta.ino(), inode, "not written again");
    assert_eq!(marks_on(&path), marks);
    assert!(meta.mtime() > long_ago.unix_seconds(), "used just now");

    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .and_then(|file| file.set_len(3))
        .expect("cut the file short");
    drain.blob(bytes, CACHE_ONLY).await;
    assert_eq!(std::fs::read(&path).expect("read"), bytes, "whole again");
    assert_ne!(std::fs::metadata(&path).expect("stat").ino(), inode);
    assert_eq!(marks_on(&path), marks);
}

// --- the presence question's plan -------------------------------------------

/// The presence question walks the index from each address asked: its plan is a
/// scan of the addresses with the members in a sub-plan. As a join Postgres may
/// read every member of every pack of the Org for any question (seconds,
/// measured).
///
/// The control is the same statement with `EXISTS`: Postgres turns that one
/// into a join, so this test can tell the two apart, on empty tables too.
///
/// Mutation killed: `EXISTS` in [`durable_present_sql`].
#[tokio::test]
async fn the_presence_question_is_never_planned_as_a_join() {
    let Some(pg) = TestPg::provision().await else {
        return;
    };
    let explain = |sql: String, asker: DurableFor<'static>| {
        let db = pg.pool.clone();
        async move {
            let sql = format!("EXPLAIN (FORMAT JSON) {sql}");
            let query = sqlx::query_scalar(&sql).bind(vec![format!("sha256:{}", "a".repeat(64))]);
            let query = match asker {
                DurableFor::Anyone => query,
                DurableFor::Ledgered { key } => query.bind(key),
                DurableFor::Scoped { key, run } | DurableFor::Publishing { key, run } => {
                    query.bind(key).bind(run)
                }
            };
            let plan: serde_json::Value = query.fetch_one(&db).await.expect("explain");
            plan[0]["Plan"].clone()
        }
    };
    let (key, run) = ("fence", "run");
    for asker in [
        DurableFor::Anyone,
        DurableFor::Ledgered { key },
        DurableFor::Scoped { key, run },
        DurableFor::Publishing { key, run },
    ] {
        for kind in [PackMemberKind::Blob, PackMemberKind::Tree] {
            let sql = durable_present_sql(kind, asker);
            let plan = explain(sql.clone(), asker).await;
            assert_eq!(plan["Node Type"], "Function Scan", "{sql}\n{plan:#}");
            assert!(
                plan["Plans"].as_array().is_some_and(|plans| plans
                    .iter()
                    .any(|p| p["Parent Relationship"] == "SubPlan"
                        && p.to_string().contains("depot_pack_members"))),
                "the members are read in a sub-plan: {sql}\n{plan:#}"
            );

            let joined = sql.replace("(SELECT TRUE", "EXISTS (SELECT TRUE");
            assert_ne!(joined, sql, "the control replaces the subquery");
            let plan = explain(joined.clone(), asker).await;
            assert_ne!(plan["Node Type"], "Function Scan", "{joined}\n{plan:#}");
        }
    }
}
