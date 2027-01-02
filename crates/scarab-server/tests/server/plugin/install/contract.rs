//! The plugin pages' requests against the server (git-bug a58dadf, flow 4
//! of the 2026-12-05 flow audit).
//!
//! The bodies the install dialog, the upgrade dialog and a link slot's form
//! send live in one fixture both sides read: the UI suite checks the pages
//! build exactly them (`plugin-requests.test.ts`), and this suite posts them
//! in order to a server that enforces step-up, checking the status and
//! whether a passkey was asked. Before an install and each upgrade it sends
//! the page's read (`fetch`) and checks the answer has the `reviewed`
//! values the next body is built from. A case that asks is then confirmed with the
//! admin's passkey and sent again.
//!
//! Real Postgres (skipped without `SCARAB_TEST_DATABASE_URL`); the forge a
//! manifest is read from is a `StaticFetcher` serving the fixture's
//! manifests.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::Value;

use scarab_db_postgres::PostgresDb;
use scarab_identity::{Role, Scope};
use scarab_plugin::PluginStore;
use scarab_server::test_support::{manifest_sha256, StaticFetcher};
use scarab_webauthn::soft::SoftPasskey;

use crate::common::migrated_db;
use crate::step_up_harness::*;

/// The plugin pages' request bodies, with what each is built from.
const CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ui/scarab-web-ui/src/fixtures/plugin-requests.json"
));

fn contract() -> Value {
    serde_json::from_str(CONTRACT).expect("the fixture is JSON")
}

/// An org admin signed in from a browser with a passkey enrolled, and no
/// window open.
async fn signed_in_admin(h: &Harness) -> (Sess, SoftPasskey) {
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    (s, soft)
}

/// Send `body` to `uri` as the case `case` says: refused with a step-up
/// when it asks for one (then confirmed and sent again), and answered with
/// its status.
async fn send(
    h: &Harness,
    s: &Sess,
    soft: &mut SoftPasskey,
    method: &str,
    uri: &str,
    case: &Value,
) -> Value {
    let name = case["name"].as_str().unwrap_or("install");
    let (st, b) = h.cookie(method, uri, Some(case["body"].clone()), s).await;
    if case["step_up"] == true {
        assert!(
            is_step_up(st, &b),
            "{name}: the fixture says a passkey is asked; got {st}: {b}"
        );
        let (st, conf) = h.answer(s, soft, &b["challenge"]).await;
        assert_eq!(st, StatusCode::OK, "{name}: {conf}");
        let (st, b) = h.cookie(method, uri, Some(case["body"].clone()), s).await;
        assert_eq!(st.as_u16(), case["status"], "{name}: {b}");
        b
    } else {
        assert!(
            !is_step_up(st, &b),
            "{name}: the fixture says no passkey is asked; got {b}"
        );
        assert_eq!(st.as_u16(), case["status"], "{name}: {b}");
        b
    }
}

/// Every field of `want` is in `answer` with the same value; a `null` in
/// `want` also matches a field `answer` leaves out. Arrays and scalars
/// compare whole.
fn assert_has(answer: &Value, want: &Value, at: &str) {
    match want {
        Value::Object(fields) => {
            for (k, v) in fields {
                assert_has(
                    answer.get(k).unwrap_or(&Value::Null),
                    v,
                    &format!("{at}.{k}"),
                );
            }
        }
        _ => assert_eq!(answer, want, "{at}"),
    }
}

/// The read before an install or an upgrade (`case["fetch"]["body"]` to
/// `uri`): it stores nothing and asks for no passkey, and its answer has the
/// `reviewed` values the page builds the next body from. A renamed field
/// (`current_manifest_sha256`, say) fails here, where the page would send
/// `undefined`.
async fn read_for_review(h: &Harness, s: &Sess, uri: &str, case: &Value) -> Value {
    let name = case["name"].as_str().unwrap_or("install");
    let (st, b) = h
        .cookie("POST", uri, Some(case["fetch"]["body"].clone()), s)
        .await;
    assert_eq!(st, StatusCode::OK, "{name}: read: {b}");
    assert_has(&b, &case["reviewed"], &format!("{name}.reviewed"));
    b
}

#[tokio::test]
async fn the_plugin_pages_requests_do_what_the_fixture_says() {
    let fx = contract();
    // Each hash the bodies carry is the hash of the manifest it names: a
    // manifest edited without its hash fails here, not as a 409 below.
    let fetcher = Arc::new(StaticFetcher::new());
    for m in fx["manifests"].as_array().unwrap() {
        let file = m["manifest"].to_string();
        assert_eq!(
            m["manifest_sha256"].as_str().unwrap(),
            manifest_sha256(&file),
            "the fixture's manifest_sha256 for {} is not its manifest's hash",
            m["source"]
        );
        fetcher.serve(m["source"].as_str().unwrap(), &file);
    }

    let Some(tdb) = migrated_db().await else {
        return;
    };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let (plugins, f) = (pg.clone(), fetcher.clone());
    let h = harness_with(move |st| {
        st.with_plugins(
            plugins,
            scarab_server::plugin::policy::PluginPolicy {
                enabled: true,
                namespace: "scarab-plugins".into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_library_fetcher(f)
    });
    let (s, mut soft) = signed_in_admin(&h).await;
    let org = fx["org"].as_str().unwrap();

    let install = &fx["install"];
    read_for_review(&h, &s, &format!("/v1/orgs/{org}/plugin-fetch"), install).await;
    let installed = send(
        &h,
        &s,
        &mut soft,
        "POST",
        &format!("/v1/orgs/{org}/plugins"),
        install,
    )
    .await;
    let name = installed["name"].as_str().unwrap().to_string();
    assert_eq!(installed["config"], install["body"]["config"]);

    for case in fx["links"].as_array().unwrap() {
        let slot = case["slot"].as_str().unwrap();
        let b = send(
            &h,
            &s,
            &mut soft,
            "PUT",
            &format!("/v1/orgs/{org}/plugins/{name}/links/{slot}"),
            case,
        )
        .await;
        let sent = case["body"]["base_url"].as_str().unwrap();
        let bound = b["binding"]["base_url"].as_str().unwrap();
        assert_eq!(
            bound.trim_end_matches('/'),
            sent.trim_end_matches('/'),
            "{}: {b}",
            case["name"]
        );
    }

    for case in fx["upgrades"].as_array().unwrap() {
        let read = read_for_review(
            &h,
            &s,
            &format!("/v1/orgs/{org}/plugins/{name}/upgrade-fetch"),
            case,
        )
        .await;
        assert_eq!(
            read["needs_step_up"], case["step_up"],
            "{}: the review says whether the upgrade asks for a passkey",
            case["name"]
        );
        let b = send(
            &h,
            &s,
            &mut soft,
            "POST",
            &format!("/v1/orgs/{org}/plugins/{name}/upgrade"),
            case,
        )
        .await;
        let row = pg.installation(org, &name).await.unwrap().unwrap();
        assert_eq!(row.image, case["body"]["image"].as_str().unwrap());
        assert_eq!(
            row.manifest_sha256,
            case["body"]["manifest_sha256"].as_str().unwrap()
        );
        assert_eq!(b["image"], case["body"]["image"], "{}", case["name"]);
    }
    tdb.cleanup().await;
}

/// The Argo CD fixture's hash and a step credential manifest's, as
/// da90f4660 computed them, before an exchange could declare a `host` or
/// `response_headers`. An installation records its manifest's hash, and an
/// upgrade is reviewed against it. The constants were computed without the
/// new code: the fields in the order da90f4660's structs declare them, by a
/// script that also gives both hashes of the pages' fixture above; then
/// `printf '%s' "$FILE" | shasum -a 256`.
///
/// Kills: a new field written as `null` or `[]` when it is absent, so every
/// installed manifest looks changed.
#[test]
fn a_manifest_without_the_new_fields_keeps_its_hash_and_its_review() {
    const FILE: &str = concat!(
        r#"{"plugin":"cloud-sessions","#,
        r#""capabilities":["use_connection","provide_step_credentials"],"#,
        r#""connections":[{"name":"sessions","auth_schemes":["none"],"read_rules":[]}],"#,
        r#""config_keys":[],"extensions":[{"point":"step_credential","#,
        r#""settings":{"profile":{"pattern":"[a-z]+","optional":true},"#,
        r#""role":{"pattern":"role/[a-z0-9-]+"}},"#,
        r#""exchange":{"connection":"sessions","requests":{"create_session":"#,
        r#"{"method":"POST","path":"/sessions","headers":{"x-cert":"issued_certificate","#,
        r#""x-date":{"pattern":"[0-9]{8}T[0-9]{6}Z"}},"#,
        r#""body":{"durationSeconds":{"constant":900},"roleArn":{"setting":"role"}}}}},"#,
        r#""env":{"CLOUD_CREDENTIALS_URI":"credential_server_url","#,
        r#""CLOUD_ROLE":{"setting":"role"}}}]}"#,
    );
    let manifest: scarab_plugin::PluginManifest = serde_json::from_str(FILE).unwrap();
    assert_eq!(serde_json::to_string(&manifest).unwrap(), FILE);
    assert_eq!(
        manifest_sha256(FILE),
        "c922777c01dd0304f191ce6bf9094da6a7601e706028d05d51eda310dfed9b72"
    );
    assert_eq!(
        manifest_sha256(scarab_server::test_support::ARGOCD_MANIFEST),
        "c2104f997f081b1aa22df59ba433ec89dafc3dfb7c0be2a9bdd1a6061bb2b6ad"
    );
    assert_eq!(
        manifest.step_credential().unwrap().describe(),
        [
            r#"setting profile (optional) matches "[a-z]+""#,
            r#"setting role matches "role/[a-z0-9-]+""#,
            concat!(
                "exchange create_session: POST /sessions on connection sessions",
                "; header x-cert = the issued certificate",
                r#"; header x-date = pattern "[0-9]{8}T[0-9]{6}Z""#,
                r#"; body "durationSeconds" = 900; body "roleArn" = setting role"#,
            ),
            "env CLOUD_CREDENTIALS_URI = the credential server's address",
            "env CLOUD_ROLE = setting role",
        ]
    );
}
