//! Forgejo/Codeberg adapter for the [`scarab_forge::ForgePort`] port
//! (ADR-0046) — the **non-GitHub** implementation that keeps the port honest:
//! no App/installation concept exists here, so nothing GitHub-shaped can leak
//! into the port and survive.
//!
//! - **Auth**: a bot **access token** (or a short OAuth2 token) sent as
//!   `Authorization: token …` — vendor-specific config, adapter-internal.
//! - **Base URL**: always configured (self-hosted Forgejo / Codeberg); the
//!   adapter appends `/api/v1`.
//! - **`register_webhook` is REAL here** (unlike GitHub's no-op): Forgejo has
//!   no single-app webhook, so per-repo webhooks are created idempotently.
//! - **Status feedback** is plain commit status — the LCD the port is pitched
//!   at; there is no Checks API to enrich into.
//! - **`create_deployment`** is a no-op: Forgejo has no deployments API
//!   ("Forgejo ignores what it can't render", ADR-0046).
//!
//! Inbound webhook handling (HMAC verification + payload → canonical
//! [`Event`](scarab_forge::Event)) is pure and free-standing so it unit-tests without a network.

mod client;
mod compare;
mod port;
mod webhook;

pub use compare::{compare_changed_paths, compare_lists_child_of};
pub use webhook::{normalize, sign_hex, verify_signature};

/// A Forgejo/Codeberg-backed [`ForgePort`](scarab_forge::ForgePort) over real HTTP.
pub struct ForgejoForge {
    client: reqwest::Client,
    /// The instance root (e.g. `https://codeberg.org`); `/api/v1` is appended.
    base_url: String,
    /// Bot access token (or a short OAuth2 access token).
    token: String,
    /// The last `ETag` and body per GET URL, sent back as `If-None-Match`
    /// (git-bug 5d5fc8a). An instance that sends no `ETag` costs a full GET,
    /// as before.
    etags: scarab_forge::conditional::EtagCache,
}
