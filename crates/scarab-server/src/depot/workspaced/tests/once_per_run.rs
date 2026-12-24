//! A Run stores a directory once (git-bug 0bd6b39): a Step's drain leaves out
//! the trees a finished drain of its Run has stored, and borrows them.

use axum::http::StatusCode;

use scarab_storage::{BlobHash, TreeEntry, TreeHash, TreeTarget};

use crate::depot::workspaced::tests::claim::{
    expire_and_scan, owners_of, post_while_expiry_deletes, replica, seal, unreadable,
};
use crate::depot::workspaced::tests::drain::drain_record_body;
use crate::depot::workspaced::tests::expiry::seed_run;
use crate::depot::workspaced::tests::org_scope::{Drain, Tree};
use crate::depot::workspaced::tests::verify::{check_all, corrupt, pack_of};
use crate::depot::workspaced::tests::DepotHarness;
use crate::depot::workspaced::{fence_key, hash_hex};

/// A Step's output: a file `changed`, a directory `same` with one file that no
/// Step changes, and an empty directory.
struct Output {
    blobs: [Vec<u8>; 2],
    /// Leaves first, the root last.
    trees: [Tree; 3],
}

impl Output {
    fn of(changed: &str) -> Self {
        let blobs = [b"the same in each Step".to_vec(), changed.into()];
        let same = Tree::of_blobs(&[hash_hex(&blobs[0])]);
        let empty = Tree::of(vec![]);
        let dir = |name: &str, tree: &Tree| {
            TreeEntry::new(name, TreeTarget::Tree(TreeHash(tree.hash.clone())))
        };
        let file = TreeTarget::Blob(BlobHash(hash_hex(&blobs[1])));
        let root = Tree::of(vec![
            dir("empty", &empty),
            dir("same", &same),
            TreeEntry::new("changed", file),
        ]);
        Self {
            blobs,
            trees: [same, empty, root],
        }
    }

    fn root(&self) -> &Tree {
        &self.trees[2]
    }

    /// Send all of it, as a drain does that finds none of the files durable.
    async fn send(&self, drain: &Drain<'_>) {
        for blob in &self.blobs {
            drain.blob(blob, None).await;
        }
        self.send_trees(drain).await;
    }

    async fn send_trees(&self, drain: &Drain<'_>) {
        for tree in &self.trees {
            drain.tree(tree, None).await;
        }
    }
}

/// `step` of `run` publishes `output`.
async fn publish<'h>(h: &'h DepotHarness, run: &str, step: &str, output: &Output) -> Drain<'h> {
    let drain = Drain::of(h, run, step);
    output.send(&drain).await;
    drain.publish(output.root()).await;
    drain
}

/// The trees in the packs of a drain, sorted.
async fn stored_trees(h: &DepotHarness, drain: &Drain<'_>) -> Vec<String> {
    let mut trees: Vec<String> = sqlx::query_scalar(
        "SELECT m.address FROM depot_pack_members m JOIN depot_packs p USING (pack_key) \
         WHERE p.fence_key = $1 AND m.kind = 'tree'",
    )
    .bind(fence_key(&drain.fence))
    .fetch_all(&h.state.db)
    .await
    .expect("read the stored trees");
    trees.sort_unstable();
    trees
}

fn addresses(trees: &[&Tree]) -> Vec<String> {
    let mut all: Vec<String> = trees.iter().map(|t| format!("sha256:{}", t.hash)).collect();
    all.sort_unstable();
    all
}

/// A later Step stores the directories that changed, borrows the others from
/// the Step that stored them, and has a receipt also when nothing changed.
/// Another Run stores its own, though its content is the same: no edge leads
/// from one Run to the other, not even for the empty directory.
///
/// Mutations killed: every tree is stored again; a tree any Run has is left
/// out; the owner is the newest holder of any Run (`r2`'s packs are the newest
/// when `test` and `lint` claim); a drain that stores nothing has no receipt.
#[tokio::test]
async fn a_run_stores_a_directory_once_and_shares_none_with_another_run() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1", "r2"]).await;
    let (first, second) = (Output::of("one"), Output::of("two"));

    let build = publish(&h, "r1", "build", &first).await;
    let [same, empty, root] = &first.trees;
    assert_eq!(
        stored_trees(&h, &build).await,
        addresses(&[same, empty, root])
    );

    let other = publish(&h, "r2", "build", &first).await;
    assert_eq!(
        stored_trees(&h, &other).await,
        addresses(&[same, empty, root])
    );
    assert_eq!(owners_of(&h, &other.fence).await, [""; 0]);
    sqlx::query("UPDATE depot_packs SET created_at = created_at + 100 WHERE fence_key = $1")
        .bind(fence_key(&other.fence))
        .execute(&h.state.db)
        .await
        .expect("make the other Run's packs the newest");

    let test = publish(&h, "r1", "test", &second).await;
    assert_eq!(stored_trees(&h, &test).await, addresses(&[second.root()]));
    assert_eq!(owners_of(&h, &test.fence).await, [fence_key(&build.fence)]);

    // Sends no file either: the packs of its Run have all of them.
    let lint = Drain::of(&h, "r1", "lint");
    second.send_trees(&lint).await;
    lint.publish(second.root()).await;
    assert_eq!(stored_trees(&h, &lint).await, [""; 0]);
    let packs: Vec<(String, bool)> =
        sqlx::query_as("SELECT kind, committed FROM depot_packs WHERE fence_key = $1")
            .bind(fence_key(&lint.fence))
            .fetch_all(&h.state.db)
            .await
            .expect("read the packs");
    assert_eq!(packs, [("commit".to_string(), true)], "a receipt, no body");

    let (_warm, fresh) = replica(&h);
    let lost = unreadable(&h, &fresh, &second.root().hash).await;
    assert!(lost.is_empty(), "{lost:#?}");

    // Nothing of `r2` holds `r1` back.
    seed_run(&h.state.db, "r1", "succeeded", 3600, false).await;
    assert_eq!(expire_and_scan(&h).await.0, 3, "all three Steps of r1 go");
    let lost = unreadable(&h, &replica(&h).1, &first.root().hash).await;
    assert!(lost.is_empty(), "r2 lost {lost:#?}");
}

/// Two Steps of a Run drain at once. Neither has a success record when the other
/// sends its directories, so each stores them itself: a pack without one may
/// still be deleted.
///
/// Mutation killed: a pack counts before its drain is recorded.
#[tokio::test]
async fn steps_that_drain_at_once_each_store_their_directories() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1"]).await;
    let output = Output::of("one");
    let steps = [Drain::of(&h, "r1", "a"), Drain::of(&h, "r1", "b")];
    for step in &steps {
        output.send(step).await;
        // Sealed, so its rows are there for the other to see, and with an
        // error record, so they are found by the Run.
        seal(&h, &step.fence).await;
        let mut failed = drain_record_body(&output.root().hash);
        failed["error"] = serde_json::json!({ "kind": "Ingest", "detail": "the depot hung up" });
        let (status, body) = step.post_body(failed).await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    for step in &steps {
        step.publish(output.root()).await;
        let [same, empty, root] = &output.trees;
        assert_eq!(
            stored_trees(&h, step).await,
            addresses(&[same, empty, root])
        );
        assert_eq!(owners_of(&h, &step.fence).await, [""; 0]);
    }
}

/// The Step that stored a directory goes between another's PUT, which left the
/// directory out, and its record. The record is refused, and the client's
/// retry, which sends every tree again, stores what is missing.
///
/// Mutation killed: what a drain left out once it leaves out again (an answer
/// kept for the whole drain).
#[tokio::test]
async fn a_retry_stores_the_directories_whose_holder_went() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1"]).await;
    let output = Output::of("one");
    publish(&h, "r1", "build", &output).await;
    let test = Drain::of(&h, "r1", "test");
    output.send(&test).await;

    seed_run(&h.state.db, "r1", "succeeded", 3600, false).await;
    assert_eq!(expire_and_scan(&h).await.0, 1, "`build` expires");

    let (status, body) = test.post(output.root()).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert!(body.contains("drain_state_incomplete"), "{body}");
    output.send(&test).await;
    test.publish(output.root()).await;
    let [same, empty, root] = &output.trees;
    assert_eq!(
        stored_trees(&h, &test).await,
        addresses(&[same, empty, root])
    );
    let lost = unreadable(&h, &replica(&h).1, &root.hash).await;
    assert!(lost.is_empty(), "{lost:#?}");
}

/// One corrupt copy of a directory is now the loss of each Step of the Run
/// that has it, and `depot verify` names every one.
///
/// Mutation killed: a borrowed directory is not read, or is reported once.
#[tokio::test]
async fn verify_names_every_step_that_a_corrupt_directory_takes_down() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1"]).await;
    let first = Output::of("one");
    let build = publish(&h, "r1", "build", &first).await;
    publish(&h, "r1", "test", &Output::of("two")).await;
    publish(&h, "r1", "lint", &Output::of("three")).await;
    let same = &first.trees[0].hash;
    let pack = pack_of(&h, &fence_key(&build.fence), same).await;
    corrupt(&h, &pack, same, 0).await;

    let (verified, text) = check_all(&h).await;
    assert_eq!(
        (verified.exit_code(), verified.totals.lost),
        (1, 3),
        "{text}"
    );
    for step in ["build", "test", "lint"] {
        let line = format!("LOST: no good copy. Run r1, Step {step}, Attempt a1: tree {same}");
        assert!(text.contains(&line), "{line}\n{text}");
    }
}

/// The Run has the two bytes `[]` as a file. A Step with an empty directory,
/// which is the same two bytes, stores it: a claim looks for a tree among trees.
///
/// Mutation killed: a member of either kind counts, and the record is refused
/// at every try.
#[tokio::test]
async fn a_file_of_the_run_is_not_taken_for_a_directory() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1"]).await;
    let file = Drain::of(&h, "r1", "file");
    file.blob(b"[]", None).await;
    let tree = Tree::of_blobs(&[hash_hex(b"[]")]);
    file.tree(&tree, None).await;
    file.publish(&tree).await;

    let empty = Tree::of(vec![]);
    let step = Drain::of(&h, "r1", "empty");
    step.tree(&empty, None).await;
    assert_eq!(empty.hash, hash_hex(b"[]"));
    step.publish(&empty).await;
    assert_eq!(stored_trees(&h, &step).await, addresses(&[&empty]));
}

/// One replica leaves the directories out, another gets the record. And the
/// Step that stored them goes while the claim waits for its lock: the claim
/// goes on to another Run's copy, and without one the record is refused.
///
/// Mutations killed: what was left out is known to one replica only; a pack
/// that went while the claim waited still counts.
#[tokio::test]
async fn the_claim_of_a_directory_survives_another_replica_and_a_lost_holder() {
    let Some(h) = DepotHarness::start().await else {
        return;
    };
    h.runs_of_one_org(&["r1", "r2"]).await;
    let output = Output::of("one");
    let build = publish(&h, "r1", "build", &output).await;
    let test = Drain::of(&h, "r1", "test");
    output.send_trees(&test).await;
    let (_warm, other) = replica(&h);
    let (status, body) = test.post_on(&other, output.root()).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(owners_of(&h, &test.fence).await, [fence_key(&build.fence)]);

    let elsewhere = publish(&h, "r2", "build", &output).await;
    for (step, owner, holder, want) in [
        ("lint", &build, Some(&elsewhere), StatusCode::OK),
        ("scan", &elsewhere, None, StatusCode::UNPROCESSABLE_ENTITY),
    ] {
        let drain = Drain::of(&h, "r1", step);
        output.send_trees(&drain).await;
        let (status, body) =
            post_while_expiry_deletes(&h, &fence_key(&owner.fence), &drain, output.root()).await;
        assert_eq!(status, want, "{step}: {body}");
        let owners: Vec<String> = holder.iter().map(|d| fence_key(&d.fence)).collect();
        assert_eq!(owners_of(&h, &drain.fence).await, owners, "{step}");
    }
}
