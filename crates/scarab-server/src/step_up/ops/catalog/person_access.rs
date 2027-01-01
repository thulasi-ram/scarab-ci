//! The operations that end a person's access to the whole install, give it
//! back, and read who has access (ADR-0111 §3, §5).

use super::{op, A, ADMIN};
use crate::step_up::ops::{Class, Op, OrgOf, Recorded};

// An install-wide owner only, and a person belongs to no one Org: the handler
// checks the caller first, so an Org's admin is refused and not asked for a
// passkey.
pub static PERSON_REMOVE: Op = op(
    "person.remove",
    "Remove a person's access",
    Class::Conditional {
        mode: A,
        rule: "always, once the caller and the person are checked",
    },
    Recorded::InTransaction,
    "§3 passkey reset and role changes: both at once, in every org",
    ADMIN,
    OrgOf::None,
    &[],
    &["path:id"],
)
.not_by_token();

pub static PERSON_RESTORE: Op = op(
    "person.restore",
    "Restore a person's access",
    Class::Conditional {
        mode: A,
        rule: "always, once the caller and the person are checked",
    },
    Recorded::InTransaction,
    "§3 role changes: lets somebody sign in again",
    ADMIN,
    OrgOf::None,
    &[],
    &["path:id"],
)
.not_by_token();
