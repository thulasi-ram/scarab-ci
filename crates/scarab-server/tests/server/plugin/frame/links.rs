//! Link slots over HTTP: an org admin binds a plugin's link slots to base
//! URLs, a mint hands the page the bound ones, an upgrade that drops a slot
//! deletes its binding, one that adds a slot needs a step-up, and setting
//! a slot's base URL to one other than it has or had, the first included,
//! needs a step-up. The world and its fakes are [`super`]'s.

use super::*;

/// `method` on `path` of the org admin API as `who` (a Bearer session).
async fn admin_call(
    w: &World,
    who: &Login,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Answer {
    let bearer = who.bearer();
    call(
        &w.app,
        method,
        &format!("/v1/orgs/acme/plugins/{path}"),
        &[("authorization", bearer.as_str())],
        body,
    )
    .await
}

/// The `links` a mint of `prod`'s `live` frame hands ada's page.
async fn minted_links(w: &World) -> Value {
    let cookie = w.ada.cookie();
    let headers: Vec<(&str, &str)> = cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = w
        .mint(
            &headers,
            json!({ "installation_id": w.prod, "point": "step_panel", "step": "live" }),
        )
        .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    a.json()["links"].clone()
}

/// An org admin binds a manifest's link slots to base URLs, rebinds and
/// clears them; a mint hands the page the bound slots only. A slot the
/// manifest does not declare is 404, a malformed base URL 400, and someone
/// who is not an org admin is refused every link route.
#[tokio::test]
async fn link_slots_are_bound_by_an_org_admin_and_a_mint_hands_out_the_bound_ones() {
    let Some(w) = world().await else { return };
    let ada = &w.ada;
    let a = admin_call(&w, ada, "GET", "argocd-prod/links", None).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(
        a.json(),
        json!([
            {
                "slot": "dashboard",
                "description": "The Application in Argo CD",
                "prefill_from_connection": "argocd",
                "binding": null,
                "last_base_url": null,
                "per_connection_of": null,
                "connections": []
            },
            {
                "slot": "docs",
                "description": "The runbook",
                "prefill_from_connection": null,
                "binding": null,
                "last_base_url": null,
                "per_connection_of": null,
                "connections": []
            }
        ])
    );
    assert_eq!(minted_links(&w).await, json!({}));

    // Not an org admin: every link route is refused.
    let eve = login(&w.app, "eve-code").await;
    let put = json!({ "base_url": "https://evil.example" });
    for (method, path, body) in [
        ("GET", "argocd-prod/links", None),
        ("PUT", "argocd-prod/links/dashboard", Some(put.clone())),
        ("DELETE", "argocd-prod/links/dashboard", None),
    ] {
        let a = admin_call(&w, &eve, method, path, body).await;
        assert_eq!(a.status, StatusCode::FORBIDDEN, "{method} {path}");
    }

    // A slot the manifest does not declare, and a malformed base URL.
    let a = admin_call(&w, ada, "PUT", "argocd-prod/links/logs", Some(put.clone())).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/logs", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    for bad in [
        "argocd.example.com",
        "ftp://argocd.example.com",
        "https://user:pw@argocd.example.com",
        "https://argocd.example.com/?x=1",
        "https://argocd.example.com/#x",
        "javascript:alert(1)",
    ] {
        let a = admin_call(
            &w,
            ada,
            "PUT",
            "argocd-prod/links/dashboard",
            Some(json!({ "base_url": bad })),
        )
        .await;
        assert_eq!(a.status, StatusCode::BAD_REQUEST, "{bad}");
    }
    assert_eq!(minted_links(&w).await, json!({}));

    // Bind: the trailing `/` goes; the mint hands out the bound slot only.
    let a = admin_call(
        &w,
        ada,
        "PUT",
        "argocd-prod/links/dashboard",
        Some(json!({ "base_url": "https://argocd.example.com/argo/" })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let bound = a.json();
    assert_eq!(bound["slot"], json!("dashboard"));
    assert_eq!(
        bound["binding"]["base_url"],
        json!("https://argocd.example.com/argo")
    );
    assert_eq!(bound["binding"]["updated_at"], json!(CLOCK_START_MS));
    assert!(bound["binding"]["updated_by"].is_string(), "{bound}");
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "https://argocd.example.com/argo" })
    );

    // Rebind replaces it.
    let a = admin_call(
        &w,
        ada,
        "PUT",
        "argocd-prod/links/dashboard",
        Some(json!({ "base_url": "http://argocd.internal:8080" })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "http://argocd.internal:8080" })
    );
    let a = admin_call(&w, ada, "GET", "argocd-prod/links", None).await;
    assert_eq!(
        a.json()[0]["binding"]["base_url"],
        json!("http://argocd.internal:8080")
    );
    assert_eq!(a.json()[1]["binding"], Value::Null);

    // Clear: gone from the mint, and the list shows it unset with its last
    // base URL; a second clear finds nothing.
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/dashboard", None).await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/dashboard", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    // Coded, so the page can tell it from "no such installation", which
    // is not (flow audit C18).
    assert_eq!(a.json()["code"], json!("link_not_set"));
    let a = admin_call(&w, ada, "DELETE", "no-such-plugin/links/dashboard", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_ne!(a.json()["code"], json!("link_not_set"));
    assert_eq!(minted_links(&w).await, json!({}));
    let a = admin_call(&w, ada, "GET", "argocd-prod/links", None).await;
    assert_eq!(a.json()[0]["binding"], Value::Null);
    assert_eq!(
        a.json()[0]["last_base_url"],
        json!("http://argocd.internal:8080")
    );
    w.cleanup().await;
}

/// A binding row for a slot the manifest does not declare (written behind
/// the API's back) is never handed out by a mint, and an org admin can still
/// clear it.
#[tokio::test]
async fn a_binding_of_an_undeclared_slot_is_not_minted_and_can_be_cleared() {
    let Some(w) = world().await else { return };
    let ada = &w.ada;
    let a = admin_call(
        &w,
        ada,
        "PUT",
        "argocd-prod/links/dashboard",
        Some(json!({ "base_url": "https://argocd.example.com" })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    sqlx::query(
        "INSERT INTO plugin_link_bindings (installation_id, slot, base_url, updated_by, updated_at)
         VALUES ($1, 'logs', 'https://logs.example.com', 'ada', 1)",
    )
    .bind(&w.prod)
    .execute(&w.tdb.pool)
    .await
    .unwrap();
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "https://argocd.example.com" })
    );
    // The list shows the manifest's slots only.
    let a = admin_call(&w, ada, "GET", "argocd-prod/links", None).await;
    let slots: Vec<Value> = a
        .json()
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["slot"].clone())
        .collect();
    assert_eq!(slots, vec![json!("dashboard"), json!("docs")]);

    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/logs", None).await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let left: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM plugin_link_bindings WHERE installation_id = $1 AND slot = 'logs'",
    )
    .bind(&w.prod)
    .fetch_one(&w.tdb.pool)
    .await
    .unwrap();
    assert_eq!(left, 0);
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/logs", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    w.cleanup().await;
}

/// An upgrade to a manifest without a link slot deletes that slot's
/// binding, keeps its last base URL, and keeps the other bindings; an
/// uninstall deletes them all.
#[tokio::test]
async fn an_upgrade_that_drops_a_link_slot_deletes_its_binding() {
    let Some(w) = world().await else { return };
    let ada = &w.ada;
    for slot in ["dashboard", "docs"] {
        let a = admin_call(
            &w,
            ada,
            "PUT",
            &format!("argocd-prod/links/{slot}"),
            Some(json!({ "base_url": format!("https://{slot}.example.com") })),
        )
        .await;
        assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    }
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "https://dashboard.example.com", "docs": "https://docs.example.com" })
    );

    let a = admin_call(
        &w,
        ada,
        "POST",
        "argocd-prod/upgrade-fetch",
        Some(json!({ "source": LINKS_NARROWER_SOURCE })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let fetched = a.json();
    assert_eq!(
        fetched["diff"]["links"],
        json!({ "added": [], "removed": ["docs"], "unchanged": ["dashboard"] })
    );
    assert_eq!(
        fetched["diff"]["links_changed"],
        json!([{
            "name": "dashboard",
            "old_description": "The Application in Argo CD",
            "new_description": "The Application's tree in Argo CD",
            "old_prefill_from_connection": "argocd",
            "new_prefill_from_connection": null,
            "old_per_connection_of": null,
            "new_per_connection_of": null
        }])
    );
    // Dropping a slot asks for nothing, nor does another commit of the
    // recorded file.
    assert_eq!(fetched["needs_step_up"], json!(false), "{fetched}");
    let a = admin_call(
        &w,
        ada,
        "POST",
        "argocd-prod/upgrade",
        Some(json!({
            "image": fetched["current_image"],
            "source": fetched["source"],
            "manifest_sha256": fetched["manifest_sha256"],
            "expected_current_sha256": fetched["current_manifest_sha256"],
        })),
    )
    .await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let rows: Vec<String> =
        sqlx::query_scalar("SELECT slot FROM plugin_link_bindings WHERE installation_id = $1")
            .bind(&w.prod)
            .fetch_all(&w.tdb.pool)
            .await
            .unwrap();
    assert_eq!(rows, vec!["dashboard".to_string()]);
    // The dropped slot keeps its last base URL, as a clear does.
    let last: Vec<String> = sqlx::query_scalar(
        "SELECT slot FROM plugin_link_last_base_urls WHERE installation_id = $1 ORDER BY slot",
    )
    .bind(&w.prod)
    .fetch_all(&w.tdb.pool)
    .await
    .unwrap();
    assert_eq!(last, vec!["dashboard".to_string(), "docs".to_string()]);

    // An uninstall deletes the bindings and the last base URLs.
    let a = admin_call(&w, ada, "DELETE", "argocd-prod", None).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    for table in ["plugin_link_bindings", "plugin_link_last_base_urls"] {
        let left: i64 = sqlx::query_scalar(&format!(
            "SELECT count(*) FROM {table} WHERE installation_id = $1"
        ))
        .bind(&w.prod)
        .fetch_one(&w.tdb.pool)
        .await
        .unwrap();
        assert_eq!(left, 0, "{table}");
    }
    w.cleanup().await;
}

/// An enforcing harness on Postgres with [`linked_installation`] installed,
/// and amy, an Owner of `acme`, signed in from a browser with a passkey.
struct Enforced {
    h: crate::step_up_harness::Harness,
    pg: Arc<PostgresDb>,
    tdb: TestDb,
    amy: crate::step_up_harness::Sess,
    soft: scarab_webauthn::soft::SoftPasskey,
}

const DASHBOARD: &str = "/v1/orgs/acme/plugins/argocd-prod/links/dashboard";

async fn enforced() -> Option<Enforced> {
    use crate::step_up_harness::*;
    let tdb = migrated_db().await?;
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    pg.install(&linked_installation()).await.unwrap();
    let fetcher = StaticFetcher::new();
    fetcher.serve(ARGOCD_MANIFEST_SOURCE, &ui_manifest());
    fetcher.serve(LINKS_NARROWER_SOURCE, &ui_manifest_without_docs());
    let plugins = pg.clone();
    let h = harness_with(move |st| {
        st.with_plugins(
            plugins,
            PluginPolicy {
                enabled: true,
                namespace: NAMESPACE.into(),
                dev_allow_tag: false,
                trusted_publishers: Vec::new(),
            },
        )
        .with_library_fetcher(Arc::new(fetcher))
    });
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let amy = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&amy, &mut soft, "Laptop").await;
    Some(Enforced {
        h,
        pg,
        tdb,
        amy,
        soft,
    })
}

impl Enforced {
    /// amy's PUT of `url` on `uri`, from her browser.
    async fn put(&self, uri: &str, url: &str) -> (StatusCode, Value) {
        self.h
            .cookie("PUT", uri, Some(json!({ "base_url": url })), &self.amy)
            .await
    }

    /// amy's PUT of `url`, refused with the step-up answer (always-ask),
    /// whose changes are `changes`; then confirmed with her passkey and
    /// sent again: 200.
    async fn put_confirmed(&mut self, uri: &str, url: &str, changes: &[&str]) {
        let (st, b) = self.put(uri, url).await;
        crate::step_up_harness::assert_step_up(st, &b, "action");
        assert_eq!(b["op"], "plugin_link.put", "{b}");
        assert_eq!(b["summary"]["changes"], json!(changes), "{b}");
        let (st, conf) = self
            .h
            .answer(&self.amy, &mut self.soft, &b["challenge"])
            .await;
        assert_eq!(st, StatusCode::OK, "{conf}");
        let (st, b) = self.put(uri, url).await;
        assert_eq!(st, StatusCode::OK, "{b}");
    }

    /// The bound base URL of `slot`, if any.
    async fn bound(&self, slot: &str) -> Option<String> {
        self.pg
            .link_bindings(&linked_installation().id)
            .await
            .unwrap()
            .into_iter()
            .find(|b| b.slot == slot && b.connection == "default")
            .map(|b| b.base_url)
    }
}

/// With step-up enforced, on the installed image. An upgrade that drops
/// link slot `docs` and rewords `dashboard` asks only for the source it
/// records (the installation has none recorded): dropping a slot is not
/// something to confirm. The upgrade that adds `docs` back asks for that,
/// as an install does. Refused, it writes nothing; confirmed, it goes
/// through.
#[tokio::test]
async fn an_upgrade_that_adds_a_link_slot_needs_a_passkey() {
    use scarab_plugin::PluginStore;
    let Some(mut e) = enforced().await else {
        return;
    };
    const URI: &str = "/v1/orgs/acme/plugins/argocd-prod/upgrade";
    let image = linked_installation().image;
    let upgrade = |source: &str, manifest: &str, current: &str| {
        json!({
            "image": image,
            "source": source,
            "manifest_sha256": manifest_sha256(manifest),
            "expected_current_sha256": current,
        })
    };
    let stored = |e: &Enforced| {
        let pg = e.pg.clone();
        async move {
            pg.installation("acme", "argocd-prod")
                .await
                .unwrap()
                .unwrap()
                .manifest_sha256
        }
    };

    let narrower = ui_manifest_without_docs();
    let body = upgrade(
        LINKS_NARROWER_SOURCE,
        &narrower,
        &manifest_sha256(&ui_manifest()),
    );
    let (st, b) = e.h.cookie("POST", URI, Some(body.clone()), &e.amy).await;
    crate::step_up_harness::assert_step_up(st, &b, "action");
    assert_eq!(
        b["summary"]["changes"],
        json!([
            format!("manifest_source = {LINKS_NARROWER_SOURCE}"),
            "was manifest_source = (none recorded)",
        ]),
        "{b}"
    );
    let (st, conf) = e.h.answer(&e.amy, &mut e.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = e.h.cookie("POST", URI, Some(body), &e.amy).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(stored(&e).await, manifest_sha256(&narrower));

    let body = upgrade(
        ARGOCD_MANIFEST_SOURCE,
        &ui_manifest(),
        &manifest_sha256(&narrower),
    );
    let (st, b) = e.h.cookie("POST", URI, Some(body.clone()), &e.amy).await;
    crate::step_up_harness::assert_step_up(st, &b, "action");
    assert_eq!(b["op"], "plugin.upgrade", "{b}");
    let changes = b["summary"]["changes"].to_string();
    assert!(changes.contains("adds link slot `docs`"), "{changes}");
    assert_eq!(stored(&e).await, manifest_sha256(&narrower));

    let (st, conf) = e.h.answer(&e.amy, &mut e.soft, &b["challenge"]).await;
    assert_eq!(st, StatusCode::OK, "{conf}");
    let (st, b) = e.h.cookie("POST", URI, Some(body), &e.amy).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(stored(&e).await, manifest_sha256(&ui_manifest()));
    e.tdb.cleanup().await;
}

/// [`linked_installation`]'s image: of the repository the manifest names,
/// which an upgrade checks.
fn linked_image() -> String {
    format!(
        "ghcr.io/thulasi-ram/scarab-plugin-argocd@sha256:{}",
        "a".repeat(64)
    )
}

/// `argocd-prod` in `acme`, with [`ui_manifest`]'s link slots, as a row.
fn linked_installation() -> scarab_plugin::PluginInstallation {
    scarab_plugin::PluginInstallation {
        id: "0000000001".into(),
        org: "acme".into(),
        name: "argocd-prod".into(),
        plugin: "argocd".into(),
        image: linked_image(),
        manifest: serde_json::from_str(&ui_manifest()).unwrap(),
        manifest_sha256: manifest_sha256(&ui_manifest()),
        source: None,
        source_connection: None,
        config: Default::default(),
        state: InstallationState::Enabled,
        state_version: 0,
        runtime_status: RuntimeStatus::Pending,
        runtime_message: String::new(),
        probe_passed_at: None,
        approved_by: "amy".into(),
        approved_at: 0,
        killed_by: None,
        killed_at: None,
        storage: None,
    }
}

/// With step-up enforced. Setting a slot that was never set needs a
/// passkey (flow audit C19); saving its base URL again in any spelling that
/// normalizes to it (a trailing `/`, the case of the scheme or host, the
/// default port, an IDN host in Unicode or punycode); that save writes
/// nothing. Any other base URL is refused with the always-ask step-up
/// answer, which names the new URL and the one it replaces, each with its
/// host; an open window does not satisfy it, a confirmation of that change
/// does. A clear needs no passkey and keeps the last base URL: setting the
/// cleared slot to another needs a passkey (`was (cleared)`), setting it to
/// the last one does not.
#[tokio::test]
async fn changing_a_link_that_is_or_was_set_needs_a_passkey_each_time() {
    let Some(mut e) = enforced().await else {
        return;
    };

    // Never set: a passkey, for this base URL; refused, nothing is stored.
    let (st, b) = e.put(DASHBOARD, "https://a.example/argo/").await;
    crate::step_up_harness::assert_step_up(st, &b, "action");
    assert_eq!(e.bound("dashboard").await, None);
    e.put_confirmed(
        DASHBOARD,
        "https://a.example/argo/",
        &[
            "base_url = https://a.example/argo",
            "base_url host = a.example",
        ],
    )
    .await;
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://a.example/argo")
    );
    let (_, list) =
        e.h.cookie(
            "GET",
            "/v1/orgs/acme/plugins/argocd-prod/links",
            None,
            &e.amy,
        )
        .await;
    let set_at = list[0]["binding"]["updated_at"].clone();

    // The same base URL, however spelled: no passkey, and nothing written.
    e.h.clock.advance(60_000);
    for same in ["https://a.example/argo", " HTTPS://A.example:443/argo/ "] {
        let (st, b) = e.put(DASHBOARD, same).await;
        assert_eq!(st, StatusCode::OK, "{same}: {b}");
        assert_eq!(b["binding"]["updated_at"], set_at, "{same}: {b}");
    }
    let row_at: i64 =
        sqlx::query_scalar("SELECT updated_at FROM plugin_link_bindings WHERE slot = 'dashboard'")
            .fetch_one(&e.tdb.pool)
            .await
            .unwrap();
    assert_eq!(json!(row_at), set_at);

    // Another base URL: refused, nothing stored; an open window does not
    // stand for it.
    let changes = [
        "base_url = https://b.example/",
        "base_url host = b.example",
        "was = https://a.example/argo",
        "was host = a.example",
    ];
    let (st, b) = e.put(DASHBOARD, "https://b.example").await;
    crate::step_up_harness::assert_step_up(st, &b, "action");
    assert_eq!(b["summary"]["changes"], json!(changes), "{b}");
    e.h.open_window(&e.amy, &mut e.soft).await;
    let (st, b) = e.put(DASHBOARD, "https://b.example").await;
    crate::step_up_harness::assert_step_up(st, &b, "action");
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://a.example/argo")
    );
    e.put_confirmed(DASHBOARD, "https://b.example", &changes)
        .await;
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://b.example")
    );

    // An IDN host: the change names it in punycode and says so; the same
    // host in Unicode is the same base URL.
    e.put_confirmed(
        DASHBOARD,
        "https://bücher.example",
        &[
            "base_url = https://xn--bcher-kva.example/",
            "base_url host = xn--bcher-kva.example (internationalized host: check every character)",
            "was = https://b.example/",
            "was host = b.example",
        ],
    )
    .await;
    let (st, b) = e.put(DASHBOARD, "https://BÜCHER.example/").await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://xn--bcher-kva.example")
    );

    // Clear: no passkey; the slot keeps its last base URL.
    let (st, b) = e.h.cookie("DELETE", DASHBOARD, None, &e.amy).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    assert_eq!(e.bound("dashboard").await, None);
    let (_, list) =
        e.h.cookie(
            "GET",
            "/v1/orgs/acme/plugins/argocd-prod/links",
            None,
            &e.amy,
        )
        .await;
    assert_eq!(list[0]["binding"], Value::Null, "{list}");
    assert_eq!(
        list[0]["last_base_url"],
        json!("https://xn--bcher-kva.example")
    );

    // Cleared, then set to another base URL: a change like any other.
    e.put_confirmed(
        DASHBOARD,
        "https://c.example",
        &[
            "base_url = https://c.example/",
            "base_url host = c.example",
            "was (cleared) = https://xn--bcher-kva.example/",
            "was (cleared) host = xn--bcher-kva.example (internationalized host: check every character)",
        ],
    )
    .await;
    // Cleared, then set to its last base URL: no passkey.
    let (st, b) = e.h.cookie("DELETE", DASHBOARD, None, &e.amy).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    let (st, b) = e.put(DASHBOARD, "https://C.example/").await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://c.example")
    );
    e.tdb.cleanup().await;
}

/// An upgrade whose manifest drops a link slot clears it and keeps its last
/// base URL: once a later manifest declares the slot again, setting it to
/// another base URL needs a passkey, and setting it to the last one does
/// not.
#[tokio::test]
async fn a_slot_an_upgrade_dropped_and_another_added_back_keeps_its_last_base_url() {
    let Some(mut e) = enforced().await else {
        return;
    };
    let docs = "/v1/orgs/acme/plugins/argocd-prod/links/docs";
    e.put_confirmed(
        docs,
        "https://docs.example",
        &[
            "base_url = https://docs.example/",
            "base_url host = docs.example",
        ],
    )
    .await;

    let upgrade_to = |manifest: String, expected: String| {
        let pg = e.pg.clone();
        async move {
            let current = pg
                .installation("acme", "argocd-prod")
                .await
                .unwrap()
                .unwrap();
            assert_eq!(current.manifest_sha256, expected);
            pg.upgrade_installation(
                "acme",
                "argocd-prod",
                &scarab_plugin::UpgradeBase::of(&current),
                &scarab_plugin::PluginUpgrade {
                    image: linked_image(),
                    manifest: serde_json::from_str(&manifest).unwrap(),
                    manifest_sha256: manifest_sha256(&manifest),
                    source: LINKS_NARROWER_SOURCE.into(),
                    source_connection: None,
                    approved_by: "amy".into(),
                    approved_at: 1,
                    step_up_ref: None,
                },
            )
            .await
            .unwrap()
            .expect("installed");
        }
    };
    upgrade_to(ui_manifest_without_docs(), manifest_sha256(&ui_manifest())).await;
    assert_eq!(e.bound("docs").await, None);
    let (st, b) = e.put(docs, "https://other.example").await;
    assert_eq!(st, StatusCode::NOT_FOUND, "an undeclared slot: {b}");
    upgrade_to(ui_manifest(), manifest_sha256(&ui_manifest_without_docs())).await;

    let (_, list) =
        e.h.cookie(
            "GET",
            "/v1/orgs/acme/plugins/argocd-prod/links",
            None,
            &e.amy,
        )
        .await;
    assert_eq!(list[1]["slot"], "docs", "{list}");
    assert_eq!(list[1]["binding"], Value::Null, "{list}");
    assert_eq!(list[1]["last_base_url"], json!("https://docs.example"));
    e.put_confirmed(
        docs,
        "https://other.example",
        &[
            "base_url = https://other.example/",
            "base_url host = other.example",
            "was (cleared) = https://docs.example/",
            "was (cleared) host = docs.example",
        ],
    )
    .await;
    assert_eq!(
        e.bound("docs").await.as_deref(),
        Some("https://other.example")
    );
    e.tdb.cleanup().await;
}

/// A stored base URL that no longer normalizes (written behind the API's
/// back) counts as another base URL: a set asks for a passkey, and the
/// change names the stored value as it is.
#[tokio::test]
async fn a_stored_base_url_that_no_longer_normalizes_counts_as_another() {
    let Some(mut e) = enforced().await else {
        return;
    };
    sqlx::query(
        "INSERT INTO plugin_link_bindings (installation_id, slot, base_url, updated_by, updated_at)
         VALUES ($1, 'dashboard', 'https://a.example/?x=1', 'ada', 1)",
    )
    .bind(linked_installation().id)
    .execute(&e.tdb.pool)
    .await
    .unwrap();
    e.put_confirmed(
        DASHBOARD,
        "https://a.example",
        &[
            "base_url = https://a.example/",
            "base_url host = a.example",
            "was = https://a.example/?x=1",
            "was host = a.example",
        ],
    )
    .await;
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://a.example")
    );
    e.tdb.cleanup().await;
}

/// A CLI session (Bearer) asks to change a set link: a confirmation request
/// for amy, which runs once she confirms it. A second request is confirmed
/// after someone else changed the link: the change it would make now
/// replaces a base URL amy never saw, so the replay is refused and nothing
/// is saved.
#[tokio::test]
async fn a_requested_link_change_runs_only_over_the_base_url_its_human_saw() {
    let Some(mut e) = enforced().await else {
        return;
    };
    e.put_confirmed(
        DASHBOARD,
        "https://a.example",
        &["base_url = https://a.example/", "base_url host = a.example"],
    )
    .await;
    let cli =
        e.h.session(
            crate::step_up_harness::owner("amy"),
            scarab_identity::LoginKind::Api,
        )
        .await;
    let raise = |url: &'static str| {
        let h = &e.h;
        let cli = cli.clone();
        async move {
            let (st, b) = h
                .bearer("PUT", DASHBOARD, Some(json!({ "base_url": url })), &cli.id)
                .await;
            crate::step_up_harness::assert_step_up(st, &b, "action");
            b["request_id"].as_str().expect("a request").to_string()
        }
    };
    let confirm = |id: String| {
        let h = &e.h;
        let amy = e.amy.clone();
        async move {
            let (st, ch) = h
                .cookie(
                    "POST",
                    &format!("/v1/step-up/requests/{id}/options"),
                    None,
                    &amy,
                )
                .await;
            assert_eq!(st, StatusCode::OK, "{ch}");
            (id, ch)
        }
    };

    let (id, ch) = confirm(raise("https://b.example").await).await;
    let cred = e
        .soft
        .assert(&ch["public_key"], crate::step_up_harness::ORIGIN)
        .unwrap();
    let (st, done) =
        e.h.cookie(
            "POST",
            &format!("/v1/step-up/requests/{id}/confirm"),
            Some(json!({ "challenge_id": ch["id"], "credential": cred })),
            &e.amy,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["state"], "executed", "{done}");
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://b.example")
    );

    // Raised over b; someone else sets c before amy confirms.
    let (id, ch) = confirm(raise("https://d.example").await).await;
    let b =
        e.pg.link_slot_states(&linked_installation().id)
            .await
            .unwrap()
            .remove(&("dashboard".to_string(), "default".to_string()))
            .unwrap();
    e.pg.put_link_binding(
        &scarab_plugin::PluginLinkBinding {
            installation_id: linked_installation().id,
            slot: "dashboard".into(),
            connection: "default".into(),
            base_url: "https://c.example".into(),
            updated_by: "bob".into(),
            updated_at: 2,
        },
        &b,
    )
    .await
    .unwrap();
    let cred = e
        .soft
        .assert(&ch["public_key"], crate::step_up_harness::ORIGIN)
        .unwrap();
    let (st, done) =
        e.h.cookie(
            "POST",
            &format!("/v1/step-up/requests/{id}/confirm"),
            Some(json!({ "challenge_id": ch["id"], "credential": cred })),
            &e.amy,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{done}");
    assert_eq!(done["state"], "failed", "{done}");
    assert_eq!(done["result_body"]["code"], "step_up_required", "{done}");
    assert_eq!(
        e.bound("dashboard").await.as_deref(),
        Some("https://c.example")
    );
    e.tdb.cleanup().await;
}

/// A slot set by someone else between the server's check and its write is
/// answered 409 and nothing is saved. The PUT (step-up not enforced here)
/// reads the slot as never set, then waits for the installation's lock,
/// which the test holds while it sets the slot behind the API's back.
#[tokio::test]
async fn a_set_that_loses_a_race_is_409_and_saves_nothing() {
    let Some(w) = world().await else { return };
    let mut holder = w.tdb.pool.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM plugin_installations WHERE id = $1 FOR UPDATE")
        .bind(&w.prod)
        .execute(&mut *holder)
        .await
        .unwrap();
    let put = admin_call(
        &w,
        &w.ada,
        "PUT",
        "argocd-prod/links/dashboard",
        Some(json!({ "base_url": "https://mine.example" })),
    );
    let race = async {
        // Until the PUT waits for the lock: it has read the slot by then.
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(&w.tdb.pool)
            .await
            .unwrap();
            if waiting > 0 {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        sqlx::query(
            "INSERT INTO plugin_link_bindings
                 (installation_id, slot, base_url, updated_by, updated_at)
             VALUES ($1, 'dashboard', 'https://theirs.example', 'bob', 1)",
        )
        .bind(&w.prod)
        .execute(&mut *holder)
        .await
        .unwrap();
        holder.commit().await.unwrap();
    };
    let (a, ()) = tokio::join!(put, race);
    assert_eq!(a.status, StatusCode::CONFLICT, "{:?}", a.json());
    let text = String::from_utf8_lossy(&a.body).to_string();
    assert!(text.contains("nothing was saved"), "{text}");
    assert_eq!(
        minted_links(&w).await,
        json!({ "dashboard": "https://theirs.example" })
    );
    w.cleanup().await;
}

/// With step-up enforced, a link bound per connection (ADR 0097 §11) is
/// judged by its own history, not by the slot's `default`: `qa`'s first
/// base URL asks for a passkey even when it is the one `default` has, and
/// saving `qa`'s again does not. A name other than `default` on a slot that
/// binds once is 400; a connection that is not bound is 404, before any
/// passkey. Kills: a link's state keyed by the slot or by `default` (a
/// step-up skipped, or asked for nothing).
#[tokio::test]
async fn a_link_per_connection_asks_for_a_passkey_by_its_own_history() {
    let Some(mut e) = enforced().await else {
        return;
    };
    let id = linked_installation().id;
    let mut m: Value = serde_json::from_str(&ui_manifest()).unwrap();
    m["connections"][0]["multiple"] = json!(true);
    m["links"]["dashboard"]["per_connection_of"] = json!("argocd");
    sqlx::query("UPDATE plugin_installations SET manifest = $2 WHERE id = $1")
        .bind(&id)
        .bind(&m)
        .execute(&e.tdb.pool)
        .await
        .unwrap();
    for name in ["default", "qa"] {
        e.pg.put_connection(&scarab_plugin::PluginConnection {
            installation_id: id.clone(),
            slot: "argocd".into(),
            name: name.into(),
            base_url: format!("https://{name}.argo.internal"),
            auth_scheme: scarab_plugin::PluginConnectionAuthScheme::Bearer,
            credential_ref: format!("pc-{name}"),
            ca_pem: None,
            updated_by: "amy".into(),
            updated_at: 1,
            suspended: None,
        })
        .await
        .unwrap();
    }
    let qa = format!("{DASHBOARD}/connections/qa");
    let first = ["base_url = https://a.example/", "base_url host = a.example"];

    e.put_confirmed(DASHBOARD, "https://a.example", &first)
        .await;
    // `default` has this base URL; `qa` never had one: a passkey.
    let (st, b) = e.put(&qa, "https://a.example").await;
    crate::step_up_harness::assert_step_up(st, &b, "action");
    e.put_confirmed(&qa, "https://a.example", &first).await;
    let (st, b) = e.put(&qa, "https://a.example/").await;
    assert_eq!(st, StatusCode::OK, "the same base URL again: {b}");
    assert_eq!(b["connection"], json!("qa"), "{b}");

    let (st, b) = e
        .put(
            "/v1/orgs/acme/plugins/argocd-prod/links/docs/connections/qa",
            "https://a.example",
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    let (st, b) = e
        .put(&format!("{DASHBOARD}/connections/zz"), "https://a.example")
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND, "{b}");
    e.tdb.cleanup().await;
}
