//! The operations on the roles people hold on all orgs (ADR-0111 §2).

use super::{op, A, ADMIN};
use crate::step_up::ops::{Class, Op, OrgOf, Recorded};

// An install-wide owner only, and the role belongs to no one Org: the handler
// checks the caller first, so an Org's admin is refused and not asked for a
// passkey.
pub static ALL_ORGS_ROLE_GRANT: Op = op(
    "all_orgs_role.grant",
    "Give a role on all orgs",
    Class::Conditional {
        mode: A,
        rule: "always, once the caller and the person are checked",
    },
    Recorded::ByGuard,
    "§3 role changes: one in every org at once",
    ADMIN,
    OrgOf::None,
    &[],
    &["path:id"],
)
.not_by_token();

pub static ALL_ORGS_ROLE_REVOKE: Op = op(
    "all_orgs_role.revoke",
    "Take a role on all orgs",
    Class::Exempt("takes access away; the roles given in an org stay"),
    Recorded::ByGuard,
    "§3 not on the list: an owner is no holder, so nobody is locked out",
    ADMIN,
    OrgOf::None,
    &[],
    &["path:id"],
)
.not_by_token();
