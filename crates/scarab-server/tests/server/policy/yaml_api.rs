//! Policies written as YAML, through the real router with step-up enforced
//! and an in-memory PolicyStore:
//!
//! - a create or update from `yaml` stores the text, comments included,
//!   and every read returns it; a save from `policy` (JSON) stores none;
//! - an update that changes neither the Policy nor its YAML is a 409; a
//!   comment-only change is a change, and on an enforced Policy it needs a
//!   step-up;
//! - creating an enforced plugins_allowed setting needs a step-up, at the
//!   org and at a Project, and so does moving an audit-mode one to enforce;
//! - the parser refuses anchors, aliases and duplicate keys, and not CEL's
//!   `&&` and `*`;
//! - `…/policies/import/plan` sorts a file's documents into new, unchanged,
//!   changed and error.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_identity::{Role, Scope};
use scarab_policy::store::{PolicyScope, PolicyStore};
use scarab_testkit::InMemoryPolicies;

use crate::step_up_harness::*;

fn with_policies() -> (Harness, Arc<InMemoryPolicies>) {
    let policies = Arc::new(InMemoryPolicies::new());
    let p = policies.clone();
    (harness_with(move |st| st.with_policies(p)), policies)
}

/// amy, an Owner with a passkey (no window open).
async fn admin(h: &Harness) -> (Sess, scarab_webauthn::soft::SoftPasskey) {
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    (s, soft)
}

const ORG: &str = "/v1/orgs/acme/policies";

/// A CEL Policy as YAML, with comments, and CEL's `&&` and `*` in strings.
fn no_forks(mode: &str, note: &str) -> String {
    format!(
        "# {note}\nkind: policy\nname: no-forks\ncheckpoint: run.create\nmode: {mode}\nrules:\n  \
         # forks never deploy\n  - when: trigger.fork && trigger.ref != \"refs/*\"\n    effect: deny\n    \
         message: \"No *forks*.\"\n"
    )
}

fn plugins(name: &str, mode: &str) -> Value {
    json!({
        "name": name,
        "checkpoint": "run.create",
        "mode": mode,
        "setting": { "plugins_allowed": { "installations": ["argocd"] } }
    })
}

#[tokio::test]
async fn yaml_saves_keep_comments_and_a_save_that_changes_nothing_is_refused() {
    let (h, policies) = with_policies();
    let (s, mut soft) = admin(&h).await;

    let text = no_forks("audit", "first");
    let (st, created) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "yaml": text, "reason": "r" })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{created}");
    assert_eq!(created["yaml"], text);
    assert_eq!(created["policy"]["name"], "no-forks");
    assert_eq!(
        created["policy"]["rules"][0]["when"],
        "trigger.fork && trigger.ref != \"refs/*\""
    );
    let id = created["id"].as_str().unwrap().to_string();
    let uri = format!("{ORG}/{id}");
    let (_, got) = h.cookie("GET", &uri, None, &s).await;
    assert_eq!(got["yaml"], text, "{got}");
    let (_, list) = h.cookie("GET", ORG, None, &s).await;
    assert_eq!(list[0]["yaml"], text, "{list}");

    let put = |body: Value| Some(body);
    // The same text again: nothing changed.
    let (st, b) = h
        .cookie(
            "PUT",
            &uri,
            put(json!({ "yaml": text, "expected_version": 1 })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");
    assert!(b.as_str().unwrap().starts_with("nothing changed"), "{b}");
    // A comment-only change is a change (audit mode: no step-up).
    let edited = no_forks("audit", "second");
    let (st, b) = h
        .cookie(
            "PUT",
            &uri,
            put(json!({ "yaml": edited, "expected_version": 1 })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert_eq!(
        (b["version"].as_u64(), &b["yaml"]),
        (Some(2), &json!(edited))
    );
    // The same Policy as JSON drops the YAML: a change.
    let json_body = b["policy"].clone();
    let (st, b) = h
        .cookie(
            "PUT",
            &uri,
            put(json!({ "policy": json_body, "expected_version": 2 })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    assert!(b.get("yaml").is_none(), "{b}");
    let (st, b) = h
        .cookie(
            "PUT",
            &uri,
            put(json!({ "policy": json_body, "expected_version": 3 })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{b}");

    let (_, versions) = h.cookie("GET", &format!("{uri}/versions"), None, &s).await;
    let yamls: Vec<&Value> = versions
        .as_array()
        .unwrap()
        .iter()
        .map(|v| &v["yaml"])
        .collect();
    assert_eq!(yamls, [&json!(text), &json!(edited), &Value::Null]);

    // Exactly one of `policy` and `yaml`.
    for body in [
        json!({ "reason": "r" }),
        json!({ "policy": json_body, "yaml": text }),
    ] {
        let (st, b) = h.cookie("POST", ORG, Some(body), &s).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    }

    // On an enforced Policy a comment-only change needs a step-up.
    let mut enforced = no_forks("enforce", "one").replace("no-forks", "no-forks-2");
    let (st, b) = h
        .cookie("POST", ORG, Some(json!({ "yaml": enforced })), &s)
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let uri2 = format!("{ORG}/{}", b["id"].as_str().unwrap());
    enforced = enforced.replace("# one", "# two");
    let body = json!({ "yaml": enforced, "expected_version": 1 });
    let (st, b) = h.cookie("PUT", &uri2, Some(body.clone()), &s).await;
    assert_step_up(st, &b, "window");
    h.open_window(&s, &mut soft).await;
    let (st, b) = h.cookie("PUT", &uri2, Some(body), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let id2 = b["id"].as_str().unwrap();
    assert!(policies.versions(id2).await.unwrap()[1]
        .step_up_ref
        .is_some());
}

#[tokio::test]
async fn creating_an_enforced_plugins_allowed_setting_needs_a_step_up() {
    let (h, policies) = with_policies();
    let (s, mut soft) = admin(&h).await;
    let web = "/v1/orgs/acme/projects/web/policies";

    for (uri, op) in [(ORG, "policy.create"), (web, "project_policy.create")] {
        let (st, b) = h
            .cookie(
                "POST",
                uri,
                Some(json!({ "policy": plugins("allow", "enforce") })),
                &s,
            )
            .await;
        assert_step_up(st, &b, "window");
        assert_eq!(b["op"], op, "{b}");
    }
    let org = PolicyScope::Org { org: "acme".into() };
    assert!(policies.list(&org).await.unwrap().is_empty());

    // In audit mode it lists nothing the plugin default reads: no step-up.
    let (st, audit) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "policy": plugins("allow", "audit") })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{audit}");
    // Moving it to enforce grants: a step-up, though the stored one is audit.
    let uri = format!("{ORG}/{}", audit["id"].as_str().unwrap());
    let to_enforce = json!({ "policy": plugins("allow", "enforce"), "expected_version": 1 });
    let (st, b) = h.cookie("PUT", &uri, Some(to_enforce.clone()), &s).await;
    assert_step_up(st, &b, "window");
    // Any other Policy is still added without one.
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "yaml": no_forks("enforce", "x") })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");

    h.open_window(&s, &mut soft).await;
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "policy": plugins("allow-2", "enforce") })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let versions = policies.versions(b["id"].as_str().unwrap()).await.unwrap();
    assert!(versions[0].step_up_ref.is_some(), "{versions:?}");
    let (st, b) = h.cookie("PUT", &uri, Some(to_enforce), &s).await;
    assert_eq!(st, StatusCode::OK, "{b}");
}

#[tokio::test]
async fn anchors_aliases_and_duplicate_keys_are_refused() {
    let (h, _) = with_policies();
    let (s, _) = admin(&h).await;
    let refused = [
        (
            "name: &n a\ncheckpoint: run.create\nsetting:\n  libraries_blocked:\n    sources: [*n]\n",
            "anchors and aliases",
        ),
        (
            "name: a\ncheckpoint: run.create\nrules:\n  - when: \"true\"\n    when: \"false\"\n    effect: deny\n    message: m\n",
            "duplicate",
        ),
        (
            "name: a\ncheckpoint: run.create\nname: b\nsetting:\n  libraries_blocked:\n    sources: [x]\n",
            "duplicate",
        ),
        ("name: a\n---\nname: b\n", "more than one document"),
    ];
    for (yaml, why) in refused {
        let (st, b) = h
            .cookie("POST", ORG, Some(json!({ "yaml": yaml })), &s)
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{yaml}: {b}");
        assert!(b.to_string().contains(why), "{yaml}: {b}");
        // The checker reads YAML with the same parser.
        let (st, b) = h
            .cookie(
                "POST",
                &format!("{ORG}/check"),
                Some(json!({ "yaml": yaml })),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::OK, "{b}");
        assert_eq!(b["ok"], false, "{b}");
        assert!(
            b["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(why),
            "{b}"
        );
    }
    let big = format!("{}\n{}", "#".repeat(64 * 1024), no_forks("audit", "x"));
    let (st, b) = h
        .cookie("POST", ORG, Some(json!({ "yaml": big })), &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
}

#[tokio::test]
async fn an_import_plan_sorts_each_document_into_new_unchanged_changed_and_error() {
    let (h, policies) = with_policies();
    let (s, _) = admin(&h).await;
    let plan_uri = format!("{ORG}/import/plan");

    let kept = "# kept as is\nname: kept\ncheckpoint: run.create\nmode: audit\nsetting:\n  libraries_blocked:\n    sources: [x]\n";
    let edited =
        "name: edited\ncheckpoint: run.create\nsetting:\n  libraries_blocked:\n    sources: [y]\n";
    let mut ids = Vec::new();
    for yaml in [kept, edited] {
        let (st, b) = h
            .cookie("POST", ORG, Some(json!({ "yaml": yaml })), &s)
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        ids.push(b["id"].as_str().unwrap().to_string());
    }
    let fresh =
        "name: fresh\ncheckpoint: run.create\nsetting:\n  libraries_blocked:\n    sources: [z]\n";
    let twin =
        "name: twin\ncheckpoint: run.create\nsetting:\n  libraries_blocked:\n    sources: [t]\n";
    let file = format!(
        "# acme's policies\n---\n{fresh}---\n{kept}---\n# a note on edited\n{edited}---\n\n---\nname: broken\ncheckpoint: run.create\nrules: []\n---\nname: [unclosed\n---\n{twin}---\n{twin}"
    );
    let (st, plan) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{plan}");
    let rows = plan["documents"].as_array().unwrap();
    let summary: Vec<(u64, Value, Value)> = rows
        .iter()
        .map(|r| {
            (
                r["index"].as_u64().unwrap(),
                r["name"].clone(),
                r["status"].clone(),
            )
        })
        .collect();
    assert_eq!(
        summary,
        [
            (0, json!("fresh"), json!("new")),
            (1, json!("kept"), json!("unchanged")),
            (2, json!("edited"), json!("changed")),
            (3, json!("broken"), json!("error")),
            (4, Value::Null, json!("error")),
            (5, json!("twin"), json!("error")),
            (6, json!("twin"), json!("error")),
        ],
        "{plan}"
    );
    // The head comment belongs to the first document; no `---` in any text.
    assert_eq!(rows[0]["yaml"], format!("# acme's policies\n{fresh}"));
    assert_eq!(rows[0]["line"], 1);
    assert_eq!(rows[1]["yaml"], kept);
    assert_eq!(
        rows[1]["existing"],
        json!({ "id": ids[0], "version": 1, "mode": "audit" })
    );
    assert_eq!(rows[2]["existing"]["id"], json!(ids[1]));
    // No `mode:` is enforce.
    assert_eq!(rows[2]["mode"], "enforce");
    assert_eq!(rows[1]["mode"], "audit");
    assert_eq!(rows[0]["policy"]["name"], "fresh");
    assert_eq!(rows[3]["diagnostics"][0]["severity"], "error");
    assert!(rows[4]["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("does not parse"));
    assert!(rows[5]["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("documents 6, 7"));

    // Saving a row's text makes the next plan see it unchanged.
    let (st, b) = h
        .cookie("POST", ORG, Some(json!({ "yaml": rows[0]["yaml"] })), &s)
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (_, again) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
        .await;
    assert_eq!(again["documents"][0]["status"], "unchanged", "{again}");
    // The plan saved nothing itself.
    let org = PolicyScope::Org { org: "acme".into() };
    assert_eq!(policies.list(&org).await.unwrap().len(), 3);

    // A Policy saved as JSON: its rendering without comments is unchanged,
    // so re-importing an export saves nothing; adding a comment is a change.
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(
                json!({ "policy": { "name": "as-json", "checkpoint": "run.create", "mode": "audit",
                "setting": { "libraries_blocked": { "sources": ["j"] } } } }),
            ),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let rendered =
        "name: as-json\ncheckpoint: run.create\nmode: audit\nsetting:\n  libraries_blocked:\n    sources: [j]\n";
    let (_, plain) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": rendered })), &s)
        .await;
    assert_eq!(plain["documents"][0]["status"], "unchanged", "{plain}");
    let commented = format!("# why: j is retired\n{rendered}");
    let (_, noted) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": commented })), &s)
        .await;
    assert_eq!(noted["documents"][0]["status"], "changed", "{noted}");
    let org_count = policies.list(&org).await.unwrap().len();
    assert_eq!(org_count, 4);

    // Caps: 256 documents, 256 KiB.
    let many = vec![fresh; 257].join("---\n");
    let (st, b) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": many })), &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    let huge = "#".repeat(256 * 1024 + 1);
    let (st, b) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": huge })), &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");

    // A member may not plan an import.
    h.grant("mia", Scope::Org("acme".into()), Role::Member)
        .await;
    let mia = h.browser_session(scoped("mia")).await;
    let (st, _) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": fresh })), &mia)
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}
