//! LIVE verification of the Forgejo adapter's *shapes* against a REAL Forgejo
//! (git-bug 3863d5e).
//!
//! `contract_live.rs` next door runs the shared port contract; this file exists
//! for the things that contract cannot answer, because they are guesses
//! about Forgejo's own wire format rather than about the port:
//!
//! 1. **`/user/repos` and its pagination** — the bind pick-list is built from it,
//!    and a paginator that quietly stops after page 1 looks identical to a small
//!    instance. The tier seeds MORE than one page on purpose.
//! 2. **`config.secret` on hook creation** — whether a real Forgejo accepts the
//!    field *and then signs deliveries with it*. This is the guess that already
//!    bit us: hooks were created with no secret, so every delivery from a
//!    Scarab-registered hook would have been rejected 401 by our own endpoint,
//!    while registration reported success.
//! 3. **The push payload spelling** — normalization was written from docs, never
//!    from a delivery.
//! 4. **An AGit pull request** — one opened by pushing to `refs/for/<branch>`,
//!    which read access allows, so its head is in this repository although
//!    its author may not write there. It must be fork code (git-bug 14a694f).
//!
//! Env-gated (`SCARAB_TEST_FORGEJO=1`) exactly like the `SCARAB_TEST_KUBE` tier,
//! so a plain `cargo test` / CI run never needs a Forgejo. The lifecycle is
//! owned by `just test e2e`; see `deploy/kind/README.md`.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use scarab_forge::{Event, ForgePort, HookRegistration, RepoRef, WebhookDelivery};
use scarab_forge_forgejo::{normalize, verify_signature, ForgejoForge};

/// The env guard every scenario starts with. A macro (not a fn) so the `return`
/// leaves the calling test — the same shape as `scarab-e2e`'s `require_e2e!`.
macro_rules! require_forgejo {
    () => {
        if std::env::var("SCARAB_TEST_FORGEJO").ok().as_deref() != Some("1") {
            eprintln!(
                "SKIPPED (live Forgejo): set SCARAB_TEST_FORGEJO=1 against a seeded instance — \
                 `just test e2e` owns the lifecycle (deploy/kind/forgejo.yaml)"
            );
            return;
        }
    };
}

fn env(key: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| panic!("{key} is not set — `just test e2e` writes it"))
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .expect("reqwest client")
}

/// Everything an evidence run produces lands here, so a green run leaves behind
/// the REAL payloads rather than only an assertion that passed. Promote a file
/// from here into a fixture if you want to pin a shape without a Forgejo.
fn capture_dir() -> std::path::PathBuf {
    let dir =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/forgejo-capture");
    std::fs::create_dir_all(&dir).expect("create the capture dir");
    dir
}

fn capture(name: &str, contents: &str) {
    let path = capture_dir().join(name);
    std::fs::write(&path, contents).expect("write the capture file");
    eprintln!("captured: {}", path.display());
}

/// A repository on the live Forgejo, and the token that writes to it.
struct LiveRepo<'a> {
    base: &'a str,
    token: &'a str,
    owner: &'a str,
    name: &'a str,
}

/// Commit a new file through the contents API. Forgejo turns this into a real
/// commit on `main` and fires a real `push` webhook — the same delivery a
/// `git push` produces, without needing an SSH key or a clone in the test.
async fn commit_file(
    client: &reqwest::Client,
    repo: &LiveRepo<'_>,
    path: &str,
    contents: &str,
    message: &str,
) {
    let LiveRepo {
        base,
        token,
        owner,
        name,
    } = repo;
    use base64::Engine as _;
    let body = serde_json::json!({
        "content": base64::engine::general_purpose::STANDARD.encode(contents),
        "message": message,
        "branch": "main",
    });
    let resp = client
        .post(format!(
            "{base}/api/v1/repos/{owner}/{name}/contents/{path}"
        ))
        .header("authorization", format!("token {token}"))
        .json(&body)
        .send()
        .await
        .expect("POST contents");
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "committing {path} to {owner}/{name} failed ({status}): {text}"
    );
}

// --- the delivery capture listener -------------------------------------------

#[derive(Clone, Debug)]
struct Delivery {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Delivery {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

type Inbox = Arc<Mutex<Vec<Delivery>>>;

/// A listener on the docker host that records what Forgejo actually posts.
/// Bound on 0.0.0.0 because the delivery arrives from inside the container.
async fn capture_listener() -> (u16, Inbox) {
    async fn sink(State(inbox): State<Inbox>, headers: HeaderMap, body: Bytes) -> &'static str {
        inbox.lock().expect("inbox lock").push(Delivery {
            headers: headers
                .iter()
                .map(|(k, v)| {
                    (
                        k.as_str().to_string(),
                        v.to_str().unwrap_or_default().to_string(),
                    )
                })
                .collect(),
            body: body.to_vec(),
        });
        "accepted"
    }
    let inbox: Inbox = Arc::new(Mutex::new(Vec::new()));
    let app = axum::Router::new()
        .route("/webhooks/forgejo", post(sink))
        .with_state(inbox.clone());
    let listener = tokio::net::TcpListener::bind("0.0.0.0:0")
        .await
        .expect("bind the capture listener");
    let port = listener.local_addr().expect("local addr").port();
    tokio::spawn(async move {
        axum::serve(listener, app).await.ok();
    });
    (port, inbox)
}

async fn await_delivery(inbox: &Inbox, timeout: Duration) -> Delivery {
    let start = Instant::now();
    loop {
        if let Some(d) = inbox.lock().expect("inbox lock").first().cloned() {
            return d;
        }
        assert!(
            start.elapsed() < timeout,
            "no delivery arrived within {timeout:?}. Forgejo refuses to deliver to \
             private/loopback addresses unless `webhook.ALLOWED_HOST_LIST` allows them \
             (deploy/kind/forgejo.yaml sets it), and the callback host must be \
             reachable from inside the container."
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

// --- 1. the pick-list -----------------------------------------------------------

/// `list_accessible_repos` really walks every page.
///
/// The tier seeds more repos than the adapter's page size, so an implementation
/// that fetched one page — or that stopped on the first SHORT page — comes back
/// with a truncated pick-list and fails here. Nothing about that failure is
/// visible in production: the admin simply cannot find their repo.
#[tokio::test(flavor = "multi_thread")]
async fn list_accessible_repos_walks_past_the_first_page() {
    require_forgejo!();

    let forge = ForgejoForge::new(
        env("SCARAB_TEST_FORGEJO_URL"),
        env("SCARAB_TEST_FORGEJO_TOKEN"),
    );
    let owner = env("SCARAB_TEST_FORGEJO_OWNER");
    let expected: usize = env_or("SCARAB_TEST_FORGEJO_REPO_TOTAL", "59")
        .parse()
        .expect("SCARAB_TEST_FORGEJO_REPO_TOTAL is a number");
    assert!(
        expected > 50,
        "the seed must exceed the adapter's page size (50) or this test proves nothing; \
         got {expected} — raise FORGEJO_PAD_REPOS"
    );

    let repos = forge
        .list_accessible_repos()
        .await
        .expect("/user/repos is readable with the configured token");
    capture(
        "user-repos.json",
        &serde_json::to_string_pretty(
            &repos
                .iter()
                .map(|r| format!("{}/{}", r.owner, r.name))
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    );

    assert_eq!(
        repos.len(),
        expected,
        "every seeded repo must appear; a page-1-only walk returns 50"
    );
    // A paginator that ignored `page=` would return page 1 over and over: the
    // count could still look right while the SET is wrong.
    let unique: BTreeSet<_> = repos.iter().map(|r| (&r.owner, &r.name)).collect();
    assert_eq!(unique.len(), repos.len(), "duplicate rows: {repos:?}");
    // The owner spelling actually used by the real response — `repos_from_page`
    // accepts `login` or `username`, and an owner-less row is dropped silently,
    // so an empty owner here would mean the pick-list lost its coordinates.
    // The admin's own repos, plus the team org's repo, which it owns through
    // the org (seeded for the list_collaborators cases).
    let team_org = env("SCARAB_TEST_FORGEJO_TEAM_ORG");
    for r in &repos {
        assert!(
            r.owner == owner || r.owner == team_org,
            "every seeded repo belongs to {owner} or {team_org}: {r:?}"
        );
    }
    // And the two working repos are in the set, not just the filler.
    for name in [
        env("SCARAB_TEST_FORGEJO_HOOK_REPO"),
        env("SCARAB_TEST_FORGEJO_ONBOARD_REPO"),
    ] {
        assert!(
            repos.iter().any(|r| r.name == name),
            "{name} missing from the pick-list"
        );
    }
}

// --- 2 + 3. registration, signing, and the payload spelling ---------------------

/// The guess that already bit us, answered by Forgejo itself: a hook this adapter
/// registers must arrive **signed with the secret we configured**, and the push
/// payload it carries must be one `normalize` understands.
///
/// The proof that `config.secret` was accepted is not a readback — Forgejo
/// redacts hook secrets from `GET /hooks` — it is that
/// [`verify_signature`] accepts the real delivery under the same secret. That is
/// also exactly the check `/webhooks/forgejo` performs, so a green assertion here
/// means a real push cannot 401.
#[tokio::test(flavor = "multi_thread")]
async fn a_registered_hook_delivers_a_signed_push_we_can_normalize() {
    require_forgejo!();

    let base = env("SCARAB_TEST_FORGEJO_URL");
    let token = env("SCARAB_TEST_FORGEJO_TOKEN");
    let secret = env("SCARAB_TEST_FORGEJO_WEBHOOK_SECRET");
    let owner = env("SCARAB_TEST_FORGEJO_OWNER");
    let name = env("SCARAB_TEST_FORGEJO_HOOK_REPO");
    let callback_host = env_or("SCARAB_TEST_FORGEJO_CALLBACK_HOST", "host.docker.internal");
    let repo = RepoRef {
        owner: owner.clone(),
        name: name.clone(),
    };
    let client = http();

    let (port, inbox) = capture_listener().await;
    let callback = format!("http://{callback_host}:{port}/webhooks/forgejo");

    // First under an older secret, as a hook made before the secret changed
    // (git-bug 27006cc).
    ForgejoForge::new(&base, &token)
        .register_webhook(
            &repo,
            &HookRegistration {
                callback_url: callback.clone(),
                secret: Some("an-older-secret".into()),
                replaces: Vec::new(),
            },
        )
        .await
        .expect("register_webhook against a real Forgejo");
    // Then under the current one. Idempotency, against the REAL list
    // response: Forgejo 16 reports a hook's callback at top-level `url` and
    // marks `config` deprecated, so an adapter that only read `config.url`
    // would create a second hook here — and every later push would fan out
    // into duplicate runs. And the replaced hook must carry the current
    // secret: the delivery below is verified under it.
    let forge = ForgejoForge::new(&base, &token);
    forge
        .register_webhook(
            &repo,
            &HookRegistration {
                callback_url: callback.clone(),
                secret: Some(secret.clone()),
                replaces: Vec::new(),
            },
        )
        .await
        .expect("re-registration replaces the hook");

    let hooks: serde_json::Value = client
        .get(format!("{base}/api/v1/repos/{owner}/{name}/hooks"))
        .header("authorization", format!("token {token}"))
        .send()
        .await
        .expect("GET hooks")
        .json()
        .await
        .expect("hooks JSON");
    capture("hooks.json", &serde_json::to_string_pretty(&hooks).unwrap());
    let matching = hooks
        .as_array()
        .expect("hooks is an array")
        .iter()
        .filter(|h| {
            h.get("url").and_then(serde_json::Value::as_str) == Some(callback.as_str())
                || h.pointer("/config/url").and_then(serde_json::Value::as_str)
                    == Some(callback.as_str())
        })
        .count();
    assert_eq!(
        matching, 1,
        "exactly one hook for {callback}; two means the idempotency check missed \
         the URL spelling this Forgejo uses: {hooks:#}"
    );

    // --- the real push -------------------------------------------------------
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis();
    let message = "feat: prove the forgejo delivery path";
    commit_file(
        &client,
        &LiveRepo {
            base: &base,
            token: &token,
            owner: &owner,
            name: &name,
        },
        &format!("pushes/{stamp}.txt"),
        "scarab forgejo verification\n",
        message,
    )
    .await;

    let delivery = await_delivery(&inbox, Duration::from_secs(90)).await;
    capture(
        "push-headers.txt",
        &delivery
            .headers
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    capture(
        "push-payload.json",
        &String::from_utf8_lossy(&delivery.body),
    );

    // The event + signature headers the server reads (`forgejo_webhook` accepts
    // the `x-forgejo-*` spelling or the `x-gitea-*` one).
    let event = delivery
        .header("x-forgejo-event")
        .or_else(|| delivery.header("x-gitea-event"))
        .expect("a delivery must name its event")
        .to_string();
    assert_eq!(event, "push", "headers: {:?}", delivery.headers);
    let signature = delivery
        .header("x-forgejo-signature")
        .or_else(|| delivery.header("x-gitea-signature"))
        .unwrap_or_else(|| {
            panic!(
                "the delivery arrived UNSIGNED — `config.secret` was not honoured. \
                 Headers: {:?}",
                delivery.headers
            )
        })
        .to_string();

    // THE assertion: the secret we put in `config.secret` is the one Forgejo
    // signed with. This is byte-for-byte what `/webhooks/forgejo` does.
    verify_signature(secret.as_bytes(), &delivery.body, Some(&signature))
        .expect("the real signature must verify under the registered secret");

    // --- the payload spelling ------------------------------------------------
    let payload: serde_json::Value =
        serde_json::from_slice(&delivery.body).expect("the delivery body is JSON");
    let owner_spelling = ["login", "username"]
        .into_iter()
        .find(|k| payload.pointer(&format!("/repository/owner/{k}")).is_some())
        .unwrap_or_else(|| {
            panic!("repository.owner carries neither `login` nor `username`: {payload:#}")
        });
    eprintln!("real push payload spells repository.owner.{owner_spelling}");
    assert_eq!(
        payload
            .pointer(&format!("/repository/owner/{owner_spelling}"))
            .and_then(serde_json::Value::as_str),
        Some(owner.as_str())
    );

    let normalized = normalize(&WebhookDelivery {
        id: delivery
            .header("x-forgejo-delivery")
            .or_else(|| delivery.header("x-gitea-delivery"))
            .unwrap_or_default()
            .to_string(),
        event,
        signature: Some(signature),
        payload: payload.clone(),
    })
    .expect("a real push delivery must normalize");
    match normalized {
        Event::Push {
            repo: got,
            r#ref,
            after,
            message: got_message,
            ..
        } => {
            assert_eq!(got, repo);
            assert_eq!(r#ref, "refs/heads/main");
            assert_eq!(
                after.len(),
                40,
                "`after` must be the new tip SHA, got {after:?}"
            );
            assert!(
                got_message.starts_with(message),
                "head_commit.message feeds the run Headline (ADR-0057); got {got_message:?}"
            );
        }
        other => panic!("a push delivery normalized to {other:?}"),
    }
}

// --- 4. who has access (ADR-0069 s7) --------------------------------------------

/// A Forgejo user's numeric id, as `GET /api/v1/users/{name}` reports it —
/// the id `/api/v1/user` hands a sign-in, and so the id an import must pin.
async fn user_id(login: &str) -> String {
    let resp = reqwest::Client::new()
        .get(format!(
            "{}/api/v1/users/{login}",
            env("SCARAB_TEST_FORGEJO_URL").trim_end_matches('/')
        ))
        .header(
            "authorization",
            format!("token {}", env("SCARAB_TEST_FORGEJO_TOKEN")),
        )
        .send()
        .await
        .expect("GET /users/{name}");
    let body: serde_json::Value = resp.json().await.expect("user JSON");
    body["id"]
        .as_u64()
        .unwrap_or_else(|| panic!("no numeric id for {login}: {body}"))
        .to_string()
}

/// `list_collaborators` on a REAL org repo reaches everyone with access — the
/// org owner (via the Owners team), a write team member, a read collaborator —
/// each under the numeric id a sign-in would present, at the effective level.
///
/// The three wire guesses this pins (all made from docs, never from a live
/// instance): that `/repos/{o}/{r}/teams` lists the Owners team too, that
/// `/teams/{id}/members` returns `id` + `login`, and that the per-user
/// permission endpoint answers for someone who is NOT a collaborator. Any one
/// being wrong drops a person from the list — and a re-sync then revokes them.
#[tokio::test(flavor = "multi_thread")]
async fn list_collaborators_reaches_owner_team_member_and_collaborator() {
    require_forgejo!();
    let forge = ForgejoForge::new(
        env("SCARAB_TEST_FORGEJO_URL"),
        env("SCARAB_TEST_FORGEJO_TOKEN"),
    );
    let repo = RepoRef {
        owner: env("SCARAB_TEST_FORGEJO_TEAM_ORG"),
        name: env("SCARAB_TEST_FORGEJO_TEAM_REPO"),
    };
    let got = forge
        .list_collaborators(&repo)
        .await
        .expect("the org repo's access list is readable with the admin token");
    capture(
        "collaborators-org.json",
        &serde_json::to_string_pretty(&got).unwrap(),
    );
    let find = |login: &str| {
        got.iter()
            .find(|c| c.login == login)
            .unwrap_or_else(|| panic!("{login} missing from {got:?}"))
            .clone()
    };

    let owner = find(&env("SCARAB_TEST_FORGEJO_OWNER"));
    assert!(
        owner.permissions.admin,
        "the org owner administers it: {owner:?}"
    );
    let member = find(&env("SCARAB_TEST_FORGEJO_TEAM_MEMBER"));
    assert!(
        member.permissions.write && !member.permissions.admin,
        "team access is write: {member:?}"
    );
    let colin = find(&env("SCARAB_TEST_FORGEJO_COLLABORATOR"));
    assert!(
        colin.permissions.read && !colin.permissions.write,
        "collaborator access is read: {colin:?}"
    );
    for c in [&owner, &member, &colin] {
        assert_eq!(
            c.external_id,
            user_id(&c.login).await,
            "pinned by the id a sign-in presents"
        );
    }
}

/// Who is in a team (ADR-0098), read with a token that has the scope
/// `read:organization` and no other, minted here: the seeded one has every
/// scope. Someone taken out of the team is gone from the next read.
#[tokio::test(flavor = "multi_thread")]
async fn a_token_with_read_organization_alone_reads_a_teams_members() {
    require_forgejo!();
    let base = env("SCARAB_TEST_FORGEJO_URL")
        .trim_end_matches('/')
        .to_string();
    let (owner, org) = (
        env("SCARAB_TEST_FORGEJO_OWNER"),
        env("SCARAB_TEST_FORGEJO_TEAM_ORG"),
    );
    let member = env("SCARAB_TEST_FORGEJO_TEAM_MEMBER");
    let name = format!("scarab-teams-{}", std::process::id());
    let client = http();
    let password = env("SCARAB_TEST_FORGEJO_ADMIN_PASSWORD");
    let tokens = format!("{base}/api/v1/users/{owner}/tokens");
    let minted: serde_json::Value = client
        .post(&tokens)
        .basic_auth(&owner, Some(&password))
        .json(&serde_json::json!({ "name": name, "scopes": ["read:organization"] }))
        .send()
        .await
        .expect("POST a token")
        .json()
        .await
        .expect("token JSON");
    let least = minted["sha1"]
        .as_str()
        .unwrap_or_else(|| panic!("no token minted: {minted}"));

    let admin = format!("token {}", env("SCARAB_TEST_FORGEJO_TOKEN"));
    let call = |method: reqwest::Method, path: String| {
        client
            .request(method, format!("{base}/api/v1{path}"))
            .header("authorization", &admin)
    };
    let team: serde_json::Value = call(reqwest::Method::POST, format!("/orgs/{org}/teams"))
        .json(&serde_json::json!({
            "name": name, "permission": "read", "units": ["repo.code"],
        }))
        .send()
        .await
        .expect("POST a team")
        .json()
        .await
        .expect("team JSON");
    let id = team["id"]
        .as_u64()
        .unwrap_or_else(|| panic!("no team created: {team}"));
    let in_team = format!("/teams/{id}/members/{member}");
    let added = call(reqwest::Method::PUT, in_team.clone()).send().await;
    assert!(added.unwrap().status().is_success());

    let forge = ForgejoForge::new(&base, least);
    let account = ForgejoForge::new(&base, env("SCARAB_TEST_FORGEJO_TOKEN"))
        .account(&org)
        .await
        .expect("the org's id")
        .id;
    let teams = forge.list_teams(&org, account).await;
    let members = forge.team_members(account, id, 500).await;
    let removed = call(reqwest::Method::DELETE, in_team).send().await;
    let after = forge.team_members(account, id, 500).await;
    // Cleaned up before anything is asserted about the reads.
    let _ = call(reqwest::Method::DELETE, format!("/teams/{id}"))
        .send()
        .await;
    let _ = client
        .delete(format!("{tokens}/{name}"))
        .basic_auth(&owner, Some(&password))
        .send()
        .await;

    let listed = teams.expect("the org's teams");
    assert!(
        listed
            .iter()
            .any(|t| t.id == id && t.path == format!("{org}/{name}")),
        "{listed:?}"
    );
    let members = members.expect("the team's members");
    let expected = user_id(&member).await;
    assert_eq!(
        members
            .iter()
            .map(|m| m.external_id.as_str())
            .collect::<Vec<_>>(),
        [expected]
    );
    assert!(removed.unwrap().status().is_success());
    assert_eq!(after.expect("the team without its member"), []);
}

/// A USER-owned repo has no teams; its owner has access by ownership alone and
/// must still be listed (as admin).
#[tokio::test(flavor = "multi_thread")]
async fn list_collaborators_includes_a_user_repos_owner() {
    require_forgejo!();
    let forge = ForgejoForge::new(
        env("SCARAB_TEST_FORGEJO_URL"),
        env("SCARAB_TEST_FORGEJO_TOKEN"),
    );
    let owner = env("SCARAB_TEST_FORGEJO_OWNER");
    let got = forge
        .list_collaborators(&RepoRef {
            owner: owner.clone(),
            name: env("SCARAB_TEST_FORGEJO_HOOK_REPO"),
        })
        .await
        .expect("a user repo's access list is readable");
    capture(
        "collaborators-user.json",
        &serde_json::to_string_pretty(&got).unwrap(),
    );
    let me = got
        .iter()
        .find(|c| c.login == owner)
        .unwrap_or_else(|| panic!("owner {owner} missing from {got:?}"));
    assert!(me.permissions.admin);
    assert_eq!(me.external_id, user_id(&owner).await);
}

/// `commit_in_branch` against a real Forgejo's compare (GH 316): an older
/// commit of `main` and `main`'s head are in `main`'s history; a commit on
/// another branch is not. The adapter reads "no commits from the merge base
/// to the commit" as "in the history", which is a guess about Forgejo's
/// compare this pins.
#[tokio::test]
async fn commit_in_branch_reads_mains_history_from_the_compare() {
    use scarab_forge::RefKind;
    require_forgejo!();
    let base = env("SCARAB_TEST_FORGEJO_URL");
    let token = env("SCARAB_TEST_FORGEJO_TOKEN");
    let owner = env("SCARAB_TEST_FORGEJO_OWNER");
    let name = env("SCARAB_TEST_FORGEJO_HOOK_REPO");
    let repo = RepoRef {
        owner: owner.clone(),
        name: name.clone(),
    };
    let client = http();
    let forge = ForgejoForge::new(&base, &token);
    let tag = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let head_of = |branch: String| {
        let (forge, repo) = (&forge, &repo);
        async move {
            forge
                .ref_commit(repo, RefKind::Branch, &branch)
                .await
                .expect("ref_commit")
                .expect("the branch exists")
        }
    };

    for step in ["a", "b"] {
        commit_file(
            &client,
            &LiveRepo {
                base: &base,
                token: &token,
                owner: &owner,
                name: &name,
            },
            &format!("history/{tag}-{step}.txt"),
            step,
            &format!("history {step}"),
        )
        .await;
    }
    let head = head_of("main".into()).await;
    let older = {
        let commit: serde_json::Value = client
            .get(format!(
                "{base}/api/v1/repos/{owner}/{name}/git/commits/{head}"
            ))
            .header("authorization", format!("token {token}"))
            .send()
            .await
            .expect("GET commit")
            .json()
            .await
            .expect("commit JSON");
        commit["parents"][0]["sha"]
            .as_str()
            .expect("main's head has a parent")
            .to_string()
    };

    // A commit on a new branch made from main.
    let topic = format!("topic-{tag}");
    let resp = client
        .post(format!(
            "{base}/api/v1/repos/{owner}/{name}/contents/history/{tag}-topic.txt"
        ))
        .header("authorization", format!("token {token}"))
        .json(&serde_json::json!({
            "content": "dG9waWM=",
            "message": "topic",
            "branch": "main",
            "new_branch": topic,
        }))
        .send()
        .await
        .expect("POST contents on a new branch");
    assert!(resp.status().is_success(), "{}", resp.status());
    let on_topic = head_of(topic).await;

    let answer = |sha: String| {
        let (forge, repo) = (&forge, &repo);
        async move {
            forge
                .commit_in_branch(repo, "main", &sha)
                .await
                .expect("commit_in_branch")
        }
    };
    assert!(
        answer(older.clone()).await,
        "an older commit of main: {older}"
    );
    assert!(answer(head.clone()).await, "main's head: {head}");
    assert!(
        !answer(on_topic.clone()).await,
        "a commit on another branch: {on_topic}"
    );

    // An orphan commit: no history shared with main, as one pushed with a
    // fork's pull request lands in the repository. Forgejo's compare lists
    // no commits for it, which must not read as "in main".
    let orphan = push_orphan_commit(&base, &token, &owner, &name, &format!("orphan-{tag}"));
    assert!(!answer(orphan.clone()).await, "an orphan commit: {orphan}");
}

/// Push a commit with no parent to a new branch `branch` of `owner/name`
/// with `git`, and return its SHA. The contents API cannot make one.
fn push_orphan_commit(base: &str, token: &str, owner: &str, name: &str, branch: &str) -> String {
    let dir = std::env::temp_dir().join(format!("scarab-{branch}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the orphan repo dir");
    let git = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(&dir)
            .args([
                "-c",
                "user.name=scarab-test",
                "-c",
                "user.email=test@example.invalid",
            ])
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    git(&["init", "-q"]);
    git(&["commit", "-q", "--allow-empty", "-m", "orphan"]);
    let sha = git(&["rev-parse", "HEAD"]);
    let (scheme, host) = base.split_once("://").expect("a URL with a scheme");
    let remote = format!("{scheme}://scarab-test:{token}@{host}/{owner}/{name}.git");
    git(&["push", "-q", &remote, &format!("HEAD:refs/heads/{branch}")]);
    let _ = std::fs::remove_dir_all(&dir);
    sha
}

// --- 6. a pull request opened by a push to refs/for (AGit) -----------------------

/// Run `git` in `dir`, as `user` with `password` for a remote.
fn git_as(
    dir: &std::path::Path,
    user: &str,
    password: &str,
    args: &[&str],
) -> std::process::Output {
    use base64::Engine as _;
    let basic = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
    std::process::Command::new("git")
        .arg("-C")
        .arg(dir)
        // In the environment, not in the arguments that `ps` shows.
        .env("GIT_CONFIG_COUNT", "1")
        .env("GIT_CONFIG_KEY_0", "http.extraHeader")
        .env(
            "GIT_CONFIG_VALUE_0",
            format!("Authorization: Basic {basic}"),
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "user.name=scarab-test"])
        .args(["-c", "user.email=test@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("run git")
}

/// The first delivery of `event` with `action`.
async fn await_event(inbox: &Inbox, event: &str, action: &str) -> Delivery {
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let found = inbox.lock().expect("inbox lock").iter().find_map(|d| {
            let named = d
                .header("x-forgejo-event")
                .or_else(|| d.header("x-gitea-event"))
                == Some(event);
            let body: serde_json::Value = serde_json::from_slice(&d.body).ok()?;
            (named && body["action"] == action).then(|| d.clone())
        });
        if let Some(d) = found {
            return d;
        }
        assert!(
            Instant::now() < deadline,
            "no `{event}` delivery with action `{action}` within 90s"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// `colin` may only read `verify-org/team-repo`: Forgejo refuses his push to
/// a branch, and takes his push to `refs/for/main/<topic>`, which opens a
/// pull request whose head repository is this one. The adapter must call it
/// fork code, from the delivery a real Forgejo sends (git-bug 14a694f).
/// `just test record-agit` keeps the two answers as fixtures.
///
/// Mutation killed: own code whenever the head repository is the base one.
#[tokio::test(flavor = "multi_thread")]
async fn an_agit_pull_request_from_a_reader_is_fork_code() {
    require_forgejo!();
    let base = env("SCARAB_TEST_FORGEJO_URL");
    let token = env("SCARAB_TEST_FORGEJO_TOKEN");
    let secret = env("SCARAB_TEST_FORGEJO_WEBHOOK_SECRET");
    let owner = env("SCARAB_TEST_FORGEJO_TEAM_ORG");
    let name = env("SCARAB_TEST_FORGEJO_TEAM_REPO");
    let reader = env("SCARAB_TEST_FORGEJO_COLLABORATOR");
    // forgejo.sh gives every user it creates the admin's password.
    let password = env("SCARAB_TEST_FORGEJO_ADMIN_PASSWORD");
    let callback_host = env_or("SCARAB_TEST_FORGEJO_CALLBACK_HOST", "host.docker.internal");
    let repo = RepoRef {
        owner: owner.clone(),
        name: name.clone(),
    };
    let client = http();
    let api = format!("{base}/api/v1/repos/{owner}/{name}");

    let (port, inbox) = capture_listener().await;
    let callback = format!("http://{callback_host}:{port}/webhooks/forgejo");
    ForgejoForge::new(&base, &token)
        .register_webhook(
            &repo,
            &HookRegistration {
                callback_url: callback.clone(),
                secret: Some(secret.clone()),
                replaces: Vec::new(),
            },
        )
        .await
        .expect("register the hook");

    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_millis();
    let dir = std::env::temp_dir().join(format!("scarab-agit-{stamp}"));
    std::fs::create_dir_all(&dir).expect("create the clone dir");
    let git = |args: &[&str]| git_as(&dir, &reader, &password, args);
    let ok = |args: &[&str]| {
        let out = git(args);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "git {args:?}: {err}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    };
    ok(&["clone", "-q", &format!("{base}/{owner}/{name}.git"), "."]);
    std::fs::write(dir.join("agit.txt"), format!("{stamp}\n")).expect("write a file");
    ok(&["add", "agit.txt"]);
    ok(&["commit", "-q", "-m", "agit: a change from a reader"]);
    let head = ok(&["rev-parse", "HEAD"]);

    let branch = git(&[
        "push",
        "-q",
        "origin",
        &format!("HEAD:refs/heads/agit-{stamp}"),
    ]);
    assert!(
        !branch.status.success(),
        "{reader} pushed a branch, so has write access and this case shows nothing"
    );
    ok(&[
        "push",
        "-q",
        "origin",
        &format!("HEAD:refs/for/main/topic-{stamp}"),
    ]);
    let _ = std::fs::remove_dir_all(&dir);

    let delivery = await_event(&inbox, "pull_request", "opened").await;
    let payload: serde_json::Value =
        serde_json::from_slice(&delivery.body).expect("the delivery is JSON");
    capture(
        "agit-pull-request-webhook.json",
        &serde_json::to_string_pretty(&payload).unwrap(),
    );
    let number = payload["number"].as_u64().expect("the pull request number");
    let pull: serde_json::Value = client
        .get(format!("{api}/pulls/{number}"))
        .header("authorization", format!("token {token}"))
        .send()
        .await
        .expect("GET the pull request")
        .json()
        .await
        .expect("pull request JSON");
    capture(
        "agit-pull.json",
        &serde_json::to_string_pretty(&pull).unwrap(),
    );

    let full_name = format!("{owner}/{name}");
    for (what, pr) in [("delivery", &payload["pull_request"]), ("API", &pull)] {
        assert_eq!(pr["head"]["sha"], head.as_str(), "{what}: {pr:#}");
        assert_eq!(
            pr["head"]["repo"]["full_name"],
            full_name.as_str(),
            "{what}: the head repository is the base one: {pr:#}"
        );
        assert_eq!(
            pr["head"]["ref"],
            format!("refs/pull/{number}/head"),
            "{what}: {pr:#}"
        );
        assert_eq!(pr["user"]["login"], reader.as_str(), "{what}: {pr:#}");
    }

    let signature = delivery
        .header("x-forgejo-signature")
        .or_else(|| delivery.header("x-gitea-signature"))
        .map(str::to_string);
    verify_signature(secret.as_bytes(), &delivery.body, signature.as_deref())
        .expect("the delivery is signed");
    let event = normalize(&WebhookDelivery {
        id: String::new(),
        event: "pull_request".into(),
        signature,
        payload,
    })
    .expect("the delivery normalizes");
    assert!(event.is_fork_code(), "{event:?}");

    // Leave the repository as it was: the hook points at this process.
    let hooks: serde_json::Value = client
        .get(format!("{api}/hooks"))
        .header("authorization", format!("token {token}"))
        .send()
        .await
        .expect("GET hooks")
        .json()
        .await
        .expect("hooks JSON");
    for hook in hooks.as_array().into_iter().flatten() {
        if hook["url"] != callback.as_str() && hook["config"]["url"] != callback.as_str() {
            continue;
        }
        let id = hook["id"].as_i64().expect("hook id");
        let gone = client
            .delete(format!("{api}/hooks/{id}"))
            .header("authorization", format!("token {token}"))
            .send()
            .await
            .expect("DELETE the hook");
        assert!(gone.status().is_success(), "{}", gone.status());
    }
    let closed = client
        .patch(format!("{api}/pulls/{number}"))
        .header("authorization", format!("token {token}"))
        .json(&serde_json::json!({ "state": "closed" }))
        .send()
        .await
        .expect("close the pull request");
    assert!(closed.status().is_success(), "{}", closed.status());
}
