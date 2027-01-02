//! # scarab-testkit — fakes for classical + deterministic-simulation testing
//!
//! Pure crate (depends only on the pure `scarab-engine` domain + `async-trait`).
//! These fakes are the **DST substrate**: an engine wired to `FakeClock` +
//! `InMemoryDb` + `FakeExecutor` runs entirely in virtual time with no real
//! I/O, so a test can replay a fixed schedule and assert exact behaviour, or
//! inject faults ("this handle dies") to explore recovery paths.
//!
//! `FakeClock` is functional (virtual time must actually advance). The `Db`
//! and `Executor` fakes carry the scaffolding a test configures, while the
//! port method bodies remain stubs for this skeleton.
//!
//! The feature `postgres` adds the module `postgres`: real databases for the tests that
//! want one, and with it `sqlx` and the Postgres adapter.

mod governance;
pub use governance::{
    environment_id_for, InMemoryEnvironmentGovernance, InMemoryForkRunApproval,
    InMemoryLeakCheckLimits, InMemoryPolicies,
};

/// In-memory `MemberGroupStore` and `ForgeGroupStore` (ADR-0098).
mod groups;
pub use groups::{InMemoryForgeGroups, InMemoryMemberGroups};

// The in-memory `LibraryStore` (ADR-0076).
mod libraries;
pub use libraries::InMemoryLibraries;

/// In-memory step-up stores (ADR-0073) and a real-AEAD test `Sealer`, with
/// the Postgres adapter's single-use, expiry and compare-and-swap semantics.
mod schedules;
pub use schedules::InMemorySchedules;
mod step_up;
pub use step_up::{InMemoryChallenges, InMemoryPasskeys, InMemorySecurityEvents, InMemoryStepUp};

mod clock;
mod db;
mod executor;
mod forge;
mod identity;
mod object_store;
mod pg_cut;
#[cfg(feature = "postgres")]
pub mod postgres;
mod rbac;
mod secrets;

pub use clock::FakeClock;
pub use db::{seed_log_row, DbHook, InMemoryDb};
pub use executor::{FakeExecutor, LaunchHook};
pub use forge::{
    fake_commit_sha, serve_org, FakeForge, ForgeGate, HeldStatus, RegisteredHook, TeamAnswer,
};
pub use identity::{
    FakeAuthenticator, InMemoryApiTokens, InMemoryIdentities, InMemoryOAuth, InMemorySessions,
};
pub use object_store::InMemoryObjectStore;
pub use pg_cut::PgCut;
pub use rbac::{InMemoryRbac, SeedRoles};
pub use secrets::FakeSecrets;
