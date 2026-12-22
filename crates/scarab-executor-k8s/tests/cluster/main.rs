//! Real-cluster round-trip for `K8sExecutor` (ADR-0004 acceptance).
//!
//! This test is `#[ignore]`d, so `cargo test` NEVER runs it and it never
//! touches an ambient kubeconfig by accident. Asking for the ignored set
//! (`--run-ignored`, `-- --ignored`) is the opt-in, and the case then needs
//! `SCARAB_TEST_KUBE` as well: without it, it panics ([`enter_tier`]) rather
//! than passing having done nothing (git-bug dcc4ca9).
//!
//! # How to run it — one recipe, both audiences
//!
//! Every case here needs more than a cluster: a workspace service (ADR-0061), the
//! fetcher/clone/sidecar images present in the node, a registry, a host address a
//! Pod can reach. There are exactly two places that stand all of that up, and
//! they set the SAME `SCARAB_TEST_*` set:
//!
//! - CI: the `kind` workflow (`.github/workflows/e2e.yml`);
//! - local: `just test e2e`, which brings up the kind release and drives this
//!   suite against it.
//!
//! Do not hand-roll the env. Once `SCARAB_TEST_KUBE` is set, a missing var is a
//! **panic** ([`tier_var`], [`workspace_fixture`]) and not a skip — because for
//! seven cases it silently was a skip, and `kind/cluster-tests` (since replaced by `e2e/e2e`) was
//! `required-if-run`, so the merge gate read that silence as proof.
//!
//! It proves the acceptance: a busybox `echo` runs to completion with its exit
//! code recorded, and a second `launch` of the same fence re-attaches to the
//! existing Pod rather than creating a new one.

//!
//! The cases are grouped by what they cover: [`pods`] (a step Pod's life),
//! [`workspace`], [`clone`], [`build_library`], [`results`],
//! [`node_metadata`] and [`services`]
//! (shared services); [`support`] holds the harness they share.

mod build_library;
mod clone;
mod node_metadata;
mod pods;
mod results;
mod services;
mod support;
mod workspace;
