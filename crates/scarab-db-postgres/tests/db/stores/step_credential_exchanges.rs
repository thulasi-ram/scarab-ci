//! Step credential exchanges (ADR-0090, migrations 0138 and 0170) against real
//! Postgres: the call budget is counted in the row, so every replica sees
//! one count. Skips cleanly when `SCARAB_TEST_DATABASE_URL` is
//! unset.

use crate::common::migrated_db;
use scarab_cloud_identity::signing::{CredentialEnvironment, CredentialStep};
use scarab_cloud_identity::{
    exchange_token_sha256, CarriedStrings, CloudIdentityId, CloudIdentityName,
    CloudIdentityTargetName, CloudRefusal, StepCredentialExchange, StepCredentialExchangeStore,
    MAX_EXCHANGE_CALLS, MAX_EXCHANGE_RESPONSE_STRINGS,
};
use scarab_db_postgres::PostgresDb;
use scarab_project::EnvironmentId;

/// Exchange `token` of installation `pi-aws`, open from 1 000 to 61 000 ms.
async fn start(db: &PostgresDb, token: &str) {
    start_for(db, token, None, None, CredentialEnvironment::None).await
}

/// [`start`], for a Step of the repository with the forge's id
/// `repository_id`, the identity's target `target`, and `environment`.
async fn start_for(
    db: &PostgresDb,
    token: &str,
    repository_id: Option<u64>,
    target: Option<&str>,
    environment: CredentialEnvironment,
) {
    db.start_exchange(
        &StepCredentialExchange {
            token_sha256: token.to_string(),
            installation_id: "pi-aws".into(),
            identity_id: CloudIdentityId::from_random_bytes([7; 24]),
            identity_name: CloudIdentityName::parse("deploy").unwrap(),
            target: target.map(|t| CloudIdentityTargetName::parse(t).unwrap()),
            step: CredentialStep {
                org: "acme".into(),
                project: "web".into(),
                repository_id,
                environment,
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

/// The replica that signs reads the repository id and the target the launch
/// wrote. Kills: one lost on the way, or one made up for a repository or an
/// identity that has none.
#[tokio::test]
async fn an_exchange_keeps_the_repository_id_and_the_target() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    for (name, id, target) in [
        ("with", Some(9_007_199_254_740_993), Some("data")),
        ("without", None, None),
    ] {
        let token = exchange_token_sha256(name);
        start_for(&db, &token, id, target, CredentialEnvironment::None).await;
        let open = db
            .open_exchange(&token, "pi-aws", 2_000)
            .await
            .unwrap()
            .expect("open");
        assert_eq!(open.step.repository_id, id, "{name}");
        assert_eq!(open.target.as_ref().map(|t| t.as_str()), target, "{name}");
    }
    tdb.cleanup().await;
}

/// ADR 0107: the replica that signs reads what the launch decided the
/// certificate says of the Environment. For an identity usable before approval
/// a server from before migration 0182, which reads `environment_id` and
/// `environment_name`, finds none there and signs `none`.
/// Kills: the plain id where such a server reads it, which would sign that the
/// Environment admitted a Step nobody approved; and a row that says both.
#[tokio::test]
async fn an_exchange_before_approval_keeps_its_environment_from_an_older_server() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let id = EnvironmentId::from_random_bytes([3; 24]);
    let admitted = CredentialEnvironment::Admitted {
        id: id.clone(),
        name: "prod".into(),
    };
    let before = CredentialEnvironment::BeforeApproval { id: id.clone() };
    for (name, environment, older_reads) in [
        ("admitted", admitted, Some(id.to_string())),
        ("before", before, None),
        ("none", CredentialEnvironment::None, None),
    ] {
        let token = exchange_token_sha256(name);
        start_for(&db, &token, None, None, environment.clone()).await;
        let open = db.open_exchange(&token, "pi-aws", 2_000).await.unwrap();
        assert_eq!(open.expect("open").step.environment, environment);
        let older: (Option<String>, Option<String>) = sqlx::query_as(
            "SELECT environment_id, environment_name FROM step_credential_exchanges
             WHERE token_sha256 = $1",
        )
        .bind(&token)
        .fetch_one(&tdb.pool)
        .await
        .unwrap();
        let older_name = older_reads.as_ref().map(|_| "prod".to_string());
        assert_eq!(older, (older_reads, older_name), "{name}");
    }
    let both = sqlx::query(
        "UPDATE step_credential_exchanges
         SET environment_id = before_approval_environment_id, environment_name = 'prod'
         WHERE before_approval_environment_id IS NOT NULL",
    )
    .execute(&tdb.pool)
    .await
    .expect_err("refused");
    assert!(
        both.to_string()
            .contains("step_credential_exchanges_one_environment"),
        "{both}"
    );
    tdb.cleanup().await;
}

/// Kills: response strings lost between the broker's replica and the one
/// that ends the exchange, recorded for another installation or past
/// expiry, or recorded without a bound.
#[tokio::test]
async fn an_exchange_keeps_the_strings_its_responses_carried() {
    let Some(tdb) = migrated_db().await else {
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
        kept.carried,
        all.into_iter().collect::<CarriedStrings>(),
        "the first 256, each once"
    );
    assert!(db.end_exchange(&token).await.unwrap().is_none(), "gone");
    tdb.cleanup().await;
}

/// The cloud's last answer, when it was no success: a later refusal replaces
/// it and a success takes it away.
///
/// Kills: a launch that succeeds at the second request and then reads as
/// refused; a refusal recorded for another installation or past expiry.
#[tokio::test]
async fn an_exchange_keeps_the_clouds_last_answer_when_it_was_a_refusal() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let db = PostgresDb::with_pool(tdb.pool.clone());
    db.migrate().await.unwrap();
    let refusal = |status: u16, error_type: Option<&str>| CloudRefusal {
        status,
        error_type: error_type.map(String::from),
    };
    let denied = refusal(403, Some("AccessDenied"));
    let throttled = refusal(429, None);
    let token = exchange_token_sha256("token");
    // Each: the answers in order, `None` for a success, and what is kept.
    for (answers, kept) in [
        (vec![], None),
        (vec![Some(&denied)], Some(&denied)),
        (vec![Some(&denied), Some(&throttled)], Some(&throttled)),
        (vec![Some(&denied), None], None),
        (vec![None, Some(&denied)], Some(&denied)),
    ] {
        start(&db, &token).await;
        for answer in &answers {
            match answer {
                Some(refusal) => db
                    .record_exchange_refusal(&token, "pi-aws", refusal, 2_000)
                    .await
                    .unwrap(),
                None => assert!(db
                    .record_exchange_response_strings(&token, "pi-aws", &[], 2_000)
                    .await
                    .unwrap()),
            }
        }
        for (installation, now) in [("pi-other", 2_000), ("pi-aws", 61_000)] {
            db.record_exchange_refusal(&token, installation, &refusal(500, None), now)
                .await
                .unwrap();
        }
        let ended = db.end_exchange(&token).await.unwrap().expect("open");
        assert_eq!(ended.refusal.as_ref(), kept, "{answers:?}");
    }
    tdb.cleanup().await;
}

/// Kills: a budget kept in one replica's memory, or none, so one exchange
/// token drives any number of calls with the certificate core issued.
#[tokio::test]
async fn an_exchange_token_takes_a_bounded_number_of_calls() {
    let Some(tdb) = migrated_db().await else {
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
