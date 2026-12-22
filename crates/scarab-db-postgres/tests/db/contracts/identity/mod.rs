//! `IdentityStore` and `RbacStore` contracts: each runs against the in-memory store the
//! server tests use and the Postgres adapter, as `db/` does for the `Db`
//! port.
mod change_role;
mod forge_groups;
mod member_groups;
mod org_visits;
mod search;
mod unlink;
