//! The outbox contracts, the same in both stores: the exactly-once enqueue,
//! the claim and its visibility window, the failure counter and the
//! dead-letter, expedite, and the order and fairness of a claim batch.

use super::*;
use scarab_engine::scheduler::MAX_DELIVERY_ATTEMPTS;

// ---------------------------------------------------------------------------
// 5. Outbox: exactly-once enqueue on the idempotency key; a claim hides the
//    message from other drainers for its visibility window (and an expired
//    claim is redeliverable); kind-scoped claims don't steal foreign work;
//    the failure counter is monotonic and a dead-lettered message is never
//    claimed again (the Db half of the ADR-0047 poison bound).
// ---------------------------------------------------------------------------

async fn outbox_claim_and_poison_semantics(db: &dyn Db) {
    let run = RunId("outbox-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();

    // Exactly-once enqueue: a duplicate idempotency key collapses.
    db.enqueue_outbox(&msg(&run, "launch_step", "m1"))
        .await
        .unwrap();
    db.enqueue_outbox(&msg(&run, "launch_step", "m1"))
        .await
        .unwrap();
    assert_eq!(db.outbox_depth().await.unwrap(), 1);
    let kinds = ["post_status", "launch_step"];
    let oldest = db.oldest_pending_outbox(&kinds).await.unwrap();
    assert_eq!(oldest, Some(Timestamp(0)));

    // Claim hides the message from other drainers for the visibility window.
    let claimed = db.claim_outbox("a", None, 16, 60_000).await.unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].idempotency_key, "m1");
    let m1_id = claimed[0].id;
    let stolen = db.claim_outbox("b", None, 16, 60_000).await.unwrap();
    assert!(
        stolen.is_empty(),
        "an unexpired claim must hide the message from other drainers"
    );

    // Dispatched: never redelivered, gone from the backlog gauge.
    db.mark_dispatched(m1_id).await.unwrap();
    assert!(db.claim_outbox("b", None, 16, 0).await.unwrap().is_empty());
    assert_eq!(db.oldest_pending_outbox(&kinds).await.unwrap(), None);
    assert_eq!(db.outbox_depth().await.unwrap(), 0);

    // An EXPIRED claim is redeliverable (the crashed-drainer case): claiming
    // with a zero visibility window writes an already-expired claim, so any
    // later drainer — including one with a positive window — picks it up.
    db.enqueue_outbox(&msg(&run, "launch_step", "m2"))
        .await
        .unwrap();
    let first = db.claim_outbox("a", None, 16, 0).await.unwrap();
    assert_eq!(first.len(), 1);
    let redelivered = db.claim_outbox("b", None, 16, 60_000).await.unwrap();
    assert_eq!(
        redelivered.len(),
        1,
        "an expired claim must be redelivered to the next drainer"
    );
    let m2_id = redelivered[0].id;

    // Kind-scoped claims never steal foreign work. (m2 is still claimed by
    // "b" for 60s, so it cannot leak into these claims either.)
    db.enqueue_outbox(&msg(&run, "post_status", "m3"))
        .await
        .unwrap();
    let wrong_kind = db
        .claim_outbox("c", Some("launch_step"), 16, 0)
        .await
        .unwrap();
    assert!(
        wrong_kind.is_empty(),
        "a kind-scoped claim must not return other kinds: {wrong_kind:?}"
    );
    let right_kind = db
        .claim_outbox("c", Some("post_status"), 16, 0)
        .await
        .unwrap();
    assert_eq!(right_kind.len(), 1);
    assert_eq!(right_kind[0].idempotency_key, "m3");
    db.mark_dispatched(right_kind[0].id).await.unwrap();

    // Poison: each failed delivery bumps a monotonic counter; at the
    // scheduler's bound the message is dead-lettered and NEVER claimed again
    // (but retained — it only leaves the backlog gauge, not the table).
    for i in 1..=MAX_DELIVERY_ATTEMPTS {
        let n = db.record_outbox_failure(m2_id).await.unwrap();
        assert_eq!(n, i, "the failure counter must be monotonic");
    }
    db.dead_letter_outbox(m2_id).await.unwrap();
    let after = db.claim_outbox("d", None, 16, 0).await.unwrap();
    assert!(
        after.is_empty(),
        "a dead-lettered message must never be claimed again: {after:?}"
    );
    assert_eq!(db.outbox_depth().await.unwrap(), 0);
}

contract_test!(outbox_poison, outbox_claim_and_poison_semantics);

// ---------------------------------------------------------------------------
// 5b. Expedite (GH 287): an owner frees only its OWN unexpired claims on
//     pending messages of the kind and keys it names. Another drainer's claim
//     may be mid-poll (a drain), so it is never shortened (git-bug 068cc0b).
// ---------------------------------------------------------------------------

async fn outbox_expedite_frees_only_own_pending_claims(db: &dyn Db) {
    let run = RunId("expedite-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    let keys = |ks: &[&str]| ks.iter().map(|k| k.to_string()).collect::<Vec<_>>();

    // "b" holds k4; "a" holds k1, k2, k3 and a message of another kind.
    db.enqueue_outbox(&msg(&run, "launch_step", "k4"))
        .await
        .unwrap();
    assert_eq!(
        db.claim_outbox("b", None, 1, 60_000).await.unwrap().len(),
        1
    );
    for k in ["k1", "k2", "k3"] {
        db.enqueue_outbox(&msg(&run, "launch_step", k))
            .await
            .unwrap();
    }
    db.enqueue_outbox(&msg(&run, "post_status", "k5"))
        .await
        .unwrap();
    let held = db.claim_outbox("a", None, 16, 60_000).await.unwrap();
    assert_eq!(held.len(), 4);
    let k3 = held.iter().find(|m| m.idempotency_key == "k3").unwrap().id;
    db.mark_dispatched(k3).await.unwrap();

    let changed = db
        .expedite_outbox_claims("a", "launch_step", &keys(&["k1", "k3", "k4", "k5"]))
        .await
        .unwrap();
    assert_eq!(
        changed, 1,
        "only k1: k3 is dispatched, k4 is b's claim, k5 another kind"
    );
    let next = db.claim_outbox("c", None, 16, 60_000).await.unwrap();
    assert_eq!(
        next.iter()
            .map(|m| m.idempotency_key.as_str())
            .collect::<Vec<_>>(),
        vec!["k1"],
        "k2 was not named, and b's claim on k4 must still hide it"
    );

    // Nothing named, nothing changed; an already-lapsed own claim is not
    // counted (it is claimable as it is).
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &[])
            .await
            .unwrap(),
        0
    );
    db.enqueue_outbox(&msg(&run, "launch_step", "k6"))
        .await
        .unwrap();
    assert_eq!(db.claim_outbox("a", None, 16, 0).await.unwrap().len(), 1);
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &keys(&["k6"]))
            .await
            .unwrap(),
        0
    );

    // A claim whose last delivery failed is the pause before its retry: a
    // wake must not free it.
    db.enqueue_outbox(&msg(&run, "launch_step", "k7"))
        .await
        .unwrap();
    // (The claim also takes k6 back, its claim having lapsed.)
    let k7: Vec<_> = db
        .claim_outbox("a", None, 16, 60_000)
        .await
        .unwrap()
        .into_iter()
        .filter(|m| m.idempotency_key == "k7")
        .collect();
    assert_eq!(k7.len(), 1);
    db.record_outbox_failure(k7[0].id).await.unwrap();
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &keys(&["k7"]))
            .await
            .unwrap(),
        0,
        "a claim after a failed delivery is not shortened"
    );
    assert!(db
        .claim_outbox("c", None, 16, 60_000)
        .await
        .unwrap()
        .is_empty());
}

contract_test!(
    outbox_expedite,
    outbox_expedite_frees_only_own_pending_claims
);

// A batch of re-claimed messages (settling polls, claimed before and shortened
// to a second) must not starve a message nobody has claimed yet.
async fn outbox_claim_serves_never_claimed_messages_first(db: &dyn Db) {
    let run = RunId("claim-order-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    for i in 0..3 {
        db.enqueue_outbox(&msg(&run, "launch_step", &format!("old{i}")))
            .await
            .unwrap();
    }
    // Claimed once, claim lapsed at once: claimable again, but not new.
    assert_eq!(db.claim_outbox("a", None, 16, 0).await.unwrap().len(), 3);
    db.enqueue_outbox(&msg(&run, "launch_step", "fresh"))
        .await
        .unwrap();
    let batch = db.claim_outbox("a", None, 2, 60_000).await.unwrap();
    assert_eq!(
        batch
            .iter()
            .map(|m| m.idempotency_key.as_str())
            .collect::<Vec<_>>(),
        vec!["old0", "fresh"],
        "the batch of 2 holds the oldest re-claim and the never-claimed message, in id order"
    );
}

contract_test!(
    outbox_claim_order,
    outbox_claim_serves_never_claimed_messages_first
);

// Neither class starves the other: 40 new intents must not hold back the
// polls of running work, and the polls must not hold back new intents.
async fn outbox_claim_batch_is_shared_between_new_and_lapsed(db: &dyn Db) {
    let run = RunId("claim-fair-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    for i in 0..5 {
        db.enqueue_outbox(&msg(&run, "launch_step", &format!("lapsed{i}")))
            .await
            .unwrap();
    }
    assert_eq!(db.claim_outbox("a", None, 16, 0).await.unwrap().len(), 5);
    for i in 0..40 {
        db.enqueue_outbox(&msg(&run, "launch_step", &format!("fresh{i}")))
            .await
            .unwrap();
    }
    let batch = db.claim_outbox("a", None, 16, 60_000).await.unwrap();
    let key = |m: &OutboxMessage| m.idempotency_key.clone();
    let lapsed = batch
        .iter()
        .filter(|m| key(m).starts_with("lapsed"))
        .count();
    let fresh = batch.iter().filter(|m| key(m).starts_with("fresh")).count();
    assert_eq!(batch.len(), 16);
    assert_eq!(
        (lapsed, fresh),
        (5, 11),
        "lapsed re-claims and fresh intents both served; unused lapsed slots go to fresh"
    );
}

contract_test!(
    outbox_claim_fair,
    outbox_claim_batch_is_shared_between_new_and_lapsed
);

// A delivery that succeeds ends a failure streak: the failed-delivery count
// starts over, so a wake may free the claim again (a claim after a failed
// delivery is the pause before its retry, and a wake leaves it alone).
async fn outbox_clear_failures_resets_the_count_and_frees_wakes(db: &dyn Db) {
    let run = RunId("clear-failures-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    db.enqueue_outbox(&msg(&run, "launch_step", "k1"))
        .await
        .unwrap();
    let id = db.claim_outbox("a", None, 1, 60_000).await.unwrap()[0].id;
    let keys = vec!["k1".to_string()];

    assert_eq!(db.outbox_failures(id).await.unwrap(), 0);
    assert_eq!(db.record_outbox_failure(id).await.unwrap(), 1);
    assert_eq!(db.outbox_failures(id).await.unwrap(), 1);
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &keys)
            .await
            .unwrap(),
        0,
        "a failed delivery holds the claim"
    );

    db.clear_outbox_failures(id).await.unwrap();
    assert_eq!(db.outbox_failures(id).await.unwrap(), 0);
    assert_eq!(
        db.expedite_outbox_claims("a", "launch_step", &keys)
            .await
            .unwrap(),
        1,
        "the streak is over: the wake frees the claim"
    );
    assert_eq!(
        db.record_outbox_failure(id).await.unwrap(),
        1,
        "the count started over from zero"
    );
}

contract_test!(
    outbox_clear_failures,
    outbox_clear_failures_resets_the_count_and_frees_wakes
);

// Re-claims go by the time their claim lapsed, not by id: when a backlog of
// fresh intents leaves the lapsed class a few slots, the running work that
// has waited longest gets them.
async fn outbox_lapsed_claims_go_oldest_lapse_first(db: &dyn Db) {
    let run = RunId("claim-lapse-order-run".into());
    db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    for i in 0..3 {
        db.enqueue_outbox(&msg(&run, "launch_step", &format!("l{i}")))
            .await
            .unwrap();
    }
    let ids: Vec<_> = db
        .claim_outbox("a", None, 16, 0)
        .await
        .unwrap()
        .into_iter()
        .map(|m| m.id)
        .collect();
    assert_eq!(ids.len(), 3);
    // l2 lapsed first, then l1, then l0 (a negative window lapses in the past).
    db.renew_outbox_claim(ids[2], "a", -2_000).await.unwrap();
    db.renew_outbox_claim(ids[1], "a", -1_000).await.unwrap();
    db.renew_outbox_claim(ids[0], "a", 0).await.unwrap();

    let batch = db.claim_outbox("b", None, 2, 60_000).await.unwrap();
    let mut keys: Vec<_> = batch.iter().map(|m| m.idempotency_key.as_str()).collect();
    keys.sort();
    assert_eq!(keys, vec!["l1", "l2"], "l0 lapsed last, so it waits");
}

contract_test!(
    outbox_lapsed_claim_order,
    outbox_lapsed_claims_go_oldest_lapse_first
);

// ---------------------------------------------------------------------------
// The plans of the statements that look for pending messages. Of Postgres
// alone, so not a contract.
// ---------------------------------------------------------------------------

/// `plan` and every node below it.
fn nodes(plan: &serde_json::Value) -> Vec<&serde_json::Value> {
    let below = plan["Plans"].as_array().into_iter().flatten();
    std::iter::once(plan).chain(below.flat_map(nodes)).collect()
}

/// The indexes `plan` reads.
fn indexes(plan: &serde_json::Value) -> Vec<&str> {
    nodes(plan)
        .iter()
        .filter_map(|n| n["Index Name"].as_str())
        .collect()
}

/// Each statement reads `outbox_pending_kind_idx` in the plan Postgres keeps
/// for every value of its parameters, and a claim looks its kind up in it, in
/// the order it needs.
/// Kills: a statement edited so that it no longer repeats the index's
/// predicate; `$4 IS NULL OR kind = $4` back in the claim, which reads the
/// pending messages of every kind.
#[tokio::test]
async fn the_pending_statements_read_the_pending_index() {
    use scarab_db_postgres::sql::outbox::{
        CLAIM_OF_KIND, COUNT_PENDING, OLDEST_PENDING, RUN_HAS_PENDING,
    };
    const INDEX: &str = "outbox_pending_kind_idx";
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    // A few pending messages of two kinds behind many dispatched ones.
    sqlx::raw_sql(
        "INSERT INTO outbox (run_id, kind, payload, idempotency_key, created_at, dispatched_at)
         SELECT 'r' || i % 100, CASE i % 2 WHEN 0 THEN 'launch_step' ELSE 'post_status' END,
                '{}'::jsonb, 'k' || i, 1, CASE WHEN i <= 20000 THEN 2 END
         FROM generate_series(1, 20020) i",
    )
    .execute(&tdb.pool)
    .await
    .unwrap();
    sqlx::raw_sql("ANALYZE outbox")
        .execute(&tdb.pool)
        .await
        .unwrap();

    let mut tx = tdb.pool.begin().await.unwrap();
    sqlx::raw_sql("SET LOCAL enable_seqscan = off; SET LOCAL plan_cache_mode = force_generic_plan")
        .execute(&mut *tx)
        .await
        .unwrap();
    let mut plans = Vec::new();
    for (name, sql, values) in [
        ("claim", CLAIM_OF_KIND, "('a', 16, 60000, 'launch_step')"),
        ("slot", RUN_HAS_PENDING, "('r1', '{launch_step}')"),
        ("count", COUNT_PENDING, ""),
        ("oldest", OLDEST_PENDING, "('{launch_step,post_status}')"),
    ] {
        sqlx::raw_sql(&format!("PREPARE plan_{name} AS {sql}"))
            .execute(&mut *tx)
            .await
            .unwrap();
        let explain = format!("EXPLAIN (FORMAT JSON) EXECUTE plan_{name}{values}");
        let row = sqlx::raw_sql(&explain).fetch_one(&mut *tx).await.unwrap();
        let out: serde_json::Value = sqlx::Row::get(&row, 0);
        plans.push(out[0]["Plan"].clone());
    }
    // The prepared statements outlive the transaction; the pool ends with
    // the test.
    tx.rollback().await.unwrap();

    let [claim, slot, count, oldest] = &plans[..] else {
        unreachable!("one plan per statement")
    };
    assert_eq!(indexes(slot), [INDEX], "{slot:#}");
    assert_eq!(indexes(count), [INDEX], "{count:#}");
    assert_eq!(indexes(oldest), [INDEX], "{oldest:#}");
    let sorts =
        |n: &&serde_json::Value| n["Node Type"].as_str().is_some_and(|t| t.contains("Sort"));
    assert!(!nodes(oldest).iter().any(sorts), "{oldest:#}");
    for class in ["CTE fresh", "CTE lapsed"] {
        let scan = nodes(claim)
            .into_iter()
            .find(|n| n["Subplan Name"] == class)
            .unwrap_or_else(|| panic!("{class} in {claim:#}"));
        assert_eq!(indexes(scan), [INDEX], "{class}: {scan:#}");
        let by_kind = nodes(scan).iter().any(|n| {
            n["Index Cond"]
                .as_str()
                .is_some_and(|c| c.contains("kind = $4"))
        });
        assert!(by_kind, "{class}: {scan:#}");
        if class == "CTE fresh" {
            let sorts = nodes(scan)
                .iter()
                .any(|n| n["Node Type"].as_str().is_some_and(|t| t.contains("Sort")));
            assert!(!sorts, "the index gives the order: {scan:#}");
        }
    }
    tdb.cleanup().await;
}
