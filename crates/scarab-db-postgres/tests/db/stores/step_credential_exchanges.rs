//! Step credential exchanges (ADR-0090, migration 0138) against real
//! Postgres: the call budget is counted in the row, so every replica sees
//! one count. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::fresh_db;
use scarab_cloud_identity::signing::CredentialStep;
use scarab_cloud_identity::{
    exchange_token_sha256, CarriedStrings, CloudIdentityId, CloudIdentityName,
    StepCredentialExchange, StepCredentialExchangeStore, MAX_EXCHANGE_CALLS,
    MAX_EXCHANGE_RESPONSE_STRINGS,
};
use scarab_db_postgres::PostgresDb;

/// Exchange `token` of installation `pi-aws`, open from 1 000 to 61 000 ms.
async fn start(db: &PostgresDb, token: &str) {
    db.start_exchange(
        &StepCredentialExchange {
            token_sha256: token.to_string(),
            installation_id: "pi-aws".into(),
            identity_id: CloudIdentityId::from_random_bytes([7; 24]),
            identity_name: CloudIdentityName::parse("deploy").unwrap(),
            step: CredentialStep {
                org: "acme".into(),
                project: "web".into(),
                environment: None,
                run_id: "r1".into(),
                attempt: "a1".into(),
                step_id: "s1".into(),
            },
            settings: serde_json::Map::new(),
            certificate_der: None,
            created_at: 1_000,
            expires_at: 61_000,
        },
        1_000,
    )
    .await
    .unwrap();
}

/// Kills: response strings lost between the broker's replica and the one
/// that ends the exchange, recorded for another installation or past
/// expiry, or recorded without a bound.
#[tokio::test]
async fn an_exchange_keeps_the_strings_its_responses_carried() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let token = exchange_token_sha256("token");
    start(&db, &token).await;
    let hash = |i: usize| exchange_token_sha256(&format!("s{i}"));
    assert!(db
        .record_exchange_response_strings(&token, "pi-aws", &[hash(0), hash(1)], 2_000)
        .await
        .unwrap());
    assert!(
        !db.record_exchange_response_strings(&token, "pi-other", &[hash(10_000)], 2_000)
            .await
            .unwrap(),
        "another installation: nothing recorded, and it says so"
    );
    assert!(
        !db.record_exchange_response_strings(&token, "pi-aws", &[hash(10_001)], 61_000)
            .await
            .unwrap(),
        "expired: nothing recorded, and it says so"
    );
    // A repeat is kept once, and nothing past the cap is kept.
    let many: Vec<String> = (1..MAX_EXCHANGE_RESPONSE_STRINGS + 10).map(hash).collect();
    assert!(db
        .record_exchange_response_strings(&token, "pi-aws", &many, 2_000)
        .await
        .unwrap());
    let kept = db.end_exchange(&token).await.unwrap().expect("open");
    let all: Vec<String> = (0..MAX_EXCHANGE_RESPONSE_STRINGS).map(hash).collect();
    assert_eq!(
        kept,
        all.into_iter().collect::<CarriedStrings>(),
        "the first 256, each once"
    );
    assert!(db.end_exchange(&token).await.unwrap().is_none(), "gone");
    tdb.cleanup().await;
}

/// Kills: a budget kept in one replica's memory, or none, so one exchange
/// token drives any number of calls with the certificate core issued.
#[tokio::test]
async fn an_exchange_token_takes_a_bounded_number_of_calls() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let token = exchange_token_sha256("token");
    start(&db, &token).await;

    // Another installation's call, and a call after expiry, count nothing.
    assert!(db
        .open_exchange(&token, "pi-other", 2_000)
        .await
        .unwrap()
        .is_none());
    assert!(db
        .open_exchange(&token, "pi-aws", 61_000)
        .await
        .unwrap()
        .is_none());
    for _ in 0..MAX_EXCHANGE_CALLS {
        assert!(db
            .open_exchange(&token, "pi-aws", 2_000)
            .await
            .unwrap()
            .is_some());
    }
    assert!(db
        .open_exchange(&token, "pi-aws", 2_000)
        .await
        .unwrap()
        .is_none());
    tdb.cleanup().await;
}
