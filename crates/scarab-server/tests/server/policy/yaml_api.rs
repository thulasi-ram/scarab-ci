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
//! - the parser refuses anchors, aliases, tags, directives, duplicate keys,
//!   line breaks an editor does not show and NUL, and not CEL's `&&` and
//!   `*`; it drops a leading byte order mark;
//! - `…/policies/import/plan` sorts a file's documents into new, unchanged,
//!   changed and error, and an exported file plans as unchanged;
//! - a step-up for a grant made from YAML names the Policy and the plugins
//!   it lets run;
//! - on Postgres, YAML an older server left stale is neither shown nor
//!   counted as the stored text.

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::{json, Value};

use scarab_identity::{Role, Scope};
use scarab_policy::store::{PolicyScope, PolicyStore};
use scarab_testkit::InMemoryPolicies;

use crate::common::fresh_pg;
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
        json!({ "id": ids[0], "version": 1, "mode": "audit",
            "kind": "libraries_blocked", "entries": ["x"] })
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

/// An enforced plugins_allowed setting as YAML, with no `mode:` line.
fn plugins_yaml(name: &str, installations: &str) -> String {
    format!(
        "# who may run gates\nname: {name}\ncheckpoint: run.create\nsetting:\n  plugins_allowed:\n    installations: [{installations}]\n"
    )
}

#[tokio::test]
async fn tags_directives_hidden_line_breaks_and_nul_are_refused_on_every_yaml_path() {
    let (h, policies) = with_policies();
    let (s, _) = admin(&h).await;
    let plan_uri = format!("{ORG}/import/plan");
    let refused = [
        (
            "name: a\ncheckpoint: run.create\nsetting:\n  plugins_allowed:\n    installations: [!!binary YXJnb2Nk]\n".to_string(),
            "YAML tags",
        ),
        (
            "%YAML 1.2\n---\nname: a\ncheckpoint: run.create\nsetting:\n  libraries_blocked:\n    sources: [x]\n".to_string(),
            "directives",
        ),
        (
            "# a note\u{2028}mode: audit\nname: a\ncheckpoint: run.create\nsetting:\n  libraries_blocked:\n    sources: [x]\n".to_string(),
            "U+2028",
        ),
        (
            "name: a\ncheckpoint: run.create\nrules:\n  - when: \"true\"\n    effect: deny\n    message: \"a\\0b\"\n".to_string(),
            "NUL",
        ),
    ];
    for (yaml, why) in &refused {
        let (st, b) = h
            .cookie("POST", ORG, Some(json!({ "yaml": yaml })), &s)
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{yaml}: {b}");
        assert!(b.to_string().contains(why), "{yaml}: {b}");
        let (st, b) = h
            .cookie(
                "POST",
                &format!("{ORG}/check"),
                Some(json!({ "yaml": yaml })),
                &s,
            )
            .await;
        assert_eq!((st, &b["ok"]), (StatusCode::OK, &json!(false)), "{b}");
        assert!(
            b["diagnostics"][0]["message"]
                .as_str()
                .unwrap()
                .contains(why),
            "{b}"
        );
    }
    // A document an editor shows as a comment is not dropped from an
    // import: the file is refused.
    let hidden = "name: a\ncheckpoint: run.create\nsetting:\n  libraries_blocked:\n    sources: [x]\n---\n# note\u{85}name: b\n";
    let (st, b) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": hidden })), &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("U+0085"), "{b}");
    // The other refusals are rows of their own.
    let file = refused
        .iter()
        .filter(|(_, why)| *why != "U+2028")
        .map(|(y, _)| y.trim_start_matches("%YAML 1.2\n---\n").to_string())
        .collect::<Vec<_>>()
        .join("---\n");
    let (st, plan) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{plan}");
    let statuses: Vec<&Value> = plan["documents"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["status"])
        .collect();
    assert_eq!(
        statuses,
        [&json!("error"), &json!("new"), &json!("error")],
        "{plan}"
    );
    assert!(plan["documents"][2]["diagnostics"][0]["message"]
        .as_str()
        .unwrap()
        .contains("NUL"));
    // NUL in a JSON body is a 400 too, not a store error.
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "policy": { "name": "a", "checkpoint": "run.create",
                "rules": [{ "when": "true", "effect": "deny", "message": "a\u{0}b" }] } })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("NUL"), "{b}");
    let org = PolicyScope::Org { org: "acme".into() };
    assert!(policies.list(&org).await.unwrap().is_empty());

    // A leading byte order mark is dropped, from what is parsed and from
    // what is stored.
    let text = no_forks("audit", "saved with a BOM");
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "yaml": format!("\u{feff}{text}") })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    assert_eq!(b["yaml"], text);
}

#[tokio::test]
async fn an_exported_yaml_file_plans_as_unchanged_and_a_partial_import_can_be_rerun() {
    let (h, policies) = with_policies();
    let (s, _) = admin(&h).await;
    let plan_uri = format!("{ORG}/import/plan");
    let setting = |name: &str, source: &str| {
        format!("name: {name}\ncheckpoint: run.create\nmode: audit\nsetting:\n  libraries_blocked:\n    sources: [{source}]")
    };
    // Saved from a text area: no final line break. Saved with its own `---`.
    let bare = format!("# bare\n{}", setting("bare", "a"));
    let marked = format!("---\n# marked\n{}\n", setting("marked", "b"));
    for yaml in [&bare, &marked] {
        let (st, b) = h
            .cookie("POST", ORG, Some(json!({ "yaml": yaml })), &s)
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
    }
    // Saved as JSON.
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
    let rendered = format!("{}\n", setting("as-json", "j"));

    // What Export YAML writes: each text ending in a line break, joined by
    // `---` lines; and the same file with CRLF line ends.
    let exported = format!("{bare}\n---\n{marked}---\n{rendered}");
    for file in [exported.clone(), exported.replace('\n', "\r\n")] {
        let (st, plan) = h
            .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
            .await;
        assert_eq!(st, StatusCode::OK, "{plan}");
        let statuses: Vec<(&Value, &Value)> = plan["documents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| (&r["name"], &r["status"]))
            .collect();
        assert_eq!(
            statuses,
            [
                (&json!("bare"), &json!("unchanged")),
                (&json!("marked"), &json!("unchanged")),
                (&json!("as-json"), &json!("unchanged")),
            ],
            "{plan}"
        );
    }
    // A Policy saved as JSON: an end-of-line comment is a change, so the
    // comment is kept.
    let doc = rendered.replace("mode: audit", "mode: audit  # until Q1");
    let (_, plan) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": doc })), &s)
        .await;
    assert_eq!(plan["documents"][0]["status"], "changed", "{plan}");

    // Run once, then stopped after the first row: the rows that landed are
    // unchanged on the next plan, the rest are still new, and a row edited
    // since is a change.
    let first = format!("{}\n", setting("first", "f"));
    let second = format!("{}\n", setting("second", "g"));
    let file = format!("{first}---\n{second}");
    let (_, plan) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
        .await;
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "yaml": plan["documents"][0]["yaml"] })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let edited = format!("# reviewed\n{first}---\n{second}");
    for (file, first_status) in [(&file, "unchanged"), (&edited, "changed")] {
        let (_, plan) = h
            .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
            .await;
        assert_eq!(plan["documents"][0]["status"], first_status, "{plan}");
        assert_eq!(plan["documents"][1]["status"], "new", "{plan}");
    }
    let org = PolicyScope::Org { org: "acme".into() };
    assert_eq!(policies.list(&org).await.unwrap().len(), 4);
}

#[tokio::test]
async fn a_grant_from_yaml_needs_a_step_up_that_names_the_policy_and_its_plugins() {
    let (h, policies) = with_policies();
    let (s, mut soft) = admin(&h).await;
    let web = "/v1/orgs/acme/projects/web/policies";
    let org = PolicyScope::Org { org: "acme".into() };
    let project = PolicyScope::Project {
        org: "acme".into(),
        project: "web".into(),
    };

    // No `mode:` line is enforce, so this grants, at the org and at a
    // Project; the target names the Policy, which only the YAML holds.
    for (uri, target) in [(ORG, "acme/allow"), (web, "acme/web/allow")] {
        let (st, b) = h
            .cookie(
                "POST",
                uri,
                Some(json!({ "yaml": plugins_yaml("allow", "argocd, evil") })),
                &s,
            )
            .await;
        assert_step_up(st, &b, "window");
        assert_eq!(b["summary"]["target"], target, "{b}");
        assert!(
            b["summary"]["changes"].to_string().contains("argocd, evil"),
            "{b}"
        );
    }
    assert!(policies.list(&org).await.unwrap().is_empty());
    assert!(policies.list(&project).await.unwrap().is_empty());

    // An audit-mode CEL Policy edited by YAML into an enforced grant.
    let (st, cel) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "yaml": no_forks("audit", "x") })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{cel}");
    let cel_uri = format!("{ORG}/{}", cel["id"].as_str().unwrap());
    let (st, b) = h
        .cookie(
            "PUT",
            &cel_uri,
            Some(json!({ "yaml": plugins_yaml("no-forks", "argocd"), "expected_version": 1 })),
            &s,
        )
        .await;
    assert_step_up(st, &b, "window");
    assert_eq!(
        policies
            .versions(cel["id"].as_str().unwrap())
            .await
            .unwrap()
            .len(),
        1
    );

    h.open_window(&s, &mut soft).await;
    // Confirmed: the Project's setting is stored, with its confirmation.
    let (st, b) = h
        .cookie(
            "POST",
            web,
            Some(json!({ "yaml": plugins_yaml("allow", "argocd") })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let id = b["id"].as_str().unwrap().to_string();
    assert_eq!(policies.list(&project).await.unwrap().len(), 1);
    assert!(policies.versions(&id).await.unwrap()[0]
        .step_up_ref
        .is_some());
    let targets: Vec<Option<String>> = h
        .events("op.authorised")
        .await
        .into_iter()
        .map(|e| e.target)
        .collect();
    assert!(
        targets.contains(&Some("acme/web/allow".into())),
        "{targets:?}"
    );
    let completed: Vec<Option<String>> = h
        .events("op.completed")
        .await
        .into_iter()
        .map(|e| e.target)
        .collect();
    assert!(
        completed.contains(&Some("acme/web/allow".into())),
        "{completed:?}"
    );

    // Adding a plugin to the enforced list: what is confirmed names the
    // list it leaves, not only that an enforced Policy changed.
    let (st, b) = h
        .cookie(
            "PUT",
            &format!("{web}/{id}"),
            Some(json!({ "yaml": plugins_yaml("allow", "argocd, evil"), "expected_version": 1 })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{b}");
    let update = h
        .events("op.authorised")
        .await
        .into_iter()
        .find(|e| e.target.as_deref() == Some(&format!("acme/web/{id}/allow")))
        .expect("the update's op.authorised");
    let changes = update.detail["summary"]["changes"].to_string();
    assert!(
        changes.contains("edits the enforced policy `allow`"),
        "{changes}"
    );
    assert!(
        changes.contains("lets the gates of these plugins run: argocd, evil"),
        "{changes}"
    );
}

/// A server from before the YAML columns updates a Policy and leaves its
/// YAML: the API shows none, and the import plan does not compare against
/// it.
#[tokio::test]
async fn a_yaml_source_left_stale_by_an_older_server_is_not_shown_through_the_api() {
    let Some((tdb, pg)) = fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let store = pg.clone();
    let h = harness_on(Backend::Pg(pg.clone()), move |st| st.with_policies(store));
    let (s, _) = admin(&h).await;
    let v1 = "# why: x is retired\nname: libs\ncheckpoint: run.create\nmode: audit\nsetting:\n  libraries_blocked:\n    sources: [x]\n";
    let (st, b) = h.cookie("POST", ORG, Some(json!({ "yaml": v1 })), &s).await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    assert_eq!(b["yaml"], v1);
    let id = b["id"].as_str().unwrap().to_string();

    // What an older server's update writes: body and hash, not the YAML.
    let rendered =
        "name: libs\ncheckpoint: run.create\nmode: audit\nsetting:\n  libraries_blocked:\n    sources: [y]\n";
    let v2 = scarab_policy::policy::Policy::from_json(json!({
        "name": "libs", "checkpoint": "run.create", "mode": "audit",
        "setting": { "libraries_blocked": { "sources": ["y"] } }
    }))
    .unwrap();
    sqlx::query("UPDATE policies SET body = $2, content_hash = $3, version = 2 WHERE id = $1")
        .bind(&id)
        .bind(serde_json::to_value(&v2).unwrap())
        .bind(v2.content_hash())
        .execute(&tdb.pool)
        .await
        .unwrap();

    let (_, got) = h.cookie("GET", &format!("{ORG}/{id}"), None, &s).await;
    assert_eq!(got["version"], 2, "{got}");
    assert!(got.get("yaml").is_none(), "{got}");
    // With no stored text, the Policy's rendering is unchanged: the stale
    // text is not what it is compared with.
    let (_, plan) = h
        .cookie(
            "POST",
            &format!("{ORG}/import/plan"),
            Some(json!({ "yaml": rendered })),
            &s,
        )
        .await;
    assert_eq!(plan["documents"][0]["status"], "unchanged", "{plan}");
    // Saving the rendering as YAML stores it.
    let (st, b) = h
        .cookie(
            "PUT",
            &format!("{ORG}/{id}"),
            Some(json!({ "yaml": rendered, "expected_version": 2 })),
            &s,
        )
        .await;
    assert_eq!((st, &b["yaml"]), (StatusCode::OK, &json!(rendered)), "{b}");
    tdb.cleanup().await;
}

/// The import plan describes the live Policy a document has the name of, so
/// the editor decides from it, not from the document: its kind, and a
/// list's entries.
#[tokio::test]
async fn an_import_plan_names_the_live_policys_kind_and_list_entries() {
    let (h, _) = with_policies();
    let (s, mut soft) = admin(&h).await;
    h.open_window(&s, &mut soft).await;
    let plan_uri = format!("{ORG}/import/plan");
    for yaml in [no_forks("enforce", "x"), plugins_yaml("allow", "argocd")] {
        let (st, b) = h
            .cookie("POST", ORG, Some(json!({ "yaml": yaml })), &s)
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
    }
    // `no-forks` as a list, `allow` as CEL rules: each row names the live
    // kind, whatever the document is.
    let file = format!(
        "{}---\n{}",
        plugins_yaml("no-forks", "argocd"),
        no_forks("enforce", "y").replace("no-forks", "allow")
    );
    let (st, plan) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
        .await;
    assert_eq!(st, StatusCode::OK, "{plan}");
    let rows = plan["documents"].as_array().unwrap();
    assert_eq!(rows[0]["existing"]["kind"], "rules", "{plan}");
    assert!(rows[0]["existing"].get("entries").is_none(), "{plan}");
    assert!(rows[0]["policy"]["setting"].is_object(), "{plan}");
    assert_eq!(rows[1]["existing"]["kind"], "plugins_allowed", "{plan}");
    assert_eq!(rows[1]["existing"]["entries"], json!(["argocd"]), "{plan}");
    assert!(rows[1]["policy"]["rules"].is_array(), "{plan}");
}

/// A byte order mark where a later document of a file starts is dropped by
/// the split, as a save drops it, so a saved row plans as unchanged after.
/// A carriage return without a line feed refuses the file.
#[tokio::test]
async fn a_byte_order_mark_on_a_later_document_plans_unchanged_once_saved() {
    let (h, _) = with_policies();
    let (s, _) = admin(&h).await;
    let plan_uri = format!("{ORG}/import/plan");
    let doc = |name: &str| {
        format!("name: {name}\ncheckpoint: run.create\nmode: audit\nsetting:\n  libraries_blocked:\n    sources: [x]\n")
    };
    let file = format!("{}---\n\u{feff}{}", doc("a"), doc("b"));
    let (_, plan) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
        .await;
    assert_eq!(plan["documents"][1]["yaml"], doc("b"), "{plan}");
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "yaml": plan["documents"][1]["yaml"] })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{b}");
    let (_, again) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": file })), &s)
        .await;
    assert_eq!(again["documents"][1]["status"], "unchanged", "{again}");

    // `# note<CR>name: c` is a comment to an editor and a key to YAML.
    let hidden = format!("{}---\n# note\rname: c\n", doc("a"));
    let (st, b) = h
        .cookie("POST", &plan_uri, Some(json!({ "yaml": hidden })), &s)
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
    assert!(b.to_string().contains("carriage return"), "{b}");
    let (st, b) = h
        .cookie(
            "POST",
            ORG,
            Some(json!({ "yaml": doc("c").replace('\n', "\r") })),
            &s,
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
}

/// A NUL in `reason` is a 400 on every write, at the org and at a Project,
/// before the store (Postgres cannot hold it in `text`). An update and a
/// delete name the Policy in their step-up target.
#[tokio::test]
async fn a_nul_in_reason_is_refused_and_update_and_delete_targets_name_the_policy() {
    let (h, policies) = with_policies();
    let (s, _) = admin(&h).await;
    let web = "/v1/orgs/acme/projects/web/policies";
    let setting = |mode: &str| {
        json!({ "name": "blocked", "checkpoint": "run.create", "mode": mode,
            "setting": { "libraries_blocked": { "sources": ["x"] } } })
    };
    for uri in [ORG, web] {
        let (st, b) = h
            .cookie(
                "POST",
                uri,
                Some(json!({ "policy": setting("audit"), "reason": "a\u{0}b" })),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        assert!(b.to_string().contains("NUL"), "{b}");
        let (st, b) = h
            .cookie(
                "POST",
                uri,
                Some(json!({ "policy": setting("enforce") })),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::CREATED, "{b}");
        let id = b["id"].as_str().unwrap().to_string();
        let one = format!("{uri}/{id}");
        let (st, b) = h
            .cookie(
                "PUT",
                &one,
                Some(json!({ "policy": setting("audit"), "expected_version": 1, "reason": "a\u{0}b" })),
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        assert!(b.to_string().contains("NUL"), "{b}");
        let (st, b) = h
            .cookie(
                "DELETE",
                &format!("{one}?expected_version=1&reason=a%00b"),
                None,
                &s,
            )
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{b}");
        assert!(b.to_string().contains("NUL"), "{b}");
        assert_eq!(policies.versions(&id).await.unwrap().len(), 1);

        // Enforced: the update and the delete ask for a step-up naming
        // the Policy after its id.
        let base = if uri == ORG {
            format!("acme/{id}/blocked")
        } else {
            format!("acme/web/{id}/blocked")
        };
        let (st, b) = h
            .cookie(
                "PUT",
                &one,
                Some(json!({ "policy": setting("audit"), "expected_version": 1 })),
                &s,
            )
            .await;
        assert_step_up(st, &b, "window");
        assert_eq!(b["summary"]["target"], base, "{b}");
        let (st, b) = h
            .cookie("DELETE", &format!("{one}?expected_version=1"), None, &s)
            .await;
        assert_step_up(st, &b, "window");
        assert_eq!(b["summary"]["target"], base, "{b}");
    }
}
