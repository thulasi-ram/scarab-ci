//! An org's Members list (git-bug 205c39b): everyone who holds a role in
//! the org, and everyone the forge said was a member of an account one of
//! the org's connections serves when they last signed in.
//!
//! The forge is a stub over real HTTP (the one true external). As GitHub it
//! serves the sign-in (`/token`, `/user`), mints installation tokens, and
//! answers `GET /orgs/{org}/members/{login}` and the paged
//! `GET /orgs/{org}/members` only to that org's own installation token. As
//! Forgejo it serves `GET /api/v1/user/orgs` to the
//! person's own token, and `GET /api/v1/orgs/{name}` only to a connection's
//! own credential ([`FORGEJO_TOKEN`]), redirecting a renamed org's old name
//! to its new one as Forgejo does. A second stub, on another port, answers every
//! membership check with 204: where a redirect to another host leads. The
//! forge router is the production one in App mode; stores are the in-memory
//! fakes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::extract::{Path, Query};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use tower::ServiceExt;

use scarab_engine::stores::LeaseStore;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::{Binding, BindingOrigin, Role, Scope};
use scarab_server::config::OAuthConfig;
use scarab_server::forge::router::RegistryForge;
use scarab_server::oauth::{OAuthAuthenticator, OrgMemberListing, ORG_LISTING_LEASE};
use scarab_server::{router, AppState, LogService};
use scarab_testkit::{
    FakeClock, FakeSecrets, InMemoryDb, InMemoryIdentities, InMemoryObjectStore, InMemoryRbac,
    InMemorySessions, SeedRoles,
};

/// acme's account id and installation, and globex's.
pub(super) const ACME: (u64, u64) = (500, 71);
pub(super) const GLOBEX: (u64, u64) = (600, 72);

/// The credential of every Forgejo connection on the stub, the only token
/// `GET /api/v1/orgs/{name}` answers.
pub(super) const FORGEJO_TOKEN: &str = "forgejo-connection-token";

/// One page of an org's members: account ids, or the status it fails with.
type MembersPage = Result<Vec<u64>, StatusCode>;

/// What the stub forge says right now.
#[derive(Clone)]
pub(super) struct Forge {
    pub(super) base: String,
    /// Who signs in (the `/user` body).
    user: Arc<Mutex<serde_json::Value>>,
    /// GitHub's answer to `/orgs/{org}/members/{login}`; 404 when unset.
    members: Arc<Mutex<HashMap<(String, String), StatusCode>>>,
    /// The login now of an account id (`/user/{id}`); 404 when unset.
    renamed: Arc<Mutex<HashMap<u64, String>>>,
    /// Forgejo's answer to `/api/v1/user/orgs`, served in pages; a number is
    /// the status it fails with.
    user_orgs: Arc<Mutex<serde_json::Value>>,
    /// The most orgs Forgejo puts on one page, whatever `limit` asks for
    /// (its `[api] MAX_RESPONSE_ITEMS`).
    forgejo_page_cap: Arc<Mutex<usize>>,
    /// Forgejo's orgs by the name asked for: `(id, current name)`. A name
    /// that is not the current one redirects to it (a renamed org).
    forgejo_orgs: Arc<Mutex<HashMap<String, (u64, String)>>>,
    /// Forgejo's repositories by `owner/name`: `(repository id, owner id)`,
    /// as `GET /api/v1/repos/{owner}/{name}` answers a connection.
    forgejo_repos: Arc<Mutex<HashMap<String, (u64, u64)>>>,
    /// Each org's installation; only its token is answered for the org.
    installations: Arc<Mutex<HashMap<String, u64>>>,
    /// GitHub's pages of `/orgs/{org}/members`: each a list of account ids,
    /// or the status that page fails with. Unset: one empty page.
    listings: Arc<Mutex<HashMap<String, Vec<MembersPage>>>>,
    /// Installations that have not approved Members: read.
    no_members_read: Arc<Mutex<Vec<u64>>>,
    /// Each installation's account, `(id, login)`, as
    /// `/app/installations/{id}` names it.
    accounts: Arc<Mutex<HashMap<u64, (u64, String)>>>,
    /// Calls to `/orgs/{org}/members/{login}`.
    checks: Arc<AtomicUsize>,
    /// Calls to `/orgs/{org}/members`.
    lists: Arc<AtomicUsize>,
    /// Calls to Forgejo's `/api/v1/repos/{owner}/{name}`.
    pub(super) repo_reads: Arc<AtomicUsize>,
}

/// A host that says "member" (204) to every membership check, asked by
/// nobody but a redirect.
async fn elsewhere() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route(
        "/orgs/{org}/members/{login}",
        get(|| async { StatusCode::NO_CONTENT }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

impl Forge {
    pub(super) fn signs_in(&self, user: serde_json::Value) {
        *self.user.lock().unwrap() = user;
    }

    /// GitHub lists `org`'s members as these pages.
    pub(super) fn lists(&self, org: &str, pages: Vec<Result<Vec<u64>, StatusCode>>) {
        self.listings.lock().unwrap().insert(org.into(), pages);
    }

    /// Forgejo lists the person's orgs as `orgs` (`/api/v1/user/orgs`).
    pub(super) fn forgejo_lists(&self, orgs: serde_json::Value) {
        *self.user_orgs.lock().unwrap() = orgs;
    }

    /// Forgejo puts at most `n` orgs on a page of `/api/v1/user/orgs`.
    pub(super) fn forgejo_pages_of(&self, n: usize) {
        *self.forgejo_page_cap.lock().unwrap() = n;
    }

    /// GitHub org `from` is renamed `to`: its installation, account and
    /// memberships follow, and its old name answers 404.
    pub(super) fn github_renames(&self, from: &str, to: &str) {
        let installation = self.installations.lock().unwrap().remove(from).unwrap();
        self.installations
            .lock()
            .unwrap()
            .insert(to.into(), installation);
        if let Some((_, login)) = self.accounts.lock().unwrap().get_mut(&installation) {
            *login = to.into();
        }
        let mut members = self.members.lock().unwrap();
        let moved: Vec<_> = members
            .iter()
            .filter(|((org, _), _)| org == from)
            .map(|((_, login), status)| (login.clone(), *status))
            .collect();
        members.retain(|(org, _), _| org != from);
        for (login, status) in moved {
            members.insert((to.into(), login), status);
        }
    }

    /// Forgejo answers `GET /api/v1/repos/{full_name}` with repository `id`,
    /// owned by account `owner_id`.
    pub(super) fn forgejo_repo(&self, full_name: &str, id: u64, owner_id: u64) {
        self.forgejo_repos
            .lock()
            .unwrap()
            .insert(full_name.into(), (id, owner_id));
    }

    /// Forgejo answers `GET /api/v1/orgs/{name}` with org `id`, now named
    /// `current` (a redirect when that is not `name`).
    pub(super) fn forgejo_org(&self, name: &str, id: u64, current: &str) {
        self.forgejo_orgs
            .lock()
            .unwrap()
            .insert(name.into(), (id, current.into()));
    }

    /// The account `id` has the login `login` now.
    pub(super) fn has_login(&self, id: u64, login: &str) {
        self.renamed.lock().unwrap().insert(id, login.into());
    }

    pub(super) fn says(&self, org: &str, login: &str, status: StatusCode) {
        self.members
            .lock()
            .unwrap()
            .insert((org.into(), login.into()), status);
    }
}

pub(super) async fn forge() -> Forge {
    let elsewhere = elsewhere().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let f = Forge {
        base: format!("http://{}", listener.local_addr().unwrap()),
        user: Arc::new(Mutex::new(serde_json::Value::Null)),
        members: Arc::new(Mutex::new(HashMap::new())),
        renamed: Arc::new(Mutex::new(HashMap::new())),
        user_orgs: Arc::new(Mutex::new(serde_json::json!([]))),
        forgejo_page_cap: Arc::new(Mutex::new(50)),
        forgejo_orgs: Arc::new(Mutex::new(HashMap::new())),
        forgejo_repos: Arc::new(Mutex::new(HashMap::new())),
        installations: Arc::new(Mutex::new(HashMap::from([
            ("acme".to_string(), ACME.1),
            ("globex".to_string(), GLOBEX.1),
        ]))),
        listings: Arc::new(Mutex::new(HashMap::new())),
        no_members_read: Arc::new(Mutex::new(Vec::new())),
        accounts: Arc::new(Mutex::new(HashMap::new())),
        checks: Arc::new(AtomicUsize::new(0)),
        lists: Arc::new(AtomicUsize::new(0)),
        repo_reads: Arc::new(AtomicUsize::new(0)),
    };
    let (user, members, user_orgs) = (f.user.clone(), f.members.clone(), f.user_orgs.clone());
    let renamed = f.renamed.clone();
    let installations = f.installations.clone();
    let (installations2, listings, no_members_read) = (
        f.installations.clone(),
        f.listings.clone(),
        f.no_members_read.clone(),
    );
    let accounts = f.accounts.clone();
    let forgejo_orgs = f.forgejo_orgs.clone();
    let forgejo_repos = f.forgejo_repos.clone();
    let repo_reads = f.repo_reads.clone();
    let forgejo_page_cap = f.forgejo_page_cap.clone();
    let (org_installations, org_accounts) = (f.installations.clone(), f.accounts.clone());
    let (checks, lists, base) = (f.checks.clone(), f.lists.clone(), f.base.clone());
    let app = axum::Router::new()
        .route(
            "/token",
            post(|| async {
                axum::Json(serde_json::json!({ "access_token": "at", "token_type": "bearer" }))
            }),
        )
        .route(
            "/user",
            get(move || {
                let user = user.clone();
                async move { axum::Json(user.lock().unwrap().clone()) }
            }),
        )
        .route(
            "/user/{id}",
            get(move |Path(id): Path<u64>| async move {
                match renamed.lock().unwrap().get(&id) {
                    Some(login) => {
                        axum::Json(serde_json::json!({ "id": id, "login": login })).into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }),
        )
        .route(
            "/app/installations/{id}/access_tokens",
            post(|Path(id): Path<u64>| async move {
                (
                    StatusCode::CREATED,
                    axum::Json(serde_json::json!({ "token": format!("ghs_{id}") })),
                )
            }),
        )
        .route(
            "/app/installations/{id}",
            get(move |Path(id): Path<u64>| {
                let no_members_read = no_members_read.clone();
                let accounts = accounts.clone();
                async move {
                    let members = if no_members_read.lock().unwrap().contains(&id) {
                        serde_json::Value::Null
                    } else {
                        serde_json::json!("read")
                    };
                    let account = accounts.lock().unwrap().get(&id).cloned().map(
                        |(account, login)| {
                            serde_json::json!({ "id": account, "login": login, "type": "Organization" })
                        },
                    );
                    axum::Json(serde_json::json!({
                        "id": id,
                        "account": account,
                        "permissions": { "members": members, "metadata": "read" },
                    }))
                }
            }),
        )
        .route(
            "/orgs/{org}/members",
            get(
                move |Path(org): Path<String>,
                      Query(q): Query<HashMap<String, String>>,
                      headers: HeaderMap| {
                    let (installations, listings) = (installations2.clone(), listings.clone());
                    let (lists, base) = (lists.clone(), base.clone());
                    async move {
                        lists.fetch_add(1, Ordering::SeqCst);
                        let Some(installation) = installations.lock().unwrap().get(&org).copied()
                        else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let bearer = format!("Bearer ghs_{installation}");
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some(bearer.as_str())
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        let page: usize = q.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                        let pages = listings
                            .lock()
                            .unwrap()
                            .get(&org)
                            .cloned()
                            .unwrap_or_else(|| vec![Ok(vec![])]);
                        let Some(this) = pages.get(page - 1).cloned() else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let ids = match this {
                            Ok(ids) => ids,
                            Err(status) => return status.into_response(),
                        };
                        let body: Vec<_> = ids
                            .iter()
                            .map(|id| serde_json::json!({ "id": id, "login": format!("user{id}") }))
                            .collect();
                        let mut resp = axum::Json(body).into_response();
                        if page < pages.len() {
                            let next = format!(
                                "<{base}/orgs/{org}/members?per_page=100&page={}>; rel=\"next\"",
                                page + 1
                            );
                            resp.headers_mut().insert("link", next.parse().unwrap());
                        }
                        resp
                    }
                },
            ),
        )
        .route(
            "/orgs/{org}/members/{login}",
            get(
                move |Path((org, login)): Path<(String, String)>, headers: HeaderMap| {
                    let members = members.clone();
                    let elsewhere = elsewhere.clone();
                    let installations = installations.clone();
                    let checks = checks.clone();
                    async move {
                        checks.fetch_add(1, Ordering::SeqCst);
                        // Only the org's own installation token is answered.
                        let Some(installation) = installations.lock().unwrap().get(&org).copied()
                        else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        let bearer = format!("Bearer ghs_{installation}");
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some(bearer.as_str())
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        let status = members
                            .lock()
                            .unwrap()
                            .get(&(org.clone(), login.clone()))
                            .copied()
                            .unwrap_or(StatusCode::NOT_FOUND);
                        if status == StatusCode::FOUND {
                            // GitHub's answer when the requester is not in
                            // the org: a redirect to the public list.
                            return (
                                StatusCode::FOUND,
                                [("location", format!("/orgs/{org}/public_members/{login}"))],
                            )
                                .into_response();
                        }
                        if status == StatusCode::TEMPORARY_REDIRECT {
                            // The same path on another host, which says 204.
                            return (
                                StatusCode::TEMPORARY_REDIRECT,
                                [(
                                    "location",
                                    format!("{elsewhere}/orgs/{org}/members/{login}"),
                                )],
                            )
                                .into_response();
                        }
                        if status == StatusCode::TOO_MANY_REQUESTS {
                            // Asked again at once, until the tries run out.
                            return (status, [("retry-after", "0")]).into_response();
                        }
                        status.into_response()
                    }
                },
            ),
        )
        .route(
            "/orgs/{org}/public_members/{login}",
            get(|| async { StatusCode::NOT_FOUND }),
        )
        .route(
            "/orgs/{org}",
            get(move |Path(org): Path<String>| {
                let (installations, accounts) = (org_installations.clone(), org_accounts.clone());
                async move {
                    // An org GitHub knows by this name now.
                    let installation = installations.lock().unwrap().get(&org).copied();
                    let account =
                        installation.and_then(|i| accounts.lock().unwrap().get(&i).cloned());
                    match account {
                        Some((id, login)) if login == org => {
                            axum::Json(serde_json::json!({ "id": id, "login": login }))
                                .into_response()
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        )
        .route(
            "/api/v1/user/orgs",
            get(
                move |headers: HeaderMap, Query(q): Query<HashMap<String, String>>| {
                    let user_orgs = user_orgs.clone();
                    let cap = *forgejo_page_cap.lock().unwrap();
                    async move {
                        // The person's own token, as the sign-in got it.
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some("Bearer at")
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        if let Some(status) = user_orgs.lock().unwrap().as_u64() {
                            return StatusCode::from_u16(status as u16).unwrap().into_response();
                        }
                        let num = |k: &str, d: usize| {
                            q.get(k).and_then(|v| v.parse::<usize>().ok()).unwrap_or(d)
                        };
                        let per = num("limit", cap).min(cap);
                        let page = num("page", 1).max(1);
                        let all = user_orgs.lock().unwrap().as_array().cloned().unwrap_or_default();
                        let this: Vec<_> =
                            all.into_iter().skip((page - 1) * per).take(per).collect();
                        axum::Json(this).into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v1/repos/{owner}/{name}",
            get(
                move |Path((owner, name)): Path<(String, String)>, headers: HeaderMap| {
                    let forgejo_repos = forgejo_repos.clone();
                    repo_reads.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    async move {
                        let token = format!("token {FORGEJO_TOKEN}");
                        if headers.get("authorization").and_then(|v| v.to_str().ok())
                            != Some(token.as_str())
                        {
                            return StatusCode::UNAUTHORIZED.into_response();
                        }
                        let full = format!("{owner}/{name}");
                        let Some((id, owner_id)) = forgejo_repos.lock().unwrap().get(&full).cloned()
                        else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        axum::Json(serde_json::json!({
                            "id": id,
                            "full_name": full,
                            "owner": { "id": owner_id }
                        }))
                        .into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v1/orgs/{name}",
            get(move |Path(name): Path<String>, headers: HeaderMap| {
                let forgejo_orgs = forgejo_orgs.clone();
                async move {
                    // A connection's own credential, never the person's.
                    let token = format!("token {FORGEJO_TOKEN}");
                    if headers.get("authorization").and_then(|v| v.to_str().ok())
                        != Some(token.as_str())
                    {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    let Some((id, current)) = forgejo_orgs.lock().unwrap().get(&name).cloned()
                    else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    if current != name {
                        return (
                            StatusCode::MOVED_PERMANENTLY,
                            [("location", format!("/api/v1/orgs/{current}"))],
                        )
                            .into_response();
                    }
                    axum::Json(serde_json::json!({ "id": id, "name": current, "username": current }))
                        .into_response()
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    f
}

/// One throwaway App key for the whole binary: 2048-bit keygen is slow.
pub(super) fn app_pem() -> String {
    static PEM: OnceLock<String> = OnceLock::new();
    PEM.get_or_init(|| {
        use rsa::pkcs8::EncodePrivateKey;
        let key = rsa::PrivateKey::new(&mut getrandom::SysRng, 2048).unwrap();
        key.to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .unwrap()
            .to_string()
    })
    .clone()
}

/// A GitHub App installation on the stub forge serving `org`.
pub(super) fn github_connection(
    f: &Forge,
    org: &str,
    (account_id, installation): (u64, u64),
) -> ForgeConnection {
    f.accounts
        .lock()
        .unwrap()
        .insert(installation, (account_id, org.to_string()));
    ForgeConnection {
        id: format!("github-install-{installation}"),
        kind: ForgeKind::GitHub,
        base_url: f.base.clone(),
        credential_ref: "github-app".into(),
        org: Some(org.into()),
        installation_id: Some(installation),
        account_id: Some(account_id),
        account_login: Some(org.into()),
    }
}

/// A Forgejo connection on the stub forge serving `org`.
fn forgejo_connection(f: &Forge, org: &str) -> ForgeConnection {
    ForgeConnection {
        id: format!("forgejo-{org}"),
        kind: ForgeKind::Forgejo,
        base_url: f.base.clone(),
        credential_ref: format!("forgejo-{org}"),
        org: Some(org.into()),
        installation_id: None,
        account_id: None,
        account_login: Some(org.into()),
    }
}

/// Sign-in through the stub forge as provider `default`, with `boss` a
/// configured owner.
pub(super) fn oauth_config(f: &Forge) -> OAuthConfig {
    OAuthConfig {
        client_id: "cid".into(),
        client_secret: "sekret".into(),
        authorize_url: format!("{}/authorize", f.base),
        token_url: format!("{}/token", f.base),
        userinfo_url: format!("{}/user", f.base),
        oidc_issuer: None,
        scopes: "read:user".into(),
        owners: vec!["boss".into()],
        provider_id: "default".into(),
        unqualified_ids: true,
        name: "Forge".into(),
        forge_url: Some(f.base.clone()),
        login: true,
    }
}

/// The router with orgs `acme` and `globex` served by `connections` on the
/// stub forge, and `boss` a configured owner who can read both lists.
async fn app_with(
    f: &Forge,
    rbac: Arc<InMemoryRbac>,
    connections: Vec<ForgeConnection>,
) -> axum::Router {
    served(f, rbac, connections).await.0
}

/// [`app_with`], and the background listing over the same stores as
/// replica `owner`.
async fn served(
    f: &Forge,
    rbac: Arc<InMemoryRbac>,
    connections: Vec<ForgeConnection>,
) -> (
    axum::Router,
    impl Fn(&str) -> OrgMemberListing,
    Arc<InMemoryDb>,
) {
    served_as(f, rbac, connections, true, FakeSecrets::new()).await
}

/// [`served`], in App mode (`app`) or token mode, with the connections'
/// credentials in `secrets`.
async fn served_as(
    f: &Forge,
    rbac: Arc<InMemoryRbac>,
    connections: Vec<ForgeConnection>,
    app: bool,
    secrets: FakeSecrets,
) -> (
    axum::Router,
    impl Fn(&str) -> OrgMemberListing,
    Arc<InMemoryDb>,
) {
    let db = Arc::new(InMemoryDb::new());
    for c in &connections {
        db.put_connection(c).await.unwrap();
    }
    let adapters = Arc::new(if app {
        RegistryForge::new(
            db.clone(),
            Arc::new(secrets),
            Some("4323648".into()),
            Some(app_pem()),
        )
    } else {
        RegistryForge::new(db.clone(), Arc::new(secrets), None, None)
    });
    let identities = Arc::new(InMemoryIdentities::new());
    let login = Arc::new(
        OAuthAuthenticator::new(oauth_config(f))
            .with_identities(identities.clone())
            .with_forge_org_memberships(db.clone(), adapters.clone()),
    );
    let listing = {
        let (db, identities, base) = (db.clone(), identities.clone(), f.base.clone());
        move |owner: &str| {
            OrgMemberListing::new(
                db.clone(),
                adapters.clone(),
                identities.clone(),
                db.clone(),
                vec![("default".to_string(), base.clone())],
                owner.to_string(),
            )
        }
    };
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let app = router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_public_url("https://scarab.example.com")
            .with_auth(login.clone(), Arc::new(InMemorySessions::new()))
            .with_oauth_login(login)
            .with_rbac(rbac)
            .with_identities(identities)
            .with_forge_connections(db.clone()),
    );
    (app, listing, db)
}

/// acme and globex as GitHub App installations.
async fn app(f: &Forge, rbac: Arc<InMemoryRbac>) -> axum::Router {
    app_with(
        f,
        rbac,
        vec![
            github_connection(f, "acme", ACME),
            github_connection(f, "globex", GLOBEX),
        ],
    )
    .await
}

fn cookie(resp: &axum::response::Response, name: &str) -> Option<String> {
    resp.headers()
        .get_all(axum::http::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|v| {
            let (kv, _) = v.split_once(';').unwrap_or((v, ""));
            let (k, val) = kv.split_once('=')?;
            (k == name && !v.contains("Max-Age=0")).then(|| val.to_string())
        })
}

/// A browser session: its cookie and the CSRF token an Administer request
/// sends back.
pub(super) struct Session {
    pub(super) cookie: String,
    pub(super) csrf: String,
}

/// A browser sign-in as whoever the stub says; returns the session and the
/// signed-in Principal's id.
pub(super) async fn sign_in(app: &axum::Router) -> (Session, String) {
    sign_in_with(app, "").await
}

/// [`sign_in`] through login provider `provider` (`""`: the default).
async fn sign_in_with(app: &axum::Router, provider: &str) -> (Session, String) {
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/auth/login?provider={provider}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    let flow = cookie(&resp, "scarab_oauth_state").unwrap();
    let state = flow.split('.').next().unwrap().to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/auth/callback?code=good-code&state={state}"))
                .header("cookie", format!("scarab_oauth_state={flow}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND, "the sign-in succeeds");
    let session = Session {
        cookie: cookie(&resp, "scarab_session").expect("a session"),
        csrf: cookie(&resp, "scarab_csrf").expect("a CSRF token"),
    };
    let me = get_json(app, &session, "/v1/me").await;
    (session, me["subject"].as_str().unwrap().to_string())
}

pub(super) async fn get_json(
    app: &axum::Router,
    session: &Session,
    uri: &str,
) -> serde_json::Value {
    let resp = app
        .clone()
        .oneshot(
            Request::get(uri)
                .header("cookie", format!("scarab_session={}", session.cookie))
                .header("x-csrf-token", &session.csrf)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    assert_eq!(
        status,
        StatusCode::OK,
        "{uri}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap()
}

/// The ids on `org`'s Members list.
async fn member_ids(app: &axum::Router, boss: &Session, org: &str) -> Vec<String> {
    get_json(app, boss, &format!("/v1/orgs/{org}/members"))
        .await
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect()
}

async fn boss(f: &Forge, app: &axum::Router) -> Session {
    f.signs_in(serde_json::json!({ "id": 1, "login": "boss" }));
    sign_in(app).await.0
}

/// GitHub says Ada, who holds no role, is in acme (204): she is on acme's
/// list with no org role. Bob is a member of globex's installation only:
/// he is on globex's list and not on acme's. A binding holder's row is as
/// before.
#[tokio::test]
async fn a_role_less_forge_member_is_listed_and_another_orgs_member_is_not() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let app = app(&f, rbac.clone()).await;
    let boss = boss(&f, &app).await;

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada", "name": "Ada L" }));
    let (_, ada) = sign_in(&app).await;
    f.says("globex", "bob", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 12, "login": "bob" }));
    let (_, bob) = sign_in(&app).await;
    // Dan holds a role in acme and GitHub lists him in no org.
    f.signs_in(serde_json::json!({ "id": 14, "login": "dan" }));
    let (_, dan) = sign_in(&app).await;
    rbac.grant(
        &Binding {
            subject: dan.clone(),
            scope: Scope::Org("acme".into()),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();

    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), 2, "{list}");
    let ada_row = rows.iter().find(|r| r["id"] == ada.as_str()).unwrap();
    assert_eq!(ada_row["handle"], "ada");
    assert_eq!(ada_row["display_name"], "Ada L");
    assert_eq!(ada_row["claimed"], true);
    assert_eq!(ada_row["org_role"], serde_json::Value::Null);
    assert_eq!(ada_row["repositories"], serde_json::json!([]));
    assert_eq!(ada_row["via"], serde_json::json!(["forge_membership"]));
    let dan_row = rows.iter().find(|r| r["id"] == dan.as_str()).unwrap();
    assert_eq!(dan_row["org_role"], "viewer");
    assert_eq!(dan_row["via"], serde_json::json!(["binding"]));
    assert!(!rows.iter().any(|r| r["id"] == bob.as_str()));

    assert_eq!(member_ids(&app, &boss, "globex").await, vec![bob]);
}

/// GitHub answers 404 for Ada at her next sign-in: her acme row goes.
#[tokio::test]
async fn a_404_at_the_next_sign_in_drops_the_member() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);

    f.says("acme", "ada", StatusCode::NOT_FOUND);
    f.signs_in(ada);
    sign_in(&app).await;
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// GitHub refuses the check (403: the installation has not approved
/// Members: read) or redirects it (302: the installation is not in the
/// org). The sign-in still works, and the earlier row is kept: the public
/// list the redirect leads to says 404, which must not count.
#[tokio::test]
async fn a_403_or_302_keeps_the_earlier_row_and_sign_in_works() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;

    for refused in [StatusCode::FORBIDDEN, StatusCode::FOUND] {
        f.says("acme", "ada", refused);
        f.signs_in(ada.clone());
        let (session, _) = sign_in(&app).await;
        assert_eq!(get_json(&app, &session, "/v1/me").await["handle"], "ada");
        assert_eq!(
            member_ids(&app, &boss, "acme").await,
            vec![id.clone()],
            "after {refused}"
        );
    }

    // Bob, never recorded and refused: nothing is added for him.
    f.says("acme", "bob", StatusCode::FORBIDDEN);
    f.signs_in(serde_json::json!({ "id": 12, "login": "bob" }));
    sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);
}

/// Forgejo is asked with the person's own token for their orgs: acme's
/// member is on acme's list and not on globex's.
#[tokio::test]
async fn a_forgejo_sign_in_records_the_orgs_the_user_token_lists() {
    let f = forge().await;
    let app = app_with(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![
            forgejo_connection(&f, "acme"),
            forgejo_connection(&f, "globex"),
        ],
    )
    .await;
    let boss = boss(&f, &app).await;

    *f.user_orgs.lock().unwrap() = serde_json::json!([{ "id": 7, "name": "acme" }]);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (_, ada) = sign_in(&app).await;

    assert_eq!(member_ids(&app, &boss, "acme").await, vec![ada]);
    assert!(member_ids(&app, &boss, "globex").await.is_empty());
}

/// A connection whose account id is not known (an older GitHub row, every
/// Forgejo connection) serves `acme`. Someone who signs in as `acme` (the
/// login the account had, now someone else's after a rename) is not listed
/// on the name alone: GitHub says 404 for them, and Forgejo lists no org.
#[tokio::test]
async fn a_name_match_the_forge_does_not_confirm_records_nothing() {
    let f = forge().await;
    let github = app_with(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![ForgeConnection {
            account_id: None,
            ..github_connection(&f, "acme", ACME)
        }],
    )
    .await;
    let forgejo = app_with(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![forgejo_connection(&f, "acme")],
    )
    .await;
    for app in [github, forgejo] {
        let boss = boss(&f, &app).await;
        f.signs_in(serde_json::json!({ "id": 99, "login": "acme" }));
        sign_in(&app).await;
        assert!(member_ids(&app, &boss, "acme").await.is_empty());
    }
}

/// GitHub's membership check is redirected to the same path on another
/// host, which says 204. That answer is not GitHub's: nothing is recorded.
#[tokio::test]
async fn a_redirect_to_another_host_is_not_trusted() {
    let f = forge().await;
    let app = app(&f, Arc::new(InMemoryRbac::new())).await;
    let boss = boss(&f, &app).await;

    f.says("acme", "ada", StatusCode::TEMPORARY_REDIRECT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    sign_in(&app).await;
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// A row says when the forge last confirmed the membership (`seen_at`). A
/// sign-in the forge did not answer for (403) keeps the old time, so an
/// admin sees how old it is; the next 204 moves it on. A row listed only
/// for a role has none.
#[tokio::test]
async fn seen_at_is_listed_and_kept_when_the_forge_does_not_answer() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let app = app(&f, rbac.clone()).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });
    let seen_at = |list: &serde_json::Value, id: &str| {
        list.as_array()
            .unwrap()
            .iter()
            .find(|r| r["id"] == id)
            .unwrap()["seen_at"]
            .clone()
    };

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    let first = seen_at(&get_json(&app, &boss, "/v1/orgs/acme/members").await, &id);
    assert!(first.as_i64().is_some_and(|t| t > 0), "{first}");

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    f.says("acme", "ada", StatusCode::FORBIDDEN);
    f.signs_in(ada.clone());
    sign_in(&app).await;
    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    assert_eq!(seen_at(&list, &id), first, "a 403 keeps the old time");

    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada);
    sign_in(&app).await;
    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    assert!(seen_at(&list, &id).as_i64() > first.as_i64(), "{list}");

    f.signs_in(serde_json::json!({ "id": 14, "login": "dan" }));
    let (_, dan) = sign_in(&app).await;
    rbac.grant(
        &Binding {
            subject: dan.clone(),
            scope: Scope::Org("acme".into()),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    assert_eq!(seen_at(&list, &dan), serde_json::Value::Null);
}

/// `n` GitHub org connections on the stub forge: acme, globex, then
/// `org3`, `org4`, ... each with its own installation.
pub(super) fn github_orgs(f: &Forge, n: usize) -> Vec<ForgeConnection> {
    let mut out = vec![
        github_connection(f, "acme", ACME),
        github_connection(f, "globex", GLOBEX),
    ];
    for i in 3..=n {
        let org = format!("org{i}");
        let installation = 70 + i as u64;
        f.installations
            .lock()
            .unwrap()
            .insert(org.clone(), installation);
        out.push(github_connection(f, &org, (500 + i as u64, installation)));
    }
    out.truncate(n);
    out
}

/// Six GitHub orgs on one host (git-bug 14e1dd0): the background listing
/// replaces acme's rows from GitHub's two pages. Ada, listed, keeps her row
/// with the listing's time; Bob, recorded at his sign-in and no longer
/// listed, is dropped without signing in again; a listed account nobody
/// signed in as adds nothing.
#[tokio::test]
async fn a_listing_replaces_the_orgs_rows_and_drops_a_leaver() {
    let f = forge().await;
    let (app, listing, _) = served(&f, Arc::new(InMemoryRbac::new()), github_orgs(&f, 6)).await;
    let boss = boss(&f, &app).await;
    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.says("acme", "bob", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (_, ada) = sign_in(&app).await;
    f.signs_in(serde_json::json!({ "id": 12, "login": "bob" }));
    let (_, bob) = sign_in(&app).await;
    let mut both = member_ids(&app, &boss, "acme").await;
    both.sort();
    let mut want = vec![ada.clone(), bob];
    want.sort();
    assert_eq!(both, want);

    f.lists("acme", vec![Ok(vec![11, 500]), Ok(vec![77])]);
    // After the sign-ins, which stamp the wall clock.
    let later = wall_ms() + 60_000;
    let pass = listing("replica-a").pass(|| later).await;
    assert!(pass.led);
    assert_eq!((pass.listed, pass.failed), (6, 0), "{pass:?}");

    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    let rows = list.as_array().unwrap();
    assert_eq!(rows.len(), 1, "{list}");
    assert_eq!(rows[0]["id"], ada.as_str());
    assert_eq!(rows[0]["seen_at"], later);

    // A listing stamped before her sign-in does not move her time back
    // (review F6).
    let pass = listing("replica-a").pass(|| 5_000).await;
    assert_eq!((pass.listed, pass.failed), (6, 0), "{pass:?}");
    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    assert_eq!(list.as_array().unwrap()[0]["seen_at"], later, "{list}");
}

/// Milliseconds since the epoch, as a sign-in stamps them.
fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// A listing that fails on its second page, or from an installation that
/// has not approved Members: read, keeps that org's rows as they were;
/// the other orgs are still listed in the same pass.
#[tokio::test]
async fn a_failed_listing_keeps_the_orgs_rows() {
    let f = forge().await;
    let (app, listing, _) = served(&f, Arc::new(InMemoryRbac::new()), github_orgs(&f, 6)).await;
    let boss = boss(&f, &app).await;
    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.says("globex", "ada", StatusCode::NO_CONTENT);
    f.says("org3", "ada", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (_, ada) = sign_in(&app).await;

    f.lists(
        "acme",
        vec![Ok(vec![]), Err(StatusCode::INTERNAL_SERVER_ERROR)],
    );
    f.no_members_read.lock().unwrap().push(GLOBEX.1);
    let pass = listing("replica-a").pass(|| 5_000).await;
    assert_eq!((pass.listed, pass.failed), (4, 2), "{pass:?}");

    assert_eq!(member_ids(&app, &boss, "acme").await, vec![ada.clone()]);
    assert_eq!(member_ids(&app, &boss, "globex").await, vec![ada]);
    // org3 listed fully, without Ada.
    assert!(member_ids(&app, &boss, "org3").await.is_empty());
}

/// Five GitHub orgs on the host: each sign-in asks GitHub about every org, so
/// a 404 drops the row at once, and the background listing runs too.
/// Kills: a listing that leaves out the hosts with few orgs, where somebody who
/// left and never signs in again kept everything.
#[tokio::test]
async fn up_to_five_orgs_are_checked_at_each_sign_in_and_listed() {
    let f = forge().await;
    let (app, listing, _) = served(&f, Arc::new(InMemoryRbac::new()), github_orgs(&f, 5)).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);

    let before = f.checks.load(Ordering::SeqCst);
    f.says("acme", "ada", StatusCode::NOT_FOUND);
    f.signs_in(ada);
    sign_in(&app).await;
    assert_eq!(f.checks.load(Ordering::SeqCst) - before, 5);
    assert!(member_ids(&app, &boss, "acme").await.is_empty());

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await.len(), 1);
    f.lists("acme", vec![Ok(vec![12])]);
    let pass = listing("replica-a").pass(|| wall_ms() + 60_000).await;
    assert_eq!((pass.listed, pass.failed), (5, 0));
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// Six GitHub orgs on the host: a person with no row for any of them is
/// asked about at sign-in, so a new member is listed at once. Once they
/// have a row, a sign-in asks GitHub nothing and keeps their rows; the
/// listing is what drops them.
#[tokio::test]
async fn more_than_five_orgs_are_asked_at_sign_in_only_on_a_cache_miss() {
    let f = forge().await;
    let (app, _, _) = served(&f, Arc::new(InMemoryRbac::new()), github_orgs(&f, 6)).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let before = f.checks.load(Ordering::SeqCst);
    let (_, id) = sign_in(&app).await;
    assert_eq!(
        f.checks.load(Ordering::SeqCst) - before,
        6,
        "a cache miss asks"
    );
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id.clone()]);

    f.says("acme", "ada", StatusCode::NOT_FOUND);
    f.says("globex", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada);
    let before = f.checks.load(Ordering::SeqCst);
    sign_in(&app).await;
    assert_eq!(
        f.checks.load(Ordering::SeqCst),
        before,
        "a listed person is not asked"
    );
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);
    assert!(member_ids(&app, &boss, "globex").await.is_empty());
}

/// Another replica holds the listing lease: this one lists nothing and
/// leaves every row alone.
#[tokio::test]
async fn a_replica_without_the_lease_lists_nothing() {
    let f = forge().await;
    let (app, listing, db) = served(&f, Arc::new(InMemoryRbac::new()), github_orgs(&f, 6)).await;
    let boss = boss(&f, &app).await;
    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (_, ada) = sign_in(&app).await;

    db.lease(ORG_LISTING_LEASE, "replica-b", 60_000)
        .await
        .unwrap();
    let pass = listing("replica-a").pass(|| 5_000).await;
    assert!(!pass.led);
    assert_eq!(f.lists.load(Ordering::SeqCst), 0);
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![ada]);

    // The holder lists (acme lists nobody) and drops her.
    let pass = listing("replica-b").pass(|| 5_000).await;
    assert!(pass.led);
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// The listing reads the installation's account before it lists (review
/// RT-L1). acme was renamed `acme-inc` and someone else took the name
/// `acme`: the connection still says `acme`, and the installation, still
/// account 500, is listed under its login now, so the other `acme`'s
/// members never replace Ada's row. globex's installation names another
/// account than the connection's: its listing fails and its rows stay.
#[tokio::test]
async fn a_listing_lists_the_installations_own_account_and_no_other() {
    let f = forge().await;
    let (app, listing, _) = served(&f, Arc::new(InMemoryRbac::new()), github_orgs(&f, 6)).await;
    let boss = boss(&f, &app).await;
    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.says("globex", "ada", StatusCode::NO_CONTENT);
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (_, ada) = sign_in(&app).await;

    f.accounts
        .lock()
        .unwrap()
        .insert(ACME.1, (ACME.0, "acme-inc".into()));
    f.installations
        .lock()
        .unwrap()
        .insert("acme-inc".into(), ACME.1);
    f.lists("acme-inc", vec![Ok(vec![11])]);
    f.lists("acme", vec![Ok(vec![99])]);
    f.accounts
        .lock()
        .unwrap()
        .insert(GLOBEX.1, (999, "globex".into()));
    f.lists("globex", vec![Ok(vec![])]);

    let pass = listing("replica-a").pass(|| wall_ms() + 60_000).await;
    assert_eq!((pass.listed, pass.failed), (5, 1), "{pass:?}");
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![ada.clone()]);
    assert_eq!(member_ids(&app, &boss, "globex").await, vec![ada]);
}

/// Six GitHub orgs in token mode (git-bug 14e1dd0 review): the listing
/// cannot list any of them, so it skips them, and a sign-in asks about
/// every org even for a person who already has a row. Before, the sign-in
/// asked nothing once she had a row and the listing never ran, so someone
/// who left an org kept its row.
#[tokio::test]
async fn orgs_the_listing_cannot_serve_are_asked_at_every_sign_in() {
    let f = forge().await;
    let scope = scarab_secrets::SecretScope::Org {
        org: scarab_server::FORGE_CREDENTIALS_ORG.into(),
    };
    let mut secrets = FakeSecrets::new();
    let mut connections = Vec::new();
    for mut c in github_orgs(&f, 6) {
        let org = c.org.clone().unwrap();
        let installation = c.installation_id.unwrap();
        c.credential_ref = format!("token-{org}");
        secrets = secrets.with_secret(
            &scope,
            &c.credential_ref,
            format!("ghs_{installation}").as_bytes(),
        );
        connections.push(c);
    }
    let (app, listing, _) = served_as(
        &f,
        Arc::new(InMemoryRbac::new()),
        connections,
        false,
        secrets,
    )
    .await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);

    let pass = listing("replica-a").pass(wall_ms).await;
    assert_eq!(
        (pass.listed, pass.failed, pass.skipped),
        (0, 0, 6),
        "{pass:?}"
    );
    assert_eq!(f.lists.load(Ordering::SeqCst), 0);

    // Ada leaves acme; her next sign-in asks and drops the row.
    f.says("acme", "ada", StatusCode::NOT_FOUND);
    f.signs_in(ada);
    let before = f.checks.load(Ordering::SeqCst);
    sign_in(&app).await;
    assert_eq!(f.checks.load(Ordering::SeqCst) - before, 6);
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// `org`'s connection replaced by a GitHub App connection with no
/// installation recorded (a legacy row assigned to the org): neither the
/// listing nor a sign-in can ask GitHub about its members.
async fn unpin(db: &InMemoryDb, f: &Forge, org: &str, (account_id, installation): (u64, u64)) {
    db.delete_connection(
        &format!("github-install-{installation}"),
        scarab_forge::ConnectionChange { by: "test", at: 0 },
    )
    .await
    .unwrap();
    db.put_connection(&ForgeConnection {
        id: format!("github-legacy-{org}"),
        installation_id: None,
        ..github_connection(f, org, (account_id, installation))
    })
    .await
    .unwrap();
}

/// acme's App connection has no installation recorded (git-bug 14e1dd0):
/// its members cannot be checked, so the org fails closed. Ada's earlier
/// acme row goes at her next sign-in; globex, which has an installation,
/// is checked as before and keeps her.
#[tokio::test]
async fn a_sign_in_drops_the_row_of_an_org_whose_app_is_not_installed() {
    let f = forge().await;
    let (app, _, db) = served(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![
            github_connection(&f, "acme", ACME),
            github_connection(&f, "globex", GLOBEX),
        ],
    )
    .await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });
    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.says("globex", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id.clone()]);

    unpin(&db, &f, "acme", ACME).await;
    f.signs_in(ada);
    let before = f.checks.load(Ordering::SeqCst);
    sign_in(&app).await;
    assert_eq!(
        f.checks.load(Ordering::SeqCst) - before,
        1,
        "globex is asked, acme is not"
    );
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
    assert_eq!(member_ids(&app, &boss, "globex").await, vec![id]);
}

/// The same org, and Ada, who left acme, never signs in again: the next
/// listing pass removes acme's rows, on a host with few orgs and on a busier
/// one. globex, which has an installation and lists her, keeps her.
#[tokio::test]
async fn a_listing_pass_drops_the_rows_of_an_org_whose_app_is_not_installed() {
    for (n, listed) in [(2, 1), (6, 5)] {
        let f = forge().await;
        let (app, listing, db) =
            served(&f, Arc::new(InMemoryRbac::new()), github_orgs(&f, n)).await;
        let boss = boss(&f, &app).await;
        f.says("acme", "ada", StatusCode::NO_CONTENT);
        f.says("globex", "ada", StatusCode::NO_CONTENT);
        f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
        let (_, ada) = sign_in(&app).await;
        assert_eq!(member_ids(&app, &boss, "acme").await, vec![ada.clone()]);

        unpin(&db, &f, "acme", ACME).await;
        f.lists("globex", vec![Ok(vec![11])]);
        let pass = listing("replica-a").pass(|| wall_ms() + 60_000).await;
        assert_eq!(
            (pass.listed, pass.failed, pass.unchecked),
            (listed, 0, 1),
            "{n} orgs: {pass:?}"
        );
        assert!(member_ids(&app, &boss, "acme").await.is_empty(), "{n} orgs");
        assert_eq!(
            member_ids(&app, &boss, "globex").await,
            vec![ada],
            "{n} orgs"
        );
    }
}

/// A GitHub connection in token mode serves acme, and Ada is its member.
/// acme is renamed on GitHub, so its old name answers 404 for the org
/// itself: that says nothing about Ada, and her row stays.
/// Kills: a 404 for an org that no longer answers under its stored name
/// read as "not a member".
#[tokio::test]
async fn a_404_for_a_renamed_github_org_keeps_the_row() {
    let f = forge().await;
    let scope = scarab_secrets::SecretScope::Org {
        org: scarab_server::FORGE_CREDENTIALS_ORG.into(),
    };
    let mut c = github_connection(&f, "acme", ACME);
    c.credential_ref = "token-acme".into();
    let secrets =
        FakeSecrets::new().with_secret(&scope, "token-acme", format!("ghs_{}", ACME.1).as_bytes());
    let (app, _, _) = served_as(&f, Arc::new(InMemoryRbac::new()), vec![c], false, secrets).await;
    let boss = boss(&f, &app).await;
    let ada = serde_json::json!({ "id": 11, "login": "ada" });

    f.says("acme", "ada", StatusCode::NO_CONTENT);
    f.signs_in(ada.clone());
    let (_, id) = sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id.clone()]);

    f.github_renames("acme", "acme-inc");
    f.signs_in(ada);
    sign_in(&app).await;
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![id]);
}

/// The router over the stub forge with two login providers: `default`, the
/// forge's (as [`oauth_config`]), and `sso`, which is no forge's. A person
/// signs in with `sso` and links their forge account; `boss` signs in with
/// `default`.
async fn linking(
    f: &Forge,
    rbac: Arc<InMemoryRbac>,
    connections: Vec<ForgeConnection>,
) -> axum::Router {
    let db = Arc::new(InMemoryDb::new());
    for c in &connections {
        db.put_connection(c).await.unwrap();
    }
    let adapters = Arc::new(RegistryForge::new(
        db.clone(),
        Arc::new(FakeSecrets::new()),
        Some("4323648".into()),
        Some(app_pem()),
    ));
    let identities = Arc::new(InMemoryIdentities::with_rbac(rbac.clone()));
    let forge_login = Arc::new(
        OAuthAuthenticator::new(oauth_config(f))
            .with_identities(identities.clone())
            .with_forge_org_memberships(db.clone(), adapters.clone()),
    );
    let sso = Arc::new(
        OAuthAuthenticator::new(OAuthConfig {
            provider_id: "sso".into(),
            name: "SSO".into(),
            unqualified_ids: false,
            forge_url: None,
            ..oauth_config(f)
        })
        .with_identities(identities.clone())
        .with_forge_org_memberships(db.clone(), adapters),
    );
    let logs = Arc::new(LogService::new(
        Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    router(
        AppState::new(db.clone(), Arc::new(FakeClock::new(1_000)), logs)
            .with_public_url("https://scarab.example.com")
            .with_auth(forge_login.clone(), Arc::new(InMemorySessions::new()))
            .with_oauth_login(forge_login)
            .with_oauth_login(sso)
            .with_rbac(rbac)
            .with_identities(identities)
            .with_forge_connections(db.clone()),
    )
}

/// Link the account the stub forge proves (provider `default`) to the
/// person signed in as `session`; where the callback sends the browser.
async fn link_forge_account(app: &axum::Router, session: &Session) -> String {
    let resp = app
        .clone()
        .oneshot(
            Request::post("/v1/me/identities/link")
                .header(
                    "cookie",
                    format!(
                        "scarab_session={}; scarab_csrf={}",
                        session.cookie, session.csrf
                    ),
                )
                .header("x-csrf-token", &session.csrf)
                .header("content-type", "application/json")
                .body(Body::from(
                    serde_json::json!({ "provider": "default" }).to_string(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "the link starts");
    let flow = cookie(&resp, "scarab_oauth_state").unwrap();
    let state = flow.split('.').next().unwrap().to_string();
    let resp = app
        .clone()
        .oneshot(
            Request::get(format!("/v1/auth/callback?code=good-code&state={state}"))
                .header(
                    "cookie",
                    format!(
                        "scarab_session={}; scarab_oauth_state={flow}",
                        session.cookie
                    ),
                )
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FOUND);
    resp.headers()[axum::http::header::LOCATION]
        .to_str()
        .unwrap()
        .to_string()
}

/// Ada signs in with `sso`, which records no org, then links her Forgejo
/// account: the link asks Forgejo with the token it was issued, as a
/// sign-in does, and she is on acme's list and not on globex's.
/// Kills: a link that records nothing, so a person who signs in with the
/// company's provider is never listed; one that records for the wrong
/// Principal.
#[tokio::test]
async fn a_forgejo_link_records_the_orgs_the_user_token_lists() {
    let f = forge().await;
    let app = linking(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![
            forgejo_connection(&f, "acme"),
            forgejo_connection(&f, "globex"),
        ],
    )
    .await;
    let boss = boss(&f, &app).await;
    f.forgejo_lists(serde_json::json!([{ "id": 7, "name": "acme" }]));
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (ada_session, ada) = sign_in_with(&app, "sso").await;
    assert!(member_ids(&app, &boss, "acme").await.is_empty());

    let location = link_forge_account(&app, &ada_session).await;
    assert_eq!(location, "/settings/profile?identity_linked=default");
    assert_eq!(member_ids(&app, &boss, "acme").await, vec![ada]);
    assert!(member_ids(&app, &boss, "globex").await.is_empty());
}

/// Ada signed in with her Forgejo account when Forgejo listed no org. She
/// then tries to link a second Forgejo account, which Forgejo lists in
/// acme: the link is refused, and nothing is recorded for her.
/// Kills: memberships recorded before the link's outcome is known, which
/// would list her through an account she does not hold.
#[tokio::test]
async fn a_refused_link_records_nothing() {
    let f = forge().await;
    let app = linking(
        &f,
        Arc::new(InMemoryRbac::new()),
        vec![forgejo_connection(&f, "acme")],
    )
    .await;
    let boss = boss(&f, &app).await;
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (ada_session, _) = sign_in_with(&app, "default").await;
    assert!(member_ids(&app, &boss, "acme").await.is_empty());

    f.forgejo_lists(serde_json::json!([{ "id": 7, "name": "acme" }]));
    f.signs_in(serde_json::json!({ "id": 21, "login": "ada-two" }));
    let location = link_forge_account(&app, &ada_session).await;
    assert!(
        location.starts_with("/settings/profile?identity_link_error="),
        "{location}"
    );
    assert!(member_ids(&app, &boss, "acme").await.is_empty());
}

/// Members names each person's linked account on the org's forge. Ada
/// linked her Forgejo account; Dan signed in with `sso` only and holds a
/// role. Her `sso` account is not a forge account and is not listed.
/// Kills: a field that lists every linked account, or none.
#[tokio::test]
async fn members_name_each_persons_forge_account() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let app = linking(&f, rbac.clone(), vec![forgejo_connection(&f, "acme")]).await;
    let boss = boss(&f, &app).await;
    f.forgejo_lists(serde_json::json!([{ "id": 7, "name": "acme" }]));
    f.signs_in(serde_json::json!({ "id": 11, "login": "ada" }));
    let (ada_session, ada) = sign_in_with(&app, "sso").await;
    link_forge_account(&app, &ada_session).await;
    f.signs_in(serde_json::json!({ "id": 14, "login": "dan" }));
    let (_, dan) = sign_in_with(&app, "sso").await;
    rbac.grant(
        &Binding {
            subject: dan.clone(),
            scope: Scope::Org("acme".into()),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();

    let list = get_json(&app, &boss, "/v1/orgs/acme/members").await;
    let rows = list.as_array().unwrap();
    let ada_row = rows.iter().find(|r| r["id"] == ada.as_str()).unwrap();
    assert_eq!(
        ada_row["forge_accounts"],
        serde_json::json!([{ "provider": "default", "handle": "ada" }])
    );
    let dan_row = rows.iter().find(|r| r["id"] == dan.as_str()).unwrap();
    assert_eq!(dan_row["forge_accounts"], serde_json::json!([]));
}

/// Org names are case-sensitive keys: `Acme`'s Members list names forge
/// accounts on `Acme`'s own forges only, never on those of its case twin
/// `acme`. `Acme`'s only connection is on a forge no login provider is, so
/// its rows have no `forge_accounts` at all.
/// Kills: a connection's org compared ignoring case.
#[tokio::test]
async fn members_read_forge_accounts_from_the_orgs_own_connections_only() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let twin = ForgeConnection {
        id: "forgejo-Acme".into(),
        base_url: "https://other-forge.example".into(),
        credential_ref: "forgejo-Acme".into(),
        ..forgejo_connection(&f, "Acme")
    };
    let app = linking(&f, rbac.clone(), vec![forgejo_connection(&f, "acme"), twin]).await;
    let boss = boss(&f, &app).await;
    f.signs_in(serde_json::json!({ "id": 14, "login": "dan" }));
    let (_, dan) = sign_in(&app).await;
    rbac.grant(
        &Binding {
            subject: dan.clone(),
            scope: Scope::Org("Acme".into()),
            role: Role::Viewer,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();

    let list = get_json(&app, &boss, "/v1/orgs/Acme/members").await;
    let row = list
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == dan.as_str())
        .unwrap_or_else(|| panic!("dan is listed: {list}"));
    assert!(
        row.get("forge_accounts")
            .is_none_or(serde_json::Value::is_null),
        "{row}"
    );
}

/// A URL that spells an org in another case reads the org the server knows
/// by it, and the caller needs Administer on that org as the server spells
/// it: an admin binding on `ACME`, a spelling the server does not know,
/// reads none of `Acme`'s people, on any of the three lists.
/// Kills: authorizing the org as typed, then reading the org it folds to.
#[tokio::test]
async fn an_admin_binding_on_another_spelling_reads_nothing_of_the_org() {
    let f = forge().await;
    let rbac = Arc::new(InMemoryRbac::new());
    let app = linking(&f, rbac.clone(), vec![forgejo_connection(&f, "Acme")]).await;
    f.signs_in(serde_json::json!({ "id": 15, "login": "eve" }));
    let (eve_session, eve) = sign_in(&app).await;
    rbac.grant(
        &Binding {
            subject: eve.clone(),
            scope: Scope::Org("ACME".into()),
            role: Role::Admin,
        },
        BindingOrigin::Native,
    )
    .await
    .unwrap();
    for uri in [
        "/v1/orgs/ACME/members",
        "/v1/orgs/ACME/visitors",
        "/v1/orgs/ACME/principals?q=eve",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::get(uri)
                    .header("cookie", format!("scarab_session={}", eve_session.cookie))
                    .header("x-csrf-token", &eve_session.csrf)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{uri}");
    }
}
