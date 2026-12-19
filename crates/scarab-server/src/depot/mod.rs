//! The Data Depot role (ADR-0061, ADR-0063): its service and its expiry sweep.

pub mod depot_expiry;
/// This process's Depot clients: Browse, and a Run's file inputs (ADR 0096).
pub mod run_files;
/// `--role workspace`: the ADR-0061 workspace service. Its own router, its own
/// `/readyz`, and NO durable core — see the module docs.
pub mod workspaced;
