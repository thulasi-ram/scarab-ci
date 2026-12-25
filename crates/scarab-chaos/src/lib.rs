//! The fault tier's harness (ADR-0077 §2, §3): a seeded nemesis (ranks 1
//! to 4), replayable scenario files and the invariant checker. `just test chaos`
//! drives the binary against the kind release in its chaos mode
//! (deploy/kind/chaos.sh).

pub mod check;
pub mod env;
pub mod fault;
pub mod finding;
pub mod nemesis;
pub mod node;
pub mod partition;
pub mod pod_proxy;
pub mod pods;
pub mod probes;
pub mod rows;
pub mod scenario;
pub mod servers;
mod settle;
pub mod time;
pub mod toxi;
