//! GitHub adapter for the [`scarab_forge::ForgePort`] port.
//!
//! Adapter crate: pairs the pure `scarab-forge` domain with `reqwest` (API
//! calls) and `hmac`/`sha2` (webhook signature verification). Inbound webhook
//! handling — HMAC-SHA256 verification and payload → canonical [`Event`](scarab_forge::Event)
//! normalization — is pure and free-standing so it unit-tests without a network
//! (ADR-0010, 0032).

mod app_client;
mod app_jwt;
mod changed_paths;
mod event;
mod forge;
mod installation;
mod request;
mod responses;
mod signature;

pub use app_client::{AppCallError, AppInstallation, AppRecord, GithubAppClient};
pub use app_jwt::{sign_app_jwt, GithubApp};
pub use changed_paths::{compare_changed_paths, GITHUB_COMPARE_FILES_MAX};
pub use event::normalize;
pub use forge::GithubForge;
pub use installation::{
    apply_installation_reach, installation_sync, InstallationSync, ReachChange,
};
pub use responses::capabilities_from_app;
pub use signature::{hook_app, sign_hex, signature_shaped, verify_signature, HookApp};
