//! `IdentityStore` contracts: each runs against the in-memory store the
//! server tests use and the Postgres adapter, as `db/` does for the `Db`
//! port.
mod org_visits;
mod search;
mod unlink;
