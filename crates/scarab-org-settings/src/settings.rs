//! An Environment's settings as one JSON document, in the shape the chart's
//! values have: what is compared, recorded and shown in the security log.
//! Approvers are not in it: they are compared as ids.

use scarab_forge::project_name_key;
use scarab_project::{
    EnvironmentProjectEligibility, EnvironmentProjectPrivilegeGrant, OrgEnvironment,
};
use serde_json::{json, Value};

/// The parts of an Environment's settings, as JSON pointers. An entry may
/// leave each out, except `allowed_refs`.
pub(crate) const ENVIRONMENT_PARTS: &[&str] = &[
    "/display_name",
    "/description",
    "/eligibility",
    "/protection/allowed_refs",
    "/protection/wait_timer_s",
    "/protection/require_reason",
    "/protection/approval_gate/missing_gate_mode",
    "/protection/approval_gate/added_gate_expiry_s",
    "/protection/approval_gate/required_approvals",
    "/protection/approval_gate/max_approval_age_s",
    "/protection/approval_gate/replace_waiting_runs",
    "/protection/approval_gate/self_approval",
    "/protection/approval_gate/unknown_starter",
    "/privileges",
];

/// The parts of a Policy.
pub(crate) const POLICY_PARTS: &[&str] = &[
    "/checkpoint",
    "/mode",
    "/match/projects",
    "/match/except_projects",
    "/match/environments",
    "/match/trigger_kinds",
    "/rules",
    "/setting",
];

/// `env`'s settings and its Projects' privilege grants, in one order however
/// they are stored.
pub fn environment_settings(
    env: &OrgEnvironment,
    grants: &[EnvironmentProjectPrivilegeGrant],
) -> Value {
    let eligibility = match &env.eligibility {
        EnvironmentProjectEligibility::AllProjects => json!({"all_projects": true}),
        EnvironmentProjectEligibility::Projects(patterns) => {
            let mut patterns = patterns.clone();
            patterns.sort();
            json!({"projects": patterns})
        }
    };
    let mut privileges: Vec<(String, Value)> = grants
        .iter()
        .map(|g| {
            let project = project_name_key(&g.project);
            let grant = json!({
                "project": project,
                "permit_k8s_overlay": g.permit_k8s_overlay,
                "privileged_images": g.privileged_images,
            });
            (project, grant)
        })
        .collect();
    privileges.sort_by(|a, b| a.0.cmp(&b.0));
    let privileges: Vec<Value> = privileges.into_iter().map(|(_, g)| g).collect();
    let rules = &env.protection;
    let gate = &rules.approval_gate;
    json!({
        "display_name": env.display_name,
        "description": env.description,
        "eligibility": eligibility,
        "protection": {
            "allowed_refs": rules.allowed_refs,
            "wait_timer_s": rules.wait_timer_s,
            "require_reason": rules.require_reason,
            "approval_gate": {
                "missing_gate_mode": gate.missing_gate.as_str(),
                "added_gate_expiry_s": gate.added_gate_expiry_s,
                "required_approvals": gate.required_approvals,
                "max_approval_age_s": gate.max_approval_age_s,
                "replace_waiting_runs": gate.replace_waiting_runs.as_str(),
                "self_approval": gate.self_approval.as_str(),
                "unknown_starter": gate.unknown_starter.as_str(),
            },
        },
        "privileges": privileges,
    })
}

/// A part's name as a message says it: `protection.wait_timer_s`.
pub(crate) fn shown(part: &str) -> String {
    part.trim_start_matches('/').replace('/', ".")
}

/// The parts in which `now` is not what `written` says. A part `written`
/// does not have is skipped: an older version wrote the record, before the
/// part existed.
pub(crate) fn differing(written: &Value, now: &Value, parts: &[&str]) -> Vec<String> {
    parts
        .iter()
        .filter(|p| {
            written
                .pointer(p)
                .is_some_and(|v| Some(v) != now.pointer(p))
        })
        .map(|p| shown(p))
        .collect()
}
