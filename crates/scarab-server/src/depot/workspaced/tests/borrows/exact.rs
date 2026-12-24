//! `depot repair-records --mode exact` ([`crate::depot::borrows`]) over a real Depot's
//! records: who keeps what, what goes then, and what it does when something
//! changes meanwhile.

use std::sync::Arc;

use scarab_storage_s3::S3Storage;
use sqlx::PgPool;

use crate::depot::borrows::{borrows, connect, exact, End, Options, Reads};
use crate::depot::verify::read_only_pool;
use crate::depot::workspaced::tests::borrows::{edges, on, rows, table};
use crate::depot::workspaced::tests::claim::holder;
use crate::depot::workspaced::tests::expiry::{expire_now, expiry_ttls, seed_run};
use crate::depot::workspaced::tests::org_scope::{Drain, Tree};
use crate::depot::workspaced::tests::pack_cut::StallingStore;
use crate::depot::workspaced::tests::verify::{borrower, check_all, pack_of};
use crate::depot::workspaced::tests::{swap_db, DepotHarness};
use crate::depot::workspaced::{fence_key, hash_hex};

async fn run(h: &DepotHarness, options: &Options) -> (End, String) {
    let mut lines = Vec::new();
    let end = run_on(h, &h.cold, options, &mut |line| lines.push(line)).await;
    (end, lines.join("\n"))
}

async fn run_on(
    h: &DepotHarness,
    bucket: &S3Storage,
    options: &Options,
    out: &mut (dyn FnMut(String) + Send),
) -> End {
    let url = swap_db(&h.pg.admin_url, &h.pg.dbname);
    let db = connect(&url, options.on).await.expect("a session");
    let pool = read_only_pool(&url).await.expect("a read-only pool");
    let reads = Reads {
        db: &pool,
        bucket,
        registry: &expiry_ttls(),
    };
    exact(db, &reads, options, out).await
}

/// Three outputs past their retention that share nothing, `first`, `second` and
/// `third`, one past it whose file `shared` the output `live` needs, and the
/// rows as `trim` leaves them: a chain from `live` to `owner`.
struct Chain {
    h: DepotHarness,
    owner: String,
    first: String,
    second: String,
    third: String,
    live: String,
}

impl Chain {
    async fn start() -> Option<Self> {
        let h = DepotHarness::start().await?;
        let old = ["owner", "first", "second", "third"];
        h.runs_of_one_org(&old).await;
        h.runs_of_one_org(&["live"]).await;
        let owner = holder(&h, "owner", b"shared", 0).await;
        let first = holder(&h, "first", b"first", 0).await;
        let second = holder(&h, "second", b"second", 0).await;
        let third = holder(&h, "third", b"third", 0).await;
        let live = borrower(&h, "live", b"shared").await;
        let db = &h.state.db.clone();
        for run in old {
            seed_run(db, run, "succeeded", 3600, false).await;
        }
        for sql in [
            // Whatever the clocks say, none of them is from before.
            "UPDATE depot_borrow_tracking_epoch SET epoch = 0",
            "DELETE FROM depot_fence_borrows WHERE borrower_fence <> '#complete'",
        ] {
            sqlx::query(sql).execute(db).await.expect("prepare");
        }
        let chain = Self {
            owner,
            first,
            second,
            third,
            live,
            h,
        };
        let links = chain.links();
        edges(db, &links).await;
        sqlx::query("UPDATE depot_fence_borrows SET via_chain = TRUE WHERE owner_fence <> ALL($1)")
            .bind(vec![chain.owner.as_str(), "#complete"])
            .execute(db)
            .await
            .expect("flag the rows");
        Some(chain)
    }

    fn links(&self) -> [(&str, &str); 4] {
        [
            (&self.live, &self.third),
            (&self.third, &self.second),
            (&self.second, &self.first),
            (&self.first, &self.owner),
        ]
    }

    /// The packs of `fences` and their rows, as the report says it.
    async fn size_of(&self, fences: &[&String]) -> (String, i64) {
        let (packs, members): (i64, i64) = sqlx::query_as(
            "SELECT count(DISTINCT p.pack_key), count(m.pack_key) FROM depot_packs p \
             LEFT JOIN depot_pack_members m USING (pack_key) WHERE p.fence_key = ANY($1)",
        )
        .bind(fences)
        .fetch_one(self.db())
        .await
        .expect("measure");
        (format!("{packs} packs, "), members)
    }

    fn db(&self) -> &PgPool {
        &self.h.state.db
    }
}

/// `exact-report` first: it says what `exact` frees and changes nothing. Then `exact`:
/// `live` has a row to the one output it needs. The other three go in **one**
/// pass, although they were a chain and are past their retention themselves. A
/// drain that commits after the walk keeps its row. What stays passes `depot
/// verify`, and a second `exact` finds nothing to do.
///
/// Mutations killed: `exact-report` writes; records that expiry may delete are
/// not walked, so they stay a chain (red team D1); the flag of a record stays; a
/// needed output goes; the row of a record that was not read is dropped.
#[tokio::test]
async fn a_chain_past_its_retention_goes_in_one_pass() {
    let Some(c) = Chain::start().await else {
        return;
    };
    let before = table(c.db()).await;
    let mut options = on();
    options.on = false;
    options.free_disk_mb = None;
    let (end, text) = run(&c.h, &options).await;
    assert_eq!((&end, end.exit_code()), (&End::Reported, 0), "{text}");
    assert_eq!(table(c.db()).await, before);
    let goes = c.size_of(&[&c.first, &c.second, &c.third]).await;
    let stays = c.size_of(&[&c.owner]).await;
    for part in [
        "Past their retention: 4 outputs with ",
        "Can go with the rows as they are: 0 outputs",
        &format!("Can go with exact rows: 3 outputs with {}", goes.0)[..],
        &format!(
            " in the bucket and {} rows of depot_pack_members. 3 of them at once",
            goes.1
        ),
        &format!("\n  1 outputs with {}", stays.0),
        "an output within its retention needs a file of them",
        "  Run live, Step build, Attempt a1: 1 outputs",
        "Nothing was changed.",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }

    let mut options = on();
    options.faults.after_walk = Some(format!(
        "WITH late AS (INSERT INTO depot_drain_records \
             (fence_key, run, step, attempt, version, posted_at, record) \
         SELECT 'late', run, 'late', attempt, version, posted_at, record \
         FROM depot_drain_records WHERE fence_key = '{}') \
         INSERT INTO depot_fence_borrows (borrower_fence, owner_fence, run, created_at) \
         VALUES ('late', '{}', 'live', 7)",
        c.live, c.owner
    ));
    let (end, text) = run(&c.h, &options).await;
    assert_eq!((&end, end.exit_code()), (&End::Exact, 0), "{text}");
    let want = [
        (&c.live[..], &c.owner[..], false),
        ("late", &c.owner, false),
    ];
    assert_eq!(table(c.db()).await.0, rows(&want), "{text}");

    assert_eq!(expire_now(c.db(), &expiry_ttls()).await, 3);
    assert_eq!(table(c.db()).await.0, rows(&want), "the needed one stays");
    let (verified, text) = check_all(&c.h).await;
    assert_eq!(verified.exit_code(), 0, "{text}");
    let (end, text) = run(&c.h, &on()).await;
    assert_eq!(end, End::Nothing, "{text}");
}

/// `second` lost its pack, so nobody can say what it needs. It and all that it
/// leans on keep their rows and their flags. `live`, which leans on it but needs
/// none of that, does not, and neither does `third`. The exit code says not to
/// go on.
///
/// Mutations killed: a record that cannot be read gets no rows; those it leans
/// on lose theirs, and with them what it held; exit 0 (red team D5).
#[tokio::test]
async fn a_record_that_cannot_be_read_keeps_all_it_reaches() {
    let Some(c) = Chain::start().await else {
        return;
    };
    let pack = pack_of(&c.h, &c.second, &hash_hex(b"second")).await;
    std::fs::remove_file(c.h.tmp.path().join("cold").join(&pack)).expect("lose a pack");
    let (end, text) = run(&c.h, &on()).await;
    assert_eq!((&end, end.exit_code()), (&End::Partly(3), 1), "{text}");
    let want = [
        (&c.live[..], &c.owner[..], false),
        (&c.second, &c.first, true),
        (&c.first, &c.owner, false),
    ];
    assert_eq!(table(c.db()).await.0, rows(&want), "{text}");
    for part in [
        &format!("BAD PACK {pack}: missing from the bucket")[..],
        "LOST: no good copy. Run second, Step build",
        "NOT CONVERTED. Run second, Step build, Attempt a1: it keeps its rows, and so do 2",
        "DO NOT SET SCARAB_DEPOT_EXPIRY TO `on`",
    ] {
        assert!(text.contains(part), "{part}\n{text}");
    }
}

/// Between the walk and the write a pack that was hashed is no longer there, a
/// record has another row, or is another one. Each time nothing is written.
///
/// Mutations killed: each of the comparisons left out (red team D4).
#[tokio::test]
async fn what_changed_since_the_walk_stops_it() {
    let Some(c) = Chain::start().await else {
        return;
    };
    let packs = |to| {
        format!(
            "UPDATE depot_packs SET committed = {to} WHERE fence_key = '{}'",
            c.owner
        )
    };
    let posted = |by| {
        format!(
            "UPDATE depot_drain_records SET posted_at = posted_at + {by} WHERE fence_key = '{}'",
            c.first
        )
    };
    let flag = |to| {
        format!(
            "UPDATE depot_fence_borrows SET via_chain = {to} WHERE borrower_fence = '{}'",
            c.first
        )
    };
    let before = table(c.db()).await;
    for (change, back, why) in [
        (packs("FALSE"), packs("TRUE"), "no longer what it was"),
        (posted("1"), posted("-1"), "records went or changed"),
        (flag("TRUE"), flag("FALSE"), "changed during the read"),
    ] {
        let mut options = on();
        options.faults.after_walk = Some(change);
        let (end, text) = run(&c.h, &options).await;
        assert_eq!(end.exit_code(), 2, "{text}");
        assert!(text.contains(why), "{why}\n{text}");
        sqlx::query(&back).execute(c.db()).await.expect("undo");
        assert_eq!(table(c.db()).await, before, "{why}");
    }
}

/// It names `trim` while the rows of a record are far more than one needs, and
/// has a limit of its own. A session that dies before the `COMMIT` changes
/// nothing.
#[tokio::test]
async fn it_refuses_too_many_rows_and_survives_a_kill() {
    let Some(c) = Chain::start().await else {
        return;
    };
    let before = table(c.db()).await;
    let with = |change: fn(&mut Options)| {
        let mut options = on();
        change(&mut options);
        options
    };
    for (options, why) in [
        (
            with(|o| o.limits.exact_rows_each = 0),
            "Run --mode trim first",
        ),
        (with(|o| o.limits.exact_rows = 3), "more than 3 rows"),
        (with(|o| o.free_disk_mb = None), "--free-disk-mb"),
        (
            with(|o| {
                o.faults.before_commit = Some("SELECT pg_terminate_backend(pg_backend_pid())");
            }),
            "NOT DONE",
        ),
    ] {
        let (end, text) = run(&c.h, &options).await;
        assert_eq!(end.exit_code(), 2, "{text}");
        assert!(text.contains(why), "{why}\n{text}");
        assert_eq!(table(c.db()).await, before, "{why}");
    }
    let (end, text) = run(&c.h, &on()).await;
    assert_eq!(end, End::Exact, "{text}");
}

/// The bucket does not answer for one pack, and then does. The record is walked
/// again. When it never does, nothing is written.
///
/// Mutations killed: the first error ends the run (red team E2); a record that
/// got no answer counts as harmed.
#[tokio::test]
async fn a_record_without_an_answer_is_tried_again() {
    let Some(c) = Chain::start().await else {
        return;
    };
    let before = table(c.db()).await;
    let store = StallingStore::over(&c.h.tmp.path().join("cold"));
    let down_for = store.down_for.clone();
    let bucket = S3Storage::with_backend("cold", Arc::new(store));
    let pack = pack_of(&c.h, &c.second, &hash_hex(b"second")).await;
    *down_for.lock().expect("down_for") = Some(pack);
    let mut options = on();
    options.limits.tries = 3;

    let mut tries = 0;
    let end = run_on(&c.h, &bucket, &options, &mut |line| {
        tries += u32::from(line.starts_with("No answer: the bucket"));
    })
    .await;
    assert_eq!((end.exit_code(), tries), (2, 2), "{end:?}");
    assert_eq!(table(c.db()).await, before);

    let end = run_on(&c.h, &bucket, &options, &mut |line| {
        if line.starts_with("No answer: the bucket") {
            *down_for.lock().expect("down_for") = None;
        }
    })
    .await;
    assert_eq!(end, End::Exact);
}

/// `trim` after `exact` drops a needed row, because another record's rows say the
/// same, and flags the rest. Nothing is lost by it, and `exact` writes the row
/// again.
#[tokio::test]
async fn exact_undoes_a_later_on() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["owner", "near", "far"]).await;
    let owner = holder(&h, "owner", b"shared", 0).await;
    let shared = hash_hex(b"shared");
    let near = Drain::of(&h, "near", "build");
    near.blob(b"near", None).await;
    let tree = Tree::of_blobs(&[shared.clone(), hash_hex(b"near")]);
    near.tree(&tree, None).await;
    near.publish(&tree).await;
    let far = Drain::of(&h, "far", "build");
    let tree = Tree::of_blobs(&[hash_hex(b"near"), shared]);
    far.tree(&tree, None).await;
    far.publish(&tree).await;
    let (near, far) = (fence_key(&near.fence), fence_key(&far.fence));
    let db = &h.state.db;
    sqlx::query("UPDATE depot_borrow_tracking_epoch SET epoch = 0")
        .execute(db)
        .await
        .expect("an early epoch");
    let needed = [
        (&far[..], &near[..], false),
        (&far, &owner, false),
        (&near, &owner, false),
    ];
    assert_eq!(table(db).await.0, rows(&needed), "as the drains wrote them");
    let (end, text) = run(&h, &on()).await;
    assert_eq!(end, End::Nothing, "{text}");

    let url = swap_db(&h.pg.admin_url, &h.pg.dbname);
    let session = connect(&url, true).await.expect("a session");
    assert_eq!(borrows(session, &on(), &mut |_| {}).await, End::Swapped);
    let fewer = [(&far[..], &near[..], true), (&near, &owner, false)];
    assert_eq!(table(db).await.0, rows(&fewer));
    let (verified, text) = check_all(&h).await;
    assert_eq!(verified.exit_code(), 0, "{text}");

    let (end, text) = run(&h, &on()).await;
    assert_eq!(end, End::Exact, "{text}");
    assert_eq!(table(db).await.0, rows(&needed));
}
