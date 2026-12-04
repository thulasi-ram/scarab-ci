//! Link slots over HTTP: an org admin binds a plugin's link slots to base
//! URLs, a mint hands the page the bound ones, an upgrade that drops a slot
//! deletes its binding, and changing a bound slot's base URL needs a
//! step-up. The world and its fakes are [`super`]'s.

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
                "binding": null
            },
            { "slot": "docs", "description": "The runbook", "prefill_from_connection": null, "binding": null }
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

    // Clear: gone from the mint; a second clear finds nothing.
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/dashboard", None).await;
    assert_eq!(a.status, StatusCode::NO_CONTENT);
    let a = admin_call(&w, ada, "DELETE", "argocd-prod/links/dashboard", None).await;
    assert_eq!(a.status, StatusCode::NOT_FOUND);
    assert_eq!(minted_links(&w).await, json!({}));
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
/// binding and keeps the others; an uninstall deletes them all.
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
            "new_prefill_from_connection": null
        }])
    );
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

    let a = admin_call(&w, ada, "DELETE", "argocd-prod", None).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    let left: i64 =
        sqlx::query_scalar("SELECT count(*) FROM plugin_link_bindings WHERE installation_id = $1")
            .bind(&w.prod)
            .fetch_one(&w.tdb.pool)
            .await
            .unwrap();
    assert_eq!(left, 0);
    w.cleanup().await;
}

/// `argocd-prod` in `acme`, with [`ui_manifest`]'s link slots, as a row.
fn linked_installation() -> scarab_plugin::PluginInstallation {
    scarab_plugin::PluginInstallation {
        id: "0000000001".into(),
        org: "acme".into(),
        name: "argocd-prod".into(),
        plugin: "argocd".into(),
        image: format!("ghcr.io/acme/argocd@sha256:{}", "a".repeat(64)),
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

/// With step-up enforced: setting a link slot that has no base URL, saving
/// the one it has again (in any spelling that normalizes to it) and
/// clearing it need no passkey. Changing the base URL of a slot that has
/// one is refused with the step-up answer (window), whose summary shows the
/// new URL and the old one, and stores nothing; with a fresh confirmation it
/// goes through.
#[tokio::test]
async fn changing_a_set_link_needs_a_step_up_and_setting_saving_or_clearing_does_not() {
    use crate::step_up_harness::*;
    let Some(tdb) = fresh_db().await else { return };
    let pg = Arc::new(PostgresDb::with_pool(tdb.pool.clone()));
    pg.migrate().await.unwrap();
    let installation = linked_installation();
    pg.install(&installation).await.unwrap();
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
    });
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let uri = "/v1/orgs/acme/plugins/argocd-prod/links/dashboard";
    let put = |url: &str| Some(json!({ "base_url": url }));
    let stored = || async {
        pg.link_bindings(&installation.id)
            .await
            .unwrap()
            .into_iter()
            .map(|b| b.base_url)
            .collect::<Vec<_>>()
    };

    // Not set: set without a passkey.
    let (st, b) = h
        .cookie("PUT", uri, put("https://a.example/argo/"), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(stored().await, vec!["https://a.example/argo"]);

    // The same base URL again, spelled as it is stored or otherwise: no
    // passkey.
    for same in ["https://a.example/argo", " HTTPS://A.example/argo/ "] {
        let (st, b) = h.cookie("PUT", uri, put(same), &s).await;
        assert_eq!(st, StatusCode::OK, "{same}: {b}");
    }

    // Another base URL: refused with the step-up answer; nothing stored.
    let (st, b) = h.cookie("PUT", uri, put("https://b.example"), &s).await;
    assert_step_up(st, &b, "window");
    assert_eq!(b["op"], "plugin_link.put", "{b}");
    let changes: Vec<&str> = b["summary"]["changes"]
        .as_array()
        .unwrap_or_else(|| panic!("summary.changes: {b}"))
        .iter()
        .map(|c| c.as_str().unwrap())
        .collect();
    for want in [
        "base_url = https://b.example/",
        "base_url was = https://a.example/argo",
    ] {
        assert!(changes.contains(&want), "want `{want}` in {changes:?}");
    }
    assert_eq!(stored().await, vec!["https://a.example/argo"]);

    // Clear: no passkey. Then the slot has no base URL, so setting it to
    // another needs none either.
    let (st, b) = h.cookie("DELETE", uri, None, &s).await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{b}");
    assert_eq!(stored().await, Vec::<String>::new());
    let (st, b) = h.cookie("PUT", uri, put("https://b.example"), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(stored().await, vec!["https://b.example"]);

    // With a window open, the change goes through.
    let (st, b) = h.cookie("PUT", uri, put("https://c.example"), &s).await;
    assert_step_up(st, &b, "window");
    assert_eq!(stored().await, vec!["https://b.example"]);
    h.open_window(&s, &mut soft).await;
    let (st, b) = h.cookie("PUT", uri, put("https://c.example"), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(stored().await, vec!["https://c.example"]);
    tdb.cleanup().await;
}
