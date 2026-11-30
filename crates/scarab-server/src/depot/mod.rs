//! The Data Depot role (ADR-0061, ADR-0063): its service and its expiry sweep.

pub mod depot_expiry;
/// `--role workspace`: the ADR-0061 workspace service. Its own router, its own
/// `/readyz`, and NO durable core — see the module docs.
pub mod workspaced;
