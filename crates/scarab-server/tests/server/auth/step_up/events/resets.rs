//! An Owner's reset of a member's passkeys, bootstrap owners, and resets
//! across merged identities.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::fresh_pg;
use scarab_db_postgres::PostgresDb;
use scarab_identity::{
    api_token_hash, ApiToken, ApiTokenStore, IdentityStore, ProviderIdentity, Role, Scope,
};

use crate::step_up_harness::*;

use crate::auth::step_up::events::{kinds, member, secret, HOUR};

// ---------------------------------------------------------------------------
// An Owner's reset
// ---------------------------------------------------------------------------

/// An Owner resets a member's passkeys: always-ask; every passkey and
/// standing step-up of theirs goes; `passkey.reset` links the confirmation.
#[tokio::test]
async fn an_owner_resets_a_member_s_passkeys() {
    let h = harness();
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;
    let (bob, mut bob_key) = member(&h, "bob", "acme", Role::Admin).await;
    h.open_window(&bob, &mut bob_key).await;
    let uri = "/v1/orgs/acme/members/bob/passkeys/reset";

    h.open_window(&amy, &mut soft).await;
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_step_up(st, &b, "action");
    assert_eq!(b["op"], "passkey.reset");
    let (_, conf) = h.answer(&amy, &mut soft, &b["challenge"]).await;
    let (st, done) = h.cookie("POST", uri, None, &amy).await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["removed"], 1);
    assert_eq!(done["windows_revoked"], 1);
    assert!(h.passkey_store.list("bob").await.unwrap().is_empty());
    assert!(h
        .requests
        .window_expiry(&session_hash(&bob.id), "bob", h.now().await)
        .await
        .unwrap()
        .is_none());

    let reset = h.events("passkey.reset").await;
    assert_eq!(reset.len(), 1);
    assert_eq!(reset[0].subject, "bob");
    assert_eq!(reset[0].org.as_deref(), Some("acme"));
    assert_eq!(reset[0].caller, "session:cookie");
    assert_eq!(
        reset[0].confirmation_id.as_deref(),
        conf["confirmation_id"].as_str()
    );
    assert_eq!(reset[0].detail["reset_by"], "amy");

    // bob's next passkey is a first one again: a stale login cannot add it.
    h.clock.advance(6 * 60 * 1000);
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/me/passkeys/registration/options",
            Some(json!({"label": "New"})),
            &bob,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "fresh_login_required");
}

/// A member who also belongs to an Org the caller does not own cannot be
/// reset by them (403 — without naming that Org, git-bug 061450a); an
/// Admin is no Owner; a non-member is 404.
#[tokio::test]
async fn an_owner_cannot_reset_a_member_of_an_org_they_do_not_own() {
    let h = harness();
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;
    let (bob, _) = member(&h, "bob", "acme", Role::Admin).await;
    h.grant("bob", Scope::Org("beta".into()), Role::Admin).await;
    let uri = "/v1/orgs/acme/members/bob/passkeys/reset";

    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_step_up(st, &b, "action");
    h.answer(&amy, &mut soft, &b["challenge"]).await;
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    let text = b.as_str().unwrap();
    assert!(
        text.contains("an Org you do not own") && text.contains("Owner of every Org"),
        "{text}"
    );
    assert!(!text.contains("beta"), "a foreign Org is not named: {text}");
    assert_eq!(h.passkey_store.list("bob").await.unwrap().len(), 1);
    assert!(h.events("passkey.reset").await.is_empty());

    // Owner of beta too: now it goes through — and acme's event names no
    // other Org bob belongs to.
    h.grant("amy", Scope::Org("beta".into()), Role::Owner).await;
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_step_up(st, &b, "action");
    h.answer(&amy, &mut soft, &b["challenge"]).await;
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let reset = h.events("passkey.reset").await;
    assert_eq!(reset[0].org.as_deref(), Some("acme"));
    assert!(
        !reset[0].detail.to_string().contains("beta"),
        "{}",
        reset[0].detail
    );

    // An Admin is not an Owner (refused for the role, before any step-up).
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/members/amy/passkeys/reset",
            None,
            &bob,
        )
        .await;
    assert_eq!(
        (st, b),
        (
            StatusCode::FORBIDDEN,
            Value::String("insufficient role".into())
        )
    );

    // Not a member of the Org.
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/members/zed/passkeys/reset",
            None,
            &amy,
        )
        .await;
    assert_step_up(st, &b, "action");
    h.answer(&amy, &mut soft, &b["challenge"]).await;
    let (st, _) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/members/zed/passkeys/reset",
            None,
            &amy,
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

/// A login provider `default` whose install-wide owners are `owners` (never
/// called: only its owners rules are consulted).
fn provider_with_owners(owners: &[&str]) -> Arc<scarab_server::oauth::OAuthAuthenticator> {
    Arc::new(scarab_server::oauth::OAuthAuthenticator::new(
        scarab_server::config::OAuthConfig {
            client_id: "cid".into(),
            client_secret: "sekret".into(),
            authorize_url: "http://127.0.0.1:9/authorize".into(),
            token_url: "http://127.0.0.1:9/token".into(),
            userinfo_url: "http://127.0.0.1:9/user".into(),
            oidc_issuer: None,
            scopes: String::new(),
            owners: owners.iter().map(|o| o.to_string()).collect(),
            provider_id: "default".into(),
            unqualified_ids: true,
            name: "default".into(),
            forge_url: None,
            login: true,
        },
    ))
}

/// git-bug 061450a: which install owners hold no passkey is install
/// posture. An Org's Owner reads their Org's admins only; a global
/// administrator also sees the bootstrap owners.
#[tokio::test]
async fn bootstrap_owners_are_counted_only_for_a_global_caller() {
    let h = harness_with(|st| st.with_oauth_login(provider_with_owners(&["root"])));
    let (olga, _) = member(&h, "olga", "acme", Role::Owner).await;
    let (st, sum) = h
        .cookie("GET", "/v1/orgs/acme/security/summary", None, &olga)
        .await;
    assert_eq!(st, StatusCode::OK, "{sum}");
    assert_eq!(sum["admins_total"], 1, "{sum}");
    assert_eq!(sum["admins_without_passkey"], json!([]), "{sum}");

    let amy = h.browser_session(owner("amy")).await;
    let (st, sum) = h
        .cookie("GET", "/v1/orgs/acme/security/summary", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{sum}");
    assert_eq!(sum["admins_total"], 2, "{sum}");
    assert_eq!(sum["admins_without_passkey"], json!(["root"]), "{sum}");
}

/// git-bug 08d676d: an owners entry that only matches a verified email
/// names no Principal, so no passkey is ever stored under it: it is not
/// counted as an admin without a passkey (for good), but reported apart.
#[tokio::test]
async fn an_email_owners_entry_is_reported_apart_not_counted() {
    let ids = Arc::new(scarab_testkit::InMemoryIdentities::new());
    // Their ids are their handles, so the sessions below name them.
    for handle in ["root", "bob"] {
        ids.seed(handle, &identity("default", handle, handle));
    }
    let wired = ids.clone();
    let h = harness_with(move |st| {
        st.with_oauth_login(provider_with_owners(&["root", "boss@acme.test", "bob"]))
            .with_identities(wired as Arc<dyn IdentityStore>)
    });
    let bob = h.browser_session(scoped("bob")).await;
    h.enroll(&bob, &mut passkey(), "bob's key").await;
    let amy = h.browser_session(owner("amy")).await;
    let (st, sum) = h
        .cookie("GET", "/v1/orgs/acme/security/summary", None, &amy)
        .await;
    assert_eq!(st, StatusCode::OK, "{sum}");
    assert_eq!(sum["admins_total"], 2, "root and bob: {sum}");
    assert_eq!(sum["admins_without_passkey"], json!(["root"]), "{sum}");
    assert_eq!(sum["unresolved_owner_entries"], 1, "{sum}");
}

/// mallory, Owner of `evil`, binds the install owner `root` as a Viewer of
/// `evil` and resets root's passkeys with her own always-ask confirmation.
/// Returns the status and body of the confirmed reset.
async fn mallory_resets_root(h: &Harness) -> (StatusCode, Value) {
    let (mallory, mut soft) = member(h, "mallory", "evil", Role::Owner).await;
    let _root = member(h, "root", "evil", Role::Viewer).await;
    assert_eq!(h.passkey_store.list("root").await.unwrap().len(), 1);
    let uri = "/v1/orgs/evil/members/root/passkeys/reset";
    let (st, b) = h.cookie("POST", uri, None, &mallory).await;
    assert_step_up(st, &b, "action");
    let (st, conf) = h.answer(&mallory, &mut soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    h.cookie("POST", uri, None, &mallory).await
}

/// (a) An Org Owner cannot strip an id-matched install owner's passkeys.
#[tokio::test]
async fn an_org_owner_cannot_reset_an_install_owner_by_id() {
    let h = harness_with(|st| st.with_oauth_login(provider_with_owners(&["root"])));
    let (st, b) = mallory_resets_root(&h).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(b.as_str().unwrap().contains("install-wide owner"), "{b}");
    assert_eq!(h.passkey_store.list("root").await.unwrap().len(), 1);
    assert!(h.events("passkey.reset").await.is_empty());
}

/// (b) … nor one matched by a verified email of a linked identity.
#[tokio::test]
async fn an_org_owner_cannot_reset_an_install_owner_by_verified_email() {
    let ids = Arc::new(scarab_testkit::InMemoryIdentities::new());
    ids.seed(
        "root",
        &ProviderIdentity {
            provider: "default".into(),
            external_id: "root-sub".into(),
            handle: "root".into(),
            email: Some("root@acme.test".into()),
            email_verified: true,
            display_name: None,
        },
    );
    let wired = ids.clone();
    let h = harness_with(move |st| {
        st.with_oauth_login(provider_with_owners(&["root@acme.test"]))
            .with_identities(wired as Arc<dyn IdentityStore>)
    });
    let (st, b) = mallory_resets_root(&h).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(h.passkey_store.list("root").await.unwrap().len(), 1);
}

/// (c) A bootstrap owner can reset another install owner.
#[tokio::test]
async fn a_bootstrap_owner_can_reset_an_install_owner() {
    let h = harness_with(|st| st.with_oauth_login(provider_with_owners(&["root", "boss"])));
    let (boss, mut soft) = member(&h, "boss", "evil", Role::Owner).await;
    let _root = member(&h, "root", "evil", Role::Viewer).await;
    let uri = "/v1/orgs/evil/members/root/passkeys/reset";
    let (st, b) = h.cookie("POST", uri, None, &boss).await;
    assert_step_up(st, &b, "action");
    h.answer(&boss, &mut soft, &b["challenge"]).await;
    let (st, b) = h.cookie("POST", uri, None, &boss).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(b["removed"], 1);
    assert!(h.passkey_store.list("root").await.unwrap().is_empty());
}

/// A login identity on `provider`.
fn identity(provider: &str, external_id: &str, handle: &str) -> ProviderIdentity {
    ProviderIdentity {
        provider: provider.into(),
        external_id: external_id.into(),
        handle: handle.into(),
        email: None,
        email_verified: false,
        display_name: None,
    }
}

/// On Postgres: `bob` (github) and `bobby` (forgejo) are minted as two
/// Principals; `bobby` is an Admin of acme and holds an acme API token;
/// then bob proves the forgejo account and `bobby` is folded into `bob`
/// (ADR-0069 §6) — the binding and the token move to bob. Returns the
/// harness (identities, tokens and step-up stores on Postgres) and the
/// token's plaintext.
async fn merged_bob(pg: &Arc<PostgresDb>) -> (Harness, String) {
    let ids = pg.clone();
    let toks = pg.clone();
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        st.with_identities(ids as Arc<dyn IdentityStore>)
            .with_api_tokens(toks as Arc<dyn ApiTokenStore>)
    });
    for (provider, ext, handle) in [("github", "b1", "bob"), ("forgejo", "f1", "bobby")] {
        crate::common::seed_principal(pg, provider, ext, handle).await;
    }
    h.grant("bobby", Scope::Org("acme".into()), Role::Admin)
        .await;
    let plaintext = "scarab_pat_tb_0123456789abcdef0123456789abcdef".to_string();
    ApiTokenStore::put(
        pg.as_ref(),
        &ApiToken {
            id: "tb".into(),
            name: "ci".into(),
            owner_subject: "bobby".into(),
            scope: Scope::Org("acme".into()),
            role: Role::Admin,
            expires_at: T0 + 24 * HOUR,
            created_by: "bobby".into(),
            created_at: T0,
            last_used_at: None,
            use_count: 0,
            revoked_at: None,
            kind: scarab_identity::PrincipalTokenKind::Issued,
            operations: None,
            audience: None,
            oauth_client: None,
        },
        &api_token_hash(&plaintext),
    )
    .await
    .unwrap();
    (h, plaintext)
}

async fn fold_bobby_into_bob(pg: &PostgresDb) {
    let outcome = IdentityStore::link(
        pg,
        "bob",
        &identity("forgejo", "f1", "bobby"),
        T0,
        &scarab_identity::FoldedPasskey::Unproven,
    )
    .await
    .unwrap();
    assert!(
        matches!(
            &outcome,
            scarab_identity::LinkOutcome::Merged { from, .. } if from == "bobby"
        ),
        "{outcome:?}"
    );
}

/// git-bug fe777ed: an API token (always scoped to one Org or Project)
/// never reads its owner's personal security: `/v1/me/security` tells it
/// whether its human holds a passkey (what `scarab security setup` polls)
/// but not the passkeys, and `/v1/me/security/events` is refused. A session
/// presented as Bearer (the CLI with a session id) is the human's own and
/// still sees both.
#[tokio::test]
async fn an_api_token_does_not_read_its_owner_s_passkeys_or_history() {
    let h = harness();
    let (_amy, _) = member(&h, "amy", "acme", Role::Owner).await;
    let plaintext = "scarab_pat_tp_0123456789abcdef0123456789abcdef";
    let now = h.now().await;
    h.tokens
        .put(
            &ApiToken {
                id: "tp".into(),
                name: "web-ci".into(),
                owner_subject: "amy".into(),
                scope: Scope::Project {
                    org: "acme".into(),
                    name: "web".into(),
                },
                role: Role::Member,
                expires_at: now + 24 * HOUR,
                created_by: "amy".into(),
                created_at: now,
                last_used_at: None,
                use_count: 0,
                revoked_at: None,
                kind: scarab_identity::PrincipalTokenKind::Issued,
                operations: None,
                audience: None,
                oauth_client: None,
            },
            &api_token_hash(plaintext),
        )
        .await
        .unwrap();
    let (st, me) = h.bearer("GET", "/v1/me/security", None, plaintext).await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["subject"], "amy");
    assert_eq!(me["has_passkey"], true);
    assert_eq!(me["usable_passkey_count"], 1);
    assert_eq!(me["passkeys_hidden"], true);
    assert_eq!(me["passkeys"], json!([]), "{me}");
    let (st, b) = h
        .bearer("GET", "/v1/me/security/events", None, plaintext)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(b.get("events").is_none(), "{b}");

    let cli = h
        .session(scoped("amy"), scarab_identity::LoginKind::Api)
        .await;
    let (st, me) = h.bearer("GET", "/v1/me/security", None, &cli.id).await;
    assert_eq!(st, StatusCode::OK, "{me}");
    assert_eq!(me["passkeys_hidden"], false);
    assert_eq!(me["passkeys"].as_array().unwrap().len(), 1, "{me}");
    let (st, page) = h
        .bearer("GET", "/v1/me/security/events", None, &cli.id)
        .await;
    assert_eq!(st, StatusCode::OK, "{page}");
    assert!(kinds(&page).contains(&"passkey.enrolled".to_string()));
}

/// git-bug 0314275: an Owner's reset naming a merged (folded) id resets the
/// live Principal it was folded into — the one whose bindings and passkeys
/// those are — exactly as the break-glass resolves it. (Before, the path id
/// was used verbatim: the alias belongs to no Org any more, so 404.)
#[tokio::test]
async fn an_owner_s_reset_of_a_merged_id_resets_the_live_principal() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let (h, _) = merged_bob(&pg).await;
    fold_bobby_into_bob(&pg).await;
    let (amy, mut soft) = member(&h, "amy", "acme", Role::Owner).await;
    let bob = h.browser_session(scoped("bob")).await;
    h.enroll(&bob, &mut passkey(), "bob's key").await;

    let uri = "/v1/orgs/acme/members/bobby/passkeys/reset";
    let (st, b) = h.cookie("POST", uri, None, &amy).await;
    assert_step_up(st, &b, "action");
    h.answer(&amy, &mut soft, &b["challenge"]).await;
    let (st, done) = h.cookie("POST", uri, None, &amy).await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["subject"], "bob");
    assert_eq!(done["removed"], 1);
    assert!(h.passkey_store.list("bob").await.unwrap().is_empty());
    let reset = h.events("passkey.reset").await;
    assert_eq!(reset.len(), 1);
    assert_eq!(reset[0].subject, "bob");
    tdb.cleanup().await;
}

/// ADR-0079 (reverses def16bd): a passkey is registered for one Principal
/// and never moves. Folding in bobby, who holds one, needs proof from it;
/// the merge then deletes it, and bob holds no passkey of bobby's.
#[tokio::test]
async fn a_merge_deletes_the_folded_id_s_passkeys_once_one_proves_it() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let (h, _) = merged_bob(&pg).await;
    let bobby = h.browser_session(scoped("bobby")).await;
    h.enroll(&bobby, &mut passkey(), "bobby's key").await;
    let key = h.passkey_store.list("bobby").await.unwrap()[0].id.clone();
    let link = |proof: scarab_identity::FoldedPasskey| {
        let pg = pg.clone();
        async move {
            IdentityStore::link(
                pg.as_ref(),
                "bob",
                &identity("forgejo", "f1", "bobby"),
                T0,
                &proof,
            )
            .await
            .unwrap()
        }
    };

    assert_eq!(
        link(scarab_identity::FoldedPasskey::Unproven).await,
        scarab_identity::LinkOutcome::NeedsFoldedPasskey {
            from: "bobby".into(),
            from_handle: "bobby".into(),
        }
    );
    assert_eq!(
        link(scarab_identity::FoldedPasskey::Proven(key.clone())).await,
        scarab_identity::LinkOutcome::Merged {
            from: "bobby".into(),
            from_handle: "bobby".into(),
            removed_passkeys: vec![key],
        }
    );
    assert!(h.passkey_store.list("bobby").await.unwrap().is_empty());
    assert!(h.passkey_store.list("bob").await.unwrap().is_empty());
    let bob = h.browser_session(scoped("bob")).await;
    let (_, me) = h.cookie("GET", "/v1/me/security", None, &bob).await;
    assert_eq!(me["has_passkey"], false, "{me}");
    tdb.cleanup().await;
}

/// git-bug 0314275: a request a token raised for `bobby` before bobby was
/// folded into bob is bob's to confirm (404 to anyone else) — and it RUNS:
/// the merge moved the token to bob, and the replay acts for the confirmer.
#[tokio::test]
async fn a_request_for_a_merged_id_is_confirmed_by_its_live_principal() {
    let Some((tdb, pg)) = fresh_pg().await else {
        return;
    };
    let (h, token) = merged_bob(&pg).await;
    let (st, b) = h
        .bearer("POST", "/v1/secrets", Some(secret("acme", "v")), &token)
        .await;
    assert_step_up(st, &b, "window");
    let id = b["request_id"].as_str().expect("a request").to_string();
    assert_eq!(
        h.requests
            .get_request(&id)
            .await
            .unwrap()
            .unwrap()
            .for_human,
        "bobby"
    );
    fold_bobby_into_bob(&pg).await;

    let (amy, _) = member(&h, "amy", "acme", Role::Owner).await;
    let (st, _) = h
        .cookie("GET", &format!("/v1/step-up/requests/{id}"), None, &amy)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "another Owner learns nothing");

    let bob = h.browser_session(scoped("bob")).await;
    let mut key = passkey();
    h.enroll(&bob, &mut key, "bob's key").await;
    let (st, seen) = h
        .cookie("GET", &format!("/v1/step-up/requests/{id}"), None, &bob)
        .await;
    assert_eq!(st, StatusCode::OK, "{seen}");
    let (st, ch) = h
        .cookie(
            "POST",
            &format!("/v1/step-up/requests/{id}/options"),
            None,
            &bob,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{ch}");
    let cred = key.assert(&ch["public_key"], ORIGIN).unwrap();
    let (st, done) = h
        .cookie(
            "POST",
            &format!("/v1/step-up/requests/{id}/confirm"),
            Some(json!({ "challenge_id": ch["id"], "credential": cred })),
            &bob,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["state"], "executed", "{done}");
    tdb.cleanup().await;
}

/// How the server keys a session's confirmations: the session id's hash.
pub(super) fn session_hash(id: &str) -> String {
    api_token_hash(id)
}
