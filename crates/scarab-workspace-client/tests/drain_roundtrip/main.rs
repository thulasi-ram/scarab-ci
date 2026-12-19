//! Acceptance tests for the stage-1 **in-Pod drain** helpers, at their own
//! grain: the real `workspaced` router over a real two-tier store, driven by
//! the real `WorkspaceClient` — the same discipline as `service_roundtrip.rs`,
//! plus one counting middleware where a test's whole claim is "no HTTP".
//!
//! The Depot routes these drive — `POST /v1/drains` /
//! `GET /v1/drains/{fence_key}` and the fence write ledger their validation
//! reads — exist in `scarab_server::workspaced`; every test here runs against
//! the real router as it stands.

#[path = "../common/mod.rs"]
mod common;
mod harness;

mod cache;
mod cache_replicas;
mod inherited;
mod packs;
mod records;
