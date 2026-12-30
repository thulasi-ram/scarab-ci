//! ADR-0073 §3: the conditional crown jewels. An Environment governance
//! write needs a step-up only when it **loosens** — the handler compares the
//! stored state with the request, asks when something widens and lets a
//! tightening through — and a gate approval needs one only when the run's
//! Environment has approvers (or, fail-closed, cannot be resolved). Every
//! branch is asserted both ways, with step-up **enforced**. One file per
//! route family: [`governance`] (Environment governance writes, on a real
//! Postgres store), [`gates`] (gate approval, hermetic), [`oauth`] (the
//! loopback-redirect switch, hermetic), [`plugins`] (Plugin storage and
//! upgrades), [`plugin_addresses`] (the readable addresses of Plugin
//! endpoints) and [`sessions`] (ending a person's sessions, hermetic).

use axum::http::StatusCode;
use scarab_identity::{Role, Scope};
use scarab_project::EnvironmentProtectionRules;
use scarab_webauthn::soft::SoftPasskey;
use serde_json::Value;

use crate::step_up_harness::*;

mod gates;
mod governance;
mod oauth;
mod plugin_addresses;
mod plugins;
mod sessions;

fn strings(xs: &[&str]) -> Vec<String> {
    xs.iter().map(|s| s.to_string()).collect()
}

/// An org admin signed in from a browser with a passkey enrolled, and no
/// window open: every loosening below is refused until one is.
async fn signed_in_admin(h: &Harness) -> (Sess, SoftPasskey) {
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    (s, soft)
}

#[track_caller]
fn assert_ok(status: StatusCode, body: &Value) {
    assert_eq!(status, StatusCode::OK, "{body}");
}

fn rules(approvers: &[&str], allowed_refs: &[&str]) -> EnvironmentProtectionRules {
    EnvironmentProtectionRules {
        approvers: strings(approvers),
        allowed_refs: strings(allowed_refs),
        ..Default::default()
    }
}
