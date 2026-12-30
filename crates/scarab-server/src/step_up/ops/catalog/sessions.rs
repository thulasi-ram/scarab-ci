//! The operations that end login sessions from outside them. A logout is
//! `auth.logout`.

use super::{op, ADMIN, ANYONE, W};
use crate::step_up::ops::{Class, Op, OrgOf, Recorded};

// A global administrator only, and a session belongs to no Org: the handler
// checks that first, so an Org's admin is refused and not asked for a passkey.
// The path can hold a handle, so the handler puts the person's id in the note.
pub static SESSIONS_END: Op = op(
    "session.end",
    "End every session of a person",
    Class::Conditional {
        mode: W,
        rule: "always, once the caller is checked",
    },
    Recorded::InSignInLog,
    "§3 not on the list: signs somebody else out everywhere",
    ADMIN,
    OrgOf::None,
    &[],
    &["path:id"],
)
.not_by_token();

pub static SESSIONS_END_OWN: Op = op(
    "session.end_own",
    "End your other sessions",
    Class::Exempt("ends sessions of the caller alone, and grants nothing"),
    Recorded::InSignInLog,
    "§3 not on the list",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
)
// A token has no session to keep, so its owner would be signed out everywhere.
.not_by_token();
