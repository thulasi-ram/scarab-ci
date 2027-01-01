//! A role on all orgs (ADR-0111 §2) through the real router with step-up
//! enforced: what its Admin does and is refused, that it gives its holder
//! nothing that outlives it, and who gives and takes it.
//!
//! Dana is Admin on all orgs and holds no role in any org.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use crate::common::{fresh_pg, seed_principal};
use crate::step_up_harness::*;
use scarab_forge::{ForgeConnection, ForgeConnectionStore, ForgeKind};
use scarab_identity::{
    api_token_hash, AllOrgsRole, ApiToken, ApiTokenStore, PrincipalTokenKind, ProviderIdentity,
    RbacStore, Role, Scope,
};
use scarab_project::EnvironmentProjectEligibility;
use scarab_server::AppState;
use scarab_testkit::{
    InMemoryDb, InMemoryEnvironmentGovernance, InMemoryIdentities, InMemoryMemberGroups,
    InMemorySecurityEvents,
};
use scarab_webauthn::soft::SoftPasskey;

const GROUP: &str = "~g_00000000000000000000000000000001";

fn acme() -> Scope {
    Scope::Org("acme".into())
}

/// The harness, with acme on record and dana signed in with a passkey.
async fn with_dana(extra: impl FnOnce(AppState) -> AppState) -> (Harness, Sess, SoftPasskey) {
    let h = harness_with(extra);
    h.mem_rbac().know_org("acme");
    h.rbac_store
        .grant_all_orgs_role(&AllOrgsRole {
            subject: "dana".into(),
            role: Role::Admin,
            granted_by: "root".into(),
            granted_at: T0,
        })
        .await
        .unwrap();
    let dana = h.browser_session(scoped("dana")).await;
    let mut key = passkey();
    h.enroll(&dana, &mut key, "Laptop").await;
    (h, dana, key)
}

/// Kills: an Admin on all orgs who changes a secret with no passkey, because
/// the guard looks for the role in the org alone.
#[tokio::test]
async fn its_admin_changes_a_secret_with_a_passkey() {
    let (h, dana, mut key) = with_dana(|st| st).await;
    let put = || {
        let secret = json!({ "org": "acme", "name": "DB_PASSWORD", "value": "v" });
        h.cookie("POST", "/v1/secrets", Some(secret), &dana)
    };
    let (st, b) = put().await;
    assert_step_up(st, &b, "window");
    h.open_window(&dana, &mut key).await;
    let (st, b) = put().await;
    assert!(st.is_success(), "{st} {b}");
}

/// What stays with the install's owners and each org's own, refused for the
/// role with dana's window open, and never by asking for a passkey.
#[tokio::test]
async fn its_admin_is_refused_what_belongs_to_owners() {
    let registry = Arc::new(InMemoryDb::new());
    for (id, org) in [("of-acme", Some("acme")), ("of-none", None)] {
        registry
            .put_connection(&ForgeConnection {
                id: id.into(),
                kind: ForgeKind::Forgejo,
                base_url: format!("https://{id}.example.com"),
                credential_ref: id.into(),
                org: org.map(Into::into),
                installation_id: None,
                account_id: None,
                account_login: None,
            })
            .await
            .unwrap();
    }
    let (h, dana, mut key) = with_dana(|st| st.with_forge_connections(registry)).await;
    h.grant("eve", acme(), Role::Owner).await;
    h.grant("bob", acme(), Role::Member).await;
    h.open_window(&dana, &mut key).await;

    let connection = json!({
        "org": "newco", "kind": "forgejo", "base_url": "https://git.example.com",
        "credential": "c",
    });
    for (what, method, uri, body) in [
        (
            "end a person's sessions",
            "DELETE",
            "/v1/principals/bob/sessions",
            None,
        ),
        ("read the sign-ins", "GET", "/v1/sign-ins", None),
        ("read the install's log", "GET", "/v1/security/events", None),
        (
            "add the first connection of a new org",
            "POST",
            "/v1/connections",
            Some(connection),
        ),
        (
            "give an org a connection that serves none",
            "PUT",
            "/v1/connections/of-none/org",
            Some(json!({ "org": "acme" })),
        ),
        (
            "move a connection",
            "PUT",
            "/v1/connections/of-acme/org",
            Some(json!({ "org": "globex" })),
        ),
        (
            "register a GitHub App for an org that does not exist",
            "POST",
            "/v1/orgs/newco/github-apps",
            Some(json!({ "app_id": 1, "private_key": "k" })),
        ),
        (
            "make an Owner",
            "PUT",
            "/v1/orgs/acme/bindings",
            Some(json!({ "subject": "bob", "role": "owner" })),
        ),
        (
            "lower an Owner",
            "PUT",
            "/v1/orgs/acme/bindings",
            Some(json!({ "subject": "eve", "role": "viewer" })),
        ),
        (
            "reset a person's passkeys",
            "POST",
            "/v1/orgs/acme/members/bob/passkeys/reset",
            None,
        ),
        (
            "give a role on all orgs",
            "PUT",
            "/v1/all-orgs-roles/bob",
            Some(json!({ "role": "admin" })),
        ),
        ("take one", "DELETE", "/v1/all-orgs-roles/dana", None),
    ] {
        let (st, b) = h.cookie(method, uri, body, &dana).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{what}: {b}");
        assert!(!is_step_up(st, &b), "{what}: asked for a passkey: {b}");
    }
    let (_, seen) = h.cookie("GET", "/v1/connections", None, &dana).await;
    let seen = seen.as_array().expect("her orgs' connections");
    let ids: Vec<&str> = seen.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["of-acme"]);
}

/// Eve owns acme, the only org there is, and dana is an Admin of every org.
/// Kills: an org's Owner who resets dana's passkeys, and with her account
/// reaches every org added later.
#[tokio::test]
async fn an_org_s_owner_cannot_reset_its_holder_s_passkeys() {
    let (h, _, _) = with_dana(|st| st).await;
    h.grant("eve", acme(), Role::Owner).await;
    let eve = h.browser_session(scoped("eve")).await;
    let mut key = passkey();
    h.enroll(&eve, &mut key, "Laptop").await;
    let reset = || {
        let uri = "/v1/orgs/acme/members/dana/passkeys/reset";
        h.cookie("POST", uri, None, &eve)
    };
    let (st, b) = reset().await;
    assert_step_up(st, &b, "action");
    h.answer(&eve, &mut key, &b["challenge"]).await;
    let (st, b) = reset().await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert!(b.to_string().contains("holds a role on all orgs"), "{b}");
    assert_eq!(h.passkey_store.list("dana").await.unwrap().len(), 1);
}

/// Dana names herself: an approver of `prod`, a member of a group approvers may
/// name, and a role in acme. Through her role on all orgs alone she is refused;
/// as an Admin given in acme too she is let through, like any Admin of it.
/// Kills: access an all-orgs Admin writes to her own name and keeps when the
/// role is taken away.
#[tokio::test]
async fn its_admin_names_herself_nowhere() {
    for also_given in [false, true] {
        let governance = Arc::new(InMemoryEnvironmentGovernance::new().with_environment(
            "acme",
            "prod",
            EnvironmentProjectEligibility::AllProjects,
        ));
        let log = Arc::new(InMemorySecurityEvents::new());
        let groups = Arc::new(InMemoryMemberGroups::new(governance.clone(), log));
        groups.seed("acme", GROUP, "deployers", &[]);
        let identities = Arc::new(InMemoryIdentities::new());
        for who in ["dana", "bob"] {
            let account = ProviderIdentity {
                provider: "default".into(),
                external_id: format!("id-{who}"),
                handle: who.into(),
                email: None,
                email_verified: false,
                display_name: None,
            };
            identities.seed(who, &account);
        }
        let (h, dana, mut key) = with_dana(|st| {
            st.with_environment_governance(governance)
                .with_member_groups(groups)
                .with_identities(identities)
        })
        .await;
        if also_given {
            h.grant("dana", acme(), Role::Admin).await;
        }
        h.open_window(&dana, &mut key).await;

        let protection = "/v1/orgs/acme/environments/prod/protection";
        let members = format!("/v1/orgs/acme/groups/{GROUP}/members");
        let roles = "/v1/orgs/acme/bindings";
        // Somebody else first: the routes work, and only the name is refused.
        for (who, done) in [("bob", true), ("dana", also_given)] {
            for (what, method, uri, body) in [
                (
                    "an approver",
                    "PUT",
                    protection,
                    json!({ "approvers": [who] }),
                ),
                (
                    "a group's member",
                    "POST",
                    &members,
                    json!({ "members": [who] }),
                ),
                (
                    "a role",
                    "PUT",
                    roles,
                    json!({ "subject": who, "role": "member" }),
                ),
            ] {
                let (st, b) = h.cookie(method, uri, Some(body), &dana).await;
                let case = format!("{who}, {what}, given in acme: {also_given}: {st} {b}");
                if done {
                    assert!(st.is_success(), "{case}");
                } else {
                    assert_eq!(st, StatusCode::FORBIDDEN, "{case}");
                    assert!(b.to_string().contains("your role on all orgs"), "{case}");
                }
            }
        }
        let given = h.rbac_store.given_role_of("dana", &acme()).await.unwrap();
        assert_eq!(given, also_given.then_some(Role::Member));
    }
}

/// Root, an owner the configuration names, gives bob Admin on all orgs and
/// takes it, over real stores.
/// Kills: a grant with no passkey, or by an API token; a role for a service
/// account, or for a name nobody has signed in under, which its first user
/// would take over; a change the install's log does not have; and an API token
/// that still works when the role it rested on is gone.
#[tokio::test]
async fn an_owner_gives_it_with_a_passkey_and_its_end_reaches_tokens() {
    let Some((tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    for (i, who) in ["root", "bob"].iter().enumerate() {
        seed_principal(&pg, "github", &(i + 1).to_string(), who).await;
    }
    sqlx::query("INSERT INTO principals (id, handle, created_at) VALUES ('gone', 'gone', 0)")
        .execute(&tdb.pool)
        .await
        .unwrap();
    pg.record_org("acme").await.unwrap();
    let store = pg.clone();
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        st.with_identities(store.clone())
            .with_oauth_login(provider_with_owners(&["root"]))
            .with_security_events(store.clone())
            .with_forge_connections(store.clone())
            .with_service_accounts(store)
    });
    let root = h.browser_session(owner("root")).await;
    let put = |who: String, role: &'static str| {
        let uri = format!("/v1/all-orgs-roles/{who}");
        let (h, root) = (&h, &root);
        async move {
            h.cookie("PUT", &uri, Some(json!({ "role": role })), root)
                .await
        }
    };
    let (st, b) = put("bob".into(), "admin").await;
    assert_step_up(st, &b, "enroll");
    let mut key = passkey();
    h.enroll(&root, &mut key, "Laptop").await;
    h.open_window(&root, &mut key).await;

    let account = json!({ "name": "agent", "contact": "root" });
    let (st, b) = h
        .cookie(
            "POST",
            "/v1/orgs/acme/service-accounts",
            Some(account),
            &root,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let account = b["id"].as_str().unwrap().to_string();
    for (who, role) in [
        (account, "viewer"),
        ("gone".into(), "viewer"),
        ("bob".into(), "owner"),
        ("bob".into(), "member"),
    ] {
        let (st, b) = put(who.clone(), role).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{who} as {role}: {b}");
    }

    // A passkey each time: the open window does not answer for it.
    let (st, b) = put("bob".into(), "admin").await;
    assert_step_up(st, &b, "action");
    assert_eq!(pg.all_orgs_role_of("bob").await.unwrap(), None);
    h.answer(&root, &mut key, &b["challenge"]).await;
    let (st, b) = put("bob".into(), "admin").await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");

    let as_token = |id: &'static str, who: &'static str| {
        let token = ApiToken {
            id: id.into(),
            name: "ci".into(),
            owner_subject: who.into(),
            scope: acme(),
            role: Role::Admin,
            expires_at: T0 + 24 * 60 * 60 * 1000,
            created_by: who.into(),
            created_at: T0,
            last_used_at: None,
            use_count: 0,
            revoked_at: None,
            kind: PrincipalTokenKind::Issued,
            operations: None,
            audience: None,
            oauth_client: None,
        };
        let h = &h;
        async move {
            let plaintext = format!("scarab_pat_{id}");
            h.tokens
                .put(&token, &api_token_hash(&plaintext))
                .await
                .unwrap();
            plaintext
        }
    };
    let bobs = as_token("bobs", "bob").await;
    let repos = || async { h.bearer("GET", "/v1/orgs/acme/repos", None, &bobs).await.0 };
    assert_eq!(repos().await, StatusCode::OK);

    let roots = as_token("roots", "root").await;
    for (method, body) in [("PUT", Some(json!({ "role": "viewer" }))), ("DELETE", None)] {
        let uri = "/v1/all-orgs-roles/bob";
        let (st, b) = h.bearer(method, uri, body, &roots).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{method}: {b}");
        assert!(
            b.to_string().contains("install-wide owner"),
            "{method}: {b}"
        );
    }
    assert_eq!(pg.all_orgs_role_of("bob").await.unwrap(), Some(Role::Admin));

    let (st, b) = h
        .cookie("DELETE", "/v1/all-orgs-roles/bob", None, &root)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    assert_eq!(repos().await, StatusCode::FORBIDDEN);

    let recorded: Vec<(String, Option<String>, Value)> = h
        .events("op.completed")
        .await
        .into_iter()
        .filter_map(|e| {
            let op = e.op.filter(|op| op.starts_with("all_orgs_role."))?;
            Some((op, e.org, e.detail["person"].clone()))
        })
        .collect();
    assert_eq!(
        recorded,
        [
            ("all_orgs_role.grant".into(), None, json!("bob")),
            ("all_orgs_role.revoke".into(), None, json!("bob")),
        ]
    );
    tdb.cleanup().await;
}
