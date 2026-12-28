//! The operations of Settings › Repairs: checking what a Project's binding
//! should be, and changing it.

use super::{op, A, ADMIN};
use crate::step_up::ops::describe::describe_moves_repair;
use crate::step_up::ops::{Class, Op, OrgOf, Recorded};

// A Repair (git-bug 38f1443): a repository created again on the forge
// takes over a Project, with its secrets, grants and role bindings, or a
// Project moves to another connection (git-bug ea2fa30). Always asks:
// rare, and it changes which repository or credential a Project is. The body's
// `expect` (the facts the admin saw) is in the digest the passkey confirms,
// and its ids are in the record's target.
pub static DIAGNOSIS_REPAIR: Op = op(
    "diagnosis.repair",
    "Repair a Diagnosis (a new repository takes over a Project, or a Project moves to another connection)",
    Class::CrownJewel(A),
    Recorded::InTransaction,
    "§3 ForgeConnection edits (which repository a Project is)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &[
        "path:org",
        "path:id",
        "body:/expect/kind",
        "body:/expect/owner",
        "body:/expect/name",
        "body:/expect/recorded_id",
        "body:/expect/new_id",
        "body:/expect/from_connection_id",
        "body:/expect/to_connection_id",
        "body:/expect/forge_repo_id",
        "body:/expect/account_id",
    ],
);

// A move's check (git-bug ea2fa30): reads the forge through the new
// connection and records what it found as an open Diagnosis. The binding
// moves only when that Diagnosis is repaired, under `diagnosis.repair`.
pub static DIAGNOSIS_MOVE_CHECK: Op = op(
    "diagnosis.move.check",
    "Check a Project's move to another connection",
    Class::NotGoverned("reads the forge and records a Diagnosis for review; moves nothing"),
    Recorded::ByHandler,
    "§3 ForgeConnection edits: the move itself is diagnosis.repair",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &[
        "path:org",
        "body:/owner",
        "body:/name",
        "body:/to_connection_id",
    ],
);

// The Repair of several moves with one passkey (git-bug cab52ae). The body
// names both connections and every Project with its repository id and
// Diagnosis, and is in the digest the passkey confirms, so no other Project
// moves by it; its summary lists each one.
pub static DIAGNOSIS_MOVES_REPAIR: Op = op(
    "diagnosis.moves.repair",
    "Move Projects to another connection",
    Class::CrownJewel(A),
    Recorded::InTransaction,
    "§3 ForgeConnection edits (which connection a Project is bound through)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
)
.describe_with(describe_moves_repair);

// The check of every move from one connection to another: as
// `diagnosis.move.check`, for each Project.
pub static DIAGNOSIS_MOVES_CHECK: Op = op(
    "diagnosis.moves.check",
    "Check the moves of a connection's Projects to another connection",
    Class::NotGoverned("reads the forge and records Diagnoses for review; moves nothing"),
    Recorded::ByHandler,
    "§3 ForgeConnection edits: the moves themselves are diagnosis.moves.repair",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &[
        "path:org",
        "body:/from_connection_id",
        "body:/to_connection_id",
    ],
);
