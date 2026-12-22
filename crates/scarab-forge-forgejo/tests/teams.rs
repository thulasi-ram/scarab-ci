//! `list_teams` and `team_members` (ADR-0098) against a stub Forgejo served
//! over real HTTP. Whether a token with only `read:organization` is enough is
//! checked in `live.rs`, against a real one.

use std::collections::HashMap;

use axum::extract::{Path, Query};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use scarab_forge::{ForgeError, ForgePort, ForgeTeam};
use scarab_forge_forgejo::ForgejoForge;
use serde_json::{json, Value};

/// Pages of 2, whatever `limit` asks for, as a Forgejo with a smaller
/// maximum answers.
fn page(q: &HashMap<String, String>, items: Vec<Value>) -> Response {
    let n: usize = q.get("page").and_then(|v| v.parse().ok()).unwrap_or(1);
    let shown: Vec<Value> = items.into_iter().skip((n - 1) * 2).take(2).collect();
    Json(Value::Array(shown)).into_response()
}

/// Org `acme` (id 900) with three teams. Team 7 has three members, and so has
/// team 11, of org 901; the other ids refuse.
async fn stub() -> ForgejoForge {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let refused = |status: StatusCode, message: &str| {
        (status, Json(json!({ "message": message }))).into_response()
    };
    let app = Router::new()
        .route(
            "/api/v1/teams/{id}",
            get(move |Path(id): Path<u64>| async move {
                let of = |org: u64| json!({ "id": id, "organization": { "id": org } });
                match id {
                    7 | 8 => Json(of(900)).into_response(),
                    11 => Json(of(901)).into_response(),
                    12 => Json(json!({ "id": id })).into_response(),
                    9 => refused(
                        StatusCode::FORBIDDEN,
                        "token does not have at least one of required scope(s)",
                    ),
                    _ => refused(StatusCode::NOT_FOUND, "not found"),
                }
            }),
        )
        .route(
            "/api/v1/orgs/acme",
            get(|| async { Json(json!({ "id": 900, "username": "acme" })) }),
        )
        .route(
            "/api/v1/orgs/acme/teams",
            get(|Query(q): Query<HashMap<String, String>>| async move {
                let team = |id: u64, name: &str| json!({ "id": id, "name": name });
                page(
                    &q,
                    vec![team(5, "Owners"), team(7, "platform"), team(8, "qa")],
                )
            }),
        )
        .route(
            "/api/v1/teams/{id}/members",
            get(
                move |Path(id): Path<u64>, Query(q): Query<HashMap<String, String>>| async move {
                    match id {
                        7 | 11 | 12 => page(
                            &q,
                            vec![
                                json!({ "id": 1, "login": "amy" }),
                                json!({ "id": 2, "login": "bob" }),
                                json!({ "id": 3, "username": "cy" }),
                            ],
                        ),
                        8 => refused(StatusCode::FORBIDDEN, "Must be a team member"),
                        _ => refused(StatusCode::NOT_FOUND, "not found"),
                    }
                },
            ),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    ForgejoForge::new(base, "tok")
}

#[tokio::test]
async fn the_teams_of_the_org_are_listed_from_every_page() {
    let forge = stub().await;
    let team = |id, path: &str| ForgeTeam {
        id,
        path: path.into(),
    };
    assert_eq!(
        forge.list_teams("acme", 900).await.unwrap(),
        [
            team(5, "acme/Owners"),
            team(7, "acme/platform"),
            team(8, "acme/qa")
        ]
    );
    let other = forge.list_teams("acme", 901).await;
    assert!(
        matches!(other, Err(ForgeError::Api(_))),
        "the name belongs to another account now: {other:?}"
    );
}

/// Kills: a walk that stops at the first page, and a refusal read as a team
/// with nobody in it.
#[tokio::test]
async fn a_teams_members_are_all_of_them_or_an_error_that_says_what_the_token_lacks() {
    let forge = stub().await;
    let read = |team| forge.team_members(900, team, 500);
    let members = read(7).await.unwrap();
    let members: Vec<_> = members
        .iter()
        .map(|m| (m.external_id.as_str(), m.login.as_str()))
        .collect();
    assert_eq!(members, [("1", "amy"), ("2", "bob"), ("3", "cy")]);

    for (team, says) in [(8, "a member of the team"), (9, "read:organization")] {
        let refused = read(team).await;
        assert!(
            matches!(&refused, Err(ForgeError::Forbidden(m)) if m.contains(says)),
            "{refused:?}"
        );
    }
    // No such team; one of another organization, though the token reads its
    // members; and one whose organization the answer leaves out.
    for team in [10, 11, 12] {
        let gone = read(team).await;
        assert!(matches!(gone, Err(ForgeError::NotFound(_))), "{gone:?}");
    }
}
