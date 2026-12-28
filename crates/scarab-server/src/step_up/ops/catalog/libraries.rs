//! The operations of an Org's pipeline libraries: what is installed, and what
//! each is trusted with.

use super::{op, A, ADMIN, W};
use crate::step_up::ops::describe::{
    describe_library_install, describe_library_trust, describe_library_unyank,
};
use crate::step_up::ops::{Class, Op, OrgOf, Recorded};

pub static LIBRARY_FETCH: Op = op(
    "library.fetch",
    "Fetch a library version to review",
    Class::NotGoverned("stores a version for review; installs nothing"),
    Recorded::ByGuard,
    "ADR-0076 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
);

pub static LIBRARY_INSTALL: Op = op(
    "library.install",
    "Install or upgrade a library",
    // Every install, upgrade and move to another commit asks for a passkey
    // confirmation of its own; a window opened for another operation does
    // not count (git-bug bb78b79). Conditional only so the handler asks
    // after it has checked the request (git-bug 9c54b46: a wrong
    // `carry_grants` is a 400 that costs no confirmation).
    Class::Conditional {
        mode: A,
        rule: "always, once the request is checked",
    },
    Recorded::ByGuard,
    "ADR-0076 §4: installing and upgrading loosen",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/name", "body:/content_hash"],
)
.describe_with(describe_library_install);

pub static LIBRARY_REMOVE: Op = op(
    "library.remove",
    "Remove a library",
    Class::Exempt("removing a library tightens"),
    Recorded::InTransaction,
    "ADR-0076 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static LIBRARY_YANK: Op = op(
    "library.yank",
    "Yank a library version",
    Class::Exempt("yanking tightens"),
    Recorded::InTransaction,
    "ADR-0076 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/content_hash"],
);

pub static LIBRARY_UNYANK: Op = op(
    "library.unyank",
    "Lift a library yank",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0076 §6: un-yanking loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:hash"],
)
.describe_with(describe_library_unyank);

pub static LIBRARY_TRUST: Op = op(
    "library.trust",
    "Trust a library source",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0076 §9: trusting a source loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
)
.describe_with(describe_library_trust);

pub static LIBRARY_UNTRUST: Op = op(
    "library.untrust",
    "Stop trusting a library source",
    Class::Exempt("removing trust tightens"),
    Recorded::InTransaction,
    "ADR-0076 §9",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static LIBRARY_IDENTITY_CHOOSE: Op = op(
    "library.identity.choose",
    "Choose the cloud identity a library gets",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0099 §4: giving a library an identity loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source", "body:/request"],
);

pub static LIBRARY_IDENTITY_CLEAR: Op = op(
    "library.identity.clear",
    "Take back the cloud identity a library gets",
    Class::Exempt("taking an identity back tightens"),
    Recorded::ByGuard,
    "ADR-0099 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "query:source", "query:request"],
);
