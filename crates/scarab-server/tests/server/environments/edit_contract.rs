//! The web UI's secret writes and Environment edits against the server
//! (git-bug a58dadf), and a Save from a stale form (flow audit B15; the
//! privilege grant and overlay removal, flow audit 0.14.0 M8).
//!
//! The requests live in one fixture both sides read: the UI suite checks the
//! manage page, the overlay dialog, the grant form and the New secret
//! dialog build and send
//! exactly them (`environment-requests.test.ts`), and this suite reads the
//! fixture's `stored` Environment back, posts the requests with the content
//! type and precondition the UI sends, and asserts the outcome and whether a
//! step-up is asked.
//!
//! The Environment governance runs on a real Postgres store (skipped without
//! `SCARAB_TEST_DATABASE_URL`), as in `auth/step_up/conditional.rs`.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::Value;
use tower::ServiceExt;

use scarab_db_postgres::PostgresDb;
use scarab_identity::{Role, Scope};
use scarab_project::{
    EnvironmentGovernanceChange, EnvironmentGovernanceStore, EnvironmentProjectEligibility,
    EnvironmentProjectOverlay, EnvironmentProjectPrivilegeGrant, EnvironmentProtectionRules,
    ImageGrant, NewEnvironmentProjectEligibility, OrgEnvironment, OrgEnvironmentStore,
};
use scarab_webauthn::soft::SoftPasskey;

use crate::common::{migrated_db, TestDb};
use crate::step_up_harness::*;

/// The UI's requests, one per edit.
const CONTRACT: &str = include_str!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../ui/scarab-web-ui/src/fixtures/environment-requests.json"
));

/// Every case this suite has an expectation for.
const CASES: &[&str] = &[
    "details",
    "baseline-tightened",
    "baseline-loosened",
    "eligibility-widened",
    "overlay-created",
    "secret",
    "secret-repo",
    "grant-created",
    "grant-narrowed",
    "overlay-removed",
];

fn contract() -> Value {
    serde_json::from_str(CONTRACT).expect("the fixture is JSON")
}

fn case(name: &str) -> Value {
    contract()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("the fixture has a `{name}` case"))
        .clone()
}

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|s| s.as_str().unwrap().to_string())
        .collect()
}

struct Stack {
    h: Harness,
    pg: Arc<PostgresDb>,
    tdb: TestDb,
}

/// An enforcing harness over Postgres governance holding the fixture's
/// `stored` Environment in `acme`.
async fn stack() -> Option<Stack> {
    let tdb = migrated_db().await?;
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    pg.put_org_environment(&OrgEnvironment {
        id: scarab_testkit::environment_id_for("acme", "prod"),
        org: "acme".into(),
        name: "prod".into(),
        display_name: None,
        description: String::new(),
        protection: Default::default(),
        eligibility: Default::default(),
        created_at: 0,
        updated_at: 0,
        updated_by: "seed".into(),
    })
    .await
    .unwrap();
    let stored = &contract()["stored"];
    let rules = EnvironmentProtectionRules {
        approvers: strings(&stored["protection"]["approvers"]),
        allowed_refs: strings(&stored["protection"]["allowed_refs"]),
        ..Default::default()
    };
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &rules,
            expected: None,
        },
        "seed",
        0,
        None,
    )
    .await
    .unwrap();
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Eligibility {
            org: "acme",
            environment: "prod",
            eligibility: &NewEnvironmentProjectEligibility::parse(
                EnvironmentProjectEligibility::Projects(strings(
                    &stored["eligibility"]["projects"],
                )),
            )
            .unwrap(),
            expected: None,
        },
        "seed",
        0,
        None,
    )
    .await
    .unwrap();
    let envs = pg.clone();
    let gov = pg.clone();
    let h = harness_with(move |st| {
        st.with_org_environments(envs)
            .with_environment_governance(gov)
    });
    Some(Stack { h, pg, tdb })
}

/// Project `web`'s overlay in `prod`, as the fixture's `seed: overlay`
/// names it.
async fn seed_overlay(pg: &PostgresDb, approvers: &[&str]) {
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectOverlay {
            overlay: &EnvironmentProjectOverlay {
                org: "acme".into(),
                environment: "prod".into(),
                project: "web".into(),
                rules: EnvironmentProtectionRules {
                    approvers: approvers.iter().map(|a| a.to_string()).collect(),
                    ..Default::default()
                },
            },
            expected: None,
        },
        "bob",
        1,
        None,
    )
    .await
    .unwrap();
}

/// Project `web`'s privilege grant in `prod`, as the fixture's `seed:
/// grant` names it, with `digests` privileged.
async fn seed_grant(pg: &PostgresDb, digests: &[&str]) {
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectPrivilegeGrant {
            grant: &EnvironmentProjectPrivilegeGrant {
                org: "acme".into(),
                environment: "prod".into(),
                project: "web".into(),
                privileged_images: digests
                    .iter()
                    .map(|d| ImageGrant {
                        image_digest: d.to_string(),
                        privileged: true,
                        capabilities: vec![],
                    })
                    .collect(),
                permit_k8s_overlay: true,
            },
            expected: None,
        },
        "bob",
        1,
        None,
    )
    .await
    .unwrap();
}

/// Project `web`'s grant tag, as the Environment page's project list
/// carries it.
async fn grant_tag(h: &Harness, s: &Sess) -> String {
    let (status, list) = h
        .cookie("GET", "/v1/orgs/acme/environments/prod/projects", None, s)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list.as_array()
        .unwrap()
        .iter()
        .find(|p| p["project"] == "web")
        .unwrap()["privilege_grant_etag"]
        .as_str()
        .unwrap()
        .to_string()
}

/// Project `web`'s overlay tag, as the repository's Environments list
/// carries it.
async fn overlay_tag(h: &Harness, s: &Sess) -> String {
    let (status, list) = h
        .cookie("GET", "/v1/repos/acme/web/environments", None, s)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    list.as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "prod")
        .unwrap()["overlay_etag"]
        .as_str()
        .unwrap()
        .to_string()
}

/// The tag case `c` is sent with: its seeded record's, else the
/// Environment's.
async fn case_tag(h: &Harness, s: &Sess, c: &Value) -> String {
    match c["seed"].as_str() {
        Some("overlay") => overlay_tag(h, s).await,
        Some("grant") => grant_tag(h, s).await,
        _ => environment_tag(h, s).await,
    }
}

/// An org admin in a browser with a passkey enrolled and no window open.
async fn admin(h: &Harness) -> (Sess, SoftPasskey) {
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    (s, soft)
}

/// The Environment's `ETag`, as the manage page reads it.
async fn environment_tag(h: &Harness, s: &Sess) -> String {
    let resp = h
        .app
        .clone()
        .oneshot(cookie_req(
            "GET",
            "/v1/orgs/acme/environments/prod",
            None,
            s,
        ))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.headers()["etag"].to_str().unwrap().to_string()
}

/// Send the fixture's `request` with the content type and the precondition
/// the UI sends (`tag` for `if_match`): the status, the body, and the `ETag`
/// answered.
async fn send(
    h: &Harness,
    s: &Sess,
    request: &Value,
    tag: &str,
) -> (StatusCode, Value, Option<String>) {
    let mut req = cookie_req(
        request["method"].as_str().unwrap(),
        request["path"].as_str().unwrap(),
        request.get("body").cloned(),
        s,
    );
    // The content type the fixture names, as the UI sends it.
    req.headers_mut().remove("content-type");
    if let Some(t) = request["content_type"].as_str() {
        req.headers_mut().insert(
            "content-type",
            axum::http::HeaderValue::from_str(t).unwrap(),
        );
    }
    let header = match request["precondition"].as_str() {
        Some("if_match") => Some(("if-match", tag.to_string())),
        Some("if_none_match") => Some(("if-none-match", "*".to_string())),
        None => None,
        Some(other) => panic!("unknown precondition `{other}`"),
    };
    if let Some((name, value)) = header {
        req.headers_mut()
            .insert(name, axum::http::HeaderValue::from_str(&value).unwrap());
    }
    let resp = h.app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let etag = resp
        .headers()
        .get("etag")
        .map(|v| v.to_str().unwrap().to_string());
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body, etag)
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

/// The manage page builds its form, and so every request below, from
/// `GET /v1/orgs/acme/environments/prod`: the fixture's `stored` is what
/// that answers. A renamed field (`wait_timer_s`, say) fails here, where the
/// UI would build its body from `undefined`.
#[tokio::test]
async fn the_stored_environment_is_what_the_manage_page_reads() {
    let Some(stack) = stack().await else { return };
    let h = &stack.h;
    let (s, _soft) = admin(h).await;
    let (status, body) = h
        .cookie("GET", "/v1/orgs/acme/environments/prod", None, &s)
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_has(&body, &contract()["stored"], "stored");
    stack.tdb.cleanup().await;
}

#[tokio::test]
async fn every_case_in_the_fixture_has_an_expectation_here() {
    let names: Vec<String> = contract()["cases"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, CASES, "change both sides together");
}

/// Each request the UI sends, against the Environment it was read from:
/// admitted, or refused with a step-up naming what loosens.
#[tokio::test]
async fn each_ui_request_has_the_outcome_and_step_up_the_fixture_names() {
    for name in CASES {
        let Some(stack) = stack().await else { return };
        let h = &stack.h;
        let (s, mut soft) = admin(h).await;
        let c = case(name);
        match c["seed"].as_str() {
            Some("overlay") => seed_overlay(&stack.pg, &["dave"]).await,
            Some("grant") => seed_grant(&stack.pg, &["sha256:abc"]).await,
            None => {}
            Some(other) => panic!("{name}: unknown seed `{other}`"),
        }
        let tag = case_tag(h, &s, &c).await;
        let (status, body, etag) = send(h, &s, &c["request"], &tag).await;
        let expect = &c["expect"];
        assert_eq!(
            status.as_u16() as u64,
            expect["status"].as_u64().unwrap(),
            "{name}: {body}"
        );
        assert_eq!(
            is_step_up(status, &body),
            expect["step_up"].as_bool().unwrap(),
            "{name}: {body}"
        );
        if let Some(change) = expect["change"].as_str() {
            let changes = body["summary"]["changes"].to_string();
            assert!(
                changes.contains(change),
                "{name}: want `{change}` in {changes}"
            );
        }
        // A Save sends its writes in turn: each answer carries the tag the
        // next one is sent with.
        if status == StatusCode::OK {
            assert!(etag.is_some(), "{name}: no ETag in the answer");
        }
        // A crown jewel is refused before its body is read: with a window
        // open the same request must be admitted, so its shape is checked.
        if is_step_up(status, &body) {
            h.open_window(&s, &mut soft).await;
            let tag = case_tag(h, &s, &c).await;
            let (status, body, _) = send(h, &s, &c["request"], &tag).await;
            assert!(
                status.is_success(),
                "{name} with a window open: {status} {body}"
            );
        }
        stack.tdb.cleanup().await;
    }
}

/// The finding's scenario. Admin A opens `prod`; admin B then adds approver
/// carol. A, with a step-up window open from something else, ticks
/// "Require a reason" and saves: A's baseline still lists only amy and bob.
/// Sent with the tag A read, it is refused (412) and carol stays; nothing
/// else on the page saves either. Without the precondition the same body
/// would have removed carol under the open window.
#[tokio::test]
async fn a_save_from_a_form_read_before_another_admins_change_is_refused() {
    let Some(stack) = stack().await else { return };
    let (h, pg) = (&stack.h, &stack.pg);
    let (s, mut soft) = admin(h).await;
    let read = environment_tag(h, &s).await;

    // B adds carol: a tightening, so no step-up.
    let b_rules = EnvironmentProtectionRules {
        approvers: vec!["amy".into(), "bob".into(), "carol".into()],
        allowed_refs: vec!["refs/heads/main".into()],
        ..Default::default()
    };
    let current = pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .unwrap();
    pg.change_environment_governance(
        EnvironmentGovernanceChange::Baseline {
            org: "acme",
            environment: "prod",
            rules: &b_rules,
            expected: Some(&current.protection),
        },
        "bob",
        1,
        None,
    )
    .await
    .unwrap();

    h.open_window(&s, &mut soft).await;
    for name in ["baseline-tightened", "eligibility-widened", "details"] {
        let (status, body, _) = send(h, &s, &case(name)["request"], &read).await;
        assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{name}: {body}");
        assert!(
            body.to_string().contains("reload"),
            "{name}: the refusal says to reload: {body}"
        );
    }
    let stored = pg
        .get_org_environment("acme", "prod")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(stored.protection.approvers, b_rules.approvers);
    assert!(!stored.protection.require_reason);
    assert_eq!(
        stored.eligibility,
        EnvironmentProjectEligibility::Projects(vec!["web".into()])
    );

    // Read again, the same edit saves.
    let fresh = environment_tag(h, &s).await;
    let mut request = case("baseline-tightened")["request"].clone();
    request["body"]["approvers"] = serde_json::json!(["amy", "bob", "carol"]);
    let (status, body, _) = send(h, &s, &request, &fresh).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    stack.tdb.cleanup().await;
}

/// The overlay dialog read "no overlay"; another admin then made one. The
/// dialog's create (`If-None-Match: *`) is refused and theirs stays.
#[tokio::test]
async fn an_overlay_made_after_the_dialog_read_none_is_not_replaced() {
    let Some(stack) = stack().await else { return };
    let (h, pg) = (&stack.h, &stack.pg);
    let (s, _soft) = admin(h).await;
    let theirs = EnvironmentProtectionRules {
        approvers: vec!["dave".into()],
        ..Default::default()
    };
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectOverlay {
            overlay: &EnvironmentProjectOverlay {
                org: "acme".into(),
                environment: "prod".into(),
                project: "web".into(),
                rules: theirs.clone(),
            },
            expected: None,
        },
        "bob",
        1,
        None,
    )
    .await
    .unwrap();

    let (status, body, _) = send(h, &s, &case("overlay-created")["request"], "").await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    let overlay = pg
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .unwrap()
        .overlay
        .unwrap();
    assert_eq!(overlay.rules.approvers, theirs.approvers);

    // The repository's Environments list carries the tag to replace it with.
    let (status, list) = h
        .cookie("GET", "/v1/repos/acme/web/environments", None, &s)
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let tag = list
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["name"] == "prod")
        .unwrap()["overlay_etag"]
        .as_str()
        .unwrap()
        .to_string();
    let mut request = case("overlay-created")["request"].clone();
    request["precondition"] = Value::String("if_match".into());
    request["body"]["approvers"] = serde_json::json!(["dave", "carol"]);
    let (status, body, _) = send(h, &s, &request, &tag).await;
    assert_eq!(status, StatusCode::OK, "{body}");

    stack.tdb.cleanup().await;
}

/// The overlay dialog filled from a list that shows the overlay and no
/// `overlay_etag` (served by an older replica during a rolling upgrade)
/// sends no precondition, and the replace is admitted as before tags. With
/// `If-None-Match: *` it would be refused 412 with nobody else writing.
#[tokio::test]
async fn an_overlay_listed_without_its_tag_is_replaced_with_no_precondition() {
    let Some(stack) = stack().await else { return };
    let (h, pg) = (&stack.h, &stack.pg);
    let (s, _soft) = admin(h).await;
    pg.change_environment_governance(
        EnvironmentGovernanceChange::ProjectOverlay {
            overlay: &EnvironmentProjectOverlay {
                org: "acme".into(),
                environment: "prod".into(),
                project: "web".into(),
                rules: EnvironmentProtectionRules {
                    approvers: vec!["dave".into()],
                    ..Default::default()
                },
            },
            expected: None,
        },
        "amy",
        1,
        None,
    )
    .await
    .unwrap();
    // A tightening of dave's overlay, so no step-up is asked.
    let mut request = case("overlay-created")["request"].clone();
    request["precondition"] = Value::Null;
    request["body"]["approvers"] = serde_json::json!(["dave", "carol"]);
    let (status, body, _) = send(h, &s, &request, "").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let overlay = pg
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .unwrap()
        .overlay
        .unwrap();
    assert_eq!(
        overlay.rules.approvers,
        vec!["dave".to_string(), "carol".to_string()]
    );
    assert!(overlay.rules.require_reason);
    stack.tdb.cleanup().await;
}

/// A Save sends its parts in turn, each with the tag the one before it
/// answered, as the manage page does: every part saves.
#[tokio::test]
async fn a_save_of_every_part_chains_the_answered_tags() {
    let Some(stack) = stack().await else { return };
    let h = &stack.h;
    let (s, _soft) = admin(h).await;
    let mut tag = environment_tag(h, &s).await;
    let mut eligibility = case("eligibility-widened")["request"].clone();
    // A tightening: no Project may deploy, so no step-up.
    eligibility["body"] = serde_json::json!({ "all_projects": false, "projects": [] });
    for request in [
        case("details")["request"].clone(),
        case("baseline-tightened")["request"].clone(),
        eligibility,
    ] {
        let (status, body, answered) = send(h, &s, &request, &tag).await;
        assert_eq!(status, StatusCode::OK, "{}: {body}", request["path"]);
        tag = answered.expect("each answer carries the tag");
    }
    assert_eq!(
        tag,
        environment_tag(h, &s).await,
        "the last answer is the stored tag"
    );
    stack.tdb.cleanup().await;
}

/// Admin A loads `web`'s grant into the form; admin B then withdraws one
/// of its digests. A, with a step-up window open from something else,
/// saves the form as loaded: sent with the tag A read, it is refused (412)
/// and B's change stays. A form for a project it was not loaded for
/// creates only, so it does not replace the grant either. Before, the
/// grant PUT took no precondition and A's Save put the digest back.
#[tokio::test]
async fn a_grant_saved_from_a_form_read_before_another_admins_change_is_refused() {
    let Some(stack) = stack().await else { return };
    let (h, pg) = (&stack.h, &stack.pg);
    let (s, mut soft) = admin(h).await;
    seed_grant(pg, &["sha256:abc", "sha256:def"]).await;
    let read = grant_tag(h, &s).await;

    // B withdraws `sha256:def`: a narrowing.
    seed_grant(pg, &["sha256:abc"]).await;

    h.open_window(&s, &mut soft).await;
    let mut request = case("grant-narrowed")["request"].clone();
    request["body"] = serde_json::json!({
        "privileged_images": [
            { "image_digest": "sha256:abc", "privileged": true, "capabilities": [] },
            { "image_digest": "sha256:def", "privileged": true, "capabilities": [] },
        ],
        "permit_k8s_overlay": true,
    });
    let (status, body, _) = send(h, &s, &request, &read).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    assert!(body.to_string().contains("reload"), "{body}");
    request["precondition"] = Value::String("if_none_match".into());
    let (status, body, _) = send(h, &s, &request, "").await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");

    let grant = pg
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .unwrap()
        .privilege_grant
        .unwrap();
    let digests: Vec<&str> = grant
        .privileged_images
        .iter()
        .map(|g| g.image_digest.as_str())
        .collect();
    assert_eq!(digests, ["sha256:abc"], "B's withdrawal stays");
    stack.tdb.cleanup().await;
}

/// The repository page shows dave's overlay; another admin then adds
/// carol. Remove rules, sent with the tag the page read, is refused (412)
/// and the overlay stays.
#[tokio::test]
async fn an_overlay_changed_after_the_page_read_it_is_not_removed() {
    let Some(stack) = stack().await else { return };
    let (h, pg) = (&stack.h, &stack.pg);
    let (s, mut soft) = admin(h).await;
    seed_overlay(pg, &["dave"]).await;
    let read = overlay_tag(h, &s).await;
    seed_overlay(pg, &["dave", "carol"]).await;

    h.open_window(&s, &mut soft).await;
    let (status, body, _) = send(h, &s, &case("overlay-removed")["request"], &read).await;
    assert_eq!(status, StatusCode::PRECONDITION_FAILED, "{body}");
    let overlay = pg
        .deploy_governance("acme", "web", "prod")
        .await
        .unwrap()
        .unwrap()
        .overlay
        .expect("the overlay stays");
    assert_eq!(overlay.rules.approvers, ["dave", "carol"]);
    stack.tdb.cleanup().await;
}
