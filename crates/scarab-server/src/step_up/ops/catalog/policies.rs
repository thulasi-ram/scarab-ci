//! The operations of an Org's and a Project's Policies (ADR-0075 §10).

use super::{op, ADMIN, ANYONE, W};
use crate::step_up::ops::{Class, Op, OrgOf, ProjectOf, Recorded};

// Op ids say `policy.*`, never a checkpoint name: `run.create` is already the
// id of POST /v1/runs.

// A Policy may be sent as YAML of up to 64 KiB, which grows when the request
// body escapes it as a JSON string.
const POLICY_BODY: usize = 256 * 1024;

pub static POLICY_CREATE: Op = op(
    "policy.create",
    "Add an org Policy",
    Class::Conditional {
        mode: W,
        rule: "an enforced Policy that grants (a plugins_allowed setting); none for any \
               other, since adding a Policy tightens",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/policy/name"],
)
.max_request_body(POLICY_BODY);

pub static POLICY_UPDATE: Op = op(
    "policy.update",
    "Change an org Policy",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: any change to an enforced Policy, its YAML alone included; \
               none to an audit-mode one unless the change makes it grant",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
)
.max_request_body(POLICY_BODY);

pub static POLICY_DELETE: Op = op(
    "policy.delete",
    "Delete an org Policy",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: deleting an enforced Policy; not an audit-mode one",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static PROJECT_POLICY_CREATE: Op = op(
    "project_policy.create",
    "Add a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "an enforced plugins_allowed setting, as at the org; none for any other, \
               since adding a Policy tightens",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "body:/policy/name"],
)
.in_project(ProjectOf::Path("project"))
.max_request_body(POLICY_BODY);

pub static PROJECT_POLICY_UPDATE: Op = op(
    "project_policy.update",
    "Change a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: any change to an enforced Policy, its YAML alone included; \
               none to an audit-mode one unless the change makes it grant",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "path:id"],
)
.in_project(ProjectOf::Path("project"))
.max_request_body(POLICY_BODY);

pub static PROJECT_POLICY_DELETE: Op = op(
    "project_policy.delete",
    "Delete a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: deleting an enforced Policy; not an audit-mode one",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "path:id"],
)
.in_project(ProjectOf::Path("project"));

pub static POLICY_TEST: Op = op(
    "policy.test",
    "Test Policies",
    Class::NotGoverned("evaluates without enforcing or recording"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §9",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static POLICY_CHECK: Op = op(
    "policy.check",
    "Check a draft org Policy",
    Class::NotGoverned("compiles a draft; saves nothing"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static POLICY_IMPORT_PLAN: Op = op(
    "policy.import_plan",
    "Plan an import of org Policies",
    Class::NotGoverned("reads a file and saves nothing"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static POLICY_REPLAY: Op = op(
    "policy.replay",
    "Replay a draft Policy over recorded decisions",
    Class::NotGoverned("evaluates without enforcing or recording"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §9",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);
