//! ADR-0073 §3 guard coverage: every route of the main router is registered
//! with a classification, the classification is a visible literal table, and
//! the table is what the server serves, documents and enforces.

use std::collections::BTreeSet;

use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::{json, Value};
use tower::ServiceExt;

use scarab_engine::stores::*;
use scarab_identity::{Role, Scope};
use scarab_server::step_up::Class;
use scarab_server::{route_table, AppState, LogService};
use scarab_testkit::{FakeClock, InMemoryDb, InMemoryObjectStore};

use crate::step_up_harness::*;

/// (a) The whole classification, as a literal: any reclassification, and any
/// new route, is a visible diff here. `(method, path, op id, class,
/// recorded)`; class codes: READ, CJ-W / CJ-A (crown jewel; window / always-ask), COND-W /
/// COND-A (crown jewel only when it loosens; the handler decides), CER
/// (the ceremony endpoints), EX (tightening), NG (not governed). Recorded,
/// who writes the record of the change: GUARD (`op.completed`, after the
/// handler), TX (the store, in the change's transaction), OWN (the handler,
/// beside the operation), RUN (the Run's own log), SIGN (the sign-in log, by
/// the session store), NO (nothing, for the reason its operation gives).
const EXPECTED: &[(&str, &str, &str, &str, &str)] = &[
    ("GET", "/healthz", "server.read", "READ", "NO"),
    ("GET", "/livez", "server.read", "READ", "NO"),
    ("GET", "/readyz", "server.read", "READ", "NO"),
    ("GET", "/metrics", "server.read", "READ", "NO"),
    ("GET", "/openapi.json", "server.read", "READ", "NO"),
    ("POST", "/v1/auth/login", "auth.login", "NG", "SIGN"),
    ("GET", "/v1/auth/login", "server.read", "READ", "NO"),
    ("GET", "/v1/auth/callback", "server.read", "READ", "NO"),
    ("GET", "/v1/auth/providers", "server.read", "READ", "NO"),
    ("POST", "/v1/auth/logout", "auth.logout", "NG", "SIGN"),
    ("GET", "/v1/me", "account.read", "READ", "NO"),
    ("GET", "/v1/about", "server.read", "READ", "NO"),
    ("POST", "/v1/me/identities/link", "identity.link", "CJ-W", "GUARD"),
    (
        "GET",
        "/v1/me/identities/merges/{id}",
        "account.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/me/identities/merges/{id}",
        "identity.merge_confirm",
        "CER", "GUARD",
    ),
    (
        "DELETE",
        "/v1/me/identities/{provider}",
        "identity.unlink",
        "CJ-W", "GUARD",
    ),
    ("GET", "/v1/me/security", "account.read", "READ", "NO"),
    (
        "POST",
        "/v1/me/passkeys/registration/options",
        "passkey.add",
        "COND-A", "NO",
    ),
    (
        "POST",
        "/v1/me/passkeys/registration",
        "passkey.registration",
        "CER", "OWN",
    ),
    ("DELETE", "/v1/me/passkeys/{id}", "passkey.remove", "CJ-A", "TX"),
    ("POST", "/v1/me/step-up/options", "step_up.options", "CER", "NO"),
    ("POST", "/v1/me/step-up", "step_up.confirm", "CER", "OWN"),
    ("GET", "/v1/me/security/events", "account.read", "READ", "NO"),
    ("GET", "/v1/me/tokens", "account.read", "READ", "NO"),
    ("POST", "/v1/me/tokens", "token.mint_own", "CJ-A", "GUARD"),
    ("DELETE", "/v1/me/tokens/{id}", "token.revoke_own", "EX", "TX"),
    ("DELETE", "/v1/me/sessions/others", "session.end_own", "EX", "SIGN"),
    (
        "DELETE",
        "/v1/principals/{id}/sessions",
        "session.end",
        "COND-W", "SIGN",
    ),
    ("GET", "/v1/sign-ins", "security.read", "READ", "NO"),
    ("GET", "/v1/security/events", "security.read", "READ", "NO"),
    (
        "GET",
        "/v1/orgs/{org}/security/events",
        "security.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/security/summary",
        "security.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/security/leak-checks",
        "security.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/security/leak-checks",
        "secret.match_limits",
        "COND-A", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/security/fork-run-approval",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/security/fork-run-approval",
        "fork_run_approval.put",
        "COND-A", "TX",
    ),
    ("GET", "/v1/orgs/{org}/groups", "settings.read", "READ", "NO"),
    (
        "POST",
        "/v1/orgs/{org}/groups",
        "member_group.create",
        "NG", "TX",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/groups/{id}",
        "member_group.rename",
        "COND-W", "TX",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/groups/{id}",
        "member_group.delete",
        "EX", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/groups/{id}/members",
        "member_group.member.add",
        "COND-W", "TX",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/groups/{id}/members/{principal}",
        "member_group.member.remove",
        "EX", "TX",
    ),
    ("GET", "/v1/orgs/{org}/forge-teams", "settings.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/forge-groups", "settings.read", "READ", "NO"),
    (
        "POST",
        "/v1/orgs/{org}/forge-groups",
        "forge_group.add",
        "COND-W", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/members/{id}/passkeys/reset",
        "passkey.reset",
        "CJ-A", "TX",
    ),
    ("GET", "/v1/step-up/requests/{id}", "account.read", "READ", "NO"),
    (
        "POST",
        "/v1/step-up/requests/{id}/options",
        "step_up.request_options",
        "CER", "NO",
    ),
    (
        "POST",
        "/v1/step-up/requests/{id}/confirm",
        "step_up.request_confirm",
        "CER", "OWN",
    ),
    ("GET", "/v1/orgs/{org}/bindings", "access.read", "READ", "NO"),
    ("PUT", "/v1/orgs/{org}/bindings", "binding.put", "CJ-W", "GUARD"),
    (
        "DELETE",
        "/v1/orgs/{org}/bindings",
        "binding.delete",
        "CJ-W", "GUARD",
    ),
    ("GET", "/v1/orgs/{org}/principals", "access.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/members", "access.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/members/{id}", "access.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/visitors", "access.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/tokens", "access.read", "READ", "NO"),
    ("POST", "/v1/orgs/{org}/tokens", "token.mint", "CJ-A", "GUARD"),
    ("DELETE", "/v1/orgs/{org}/tokens/{id}", "token.revoke", "EX", "TX"),
    (
        "POST",
        "/v1/repos/{org}/{repo}/bindings/import",
        "binding.import",
        "CJ-W", "GUARD",
    ),
    ("GET", "/v1/repos", "repo.read", "READ", "NO"),
    ("GET", "/v1/repos/{org}/{repo}/runs", "run.read", "READ", "NO"),
    (
        "GET",
        "/v1/repos/{org}/{repo}/pipelines/recent-runs",
        "run.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/repos/{org}/{repo}/refused-runs",
        "run.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/repos/{org}/{repo}/schedules",
        "repo.read",
        "READ", "NO",
    ),
    ("POST", "/v1/runs", "run.create", "NG", "RUN"),
    ("GET", "/v1/runs", "run.read", "READ", "NO"),
    ("GET", "/v1/gates/waiting", "run.read", "READ", "NO"),
    ("GET", "/v1/gates/failed", "run.read", "READ", "NO"),
    ("GET", "/v1/runs/{id}", "run.read", "READ", "NO"),
    ("GET", "/v1/runs/{id}/events", "run.read", "READ", "NO"),
    ("GET", "/v1/runs/{id}/logs", "step.logs.read", "READ", "NO"),
    (
        "POST",
        "/v1/runs/{id}/steps/{step}/rerun",
        "step.rerun",
        "NG", "RUN",
    ),
    (
        "POST",
        "/v1/runs/{id}/steps/{step}/restart",
        "step.rerun",
        "NG", "RUN",
    ),
    (
        "POST",
        "/v1/runs/{id}/steps/{step}/retry",
        "step.retry",
        "NG", "RUN",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/rerun-plan",
        "run.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/runs/{id}/snapshots-pin",
        "run.snapshots_pin",
        "NG", "RUN",
    ),
    (
        "DELETE",
        "/v1/runs/{id}/snapshots-pin",
        "run.snapshots_unpin",
        "CJ-W", "RUN",
    ),
    ("POST", "/v1/runs/{id}/cancel", "run.cancel", "EX", "RUN"),
    (
        "GET",
        "/v1/runs/{id}/artifacts",
        "run.artifacts.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/artifacts/{*name}",
        "run.artifacts.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/params/{name}/file",
        "run.files.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/logs",
        "step.logs.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/logs/raw",
        "step.logs.read",
        "READ", "NO",
    ),
    ("GET", "/v1/runs/{id}/services", "run.read", "READ", "NO"),
    (
        "GET",
        "/v1/runs/{id}/services/{service}/logs",
        "step.logs.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/services/{service}/logs/raw",
        "step.logs.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/attach",
        "step.attach",
        "CJ-W", "GUARD",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/debug-pod",
        "step.debug_pod",
        "CJ-W", "GUARD",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/workspace",
        "step.workspace.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/workspace/file",
        "step.workspace.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/runs/{id}/gates/{step}/approve",
        "gate.approve",
        "COND-W", "RUN",
    ),
    (
        "POST",
        "/v1/runs/{id}/gates/{step}/reject",
        "gate.reject",
        "EX", "RUN",
    ),
    (
        "POST",
        "/v1/runs/{id}/gates/{step}/ask-anyway",
        "step.rerun",
        "NG", "RUN",
    ),
    (
        "POST",
        "/v1/runs/{id}/gates/{step}/release",
        "gate.release_external",
        "NG", "RUN",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/results",
        "run.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/runs/{id}/steps/{step}/results",
        "step.results_ingest",
        "NG", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/consumed",
        "run.read",
        "READ", "NO",
    ),
    ("POST", "/v1/secrets", "secret.put", "CJ-W", "GUARD"),
    ("GET", "/v1/secrets", "secret.names.read", "READ", "NO"),
    ("DELETE", "/v1/secrets", "secret.delete", "CJ-W", "GUARD"),
    (
        "GET",
        "/v1/orgs/{org}/cloud-identities",
        "settings.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/cloud-identities",
        "cloud_identity.create",
        "CJ-W", "GUARD",
    ),
    (
        "GET",
        "/v1/orgs/{org}/cloud-identities/plugins",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/cloud-identities/{id}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/cloud-identities/{id}",
        "cloud_identity.update",
        "CJ-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/cloud-identities/{id}",
        "cloud_identity.delete",
        "CJ-W", "GUARD",
    ),
    (
        "GET",
        "/v1/cloud-identities/trust",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/repos/{org}/{repo}/environments",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/repos/{org}/{repo}/environments/{name}",
        "environment.legacy_put",
        "NG", "NO",
    ),
    (
        "GET",
        "/v1/repos/{org}/{repo}/environments/{name}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "DELETE",
        "/v1/repos/{org}/{repo}/environments/{name}",
        "environment.legacy_delete",
        "NG", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/secrets/orphaned",
        "secret.names.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/secrets/matrix",
        "secret.names.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/secrets/match",
        "secret.match",
        "COND-A", "OWN",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/environments/{env}",
        "environment.put",
        "NG", "GUARD",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments/{env}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/environments/{env}",
        "environment.delete",
        "CJ-W", "GUARD",
    ),
    (
        "POST",
        "/v1/orgs/{org}/environments/{env}/duplicate",
        "environment.duplicate",
        "CJ-W", "GUARD",
    ),
    (
        "POST",
        "/v1/orgs/{org}/environments/{env}/approvers/confirm",
        "environment.approver.confirm",
        "COND-W", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments/{env}/maintainers",
        "access.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/environments/{env}/maintainers",
        "environment.maintainer.grant",
        "COND-W", "TX",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/environments/{env}/maintainers/{principal}",
        "environment.maintainer.revoke",
        "EX", "TX",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/environments/{env}/eligibility",
        "environment.eligibility.put",
        "COND-W", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments/{env}/eligibility",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/environments/{env}/protection",
        "environment.protection.put",
        "COND-W", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments/{env}/protection",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments/{env}/projects",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
        "environment.overlay.put",
        "COND-W", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
        "settings.read",
        "READ", "NO",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
        "environment.overlay.delete",
        "CJ-W", "GUARD",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
        "environment.privilege_grant.put",
        "COND-W", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
        "settings.read",
        "READ", "NO",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
        "environment.privilege_grant.delete",
        "EX", "TX",
    ),
    // ADR-0075 §10: adding tightens unless the Policy grants (an enforced
    // plugins_allowed setting); an edit or delete of an enforced Policy
    // loosens (the handler decides from the stored mode).
    ("GET", "/v1/orgs/{org}/policies", "settings.read", "READ", "NO"),
    (
        "GET",
        "/v1/orgs/{org}/project-policies",
        "settings.read",
        "READ", "NO",
    ),
    ("POST", "/v1/orgs/{org}/policies", "policy.create", "COND-W", "GUARD"),
    (
        "GET",
        "/v1/orgs/{org}/policies/{id}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/policies/{id}",
        "policy.update",
        "COND-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/policies/{id}",
        "policy.delete",
        "COND-W", "GUARD",
    ),
    (
        "GET",
        "/v1/orgs/{org}/policies/{id}/versions",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/projects/{project}/policies",
        "settings.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/projects/{project}/policies",
        "project_policy.create",
        "COND-W", "GUARD",
    ),
    (
        "GET",
        "/v1/orgs/{org}/projects/{project}/policies/{id}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/projects/{project}/policies/{id}",
        "project_policy.update",
        "COND-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/projects/{project}/policies/{id}",
        "project_policy.delete",
        "COND-W", "GUARD",
    ),
    (
        "GET",
        "/v1/orgs/{org}/projects/{project}/policies/{id}/versions",
        "settings.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/policies/check",
        "policy.check",
        "NG", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/policies/import/plan",
        "policy.import_plan",
        "NG", "NO",
    ),
    ("POST", "/v1/orgs/{org}/policy-test", "policy.test", "NG", "NO"),
    (
        "POST",
        "/v1/orgs/{org}/policy-test/replay",
        "policy.replay",
        "NG", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/policy-decisions",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/policy-decisions/counts",
        "settings.read",
        "READ", "NO",
    ),
    ("GET", "/v1/policy-checkpoints", "settings.read", "READ", "NO"),
    ("GET", "/v1/runs/{id}/policy-decisions", "run.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/libraries", "settings.read", "READ", "NO"),
    (
        "GET",
        "/v1/orgs/{org}/library-installations/{id}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/library-yanks/{hash}/impact",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/runs/{id}/steps/{step}/origin",
        "run.read",
        "READ", "NO",
    ),
    ("GET", "/v1/runs/{id}/manifest", "run.read", "READ", "NO"),
    (
        "POST",
        "/v1/orgs/{org}/libraries/fetch",
        "library.fetch",
        "NG", "GUARD",
    ),
    (
        "POST",
        "/v1/orgs/{org}/library-installations",
        "library.install",
        "COND-A", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/library-installations/{id}",
        "library.remove",
        "EX", "TX",
    ),
    ("POST", "/v1/orgs/{org}/library-yanks", "library.yank", "EX", "TX"),
    (
        "DELETE",
        "/v1/orgs/{org}/library-yanks/{hash}",
        "library.unyank",
        "CJ-W", "GUARD",
    ),
    (
        "POST",
        "/v1/orgs/{org}/library-trust",
        "library.trust",
        "CJ-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/library-trust",
        "library.untrust",
        "EX", "TX",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/library-cloud-identities",
        "library.identity.choose",
        "CJ-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/library-cloud-identities",
        "library.identity.clear",
        "EX", "GUARD",
    ),
    ("POST", "/v1/orgs/{org}/plugin-fetch", "plugin.fetch", "NG", "NO"),
    ("GET", "/v1/orgs/{org}/plugins", "settings.read", "READ", "NO"),
    // ADR-0076 §7: a plugin's open gate waits; the handler takes only its
    // scarab-api token, in its own org.
    ("GET", "/v1/orgs/{org}/gates", "run.read", "READ", "NO"),
    ("POST", "/v1/orgs/{org}/plugins", "plugin.install", "CJ-A", "GUARD"),
    (
        "GET",
        "/v1/orgs/{org}/plugins/{name}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/plugin-installations/{id}",
        "settings.read",
        "READ", "NO",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/plugins/{name}",
        "plugin.uninstall",
        "EX", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugins/{name}/kill",
        "plugin.kill",
        "EX", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugins/{name}/enable",
        "plugin.enable",
        "CJ-W", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugins/{name}/upgrade-fetch",
        "plugin.upgrade_fetch",
        "NG", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugins/{name}/upgrade",
        "plugin.upgrade",
        "COND-A", "GUARD",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/plugins/{name}/storage",
        "plugin.storage.put",
        "COND-A", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/plugins/{name}/storage",
        "plugin.storage.delete",
        "EX", "GUARD",
    ),
    (
        "GET",
        "/v1/orgs/{org}/plugins/{name}/connections",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/plugins/{name}/broker-journal",
        "security.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/plugins/{name}/connections/{slot}",
        "plugin_connection.put",
        "CJ-A", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/plugins/{name}/connections/{slot}",
        "plugin_connection.delete",
        "EX", "GUARD",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
        "plugin_connection.put",
        "CJ-A", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
        "plugin_connection.delete",
        "EX", "GUARD",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/suspend",
        "plugin_connection.suspend",
        "EX", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/resume",
        "plugin_connection.resume",
        "CJ-W", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/plugins/{name}/open-waits",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/plugins/{name}/links",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/plugins/{name}/links/{slot}",
        "plugin_link.put",
        "COND-A", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/plugins/{name}/links/{slot}",
        "plugin_link.delete",
        "EX", "GUARD",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/plugins/{name}/links/{slot}/connections/{connection}",
        "plugin_link.put",
        "COND-A", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/plugins/{name}/links/{slot}/connections/{connection}",
        "plugin_link.delete",
        "EX", "GUARD",
    ),
    ("GET", "/v1/connections", "settings.read", "READ", "NO"),
    ("POST", "/v1/connections", "connection.create", "CJ-W", "GUARD"),
    (
        "DELETE",
        "/v1/connections/{id}",
        "connection.delete",
        "CJ-W", "GUARD",
    ),
    (
        "PUT",
        "/v1/connections/{id}/org",
        "connection.assign_org",
        "CJ-W", "GUARD",
    ),
    (
        "POST",
        "/v1/connections/{id}/resync",
        "connection.resync",
        "CJ-W", "GUARD",
    ),
    (
        "GET",
        "/v1/connections/{id}/preflight",
        "settings.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/connections/{id}/installation",
        "settings.read",
        "READ", "NO",
    ),
    ("GET", "/v1/forges/github/app", "settings.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/github-apps", "settings.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/diagnoses", "settings.read", "READ", "NO"),
    ("GET", "/v1/orgs/{org}/diagnoses/{id}", "settings.read", "READ", "NO"),
    (
        "POST",
        "/v1/orgs/{org}/diagnoses/moves",
        "diagnosis.move.check",
        "NG", "OWN",
    ),
    (
        "POST",
        "/v1/orgs/{org}/diagnoses/bulk-moves",
        "diagnosis.moves.check",
        "NG", "OWN",
    ),
    (
        "POST",
        "/v1/orgs/{org}/diagnoses/bulk-moves/repair",
        "diagnosis.moves.repair",
        "CJ-A", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/diagnoses/{id}/repair",
        "diagnosis.repair",
        "CJ-A", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/github-apps",
        "github_app.register",
        "CJ-W", "GUARD",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/github-apps/{app_id}/key",
        "github_app.replace_key",
        "CJ-W", "GUARD",
    ),
    (
        "POST",
        "/v1/orgs/{org}/github-apps/{app_id}/webhook-secret",
        "github_app.rotate_webhook_secret",
        "CJ-W", "GUARD",
    ),
    (
        "POST",
        "/v1/orgs/{org}/github-apps/{app_id}/sync",
        "github_app.sync",
        "CJ-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/github-apps/{app_id}",
        "github_app.delete",
        "CJ-W", "GUARD",
    ),
    (
        "PUT",
        "/v1/connections/{id}/github-app",
        "connection.set_github_app",
        "CJ-W", "GUARD",
    ),
    (
        "GET",
        "/v1/connections/{id}/available-repos",
        "settings.read",
        "READ", "NO",
    ),
    ("GET", "/v1/orgs/{org}/repos", "repo.read", "READ", "NO"),
    (
        "POST",
        "/v1/connections/{id}/repos",
        "connection.bind_repo",
        "CJ-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/connections/{id}/repos/{owner}/{name}",
        "connection.unbind_repo",
        "CJ-W", "GUARD",
    ),
    (
        "POST",
        "/v1/connections/{id}/repos/{owner}/{name}/webhook",
        "connection.webhook_register",
        "NG", "GUARD",
    ),
    (
        "GET",
        "/v1/repos/{org}/{repo}/secrets/matrix",
        "secret.names.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
        "secret_matrix.silence",
        "NG", "GUARD",
    ),
    (
        "DELETE",
        "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
        "secret_matrix.unsilence",
        "NG", "GUARD",
    ),
    ("GET", "/v1/repos/{org}/{repo}/refs", "repo.read", "READ", "NO"),
    (
        "GET",
        "/v1/repos/{org}/{repo}/pipelines",
        "repo.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/v1/repos/{org}/{repo}/pipelines/{name}/interface",
        "repo.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/repos/{org}/{repo}/dispatch",
        "repo.dispatch",
        "NG", "RUN",
    ),
    (
        "POST",
        "/v1/repos/{org}/{repo}/uploads",
        "repo.upload",
        "NG", "NO",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugin-installations/{id}/endpoints/{*endpoint_path}",
        "plugin.endpoint",
        "NG", "NO",
    ),
    (
        "POST",
        "/v1/plugins/{org}/{label}",
        "plugin.endpoint",
        "NG", "NO",
    ),
    (
        "GET",
        "/v1/orgs/{org}/plugin-addresses",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/plugin-addresses/{label}",
        "plugin.address.set",
        "COND-A", "TX",
    ),
    (
        "POST",
        "/v1/orgs/{org}/plugin-addresses/{label}/stop",
        "plugin.address.stop",
        "COND-A", "TX",
    ),
    (
        "POST",
        "/v1/runs/{id}/plugin-frames",
        "plugin.frame.mint",
        "NG", "NO",
    ),
    (
        "GET",
        "/v1/plugin-frames/{installation_id}/{*path}",
        "server.read",
        "READ", "NO",
    ),
    (
        "OPTIONS",
        "/v1/plugin-frames/{installation_id}/{*path}",
        "plugin.frame.preflight",
        "NG", "NO",
    ),
    (
        "GET",
        "/.well-known/oauth-authorization-server",
        "server.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/.well-known/oauth-protected-resource/v1/orgs/{org}/plugin-installations/{id}/endpoints/{*endpoint_path}",
        "server.read",
        "READ", "NO",
    ),
    (
        "GET",
        "/.well-known/oauth-protected-resource/v1/plugins/{org}/{label}",
        "server.read",
        "READ", "NO",
    ),
    (
        "POST",
        "/v1/oauth/authorization-requests",
        "oauth.authorization_request",
        "NG", "NO",
    ),
    ("POST", "/v1/oauth/consent", "oauth.consent", "CJ-A", "GUARD"),
    ("POST", "/oauth/token", "oauth.token", "NG", "NO"),
    ("GET", "/v1/me/connected-apps", "account.read", "READ", "NO"),
    (
        "DELETE",
        "/v1/me/connected-apps/{id}",
        "oauth.grant.revoke_own",
        "EX", "TX",
    ),
    (
        "GET",
        "/v1/orgs/{org}/oauth/client-metadata-hosts",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/oauth/client-metadata-hosts/{host}",
        "oauth.client_metadata_host.add",
        "CJ-W", "GUARD",
    ),
    (
        "DELETE",
        "/v1/orgs/{org}/oauth/client-metadata-hosts/{host}",
        "oauth.client_metadata_host.remove",
        "EX", "GUARD",
    ),
    (
        "GET",
        "/v1/orgs/{org}/oauth/loopback-redirects",
        "settings.read",
        "READ", "NO",
    ),
    (
        "PUT",
        "/v1/orgs/{org}/oauth/loopback-redirects",
        "oauth.loopback_redirects.put",
        "COND-W", "TX",
    ),
    ("POST", "/webhooks/github", "webhook.github", "NG", "NO"),
    ("POST", "/webhooks/forgejo", "webhook.forgejo", "NG", "NO"),
    (
        "POST",
        "/webhooks/forgejo/{connection}",
        "webhook.forgejo.connection",
        "NG", "NO",
    ),
];

#[test]
fn the_route_table_is_exactly_the_reviewed_classification() {
    let actual: Vec<(String, String, String, String, String)> = route_table()
        .iter()
        .map(|r| {
            (
                r.method.as_str().to_string(),
                r.path.to_string(),
                r.op.id.to_string(),
                r.op.class.code().to_string(),
                r.op.recorded.code().to_string(),
            )
        })
        .collect();
    let expected: Vec<(String, String, String, String, String)> = EXPECTED
        .iter()
        .map(|(m, p, i, c, r)| {
            (
                m.to_string(),
                p.to_string(),
                i.to_string(),
                c.to_string(),
                r.to_string(),
            )
        })
        .collect();
    let a: BTreeSet<_> = actual.iter().cloned().collect();
    let e: BTreeSet<_> = expected.iter().cloned().collect();
    let unexpected: Vec<_> = a.difference(&e).collect();
    let missing: Vec<_> = e.difference(&a).collect();
    assert!(
        unexpected.is_empty() && missing.is_empty(),
        "route classification changed (ADR-0073 §3) — review it, then update EXPECTED.\n\
         new/changed: {unexpected:#?}\nno longer present: {missing:#?}"
    );
    assert_eq!(
        actual.len(),
        a.len(),
        "a (method, path) is registered twice"
    );
    // Every mutating route names a non-read op; every GET names a read op
    // (ADR-0086 §5) but the debug shell's WebSocket upgrades (git-bug
    // 606102b).
    const GOVERNED_GETS: [&str; 2] = [
        "/v1/runs/{id}/steps/{step}/attach",
        "/v1/runs/{id}/steps/{step}/debug-pod",
    ];
    for r in route_table() {
        assert_eq!(
            r.method == axum::http::Method::GET && !GOVERNED_GETS.contains(&r.path),
            matches!(r.op.class, Class::Read),
            "{} {} is {:?}",
            r.method,
            r.path,
            r.op.class
        );
    }
}

/// `ops::ALL`, which `ops::by_id` searches, is exactly the operations the
/// route table registers: each declared operation has a route, each route's
/// operation is declared there, and no two share an id.
#[test]
fn every_declared_operation_is_registered_and_none_other() {
    use scarab_server::step_up::ops::ALL;
    let declared: BTreeSet<&str> = ALL.iter().map(|op| op.id).collect();
    assert_eq!(declared.len(), ALL.len(), "two operations share an id");
    let registered: BTreeSet<&str> = route_table().iter().map(|r| r.op.id).collect();
    assert_eq!(declared, registered);
    for r in route_table() {
        assert!(
            ALL.iter().any(|op| std::ptr::eq(*op, r.op)),
            "`{} {}` names an operation that is not in ops::ALL",
            r.method,
            r.path
        );
    }
}

/// ADR-0073 C5: the CredentialBroker is a separate listener (PluginPrincipal,
/// ADR-0072 §11) that never passes through the step-up guard — no broker
/// path is in the main table, so the plugin paths stay exactly as they were.
#[test]
fn no_broker_path_is_in_the_main_route_table() {
    let prefix = scarab_server::plugin::caller::BROKER_PREFIX;
    let leaked: Vec<_> = route_table()
        .iter()
        .filter(|r| r.path.starts_with(prefix) || r.path.starts_with("/_scarab"))
        .map(|r| format!("{} {}", r.method, r.path))
        .collect();
    assert!(
        leaked.is_empty(),
        "broker paths in the main router: {leaked:?}"
    );
}

/// ADR-0073 C8: the operator break-glass has no route. The only passkey
/// reset reachable over HTTP is the Owner's, an always-ask crown jewel.
#[test]
fn the_break_glass_is_not_reachable_over_http() {
    let resets: Vec<_> = route_table()
        .iter()
        .filter(|r| r.op.id.contains("reset") || r.path.contains("reset"))
        .map(|r| {
            (
                r.method.as_str().to_string(),
                r.path,
                r.op.id,
                r.op.class.code(),
            )
        })
        .collect();
    assert_eq!(
        resets,
        vec![(
            "POST".to_string(),
            "/v1/orgs/{org}/members/{id}/passkeys/reset",
            "passkey.reset",
            "CJ-A"
        )]
    );
    assert!(route_table()
        .iter()
        .all(|r| !r.op.id.contains("break_glass") && !r.path.contains("admin")));
}

/// (b) No route is registered anywhere but `src/serve/routes.rs` (the broker and
/// the workspace service are separate listeners with their own routers and
/// never pass through the guard).
#[test]
fn no_route_is_registered_outside_routes_rs() {
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut offenders = Vec::new();
    let mut stack = vec![src.clone()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            let rel = path
                .strip_prefix(&src)
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if matches!(
                rel.as_str(),
                "serve/routes.rs" | "serve/broker.rs" | "depot/workspaced/mod.rs"
            ) {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            if text.contains(".route(")
                || text.contains(".route_service(")
                || text.contains(".nest(")
            {
                offenders.push(rel);
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "routes registered outside src/serve/routes.rs (they would skip the step-up classification): {offenders:?}"
    );
}

/// (c) Full-route OpenAPI coverage (ADR-0054), from the route table rather
/// than a source scan: every registered (method, path) appears in the spec
/// and vice versa. Exemptions: `/openapi.json` (the spec serving itself) and
/// the deprecated `.../steps/{step}/restart` alias of `.../rerun`.
#[test]
fn route_table_equals_the_openapi_spec() {
    let routes: BTreeSet<(String, String)> = route_table()
        .iter()
        .filter(|r| r.path != "/openapi.json" && r.path != "/v1/runs/{id}/steps/{step}/restart")
        .map(|r| {
            (
                r.method.as_str().to_ascii_lowercase(),
                r.path.replace("{*", "{"),
            )
        })
        .collect();

    let spec: serde_json::Value = serde_json::from_str(&scarab_server::openapi_json()).unwrap();
    let mut documented = BTreeSet::new();
    for (path, item) in spec["paths"].as_object().unwrap() {
        for method in ["get", "put", "post", "delete", "patch", "head", "options"] {
            if item.get(method).is_some() {
                documented.insert((method.to_string(), path.clone()));
            }
        }
    }
    let missing: Vec<_> = routes.difference(&documented).collect();
    assert!(
        missing.is_empty(),
        "routes missing from the OpenAPI spec: {missing:?}"
    );
    let extra: Vec<_> = documented.difference(&routes).collect();
    assert!(
        extra.is_empty(),
        "spec operations with no registered route: {extra:?}"
    );
}

/// A concrete URI for a route pattern: every `{param}` gets a sample value.
fn concrete(path: &str) -> String {
    path.split('/')
        .map(|seg| match seg {
            "{org}" => "acme".to_string(),
            "{repo}" | "{project}" => "web".to_string(),
            "{env}" | "{name}" => "prod".to_string(),
            "{app_id}" => "1".to_string(),
            s if s.starts_with('{') => "x1".to_string(),
            s => s.to_string(),
        })
        .collect::<Vec<_>>()
        .join("/")
}

fn crown_jewels() -> Vec<&'static scarab_server::RouteEntry> {
    route_table()
        .iter()
        .filter(|r| matches!(r.op.class, Class::CrownJewel(_)))
        .collect()
}

/// (d) Every unconditional crown jewel, called by an Owner from a browser
/// with a valid CSRF token and no confirmation, answers 403
/// `step_up_required` — whatever the body, unless its route checks the body
/// or the query first (one that route's handler refuses is 400 before any
/// passkey: `body_check.rs`), when it is a well-formed request. First with no passkey
/// (mode `enroll`), then with one (the op's own mode, with a ready
/// challenge).
#[tokio::test]
async fn every_crown_jewel_needs_a_step_up_even_for_an_owner() {
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let request = |r: &scarab_server::RouteEntry| {
        if r.body_check.is_some() || r.query_check.is_some() {
            well_formed(r)
        } else {
            (concrete(r.path), Some(json!({ "anything": "at all" })))
        }
    };
    let jewels = crown_jewels();
    assert!(jewels.len() >= 15, "the sweep must cover the list");
    for r in &jewels {
        let (uri, body) = request(r);
        let (st, b) = h.cookie(r.method.as_str(), &uri, body, &s).await;
        assert!(is_step_up(st, &b), "{} {}: {st} {b}", r.method, r.path);
        assert_eq!(b["mode"], "enroll", "{} {}: {b}", r.method, r.path);
        assert_eq!(b["op"], r.op.id);
        assert_eq!(b["enroll_url"], "/settings/security?enroll=1");
        assert!(b["message"].as_str().unwrap().contains("step-up"));
    }

    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    for r in &jewels {
        let (uri, body) = request(r);
        let (st, b) = h.cookie(r.method.as_str(), &uri, body, &s).await;
        assert!(is_step_up(st, &b), "{} {}: {st} {b}", r.method, r.path);
        let want = match r.op.class {
            Class::CrownJewel(m) => m.as_str(),
            _ => unreachable!(),
        };
        assert_eq!(b["mode"], want, "{} {}", r.method, r.path);
        assert!(b["challenge"]["id"].is_string(), "a ready challenge: {b}");
        assert_eq!(b["challenge"]["public_key"]["rpId"], "ci.example.com");
    }
    // Every refusal was recorded.
    let refused = h.events_of("step_up.refused");
    assert_eq!(refused.len(), 2 * jewels.len());
    assert!(refused.iter().all(|e| e.caller == "session:cookie"));
}

/// git-bug 606102b: the debug shell is a GET (a WebSocket upgrade) but a
/// crown jewel: a shell into a step Pod reads its environment and acts with
/// its credentials. An Owner is asked for a window step-up, for GET and for
/// HEAD (which the GET route serves); with a live window the guard lets the
/// request through to the handler.
#[tokio::test]
async fn the_debug_shell_needs_a_step_up() {
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let shells = [
        ("/v1/runs/r1/steps/build/attach", "step.attach"),
        ("/v1/runs/r1/steps/build/debug-pod", "step.debug_pod"),
    ];
    for (uri, op) in shells {
        for method in ["GET", "HEAD"] {
            let (st, b) = h.send(cookie_req(method, uri, None, &s)).await;
            if method == "GET" {
                assert_step_up(st, &b, "window");
                assert_eq!(b["op"], op, "{b}");
            } else {
                // A HEAD response has no body to read the code from.
                assert_eq!(st, StatusCode::FORBIDDEN, "{method} {uri}");
            }
        }
    }
    h.open_window(&s, &mut soft).await;
    for (uri, _) in shells {
        let (st, b) = h.cookie("GET", uri, None, &s).await;
        assert!(!is_step_up(st, &b), "a live window satisfies it: {st} {b}");
    }
}

/// A step route named by its step key: the guard asks for the same step-up
/// as for the authored id, and the summary the person confirms names the
/// step by its authored id, not the key.
#[tokio::test]
async fn the_debug_shell_through_a_step_key_names_the_step_by_its_id() {
    use scarab_engine::{RunId, StepId, Timestamp};
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let (run, step) = (RunId("r1".into()), StepId("amd64/image".into()));
    h.db.create_run(&run, 1, 1, Timestamp(0)).await.unwrap();
    h.db.create_step_run(&run, &step, None, &[], Timestamp(0))
        .await
        .unwrap();
    let key = h.db.step_key(&run, &step).await.unwrap().unwrap();
    for (path, op) in [("attach", "step.attach"), ("debug-pod", "step.debug_pod")] {
        let uri = format!("/v1/runs/r1/steps/{key}/{path}");
        let (st, b) = h.cookie("GET", &uri, None, &s).await;
        assert_step_up(st, &b, "window");
        assert_eq!(b["op"], op, "{b}");
        assert_eq!(b["summary"]["target"], "r1/amd64/image", "{b}");
    }
}

/// The status of a WebSocket handshake to `path` on `app`, served on a
/// loopback socket so the upgrade is real. `protocols` is the
/// `Sec-WebSocket-Protocol` list a browser's `new WebSocket(url, protocols)`
/// sends; a browser cannot send `x-csrf-token` on a handshake.
async fn ws_handshake(app: axum::Router, path: &str, s: &Sess, protocols: Option<&str>) -> u16 {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
    let protocols = protocols
        .map(|p| format!("Sec-WebSocket-Protocol: {p}\r\n"))
        .unwrap_or_default();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
         Origin: {ORIGIN}\r\nCookie: scarab_session={}\r\n{protocols}\r\n",
        s.id
    );
    conn.write_all(req.as_bytes()).await.unwrap();
    let mut buf = vec![0u8; 1024];
    let n = conn.read(&mut buf).await.unwrap();
    let head = String::from_utf8_lossy(&buf[..n]);
    head.split_whitespace().nth(1).unwrap().parse().unwrap()
}

/// git-bug aeba20a: a browser's WebSocket cannot send `x-csrf-token`, so the
/// debug shell presents the session's CSRF token as a `scarab.csrf.<token>`
/// subprotocol. Without it, or with another token, a cookie handshake is
/// refused; with it, the request reaches the handler, which answers 404
/// because this server has no attacher.
#[tokio::test]
async fn the_debug_shell_handshake_carries_its_csrf_token_as_a_subprotocol() {
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    h.open_window(&s, &mut soft).await;
    for path in [
        "/v1/runs/r1/steps/build/attach",
        "/v1/runs/r1/steps/build/debug-pod",
    ] {
        let good = format!("scarab.v1, scarab.csrf.{}", s.csrf);
        assert_eq!(
            ws_handshake(h.app.clone(), path, &s, None).await,
            403,
            "{path}"
        );
        assert_eq!(
            ws_handshake(
                h.app.clone(),
                path,
                &s,
                Some("scarab.v1, scarab.csrf.not-the-token")
            )
            .await,
            403,
            "{path}"
        );
        assert_eq!(
            ws_handshake(h.app.clone(), path, &s, Some(&good)).await,
            404,
            "{path}"
        );
    }
}

/// git-bug 9bbaa1d: deleting a Run's snapshot pin shortens how long its
/// snapshots are kept, a loosening, so it needs a step-up; pinning them
/// does not.
#[tokio::test]
async fn unpinning_snapshots_needs_a_step_up_and_pinning_does_not() {
    let h = harness();
    h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
    let s = h.browser_session(owner("amy")).await;
    let mut soft = passkey();
    h.enroll(&s, &mut soft, "Laptop").await;
    let uri = "/v1/runs/r1/snapshots-pin";
    let (st, b) = h.cookie("DELETE", uri, None, &s).await;
    assert_step_up(st, &b, "window");
    assert_eq!(b["op"], "run.snapshots_unpin");
    let (st, b) = h.cookie("POST", uri, None, &s).await;
    assert!(!is_step_up(st, &b), "pinning is not governed: {st} {b}");
    h.open_window(&s, &mut soft).await;
    let (st, b) = h.cookie("DELETE", uri, None, &s).await;
    assert!(!is_step_up(st, &b), "a live window satisfies it: {st} {b}");
}

/// `connection.resync` moves Projects through the same path as
/// `connection.bind_repo`, so it needs the same window step-up: under
/// enforcement an Owner without one is refused, exactly like bind_repo.
#[tokio::test]
async fn resync_needs_the_same_step_up_as_bind_repo() {
    let h = harness();
    let (s, _soft) = {
        h.grant("amy", Scope::Org("acme".into()), Role::Owner).await;
        let s = h.browser_session(owner("amy")).await;
        let mut soft = passkey();
        h.enroll(&s, &mut soft, "Laptop").await;
        (s, soft)
    };
    let (st, resync) = h
        .cookie("POST", "/v1/connections/gh/resync", None, &s)
        .await;
    assert_step_up(st, &resync, "window");
    assert_eq!(resync["op"], "connection.resync");
    let (st, bind) = h
        .cookie(
            "POST",
            "/v1/connections/gh/repos",
            Some(json!({"owner": "acme", "name": "web"})),
            &s,
        )
        .await;
    assert_step_up(st, &bind, "window");
}

/// The 403 (and the refusal it records) never echoes a redacted field.
#[tokio::test]
async fn a_refusal_never_echoes_a_secret_value() {
    let h = harness();
    let s = h.browser_session(owner("amy")).await;
    let cases = [
        (
            "POST",
            "/v1/secrets",
            json!({"org": "acme", "name": "DB_PASSWORD", "value": "S3CR3T-hunter2"}),
        ),
        (
            "POST",
            "/v1/connections",
            json!({"org": "acme", "kind": "github", "base_url": "https://github.com", "credential": "S3CR3T-pat"}),
        ),
        (
            "PUT",
            "/v1/orgs/acme/plugins/argo/connections/api",
            json!({"base_url": "https://argo.example", "credential": "S3CR3T-bearer"}),
        ),
    ];
    for (m, uri, body) in cases {
        let (st, b) = h.cookie(m, uri, Some(body), &s).await;
        assert!(is_step_up(st, &b), "{m} {uri}: {st} {b}");
        assert!(
            !b.to_string().contains("S3CR3T"),
            "{m} {uri} echoed a secret: {b}"
        );
        assert!(
            b["summary"]["changes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|c| c.as_str().unwrap().ends_with("= (hidden)")),
            "{b}"
        );
    }
    let log = format!("{:?}", h.mem_events().all());
    assert!(!log.contains("S3CR3T"), "an event recorded a secret: {log}");
    // The secret's target is still legible.
    let (_, b) = h
        .cookie(
            "POST",
            "/v1/secrets",
            Some(json!({"org": "acme", "repo": "web", "name": "DB_PASSWORD", "value": "x"})),
            &s,
        )
        .await;
    assert_eq!(b["summary"]["target"], "acme/web/DB_PASSWORD");
    assert_eq!(b["summary"]["operation"], "Write a secret");
}

/// A request each crown jewel's handler would accept the SHAPE of — so the
/// one-role-below caller reaches the handler's own authorization.
fn well_formed(r: &scarab_server::RouteEntry) -> (String, Option<Value>) {
    let uri = concrete(r.path);
    let body = match (r.method.as_str(), r.path) {
        ("PUT", "/v1/orgs/{org}/bindings") => Some(json!({"subject": "carl", "role": "member"})),
        ("DELETE", "/v1/orgs/{org}/bindings") => return (format!("{uri}?subject=carl"), None),
        ("POST", "/v1/orgs/{org}/tokens") => {
            Some(json!({"name": "ci", "role": "member", "expires_in_days": 1}))
        }
        ("POST", "/v1/me/tokens") => {
            Some(json!({"org": "acme", "name": "ci", "role": "member", "expires_in_days": 1}))
        }
        ("POST", "/v1/repos/{org}/{repo}/bindings/import") => Some(json!({"subjects": []})),
        ("POST", "/v1/secrets") => Some(json!({"org": "acme", "name": "X", "value": "v"})),
        ("DELETE", "/v1/secrets") => return ("/v1/secrets?org=acme&name=X".into(), None),
        ("POST", "/v1/orgs/{org}/cloud-identities") => {
            Some(json!({"name": "deploy", "form": "token", "audience": "sts.example"}))
        }
        ("PUT", "/v1/orgs/{org}/cloud-identities/{id}") => Some(json!({"audience": "sts.example"})),
        ("POST", "/v1/orgs/{org}/plugins") => Some(json!({
            "name": "argo",
            "image": "img@sha256:00",
            "source": format!("github.com/acme/plugins//manifest.json@{}", "0".repeat(40)),
            "manifest_sha256": "a".repeat(64),
        })),
        ("PUT", "/v1/orgs/{org}/plugins/{name}/connections/{slot}")
        | ("PUT", "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}") => {
            Some(json!({"base_url": "https://argo.example", "credential": "c"}))
        }
        ("POST", "/v1/connections") => Some(
            json!({"org": "acme", "kind": "github", "base_url": "https://github.com", "credential": "c"}),
        ),
        ("POST", "/v1/connections/{id}/repos") => Some(json!({"owner": "acme", "name": "web"})),
        ("POST", "/v1/orgs/{org}/github-apps") => Some(json!({"app_id": 1, "private_key": "k"})),
        ("PUT", "/v1/orgs/{org}/github-apps/{app_id}/key") => Some(json!({"private_key": "k"})),
        ("PUT", "/v1/connections/{id}/github-app") => Some(json!({"app_id": null})),
        ("POST", "/v1/orgs/{org}/diagnoses/{id}/repair") => Some(json!({"expect": {
            "kind": "repository_recreated", "connection_id": "c", "owner": "acme",
            "name": "web", "recorded_id": 1, "new_id": 2,
        }})),
        ("POST", "/v1/orgs/{org}/diagnoses/moves") => {
            Some(json!({"owner": "acme", "name": "web", "to_connection_id": "c"}))
        }
        ("POST", "/v1/orgs/{org}/diagnoses/bulk-moves") => {
            Some(json!({"from_connection_id": "a", "to_connection_id": "b"}))
        }
        ("POST", "/v1/orgs/{org}/diagnoses/bulk-moves/repair") => Some(json!({
            "from_connection_id": "a", "to_connection_id": "b", "account_id": 7,
            "projects": [{
                "diagnosis_id": "dg_1", "owner": "acme", "name": "web", "forge_repo_id": 11,
            }],
        })),
        ("PUT", "/v1/connections/{id}/org") => Some(json!({"org": "acme"})),
        ("POST", "/v1/orgs/{org}/library-installations") => {
            Some(json!({"name": "acme::libs::deploy", "content_hash": "a".repeat(64)}))
        }
        ("POST", "/v1/orgs/{org}/environments/{env}/duplicate") => {
            Some(json!({"name": "prod-copy"}))
        }
        ("POST", "/v1/orgs/{org}/library-trust") => {
            Some(json!({"source": "github.com/acme/libs//push.yaml"}))
        }
        ("PUT", "/v1/orgs/{org}/library-cloud-identities") => Some(json!({
            "source": "github.com/acme/libs//push.yaml", "request": "registry",
            "identity": "ecr-push",
        })),
        ("PUT", "/v1/orgs/{org}/oauth/client-metadata-hosts/{host}") => {
            return (
                "/v1/orgs/acme/oauth/client-metadata-hosts/claude.ai".into(),
                None,
            )
        }
        ("DELETE", _)
        | ("GET", _)
        | ("POST", "/v1/connections/{id}/resync")
        | ("POST", "/v1/orgs/{org}/github-apps/{app_id}/webhook-secret")
        | ("POST", "/v1/orgs/{org}/github-apps/{app_id}/sync")
        | ("POST", "/v1/orgs/{org}/plugins/{name}/enable")
        | ("POST", "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/resume")
        | ("POST", "/v1/orgs/{org}/members/{id}/passkeys/reset") => None,
        (m, p) => panic!("add a well-formed request for the crown jewel {m} {p}"),
    };
    (uri, body)
}

/// (e) `min_role` is never overstated: a caller holding exactly it is asked
/// for a step-up; one holding the role below is refused by the HANDLER for
/// its role — so nobody the handler would accept ever skips the step-up.
#[tokio::test]
async fn min_role_is_exactly_the_lowest_role_the_handler_accepts() {
    // The OAuth authorization server on: off, its handlers answer 404 before
    // their role check, and this test is about that check.
    let h = harness_with(|st| {
        st.with_oauth_server(
            std::sync::Arc::new(scarab_testkit::InMemoryOAuth::new()),
            vec![9u8; 32],
        )
    });
    for r in crown_jewels() {
        let Some(min) = r.op.min_role else { continue };
        let below = match min {
            Role::Owner => Role::Admin,
            Role::Admin => Role::Member,
            Role::Member => Role::Viewer,
            Role::Viewer => continue,
        };
        let (uri, body) = well_formed(r);

        let at = format!("at-{}", r.op.id);
        h.grant(&at, Scope::Org("acme".into()), min).await;
        let s = h.browser_session(scoped(&at)).await;
        let (st, b) = h.cookie(r.method.as_str(), &uri, body.clone(), &s).await;
        assert!(
            is_step_up(st, &b),
            "{} {} at {min:?}: {st} {b}",
            r.method,
            r.path
        );

        let under = format!("below-{}", r.op.id);
        h.grant(&under, Scope::Org("acme".into()), below).await;
        let s = h.browser_session(scoped(&under)).await;
        let (st, b) = h.cookie(r.method.as_str(), &uri, body, &s).await;
        if r.method == axum::http::Method::GET {
            // The debug shell: its handler's WebSocket extractor refuses a
            // request that is not an upgrade before the handler's role
            // check runs, so only "not asked for a step-up" is visible here.
            assert!(
                !is_step_up(st, &b),
                "{} {} at {below:?}: {b}",
                r.method,
                r.path
            );
            continue;
        }
        assert_eq!(
            (st, b.clone()),
            (
                StatusCode::FORBIDDEN,
                Value::String("insufficient role".into())
            ),
            "{} {} at {below:?}: the handler must refuse it for its role",
            r.method,
            r.path
        );
    }
}

/// A member cannot ask for the move of a Project, or of every Project of a
/// connection, to another connection: the check reads the forge through the Org's connections and records a
/// Diagnosis. Not a step-up: the handler refuses the role.
#[tokio::test]
async fn a_member_cannot_check_a_move() {
    let h = harness();
    h.grant("mia", Scope::Org("acme".into()), Role::Member)
        .await;
    let s = h.browser_session(scoped("mia")).await;
    for (uri, body) in [
        (
            "/v1/orgs/acme/diagnoses/moves",
            json!({"owner": "acme", "name": "web", "to_connection_id": "c"}),
        ),
        (
            "/v1/orgs/acme/diagnoses/bulk-moves",
            json!({"from_connection_id": "a", "to_connection_id": "c"}),
        ),
    ] {
        let (st, b) = h.cookie("POST", uri, Some(body), &s).await;
        assert_eq!(
            (st, b),
            (
                StatusCode::FORBIDDEN,
                Value::String("insufficient role".into())
            ),
            "{uri}"
        );
    }
}

/// (f) Tightenings and ungoverned routes never answer `step_up_required`.
#[tokio::test]
async fn exempt_and_ungoverned_routes_never_ask_for_a_step_up() {
    let h = harness();
    let mut checked = 0;
    for r in route_table() {
        if !matches!(r.op.class, Class::Exempt(_) | Class::NotGoverned(_)) {
            continue;
        }
        // A fresh session each time: `logout` ends the one it is called with.
        let s = h.browser_session(owner("amy")).await;
        let (st, b) = h
            .cookie(r.method.as_str(), &concrete(r.path), Some(json!({})), &s)
            .await;
        assert!(
            !is_step_up(st, &b),
            "{} {} ({}): {b}",
            r.method,
            r.path,
            r.op.id
        );
        checked += 1;
    }
    // Counted from the reviewed classification, which
    // `the_route_table_is_exactly_the_reviewed_classification` pins to the
    // route table: the loop above must have visited every EX and NG route.
    let reviewed = EXPECTED
        .iter()
        .filter(|(_, _, _, class, _)| matches!(*class, "EX" | "NG"))
        .count();
    assert!(
        reviewed > 0,
        "the reviewed classification names EX and NG routes"
    );
    assert_eq!(checked, reviewed, "the EX + NG mutating routes");
    assert!(h.events_of("step_up.refused").is_empty());
}

async fn empty_table_guard(State(st): State<AppState>, req: Request, next: Next) -> Response {
    scarab_server::api::step_up::guard::guard_with(&[], st, req, next).await
}

/// (g) A mutating route the table does not know is refused 500 at runtime —
/// whatever the tests missed, an unclassified route cannot run unguarded.
/// Reads still pass. This holds with step-up OFF too.
#[tokio::test]
async fn an_unclassified_mutating_route_is_refused() {
    let db = std::sync::Arc::new(InMemoryDb::new());
    let logs = std::sync::Arc::new(LogService::new(
        std::sync::Arc::new(InMemoryObjectStore::new()),
        db.clone(),
    ));
    let st = AppState::new(db, std::sync::Arc::new(FakeClock::new(0)), logs);
    let app: axum::Router = axum::Router::new()
        .route(
            "/x",
            axum::routing::post(|| async { "handled" }).get(|| async { "read" }),
        )
        .route_layer(axum::middleware::from_fn_with_state(
            st.clone(),
            empty_table_guard,
        ))
        .with_state(st);
    let call = |m: &str| {
        axum::http::Request::builder()
            .method(m)
            .uri("/x")
            .body(axum::body::Body::empty())
            .unwrap()
    };
    let resp = app.clone().oneshot(call("POST")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let resp = app.oneshot(call("GET")).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
}
