//! What happens when somebody leaves (ADR-0111 §3, §5, §6), through the real
//! router on real Postgres with step-up enforced: an install-wide owner ends
//! their access everywhere, reads who has access, and limits how long new
//! credentials last. Races are in `scarab-db-postgres`, where the locks are.
//! Skips cleanly when `SCARAB_TEST_DATABASE_URL` is unset.

mod last_connection;
mod limits;
mod removal;
mod review;
mod sign_in;

use std::sync::Arc;

use axum::http::StatusCode;
use scarab_db_postgres::PostgresDb;
use scarab_forge::ForgeConnectionStore;
use scarab_identity::{
    ApiTokenStore, LoginKind, Principal, PrincipalToken, PrincipalTokenKind, Role, Scope, Session,
    SessionStore,
};
use scarab_server::oauth::PersonAccess;
use scarab_server::AppState;
use scarab_testkit::FakeAuthenticator;
use scarab_webauthn::soft::SoftPasskey;
use serde_json::Value;

use crate::common::{fresh_pg, seed_principal, TestDb};
use crate::step_up_harness::*;

const DAY: i64 = 24 * 60 * 60 * 1000;

struct World {
    h: Harness,
    pg: Arc<PostgresDb>,
    /// An install-wide owner, with a passkey.
    root: Sess,
    key: SoftPasskey,
    tdb: TestDb,
}

/// The server with every store on Postgres, `owners` on its owners list, root
/// signed in, and the people root, ada, bob and carl.
async fn world(owners: &[&str], extra: impl FnOnce(AppState) -> AppState) -> Option<World> {
    let Some((tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return None;
    };
    for (i, who) in ["root", "ada", "bob", "carl"].iter().enumerate() {
        seed_principal(&pg, "default", &(i + 1).to_string(), who).await;
    }
    for org in ["acme", "globex"] {
        pg.record_org(org).await.unwrap();
    }
    let auth = FakeAuthenticator::new()
        .with_credential("ada-code", scoped("ada"))
        .with_credential("carl-code", scoped("carl"));
    let (store, login) = (pg.clone(), provider_with_owners(owners));
    let h = harness_on(Backend::Pg(pg.clone()), move |st| {
        extra(
            st.with_auth(Arc::new(auth), store.clone())
                .with_sign_ins(store.clone())
                .with_identities(store.clone())
                .with_oauth_login(login)
                .with_security_events(store.clone())
                .with_api_tokens(store.clone())
                .with_forge_connections(store.clone())
                .with_org_environments(store.clone())
                .with_environment_governance(store.clone())
                .with_environment_maintainers(store.clone())
                .with_member_groups(store.clone())
                .with_service_accounts(store.clone())
                .with_person_access(Arc::new(PersonAccess::new(store))),
        )
    });
    let root = session(&h, &pg, owner("root")).await;
    let mut key = passkey();
    h.enroll(&root, &mut key, "Laptop").await;
    Some(World {
        h,
        pg,
        root,
        key,
        tdb,
    })
}

/// A browser session of `principal`, in the store the server reads.
async fn session(h: &Harness, pg: &PostgresDb, principal: Principal) -> Sess {
    let now = h.now().await;
    let csrf = format!("csrf-{}", principal.subject);
    let s = Session {
        id: format!("session-of-{}", principal.subject),
        principal,
        expires_at: now + DAY,
        csrf_hash: scarab_identity::csrf_hash(&csrf),
        created_at: now,
        login_kind: LoginKind::Browser,
    };
    SessionStore::put(pg, &s, scarab_identity::SignInVia::default())
        .await
        .unwrap();
    Sess { id: s.id, csrf }
}

impl World {
    async fn session(&self, who: &str) -> Sess {
        session(&self.h, &self.pg, scoped(who)).await
    }

    /// The value of a token of `who` for `org` that lasts `ms` more.
    async fn token(&self, who: &str, org: &str, role: Role, ms: i64) -> String {
        let now = self.h.now().await;
        let token = PrincipalToken {
            id: format!("t-{who}-{org}"),
            name: "CI".into(),
            owner_subject: who.into(),
            scope: Scope::Org(org.into()),
            role,
            expires_at: now + ms,
            created_by: who.into(),
            created_at: now,
            last_used_at: None,
            use_count: 0,
            revoked_at: None,
            kind: PrincipalTokenKind::Issued,
            operations: None,
            audience: None,
            oauth_client: None,
        };
        let value = format!("scarab_pat_{who}_{org}");
        let hash = token.stored_hash(&value);
        ApiTokenStore::put(self.pg.as_ref(), &token, &hash)
            .await
            .unwrap();
        value
    }

    async fn run(&self, sql: &str) {
        sqlx::raw_sql(sql).execute(&self.tdb.pool).await.unwrap();
    }

    /// Root's request, confirmed with the passkey when it asks for one.
    async fn root(&mut self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let (st, b) = self.h.cookie(method, uri, body.clone(), &self.root).await;
        if !is_step_up(st, &b) {
            return (st, b);
        }
        // A connection's change may go through on a confirmation made just
        // before; ending somebody's access never does.
        let connection = uri.starts_with("/v1/connections/");
        assert_step_up(st, &b, if connection { "window" } else { "action" });
        let (st, b) = self
            .h
            .answer(&self.root, &mut self.key, &b["challenge"])
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        self.h.cookie(method, uri, body, &self.root).await
    }

    async fn remove(&mut self, who: &str) -> Value {
        let uri = format!("/v1/principals/{who}/access");
        let (st, b) = self.root("DELETE", &uri, None).await;
        assert_eq!(st, StatusCode::OK, "{who}: {b}");
        b
    }
}
