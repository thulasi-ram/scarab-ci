//! `config export --chart`: an org's Environments and Policies as the entry
//! of the chart's `scarab.orgSettings` (ADR-0101 §8).
//!
//! Lists keep the server's order, which the chart's comparison sees, and no
//! part is left out: a take-over is refused over a part its entry does not
//! mention.

use scarab_org_settings::OrgSettings;
use serde_json::{json, Value};

use super::shape::Node;

/// What the server answers about an org.
#[derive(Debug, Default)]
pub struct Items {
    /// Each Environment, with its Projects' overlays and grants.
    pub environments: Vec<(Value, Vec<Value>)>,
    /// The org's own live Policies.
    pub policies: Vec<Value>,
    /// The live Policies of every Project.
    pub project_policies: Vec<Value>,
}

impl Items {
    pub fn is_empty(&self) -> bool {
        self.environments.is_empty() && self.policies.is_empty() && self.project_policies.is_empty()
    }

    /// The org's entry as Helm values, read back as the server reads it.
    pub fn values(&self, org: &str) -> Result<String, String> {
        let entry = Node::Map(vec![
            ("org".into(), Node::text(org)),
            (
                "environments".into(),
                Node::List(
                    self.environments
                        .iter()
                        .map(|(env, projects)| environment(env, projects))
                        .collect(),
                ),
            ),
            (
                "policies".into(),
                Node::List(self.policies.iter().map(policy).collect()),
            ),
            ("project_policies".into(), self.by_project()),
        ]);
        let under = |key: &str| Node::Map(vec![(key.into(), Node::List(vec![entry.clone()]))]);
        OrgSettings::parse(&under("org_settings").to_yaml()?).map_err(|e| e.to_string())?;
        Node::Map(vec![("scarab".into(), under("orgSettings"))]).to_yaml()
    }

    fn by_project(&self) -> Node {
        let mut projects: Vec<(&str, Vec<Node>)> = Vec::new();
        for p in &self.project_policies {
            // A project whose repository is gone can be stored in two
            // spellings; it is one project.
            let name = said(&p["project"]);
            match projects
                .iter_mut()
                .find(|(n, _)| n.eq_ignore_ascii_case(name))
            {
                Some((_, policies)) => policies.push(policy(p)),
                None => projects.push((name, vec![policy(p)])),
            }
        }
        Node::List(
            projects
                .into_iter()
                .map(|(project, policies)| {
                    Node::Map(vec![
                        ("project".into(), Node::text(project)),
                        ("policies".into(), Node::List(policies)),
                    ])
                })
                .collect(),
        )
    }

    /// The approvers that are a group the org no longer has: the values name
    /// one by its id, and nobody can approve through it, as before.
    pub fn lost_groups(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (env, _) in &self.environments {
            for a in each(&env["approver_details"]) {
                if a["kind"] != "person" && a["name"] == a["id"] {
                    out.push(format!("{} ({})", said(&env["name"]), said(&a["name"])));
                }
            }
        }
        out
    }
}

fn said(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn each(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn take_over() -> (String, Node) {
    ("take_over".into(), Node::Json(json!(true)))
}

/// `v` as it is, and nothing for a field that is not set.
fn field(name: &str, v: &Value) -> Option<(String, Node)> {
    (!v.is_null()).then(|| (name.to_string(), Node::Json(v.clone())))
}

fn environment(env: &Value, projects: &[Value]) -> Node {
    let mut out = vec![
        ("name".into(), Node::Json(env["name"].clone())),
        take_over(),
    ];
    out.extend(field("display_name", &env["display_name"]));
    out.extend(field("description", &env["description"]));
    let eligibility = match &env["eligibility"] {
        e if e["all_projects"] == true => json!({ "all_projects": true }),
        e => json!({ "projects": e["projects"] }),
    };
    out.push(("eligibility".into(), Node::Json(eligibility)));
    let approvers = each(&env["approver_details"])
        .map(|a| json!({ "kind": a["kind"], "name": a["name"] }))
        .collect();
    out.push(("approvers".into(), Node::Json(approvers)));
    let mut protection = env["protection"].clone();
    if let Some(rules) = protection.as_object_mut() {
        // Ids; the names are above.
        rules.remove("approvers");
    }
    out.push(("protection".into(), Node::Json(protection)));
    let privileges = projects
        .iter()
        .filter(|p| !p["privilege_grant"].is_null())
        .map(|p| {
            let mut grant = p["privilege_grant"].clone();
            grant["project"] = p["project"].clone();
            grant
        })
        .collect();
    out.push(("privileges".into(), Node::Json(privileges)));
    Node::Map(out)
}

fn policy(p: &Value) -> Node {
    let mut out = vec![("name".into(), Node::Json(p["name"].clone())), take_over()];
    let rest = p["policy"].as_object().into_iter().flatten();
    out.extend(
        rest.filter(|(k, _)| *k != "name")
            .filter_map(|(k, v)| field(k, v)),
    );
    Node::Map(out)
}
