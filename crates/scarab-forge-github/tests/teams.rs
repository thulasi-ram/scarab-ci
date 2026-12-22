//! `list_teams` and `team_members` (ADR-0098) against a stub GitHub served
//! over real HTTP: every page or an error, never a short list.
//!
//! The stub answers as GitHub's documentation says, which gives
//! `/organizations/{id}/team/{id}/members` as another form of the route by
//! slug. It does not say whether an installation token sees secret teams, nor
//! whether GitHub answers 403 or 404 once an installation loses Members: read.

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::{Json, Router};
use scarab_forge::{ForgeError, ForgePort, ForgeTeam};
use scarab_forge_github::GithubForge;
use serde_json::{json, Value};
use std::collections::HashMap;

const ACME: u64 = 900;

/// `items`, two a page, with a `Link` to the next one.
fn page(base: &str, path: &str, q: &HashMap<String, String>, items: Vec<Value>) -> Response {
    let n: usize = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let more = items.len() > n * 2;
    let shown: Vec<Value> = items.into_iter().skip((n - 1) * 2).take(2).collect();
    let mut resp = Json(Value::Array(shown)).into_response();
    if more {
        let next = format!("<{base}{path}?page={}>; rel=\"next\"", n + 1);
        resp.headers_mut().insert("link", next.parse().unwrap());
    }
    resp
}

/// Org `acme` (id 900) and its teams: 1 has three members, and each other id
/// answers in its own way.
async fn stub() -> GithubForge {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/orgs/acme",
            get(|| async { Json(json!({ "id": ACME, "login": "acme" })) }),
        )
        .route(
            "/orgs/acme/teams",
            get(
                |State(base): State<String>, Query(q): Query<HashMap<String, String>>| async move {
                    let team = |id: u64, slug: &str, org: Value, enterprise: Value| {
                        json!({ "id": id, "slug": slug, "name": slug.to_uppercase(),
                                "organization_id": org, "enterprise_id": enterprise })
                    };
                    let teams = vec![
                        team(1, "platform", json!(ACME), Value::Null),
                        team(2, "elsewhere", json!(901), Value::Null),
                        team(3, "everyone", Value::Null, json!(7)),
                        team(4, "release", json!(ACME), Value::Null),
                    ];
                    page(&base, "/orgs/acme/teams", &q, teams)
                },
            ),
        )
        .route(
            "/organizations/{org}/team/{team}/members",
            get(
                |State(base): State<String>,
                 Path((org, team)): Path<(u64, u64)>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    let path = format!("/organizations/{org}/team/{team}/members");
                    let refused = |status, message: &str| {
                        (status, Json(json!({ "message": message }))).into_response()
                    };
                    match team {
                        1 => {
                            let user = |id: u64, login: &str| json!({ "id": id, "login": login });
                            let all = vec![user(1, "amy"), user(2, "bob"), user(3, "cy")];
                            page(&base, &path, &q, all)
                        }
                        2 => {
                            Redirect::permanent("/organizations/900/team/1/members").into_response()
                        }
                        3 => refused(
                            StatusCode::FORBIDDEN,
                            "Resource not accessible by integration",
                        ),
                        4 => refused(
                            StatusCode::FORBIDDEN,
                            "You have exceeded a secondary rate limit. Please wait.",
                        ),
                        5 => {
                            let mut wait = HeaderMap::new();
                            wait.insert("retry-after", "42".parse().unwrap());
                            (StatusCode::TOO_MANY_REQUESTS, wait, "{}").into_response()
                        }
                        // The first page is good, the second fails.
                        6 if q.contains_key("page") => {
                            refused(StatusCode::INTERNAL_SERVER_ERROR, "boom")
                        }
                        6 => {
                            let mut resp =
                                Json(json!([{ "id": 1, "login": "amy" }])).into_response();
                            let next = format!("<{base}{path}?page=2>; rel=\"next\"");
                            resp.headers_mut().insert("link", next.parse().unwrap());
                            resp
                        }
                        _ => refused(StatusCode::NOT_FOUND, "Not Found"),
                    }
                },
            ),
        )
        .with_state(base.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    GithubForge::new("tok").with_base_url(base)
}

/// Every page, and only the org's own teams: one GitHub lists for the
/// enterprise, or for another org, cannot be named as an approver.
#[tokio::test]
async fn the_teams_of_the_org_are_listed_from_every_page() {
    let forge = stub().await;
    let team = |id, path: &str| ForgeTeam {
        id,
        path: path.into(),
    };
    assert_eq!(
        forge.list_teams("acme", ACME).await.unwrap(),
        [team(1, "acme/platform"), team(4, "acme/release")]
    );
    let other = forge.list_teams("acme", 901).await;
    assert!(
        matches!(&other, Err(ForgeError::Api(m)) if m.contains("900")),
        "the name belongs to another account now: {other:?}"
    );
}

/// Kills: a redirect followed to another team's members, a 404 or a failed
/// page read as an empty or a shorter team, and a rate limit read as a
/// permission GitHub does not give.
#[tokio::test]
async fn a_teams_members_are_all_of_them_or_an_error() {
    let forge = stub().await;
    let read = |team| forge.team_members(ACME, team, 500);
    let members = read(1).await.unwrap();
    let members: Vec<_> = members
        .iter()
        .map(|m| (m.external_id.as_str(), m.login.as_str()))
        .collect();
    assert_eq!(members, [("1", "amy"), ("2", "bob"), ("3", "cy")]);

    let moved = read(2).await;
    assert!(
        matches!(&moved, Err(ForgeError::Api(m)) if m.contains("redirected")),
        "{moved:?}"
    );
    let refused = read(3).await;
    assert!(
        matches!(&refused, Err(ForgeError::Forbidden(m)) if m.contains("Members: read")),
        "{refused:?}"
    );
    for (team, wait) in [(4, None), (5, Some(42))] {
        let limited = read(team).await;
        assert!(
            matches!(&limited, Err(ForgeError::RateLimited { retry_after_secs, .. })
                     if *retry_after_secs == wait),
            "{limited:?}"
        );
    }
    let half = read(6).await;
    assert!(matches!(half, Err(ForgeError::Api(_))), "{half:?}");
    let gone = read(7).await;
    assert!(matches!(gone, Err(ForgeError::NotFound(_))), "{gone:?}");
}
