//! The probes: what a scenario puts in or reads beside its fault, for the
//! checks that need more than the journal and the bucket. Each records what
//! it saw; the checker judges it.

pub mod cache;
pub mod depot_authz;
pub mod logs;
pub mod pod_proxy;
