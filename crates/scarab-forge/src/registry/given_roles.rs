//! The roles an Org's forge account gave, and whether anything still checks
//! who is in that account.
//!
//! A forge import seeds roles from the forge. They are right only while
//! somebody asks the forge who left, and that takes a connection of the Org.
//! So they end with its last one, in the same transaction
//! ([`ForgeConnectionStore::delete_connection`](super::ForgeConnectionStore::delete_connection),
//! [`assign_connection_org`](super::ForgeConnectionStore::assign_connection_org)).
//! A connection that is there and does not work ends nothing: it may be back
//! in an hour. The store keeps since when it has given no answer instead.

/// Who removes a connection or gives it to another Org, and when: what the
/// security log says of each role that ends with it.
#[derive(Debug, Clone, Copy)]
pub struct ConnectionChange<'a> {
    /// The Principal, or `server:…` for a change nobody asked for.
    pub by: &'a str,
    /// Unix ms.
    pub at: i64,
}

/// One person with roles the forge gave in an Org.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GivenRoles {
    pub person: String,
    /// The login provider they were imported through. `None` in a row from
    /// before it was kept.
    pub provider: Option<String>,
    /// They administer the Org through such a role and nobody was made an
    /// admin by hand, so this one outlasts the Org's last connection.
    pub stays: bool,
}

/// What the forge gave in one Org.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OrgGivenRoles {
    /// Each person once for each provider, and once more for a role that
    /// stays.
    pub given: Vec<GivenRoles>,
    /// Unix ms: since when nothing could tell who is in the Org's forge
    /// account. `None` while something can, and when it is not known.
    pub unchecked_since: Option<i64>,
}
