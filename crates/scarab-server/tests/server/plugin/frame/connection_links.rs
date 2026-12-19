//! A link slot bound once per connection (ADR 0097 §11): a step panel
//! opens the binding of the connection its gate chose, and none when that
//! connection has none; a run panel gets each chosen connection's binding
//! in `connection_links`, and the slot never in `links`. The world and its
//! fakes are [`super`]'s.
//!
//! `argocd-prod`'s manifest is set to one whose `argocd` slot declares
//! `multiple` and whose `dashboard` link names `per_connection_of: argocd`,
//! and the gate's stored choice is written as Run creation writes it
//! (`step_runs.gate_connections`): what is under test is the mint, which
//! reads both.

use super::*;

use scarab_plugin::{
    LinkSlotState, PluginConnection, PluginConnectionAuthScheme, PluginLinkBinding,
};

/// `argocd-prod` with `multiple` on `argocd` and `dashboard` bound per
/// connection of it; connections `default`, `qa` and `dev` bound; the
/// `dashboard` link bound for `default`, `qa` and `staging` (not `dev`).
async fn per_connection(w: &World) {
    let mut m: Value = serde_json::from_str(&ui_manifest()).unwrap();
    m["connections"][0]["multiple"] = json!(true);
    m["links"]["dashboard"]["per_connection_of"] = json!("argocd");
    sqlx::query("UPDATE plugin_installations SET manifest = $2 WHERE id = $1")
        .bind(&w.prod)
        .bind(&m)
        .execute(&w.tdb.pool)
        .await
        .unwrap();
    for name in ["default", "qa", "dev", "staging"] {
        w.pg.put_connection(&PluginConnection {
            installation_id: w.prod.clone(),
            slot: "argocd".into(),
            name: name.into(),
            base_url: format!("https://{name}.argo.internal"),
            auth_scheme: PluginConnectionAuthScheme::Bearer,
            credential_ref: format!("pc-{name}"),
            ca_pem: None,
            updated_by: "ada".into(),
            updated_at: 1,
            suspended: None,
        })
        .await
        .unwrap();
    }
    for name in ["default", "qa", "staging"] {
        w.pg.put_link_binding(
            &PluginLinkBinding {
                installation_id: w.prod.clone(),
                slot: "dashboard".into(),
                connection: name.into(),
                base_url: format!("https://{name}.argo.example"),
                updated_by: "ada".into(),
                updated_at: 1,
            },
            &LinkSlotState::NeverSet,
        )
        .await
        .unwrap();
    }
}

/// Set the stored choice of the gate `live` to `argocd: <name>`.
async fn live_chose(w: &World, name: &str) {
    sqlx::query(
        "UPDATE step_runs SET gate_connections = $2 WHERE run_id = $1 AND step_id = 'live'",
    )
    .bind(&w.run.0)
    .bind(json!({ "argocd": name }))
    .execute(&w.tdb.pool)
    .await
    .unwrap();
}

/// Ada's mint of `prod`'s frame for `body`: its answer.
async fn minted(w: &World, body: Value) -> Value {
    let cookie = w.ada.cookie();
    let headers: Vec<(&str, &str)> = cookie.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let a = w.mint(&headers, body).await;
    assert_eq!(a.status, StatusCode::OK, "{:?}", a.json());
    a.json()
}

/// The frame context the plugin's page gets names the same connection.
/// Kills: a step panel falling back to `default`'s link when its gate's
/// connection has none; the connection read from anywhere but the gate's
/// stored choice; a run panel leaking the slot into `links`, or a link of a
/// connection no gate chose into `connection_links`; the frame context
/// naming another connection than the gate's.
#[tokio::test]
async fn a_step_panel_opens_its_gates_connection_link_and_never_another() {
    let Some(w) = world().await else { return };
    per_connection(&w).await;
    let step = json!({ "installation_id": w.prod, "point": "step_panel", "step": "live" });

    live_chose(&w, "qa").await;
    let a = minted(&w, step.clone()).await;
    assert_eq!(
        a["links"]["dashboard"],
        json!("https://qa.argo.example"),
        "{a}"
    );
    assert!(a.get("connection_links").is_none(), "{a}");
    let d = w.data(a["token"].as_str().unwrap(), "data").await;
    assert_eq!(d.status, StatusCode::OK, "{:?}", d.json());
    let ctx = context_of(&w.plugin_saw().last().unwrap().1);
    assert_eq!(
        ctx["gate"]["connections"],
        json!({ "argocd": "qa" }),
        "{ctx}"
    );

    // `dev` is bound but has no link: no link, not `default`'s.
    live_chose(&w, "dev").await;
    let a = minted(&w, step).await;
    assert!(a["links"].get("dashboard").is_none(), "{a}");

    // The run panel names the connection; only `qa`, which the gate chose.
    live_chose(&w, "qa").await;
    let a = minted(
        &w,
        json!({ "installation_id": w.prod, "point": "run_panel" }),
    )
    .await;
    assert!(a["links"].get("dashboard").is_none(), "{a}");
    assert_eq!(
        a["connection_links"],
        json!({ "dashboard": { "qa": "https://qa.argo.example" } })
    );
    let d = w.data(a["token"].as_str().unwrap(), "data").await;
    assert_eq!(d.status, StatusCode::OK, "{:?}", d.json());
    let ctx = context_of(&w.plugin_saw().last().unwrap().1);
    assert_eq!(
        ctx["gates"][0]["connections"],
        json!({ "argocd": "qa" }),
        "{ctx}"
    );
    w.cleanup().await;
}
