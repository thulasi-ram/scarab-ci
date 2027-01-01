//! A removed person at the login provider: the browser flow through a stub
//! forge over real HTTP, the one true external.

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use scarab_identity::IdentityStore;
use scarab_server::config::OAuthConfig;
use scarab_server::oauth::OAuthAuthenticator;
use scarab_server::{router, LogService};
use scarab_testkit::{FakeClock, InMemoryObjectStore};
use tower::ServiceExt;

use super::*;
use crate::auth::org_members::{forge, oauth_config, sign_in, Forge};
use crate::common::end_access;

/// The server with its sign-in through `f`, and `owners` on its owners list.
fn app(pg: &Arc<PostgresDb>, f: &Forge, owners: &[&str]) -> axum::Router {
    let access = Arc::new(PersonAccess::new(pg.clone()));
    let login = Arc::new(
        OAuthAuthenticator::new(OAuthConfig {
            owners: owners.iter().map(|o| o.to_string()).collect(),
            ..oauth_config(f)
        })
        .with_identities(pg.clone())
        .with_person_access(access.clone()),
    );
    let logs = LogService::new(Arc::new(InMemoryObjectStore::new()), pg.clone());
    router(
        AppState::new(pg.clone(), Arc::new(FakeClock::new(1_000)), Arc::new(logs))
            .with_auth(login.clone(), pg.clone())
            .with_sign_ins(pg.clone())
            .with_oauth_login(login)
            .with_identities(pg.clone())
            .with_rbac(pg.clone())
            .with_person_access(access),
    )
}

/// The cookies a response sets, as `name=value`.
fn cookies(resp: &axum::response::Response) -> Vec<String> {
    resp.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok()?.split(';').next().map(str::to_string))
        .collect()
}

/// Ada signs in, is removed, and comes back from the forge with a good code.
/// Later the operator puts her on the owners list.
/// Kills: a removed person who signs in through the browser, or who gets a
/// blank error and no word of why; a refusal that leaves no record; and an
/// install that nobody on its owners list can sign in to.
#[tokio::test]
async fn a_removed_person_is_turned_away_until_the_owners_list_names_them() {
    let Some((tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let f = forge().await;
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let server = app(&pg, &f, &["boss"]);
    let (_, ada) = sign_in(&server).await;
    end_access(&pg, &ada).await;

    let get = |uri: String, cookie: String| {
        let request = Request::get(uri).header("cookie", cookie);
        server.clone().oneshot(request.body(Body::empty()).unwrap())
    };
    let begun = get("/v1/auth/login".into(), String::new()).await.unwrap();
    let flow = cookies(&begun).remove(0);
    let state = flow.split(['=', '.']).nth(1).unwrap();
    let back = format!("/v1/auth/callback?code=good-code&state={state}");
    let refused = get(back, flow.clone()).await.unwrap();
    assert_eq!(refused.status(), StatusCode::FOUND);
    assert_eq!(
        refused.headers()[header::LOCATION],
        "/?sign_in=access_removed"
    );
    assert_eq!(cookies(&refused), ["scarab_oauth_state="], "no session");
    let row: (Option<String>, Option<String>, Option<String>) =
        sqlx::query_as("SELECT reason, provider, login_kind FROM sign_ins WHERE kind = 'refused'")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    let said = ["access_removed", "default", "browser"].map(|s| Some(s.to_string()));
    assert_eq!([row.0, row.1, row.2], said);

    let (_, again) = sign_in(&app(&pg, &f, &["boss", "ada"])).await;
    assert_eq!(again, ada);
    assert_eq!(pg.principal(&ada).await.unwrap().unwrap().removed_at, None);
    let caller: String =
        sqlx::query_scalar("SELECT caller FROM org_security_events WHERE kind = 'person.restored'")
            .fetch_one(&tdb.pool)
            .await
            .unwrap();
    assert_eq!(caller, "server:owners_list");
    tdb.cleanup().await;
}
