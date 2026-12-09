//! Step credential exchanges (ADR-0090, migration 0138) against real
//! Postgres: the passthrough call budget is counted in the row, so every
//! replica sees one count. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::fresh_db;
use scarab_cloud_identity::signing::CredentialStep;
use scarab_cloud_identity::{
    exchange_token_sha256, CloudIdentityId, CloudIdentityName, StepCredentialExchange,
    StepCredentialExchangeStore, MAX_EXCHANGE_PASSTHROUGH_CALLS,
};
use scarab_db_postgres::PostgresDb;

/// Kills: a budget kept in one replica's memory, or none, so one exchange
/// token drives any number of calls with the certificate core issued.
#[tokio::test]
async fn an_exchange_spends_its_passthrough_calls_once_each() {
    let Some(tdb) = fresh_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let token = exchange_token_sha256("token");
    db.start_exchange(
        &StepCredentialExchange {
            token_sha256: token.clone(),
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

    // Another installation, and an expired exchange, spend nothing.
    assert!(db
        .spend_passthrough_call(&token, "pi-other", 2_000)
        .await
        .unwrap()
        .is_none());
    assert!(db
        .spend_passthrough_call(&token, "pi-aws", 61_000)
        .await
        .unwrap()
        .is_none());
    for _ in 0..MAX_EXCHANGE_PASSTHROUGH_CALLS {
        assert!(db
            .spend_passthrough_call(&token, "pi-aws", 2_000)
            .await
            .unwrap()
            .is_some());
    }
    assert!(db
        .spend_passthrough_call(&token, "pi-aws", 2_000)
        .await
        .unwrap()
        .is_none());
    // The exchange is still open: the sign route and the refusal read it.
    assert!(db
        .open_exchange(&token, "pi-aws", 2_000)
        .await
        .unwrap()
        .is_some());
    tdb.cleanup().await;
}
