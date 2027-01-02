//! The one route list of the main API router (ADR-0073 §3; "The guard" in
//! its Implementation notes).
//!
//! Every route is registered through [`Routes`], which takes the route's
//! [`Op`] classification as an argument: no route, a GET included, can be
//! registered without naming its `&'static Op` (ADR-0086 §5: a GET names
//! the read operation of the data it exposes). So a new mutating route
//! cannot exist without saying whether it is a crown jewel, a new read
//! cannot exist without saying what it exposes, and [`route_table`] is the
//! complete, test-enumerable list the step-up guard consults at runtime. A
//! mutating request the table does not know is refused 500 by the guard
//! (fail-closed).
//!
//! There is deliberately no `.any(...)`, no `.route(...)` escape hatch and no
//! nesting: `tests/server/auth/step_up/routes.rs` scans the sources for `.route(` outside
//! this file.

use std::sync::OnceLock;

use axum::handler::Handler;
use axum::http::Method;
use axum::routing::MethodRouter;
use axum::Router;

use crate::api::cloud_identities as ci;
use crate::api::groups::member_groups as groups;
use crate::api::libraries as lib;
use crate::api::org_environments as oe;
use crate::api::policies as pol;
use crate::base::error::{check_body, check_query, BodyRules};
use crate::state::AppState;
use crate::step_up::guard::RouteEntry;
use crate::step_up::ops::{self, Op};

/// The router under construction plus its classification table, built in
/// lockstep so neither can have an entry the other lacks.
pub(crate) struct Routes {
    pub(crate) router: Router<AppState>,
    pub(crate) table: Vec<RouteEntry>,
    /// Which routes of the list this router serves: every one for the main
    /// API; for PluginApi, only those a delegated call may use.
    keep: fn(&'static str, &'static Op) -> bool,
    /// The table index of the route just added; `None` when `keep` left it
    /// out, so [`Self::strict_body`] marks nothing.
    last: Option<usize>,
}

impl Routes {
    fn new() -> Self {
        Self::keeping(|_, _| true)
    }

    /// A router that serves only the routes `keep` accepts.
    fn keeping(keep: fn(&'static str, &'static Op) -> bool) -> Self {
        Self {
            router: Router::new(),
            table: Vec::new(),
            keep,
            last: None,
        }
    }

    fn add(
        mut self,
        method: Method,
        path: &'static str,
        op: &'static Op,
        mr: MethodRouter<AppState>,
    ) -> Self {
        if !(self.keep)(path, op) {
            self.last = None;
            return self;
        }
        // axum merges method routers registered on the same path, and panics
        // on a duplicate (path, method) — so the table cannot hold one either.
        self.router = self.router.route(path, mr);
        self.table.push(RouteEntry {
            method,
            path,
            op,
            body_check: None,
            query_check: None,
            raw_body: false,
        });
        self.last = Some(self.table.len() - 1);
        self
    }

    /// The route just added reads a strict `B` body: the step-up guard
    /// checks it before a crown jewel asks for a passkey, so a body the
    /// handler refuses with 400 is 400 at once (flow audit 0.14.0 L45).
    fn strict_body<B: BodyRules>(mut self) -> Self {
        if let Some(i) = self.last {
            self.table[i].body_check = Some(check_body::<B>);
        }
        self
    }

    /// The route just added reads a strict `Q` query (it denies unknown
    /// keys): the step-up guard checks it before a crown jewel asks for a
    /// passkey, as [`Self::strict_body`] does for a body (pre-release
    /// review 0.14.0 B-6).
    fn strict_query<Q: serde::de::DeserializeOwned>(mut self) -> Self {
        if let Some(i) = self.last {
            self.table[i].query_check = Some(check_query::<Q>);
        }
        self
    }

    /// The route just added takes a body as it is ([`RouteEntry::raw_body`]).
    fn raw_body(mut self) -> Self {
        if let Some(i) = self.last {
            self.table[i].raw_body = true;
        }
        self
    }

    /// A GET names its operation like any other route: a read operation
    /// named by the data it exposes ([`ops::RUN_READ`], …), or, for the
    /// debug shell's WebSocket upgrade, a crown jewel the guard governs like
    /// a write.
    fn get<H, T>(self, path: &'static str, op: &'static Op, h: H) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        self.add(Method::GET, path, op, axum::routing::get(h))
    }

    fn post<H, T>(self, path: &'static str, op: &'static Op, h: H) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        self.add(Method::POST, path, op, axum::routing::post(h))
    }

    /// A POST whose body is refused past `limit` bytes before the handler
    /// reads it.
    fn post_limited<H, T>(self, path: &'static str, op: &'static Op, h: H, limit: usize) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        self.add(
            Method::POST,
            path,
            op,
            axum::routing::post(h).layer(axum::extract::DefaultBodyLimit::max(limit)),
        )
    }

    fn put<H, T>(self, path: &'static str, op: &'static Op, h: H) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        self.add(Method::PUT, path, op, axum::routing::put(h))
    }

    fn delete<H, T>(self, path: &'static str, op: &'static Op, h: H) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        self.add(Method::DELETE, path, op, axum::routing::delete(h))
    }

    /// An OPTIONS route: a CORS preflight a route of the same path answers
    /// itself.
    fn options<H, T>(self, path: &'static str, op: &'static Op, h: H) -> Self
    where
        H: Handler<T, AppState>,
        T: 'static,
    {
        self.add(Method::OPTIONS, path, op, axum::routing::options(h))
    }

    /// The main API router: every route of the list.
    pub(crate) fn main_router() -> Router<AppState> {
        route_list(Self::new()).router
    }

    /// The routes PluginApi serves on the broker listener (ADR-0086 §4):
    /// the public API's own routes and handlers, only those whose
    /// ApiOperation a DelegatedCallerHandle could name
    /// ([`crate::plugin::api::served`]).
    pub(crate) fn plugin_api_router() -> Router<AppState> {
        route_list(Self::keeping(crate::plugin::api::served)).router
    }

    /// The main API router's classification table.
    fn main_table() -> Vec<RouteEntry> {
        route_list(Self::new()).table
    }

    /// The PluginApi router's classification table.
    #[cfg(test)]
    pub(crate) fn plugin_api_table() -> Vec<RouteEntry> {
        route_list(Self::keeping(crate::plugin::api::served)).table
    }
}

/// Every route of the main API router with its classification. Built once.
pub fn route_table() -> &'static [RouteEntry] {
    static TABLE: OnceLock<Vec<RouteEntry>> = OnceLock::new();
    TABLE.get_or_init(Routes::main_table)
}

/// The single route list, registered on `routes`.
fn route_list(routes: Routes) -> Routes {
    use crate::api::auth::identities::{
        begin_link_identity, confirm_identity_merge, identity_merge, unlink_identity,
    };
    use crate::api::auth::login::{
        auth_providers, login, logout, oauth_callback, oauth_login_redirect, sign_in_page,
    };
    use crate::api::auth::me::me;
    use crate::api::auth::members::list_members;
    use crate::api::auth::rbac::{
        delete_binding, get_member, import_bindings, list_bindings, put_binding, search_principals,
    };
    use crate::api::auth::service_accounts as service;
    use crate::api::auth::tokens::{
        list_api_tokens, list_own_api_tokens, mint_api_token, mint_own_api_token, revoke_api_token,
        revoke_own_api_token,
    };
    use crate::api::auth::visitors::list_visitors;
    use crate::api::forge::connections::{
        assign_connection_org, connection_preflight, create_connection, delete_connection,
        github_app_info, list_connections, resync_connection,
    };
    use crate::api::forge::given_roles::org_forge_roles;
    use crate::api::forge::repos::{
        available_repos, bind_repo, list_projects, org_repos, register_repo_webhook, unbind_repo,
    };
    use crate::api::forge::webhooks::{
        forgejo_connection_webhook, forgejo_webhook, github_webhook,
    };
    use crate::api::runs::attach::{attach_step, debug_pod_step};
    use crate::api::runs::browse::{
        download_artifact, download_file_input, get_attempt_consumed, get_step_results,
        get_workspace_file, list_artifacts, list_workspace,
    };
    use crate::api::runs::create::{create_run, dispatch};
    use crate::api::runs::gates::{approve_gate, reject_gate, release_gate_external};
    use crate::api::runs::logs::{
        get_logs, get_service_logs, get_service_logs_raw, get_services, get_step_logs,
        get_step_logs_raw,
    };
    use crate::api::runs::pipelines::catalog::{list_pipelines, list_refs, pipeline_interface};
    use crate::api::runs::read::{get_events, get_run, list_repo_runs, list_runs};
    use crate::api::runs::rerun::{
        ask_anyway, cancel_run, pin_run_snapshots, rerun_plan, rerun_step, retry_step,
        unpin_run_snapshots,
    };
    use crate::api::runs::results::ingest_step_results;
    use crate::api::runs::uploads::{upload, UploadQuery};
    use crate::api::runs::{refused_runs, run_origin};
    use crate::api::secrets::{
        delete_environment, delete_secret, get_environment, list_environments, list_secrets,
        org_secret_matrix, put_environment, put_secret, secret_matrix, silence_secret_cell,
        unsilence_secret_cell,
    };
    use crate::api::step_up::ceremony;
    use crate::api::system::{about, healthz, livez, metrics, readyz};

    use crate::serve::openapi_document;

    routes
        .get("/healthz", &ops::SERVER_READ, healthz)
        .get("/livez", &ops::SERVER_READ, livez)
        .get("/readyz", &ops::SERVER_READ, readyz)
        .get("/metrics", &ops::SERVER_READ, metrics)
        .get("/openapi.json", &ops::SERVER_READ, openapi_document)
        // ADR-0086 §7: the OAuth authorization server for plugin endpoints.
        .get(
            "/.well-known/oauth-authorization-server",
            &ops::SERVER_READ,
            crate::api::plugin::oauth_server::authorization_server_metadata,
        )
        .get(
            "/.well-known/oauth-protected-resource/v1/orgs/{org}/plugin-installations/{id}/endpoints/{*endpoint_path}",
            &ops::SERVER_READ,
            crate::api::plugin::oauth_server::protected_resource_metadata,
        )
        .get(
            "/.well-known/oauth-protected-resource/v1/plugins/{org}/{label}",
            &ops::SERVER_READ,
            crate::api::plugin::oauth_server::address_protected_resource_metadata,
        )
        .post(
            "/v1/oauth/authorization-requests",
            &ops::OAUTH_AUTHORIZATION_REQUEST,
            crate::api::plugin::oauth_server::describe_authorization_request,
        )
        .post(
            "/v1/oauth/consent",
            &ops::OAUTH_CONSENT,
            crate::api::plugin::oauth_server::consent,
        )
        .post("/oauth/token", &ops::OAUTH_TOKEN, crate::api::plugin::oauth_server::token)
        .get(
            "/v1/me/connected-apps",
            &ops::ACCOUNT_READ,
            crate::api::plugin::oauth_server::list_connected_apps,
        )
        .delete(
            "/v1/me/connected-apps/{id}",
            &ops::OAUTH_GRANT_REVOKE_OWN,
            crate::api::plugin::oauth_server::revoke_connected_app,
        )
        .get(
            "/v1/orgs/{org}/oauth/client-metadata-hosts",
            &ops::SETTINGS_READ,
            crate::api::plugin::oauth_server::list_client_metadata_hosts,
        )
        .put(
            "/v1/orgs/{org}/oauth/client-metadata-hosts/{host}",
            &ops::OAUTH_CLIENT_METADATA_HOST_ADD,
            crate::api::plugin::oauth_server::put_client_metadata_host,
        )
        .delete(
            "/v1/orgs/{org}/oauth/client-metadata-hosts/{host}",
            &ops::OAUTH_CLIENT_METADATA_HOST_REMOVE,
            crate::api::plugin::oauth_server::delete_client_metadata_host,
        )
        .get(
            "/v1/orgs/{org}/oauth/loopback-redirects",
            &ops::SETTINGS_READ,
            crate::api::plugin::oauth_server::get_loopback_redirects,
        )
        .put(
            "/v1/orgs/{org}/oauth/loopback-redirects",
            &ops::OAUTH_LOOPBACK_REDIRECTS_PUT,
            crate::api::plugin::oauth_server::put_loopback_redirects,
        )
        .post("/v1/auth/login", &ops::AUTH_LOGIN, login)
        .get("/v1/auth/login", &ops::SERVER_READ, oauth_login_redirect)
        .get("/v1/auth/callback", &ops::SERVER_READ, oauth_callback)
        .get("/v1/auth/providers", &ops::SERVER_READ, auth_providers)
        .get("/v1/auth/sign-in-page", &ops::SERVER_READ, sign_in_page)
        .post("/v1/auth/logout", &ops::AUTH_LOGOUT, logout)
        .get("/v1/me", &ops::ACCOUNT_READ, me)
        .get("/v1/about", &ops::SERVER_READ, about)
        .post(
            "/v1/me/identities/link",
            &ops::IDENTITY_LINK,
            begin_link_identity,
        )
        .get(
            "/v1/me/identities/merges/{id}",
            &ops::ACCOUNT_READ,
            identity_merge,
        )
        .post(
            "/v1/me/identities/merges/{id}",
            &ops::IDENTITY_MERGE_CONFIRM,
            confirm_identity_merge,
        )
        .delete(
            "/v1/me/identities/{provider}",
            &ops::IDENTITY_UNLINK,
            unlink_identity,
        )
        // ADR-0073: the caller's passkeys and the step-up ceremony.
        .get("/v1/me/security", &ops::ACCOUNT_READ, ceremony::me_security)
        .post(
            "/v1/me/passkeys/registration/options",
            &ops::PASSKEY_ADD,
            ceremony::passkey_registration_options,
        )
        .post(
            "/v1/me/passkeys/registration",
            &ops::PASSKEY_REGISTRATION,
            ceremony::passkey_registration,
        )
        .delete(
            "/v1/me/passkeys/{id}",
            &ops::PASSKEY_REMOVE,
            ceremony::remove_passkey,
        )
        .post(
            "/v1/me/step-up/options",
            &ops::STEP_UP_OPTIONS,
            ceremony::step_up_options,
        )
        .post(
            "/v1/me/step-up",
            &ops::STEP_UP_CONFIRM,
            ceremony::step_up_confirm,
        )
        // ADR-0073 §6-§8: the OrgSecurityEventLog, StepUpConfirmationRequests,
        // and an Owner's passkey reset. (The operator break-glass has no route.)
        .get(
            "/v1/me/security/events",
            &ops::ACCOUNT_READ,
            crate::api::step_up::events::my_security_events,
        )
        // The caller's own API tokens (git-bug a4cb94f).
        .get("/v1/me/tokens", &ops::ACCOUNT_READ, list_own_api_tokens)
        .post("/v1/me/tokens", &ops::TOKEN_MINT_OWN, mint_own_api_token)
        .strict_body::<crate::api::auth::tokens::MintOwnTokenRequest>()
        .delete(
            "/v1/me/tokens/{id}",
            &ops::TOKEN_REVOKE_OWN,
            revoke_own_api_token,
        )
        // Login sessions: one's own others, and all of one person's.
        .delete(
            "/v1/me/sessions/others",
            &ops::SESSIONS_END_OWN,
            crate::api::auth::end_sessions::end_my_other_sessions,
        )
        .delete(
            "/v1/principals/{id}/sessions",
            &ops::SESSIONS_END,
            crate::api::auth::end_sessions::end_sessions_of_person,
        )
        // Ending a person's access to the install, and giving it back
        // (ADR-0111 §3).
        .get(
            "/v1/principals/{id}/access",
            &ops::ACCESS_READ,
            crate::api::auth::access::removal::person_access,
        )
        .delete(
            "/v1/principals/{id}/access",
            &ops::PERSON_REMOVE,
            crate::api::auth::access::removal::remove_person,
        )
        .post(
            "/v1/principals/{id}/access/restore",
            &ops::PERSON_RESTORE,
            crate::api::auth::access::removal::restore_person,
        )
        .get(
            "/v1/removed-people",
            &ops::ACCESS_READ,
            crate::api::auth::access::removal::removed_people,
        )
        .get(
            "/v1/access-review",
            &ops::ACCESS_REVIEW_READ,
            crate::api::auth::access::review::access_review,
        )
        .get(
            "/v1/orgs/{org}/repository-differences",
            &ops::REPOSITORY_DIFFERENCES_READ,
            crate::api::org_environments::repository_differences::repository_differences,
        )
        .strict_query::<crate::api::org_environments::repository_differences::DifferencesQuery>()
        // The roles people hold on all orgs (ADR-0111 §2).
        .put(
            "/v1/all-orgs-roles/{id}",
            &ops::ALL_ORGS_ROLE_GRANT,
            crate::api::auth::all_orgs::put_all_orgs_role,
        )
        .delete(
            "/v1/all-orgs-roles/{id}",
            &ops::ALL_ORGS_ROLE_REVOKE,
            crate::api::auth::all_orgs::delete_all_orgs_role,
        )
        .get(
            "/v1/sign-ins",
            &ops::SECURITY_READ,
            crate::api::auth::sign_ins::sign_ins,
        )
        .get(
            "/v1/security/events",
            &ops::SECURITY_READ,
            crate::api::step_up::events::security_events,
        )
        .get(
            "/v1/orgs/{org}/security/events",
            &ops::SECURITY_READ,
            crate::api::step_up::events::org_security_events,
        )
        .get(
            "/v1/orgs/{org}/security/summary",
            &ops::SECURITY_READ,
            crate::api::step_up::events::org_security_summary,
        )
        // An org's leak check limits: Admins read them, Owners change them.
        .get(
            "/v1/orgs/{org}/security/leak-checks",
            &ops::SECURITY_READ,
            crate::api::secrets::secret_match::get_leak_check_limits,
        )
        .put(
            "/v1/orgs/{org}/security/leak-checks",
            &ops::LEAK_CHECK_LIMITS_PUT,
            crate::api::secrets::secret_match::put_leak_check_limits,
        )
        // An org's Fork Run approval setting (ADR-0086 §9): members read
        // it, admins change it from a browser.
        .get(
            "/v1/orgs/{org}/security/fork-run-approval",
            &ops::SETTINGS_READ,
            crate::api::runs::fork_run_approval::get_fork_run_approval,
        )
        .put(
            "/v1/orgs/{org}/security/fork-run-approval",
            &ops::FORK_RUN_APPROVAL_PUT,
            crate::api::runs::fork_run_approval::put_fork_run_approval,
        )
        // An org's member groups (ADR-0098): members read them, admins
        // change them.
        .get(
            "/v1/orgs/{org}/groups",
            &ops::SETTINGS_READ,
            groups::list_groups,
        )
        .post(
            "/v1/orgs/{org}/groups",
            &ops::MEMBER_GROUP_CREATE,
            groups::create_group,
        )
        .put(
            "/v1/orgs/{org}/groups/{id}",
            &ops::MEMBER_GROUP_RENAME,
            groups::rename_group,
        )
        .delete(
            "/v1/orgs/{org}/groups/{id}",
            &ops::MEMBER_GROUP_DELETE,
            groups::delete_group,
        )
        .post(
            "/v1/orgs/{org}/groups/{id}/members",
            &ops::MEMBER_GROUP_MEMBER_ADD,
            groups::add_group_members,
        )
        .delete(
            "/v1/orgs/{org}/groups/{id}/members/{principal}",
            &ops::MEMBER_GROUP_MEMBER_REMOVE,
            groups::remove_group_member,
        )
        // An org's service accounts (ADR-0110): admins read and change them.
        .get(
            "/v1/orgs/{org}/service-accounts",
            &ops::ACCESS_READ,
            service::list_service_accounts,
        )
        .post(
            "/v1/orgs/{org}/service-accounts",
            &ops::SERVICE_ACCOUNT_CREATE,
            service::create_service_account,
        )
        .delete(
            "/v1/orgs/{org}/service-accounts/{id}",
            &ops::SERVICE_ACCOUNT_DELETE,
            service::delete_service_account,
        )
        .put(
            "/v1/orgs/{org}/service-accounts/{id}/contact",
            &ops::SERVICE_ACCOUNT_CONTACT_PUT,
            service::put_service_account_contact,
        )
        .put(
            "/v1/orgs/{org}/service-accounts/{id}/roles",
            &ops::SERVICE_ACCOUNT_ROLE_GIVE,
            service::give_service_account_role,
        )
        .delete(
            "/v1/orgs/{org}/service-accounts/{id}/roles",
            &ops::SERVICE_ACCOUNT_ROLE_REMOVE,
            service::remove_service_account_role,
        )
        .post(
            "/v1/orgs/{org}/service-accounts/{id}/disable",
            &ops::SERVICE_ACCOUNT_DISABLE,
            service::disable_service_account,
        )
        .post(
            "/v1/orgs/{org}/service-accounts/{id}/enable",
            &ops::SERVICE_ACCOUNT_ENABLE,
            service::enable_service_account,
        )
        .post(
            "/v1/orgs/{org}/service-accounts/{id}/tokens",
            &ops::SERVICE_ACCOUNT_TOKEN_MINT,
            service::mint_service_account_token,
        )
        // The forge teams approvers may name.
        .get(
            "/v1/orgs/{org}/forge-teams",
            &ops::SETTINGS_READ,
            crate::api::groups::forge_groups::list_forge_teams,
        )
        .get(
            "/v1/orgs/{org}/forge-groups",
            &ops::SETTINGS_READ,
            crate::api::groups::forge_groups::list_forge_groups,
        )
        .post(
            "/v1/orgs/{org}/forge-groups",
            &ops::FORGE_GROUP_ADD,
            crate::api::groups::forge_groups::add_forge_group,
        )
        // Diagnoses and their Repairs (git-bug 38f1443): org admins read
        // them, and repair one with a passkey each time.
        .get(
            "/v1/orgs/{org}/diagnoses",
            &ops::SETTINGS_READ,
            crate::api::repairs::list_diagnoses,
        )
        .get(
            "/v1/orgs/{org}/diagnoses/{id}",
            &ops::SETTINGS_READ,
            crate::api::repairs::get_diagnosis,
        )
        .post(
            "/v1/orgs/{org}/diagnoses/{id}/repair",
            &ops::DIAGNOSIS_REPAIR,
            crate::api::repairs::repair_diagnosis,
        )
        .strict_body::<crate::api::repairs::RepairRequest>()
        .post(
            "/v1/orgs/{org}/diagnoses/moves",
            &ops::DIAGNOSIS_MOVE_CHECK,
            crate::api::repairs::connection_move::check_move,
        )
        .strict_body::<crate::api::repairs::MoveRequest>()
        // The moves of many Projects at once (git-bug cab52ae): checked a
        // page at a time, repaired with one passkey for the Projects named.
        .post(
            "/v1/orgs/{org}/diagnoses/bulk-moves",
            &ops::DIAGNOSIS_MOVES_CHECK,
            crate::api::repairs::bulk_moves::check_moves,
        )
        .strict_body::<crate::api::repairs::CheckMovesRequest>()
        .post(
            "/v1/orgs/{org}/diagnoses/bulk-moves/repair",
            &ops::DIAGNOSIS_MOVES_REPAIR,
            crate::api::repairs::bulk_moves::repair_moves,
        )
        .strict_body::<crate::api::repairs::RepairMovesRequest>()
        .post(
            "/v1/orgs/{org}/members/{id}/passkeys/reset",
            &ops::PASSKEY_RESET,
            crate::api::step_up::admin::reset_member_passkeys,
        )
        .get(
            "/v1/step-up/requests/{id}",
            &ops::ACCOUNT_READ,
            crate::api::step_up::requests::get_request,
        )
        .post(
            "/v1/step-up/requests/{id}/options",
            &ops::STEP_UP_REQUEST_OPTIONS,
            crate::api::step_up::requests::request_options,
        )
        .post(
            "/v1/step-up/requests/{id}/confirm",
            &ops::STEP_UP_REQUEST_CONFIRM,
            crate::api::step_up::requests::confirm_request,
        )
        .get("/v1/orgs/{org}/bindings", &ops::ACCESS_READ, list_bindings)
        .put("/v1/orgs/{org}/bindings", &ops::BINDING_PUT, put_binding)
        .strict_body::<crate::api::auth::rbac::BindingRequest>()
        .delete(
            "/v1/orgs/{org}/bindings",
            &ops::BINDING_DELETE,
            delete_binding,
        )
        .strict_query::<crate::api::auth::rbac::BindingQuery>()
        .get(
            "/v1/orgs/{org}/principals",
            &ops::ACCESS_READ,
            search_principals,
        )
        .get("/v1/orgs/{org}/members", &ops::ACCESS_READ, list_members)
        .get("/v1/orgs/{org}/forge-roles", &ops::ACCESS_READ, org_forge_roles)
        .get("/v1/orgs/{org}/members/{id}", &ops::ACCESS_READ, get_member)
        .get("/v1/orgs/{org}/visitors", &ops::ACCESS_READ, list_visitors)
        .get("/v1/orgs/{org}/tokens", &ops::ACCESS_READ, list_api_tokens)
        .post("/v1/orgs/{org}/tokens", &ops::TOKEN_MINT, mint_api_token)
        .strict_body::<crate::api::auth::tokens::MintTokenRequest>()
        .delete(
            "/v1/orgs/{org}/tokens/{id}",
            &ops::TOKEN_REVOKE,
            revoke_api_token,
        )
        .post(
            "/v1/repos/{org}/{repo}/bindings/import",
            &ops::BINDINGS_IMPORT,
            import_bindings,
        )
        .strict_body::<crate::api::auth::rbac::ImportBindingsRequest>()
        .get("/v1/repos", &ops::REPO_READ, list_projects)
        .get(
            "/v1/repos/{org}/{repo}/runs",
            &ops::RUN_READ,
            list_repo_runs,
        )
        .get(
            "/v1/repos/{org}/{repo}/pipelines/recent-runs",
            &ops::RUN_READ,
            crate::api::runs::pipelines::recent::recent_runs,
        )
        .get(
            "/v1/repos/{org}/{repo}/refused-runs",
            &ops::RUN_READ,
            refused_runs::list_refused_runs,
        )
        .get(
            "/v1/repos/{org}/{repo}/schedules",
            &ops::REPO_READ,
            crate::api::schedules::list_schedules,
        )
        .post("/v1/runs", &ops::RUN_CREATE, create_run)
        .get("/v1/runs", &ops::RUN_READ, list_runs)
        .get(
            "/v1/gates/waiting",
            &ops::RUN_READ,
            crate::api::runs::gate_lists::list_waiting_gates,
        )
        .get(
            "/v1/gates/failed",
            &ops::RUN_READ,
            crate::api::runs::gate_lists::list_failed_gates,
        )
        .get("/v1/runs/{id}", &ops::RUN_READ, get_run)
        .get("/v1/runs/{id}/events", &ops::RUN_READ, get_events)
        .get("/v1/runs/{id}/logs", &ops::STEP_LOGS_READ, get_logs)
        .post(
            "/v1/runs/{id}/steps/{step}/rerun",
            &ops::STEP_RERUN,
            rerun_step,
        )
        // Deprecated alias for pre-rename callers (restart→rerun, 2026-07-23):
        // same handler, intentionally NOT in the OpenAPI surface.
        .post(
            "/v1/runs/{id}/steps/{step}/restart",
            &ops::STEP_RERUN,
            rerun_step,
        )
        .post(
            "/v1/runs/{id}/steps/{step}/retry",
            &ops::STEP_RETRY,
            retry_step,
        )
        // The rerun PREVIEW (ADR-0061 s5): what the rerun would actually execute,
        // read before the button is pressed so a widened scope is never a surprise.
        .get(
            "/v1/runs/{id}/steps/{step}/rerun-plan",
            &ops::RUN_READ,
            rerun_plan,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/origin",
            &ops::RUN_READ,
            run_origin::get_step_origin,
        )
        .get(
            "/v1/runs/{id}/manifest",
            &ops::RUN_READ,
            run_origin::get_run_manifest,
        )
        // The manual Workspace-Snapshot pin (ADR-0061 s5) — one resource, two
        // verbs, because pin and unpin are the same fact in two states.
        .post(
            "/v1/runs/{id}/snapshots-pin",
            &ops::SNAPSHOTS_PIN,
            pin_run_snapshots,
        )
        .delete(
            "/v1/runs/{id}/snapshots-pin",
            &ops::SNAPSHOTS_UNPIN,
            unpin_run_snapshots,
        )
        .post("/v1/runs/{id}/cancel", &ops::RUN_CANCEL, cancel_run)
        .post(
            "/v1/runs/{id}/file-deletions",
            &ops::RUN_FILES_DELETE,
            crate::api::runs::file_deletions::delete_run_files,
        )
        .get(
            "/v1/runs/{id}/file-deletions",
            &ops::RUN_READ,
            crate::api::runs::file_deletions::list_file_deletions,
        )
        .get(
            "/v1/runs/{id}/file-deletions/preview",
            &ops::RUN_READ,
            crate::api::runs::file_deletions::preview_file_deletion,
        )
        .get(
            "/v1/runs/{id}/artifacts",
            &ops::RUN_ARTIFACTS_READ,
            list_artifacts,
        )
        .get(
            "/v1/runs/{id}/artifacts/{*name}",
            &ops::RUN_ARTIFACTS_READ,
            download_artifact,
        )
        .get(
            "/v1/runs/{id}/params/{name}/file",
            &ops::RUN_FILES_READ,
            download_file_input,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/logs",
            &ops::STEP_LOGS_READ,
            get_step_logs,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/logs/raw",
            &ops::STEP_LOGS_READ,
            get_step_logs_raw,
        )
        .get("/v1/runs/{id}/services", &ops::RUN_READ, get_services)
        .get(
            "/v1/runs/{id}/services/{service}/logs",
            &ops::STEP_LOGS_READ,
            get_service_logs,
        )
        .get(
            "/v1/runs/{id}/services/{service}/logs/raw",
            &ops::STEP_LOGS_READ,
            get_service_logs_raw,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/attach",
            &ops::STEP_ATTACH,
            attach_step,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/debug-pod",
            &ops::STEP_DEBUG_POD,
            debug_pod_step,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/workspace",
            &ops::STEP_WORKSPACE_READ,
            list_workspace,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/workspace/file",
            &ops::STEP_WORKSPACE_READ,
            get_workspace_file,
        )
        .post(
            "/v1/runs/{id}/gates/{step}/approve",
            &ops::GATE_APPROVE,
            approve_gate,
        )
        .post(
            "/v1/runs/{id}/gates/{step}/reject",
            &ops::GATE_REJECT,
            reject_gate,
        )
        .post(
            "/v1/runs/{id}/gates/{step}/release",
            &ops::GATE_RELEASE,
            release_gate_external,
        )
        // Ask anyway re-arms a gate its `skip_when` skipped: a Rerun of the
        // gate, so it is the Rerun operation.
        .post(
            "/v1/runs/{id}/gates/{step}/ask-anyway",
            &ops::STEP_RERUN,
            ask_anyway,
        )
        .get(
            "/v1/runs/{id}/steps/{step}/results",
            &ops::RUN_READ,
            get_step_results,
        )
        .post(
            "/v1/runs/{id}/steps/{step}/results",
            &ops::STEP_RESULTS,
            ingest_step_results,
        )
        .raw_body()
        .get(
            "/v1/runs/{id}/steps/{step}/consumed",
            &ops::RUN_READ,
            get_attempt_consumed,
        )
        .post("/v1/secrets", &ops::SECRET_PUT, put_secret)
        .strict_body::<crate::api::secrets::PutSecretRequest>()
        .get("/v1/secrets", &ops::SECRET_NAMES_READ, list_secrets)
        .delete("/v1/secrets", &ops::SECRET_DELETE, delete_secret)
        .strict_query::<crate::api::secrets::SecretScopeQuery>()
        .get(
            "/v1/orgs/{org}/cloud-identities",
            &ops::SETTINGS_READ,
            ci::list_cloud_identities,
        )
        .strict_query::<ci::CloudIdentityScopeQuery>()
        .post(
            "/v1/orgs/{org}/cloud-identities",
            &ops::CLOUD_IDENTITY_CREATE,
            ci::create_cloud_identity,
        )
        .strict_body::<ci::CreateCloudIdentityRequest>()
        .get(
            "/v1/orgs/{org}/cloud-identities/plugins",
            &ops::SETTINGS_READ,
            ci::plugins::list_cloud_identity_plugins,
        )
        .strict_query::<ci::plugins::CloudIdentityPluginsQuery>()
        .get(
            "/v1/orgs/{org}/cloud-identities/{id}",
            &ops::SETTINGS_READ,
            ci::get_cloud_identity,
        )
        .put(
            "/v1/orgs/{org}/cloud-identities/{id}",
            &ops::CLOUD_IDENTITY_UPDATE,
            ci::update_cloud_identity,
        )
        .strict_body::<ci::UpdateCloudIdentityRequest>()
        .delete(
            "/v1/orgs/{org}/cloud-identities/{id}",
            &ops::CLOUD_IDENTITY_DELETE,
            ci::delete_cloud_identity,
        )
        .get(
            "/v1/cloud-identities/trust",
            &ops::SETTINGS_READ,
            ci::cloud_identity_trust,
        )
        .get(
            "/v1/repos/{org}/{repo}/environments",
            &ops::SETTINGS_READ,
            list_environments,
        )
        .put(
            "/v1/repos/{org}/{repo}/environments/{name}",
            &ops::ENV_LEGACY_PUT,
            put_environment,
        )
        .get(
            "/v1/repos/{org}/{repo}/environments/{name}",
            &ops::SETTINGS_READ,
            get_environment,
        )
        .delete(
            "/v1/repos/{org}/{repo}/environments/{name}",
            &ops::ENV_LEGACY_DELETE,
            delete_environment,
        )
        .get(
            "/v1/orgs/{org}/environments",
            &ops::SETTINGS_READ,
            oe::list_org_environments,
        )
        .get(
            "/v1/orgs/{org}/secrets/orphaned",
            &ops::SECRET_NAMES_READ,
            oe::delete::list_orphaned_secrets,
        )
        .get(
            "/v1/orgs/{org}/secrets/matrix",
            &ops::SECRET_NAMES_READ,
            org_secret_matrix,
        )
        .post(
            "/v1/orgs/{org}/secrets/match",
            &ops::SECRET_MATCH,
            crate::api::secrets::secret_match::org_secret_match,
        )
        // It compares the text and stores none of it.
        .raw_body()
        .put(
            "/v1/orgs/{org}/environments/{env}",
            &ops::ENVIRONMENT_PUT,
            oe::put_org_environment,
        )
        .get(
            "/v1/orgs/{org}/environments/{env}",
            &ops::SETTINGS_READ,
            oe::get_org_environment,
        )
        .delete(
            "/v1/orgs/{org}/environments/{env}",
            &ops::ENVIRONMENT_DELETE,
            oe::delete::delete_org_environment,
        )
        .strict_query::<oe::delete::DeleteOrgEnvironmentQuery>()
        .post(
            "/v1/orgs/{org}/environments/{env}/duplicate",
            &ops::ENVIRONMENT_DUPLICATE,
            oe::duplicate::duplicate_org_environment,
        )
        .strict_body::<oe::duplicate::DuplicateOrgEnvironmentRequest>()
        .post(
            "/v1/orgs/{org}/environments/{env}/approvers/confirm",
            &ops::ENVIRONMENT_APPROVER_CONFIRM,
            oe::chart_approvers::confirm_environment_approver,
        )
        .get(
            "/v1/orgs/{org}/environments/{env}/maintainers",
            &ops::ACCESS_READ,
            oe::maintainers::list_environment_maintainers,
        )
        .post(
            "/v1/orgs/{org}/environments/{env}/maintainers",
            &ops::ENVIRONMENT_MAINTAINER_GRANT,
            oe::maintainers::grant_environment_maintainer,
        )
        .delete(
            "/v1/orgs/{org}/environments/{env}/maintainers/{principal}",
            &ops::ENVIRONMENT_MAINTAINER_REVOKE,
            oe::maintainers::revoke_environment_maintainer,
        )
        .put(
            "/v1/orgs/{org}/environments/{env}/eligibility",
            &ops::ELIGIBILITY_PUT,
            oe::governance::put_environment_eligibility,
        )
        .get(
            "/v1/orgs/{org}/environments/{env}/eligibility",
            &ops::SETTINGS_READ,
            oe::governance::get_environment_eligibility,
        )
        .put(
            "/v1/orgs/{org}/environments/{env}/protection",
            &ops::PROTECTION_PUT,
            oe::governance::put_environment_protection,
        )
        .get(
            "/v1/orgs/{org}/environments/{env}/protection",
            &ops::SETTINGS_READ,
            oe::governance::get_environment_protection,
        )
        .get(
            "/v1/orgs/{org}/environments/{env}/projects",
            &ops::SETTINGS_READ,
            oe::governance::list_environment_projects,
        )
        .put(
            "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
            &ops::OVERLAY_PUT,
            oe::governance::put_environment_project_overlay,
        )
        .get(
            "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
            &ops::SETTINGS_READ,
            oe::governance::get_environment_project_overlay,
        )
        .delete(
            "/v1/orgs/{org}/environments/{env}/projects/{project}/overlay",
            &ops::OVERLAY_DELETE,
            oe::governance::delete_environment_project_overlay,
        )
        .put(
            "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
            &ops::PRIVILEGE_GRANT_PUT,
            oe::governance::put_environment_project_privilege_grant,
        )
        .get(
            "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
            &ops::SETTINGS_READ,
            oe::governance::get_environment_project_privilege_grant,
        )
        .delete(
            "/v1/orgs/{org}/environments/{env}/projects/{project}/privilege-grant",
            &ops::PRIVILEGE_GRANT_DELETE,
            oe::governance::delete_environment_project_privilege_grant,
        )
        // ADR-0075: org Policies, Project typed settings, decisions, the test API.
        .get(
            "/v1/orgs/{org}/policies",
            &ops::SETTINGS_READ,
            pol::list_org_policies,
        )
        .post(
            "/v1/orgs/{org}/policies",
            &ops::POLICY_CREATE,
            pol::create_org_policy,
        )
        .get(
            "/v1/orgs/{org}/policies/{id}",
            &ops::SETTINGS_READ,
            pol::get_org_policy,
        )
        .put(
            "/v1/orgs/{org}/policies/{id}",
            &ops::POLICY_UPDATE,
            pol::update_org_policy,
        )
        .delete(
            "/v1/orgs/{org}/policies/{id}",
            &ops::POLICY_DELETE,
            pol::delete_org_policy,
        )
        .get(
            "/v1/orgs/{org}/policies/{id}/versions",
            &ops::SETTINGS_READ,
            pol::list_org_policy_versions,
        )
        .get(
            "/v1/orgs/{org}/project-policies",
            &ops::SETTINGS_READ,
            pol::list_org_project_policies,
        )
        .get(
            "/v1/orgs/{org}/projects/{project}/policies",
            &ops::SETTINGS_READ,
            pol::list_project_policies,
        )
        .post(
            "/v1/orgs/{org}/projects/{project}/policies",
            &ops::PROJECT_POLICY_CREATE,
            pol::create_project_policy,
        )
        .get(
            "/v1/orgs/{org}/projects/{project}/policies/{id}",
            &ops::SETTINGS_READ,
            pol::get_project_policy,
        )
        .put(
            "/v1/orgs/{org}/projects/{project}/policies/{id}",
            &ops::PROJECT_POLICY_UPDATE,
            pol::update_project_policy,
        )
        .delete(
            "/v1/orgs/{org}/projects/{project}/policies/{id}",
            &ops::PROJECT_POLICY_DELETE,
            pol::delete_project_policy,
        )
        .get(
            "/v1/orgs/{org}/projects/{project}/policies/{id}/versions",
            &ops::SETTINGS_READ,
            pol::list_project_policy_versions,
        )
        .post(
            "/v1/orgs/{org}/policies/check",
            &ops::POLICY_CHECK,
            pol::check::check_org_policy,
        )
        .post(
            "/v1/orgs/{org}/policies/import/plan",
            &ops::POLICY_IMPORT_PLAN,
            pol::import::plan_org_policy_import,
        )
        .post(
            "/v1/orgs/{org}/policy-test",
            &ops::POLICY_TEST,
            pol::dry_run::policy_test,
        )
        .post(
            "/v1/orgs/{org}/policy-test/replay",
            &ops::POLICY_REPLAY,
            pol::replay::policy_test_replay,
        )
        .get(
            "/v1/orgs/{org}/policy-decisions",
            &ops::SETTINGS_READ,
            pol::list_org_policy_decisions,
        )
        .get(
            "/v1/orgs/{org}/policy-decisions/counts",
            &ops::SETTINGS_READ,
            pol::org_policy_decision_counts,
        )
        .get(
            "/v1/policy-checkpoints",
            &ops::SETTINGS_READ,
            pol::check::list_policy_checkpoints,
        )
        .get(
            "/v1/runs/{id}/policy-decisions",
            &ops::RUN_READ,
            pol::list_run_policy_decisions,
        )
        // ADR-0076: org-installed libraries, yanks, trusted sources.
        .get(
            "/v1/orgs/{org}/libraries",
            &ops::SETTINGS_READ,
            lib::list_libraries,
        )
        .get(
            "/v1/orgs/{org}/library-installations/{id}",
            &ops::SETTINGS_READ,
            lib::get_library_installation,
        )
        .get(
            "/v1/orgs/{org}/library-yanks/{hash}/impact",
            &ops::SETTINGS_READ,
            lib::get_yank_impact,
        )
        .post(
            "/v1/orgs/{org}/libraries/fetch",
            &ops::LIBRARY_FETCH,
            lib::fetch_library,
        )
        .post(
            "/v1/orgs/{org}/library-installations",
            &ops::LIBRARY_INSTALL,
            lib::install_library,
        )
        .delete(
            "/v1/orgs/{org}/library-installations/{id}",
            &ops::LIBRARY_REMOVE,
            lib::remove_library,
        )
        .post(
            "/v1/orgs/{org}/library-yanks",
            &ops::LIBRARY_YANK,
            lib::yank_library,
        )
        .delete(
            "/v1/orgs/{org}/library-yanks/{hash}",
            &ops::LIBRARY_UNYANK,
            lib::unyank_library,
        )
        .post(
            "/v1/orgs/{org}/library-trust",
            &ops::LIBRARY_TRUST,
            lib::trust_library_source,
        )
        .strict_body::<lib::TrustSourceRequest>()
        .delete(
            "/v1/orgs/{org}/library-trust",
            &ops::LIBRARY_UNTRUST,
            lib::untrust_library_source,
        )
        .put(
            "/v1/orgs/{org}/library-cloud-identities",
            &ops::LIBRARY_IDENTITY_CHOOSE,
            lib::choose_library_identity,
        )
        .strict_body::<lib::ChooseLibraryIdentityRequest>()
        .delete(
            "/v1/orgs/{org}/library-cloud-identities",
            &ops::LIBRARY_IDENTITY_CLEAR,
            lib::clear_library_identity,
        )
        .post(
            "/v1/orgs/{org}/plugin-fetch",
            &ops::PLUGIN_FETCH,
            crate::api::plugin::admin::fetch_plugin_manifest,
        )
        .get(
            "/v1/orgs/{org}/plugins",
            &ops::SETTINGS_READ,
            crate::api::plugin::admin::list_plugins,
        )
        .get(
            "/v1/orgs/{org}/gates",
            &ops::RUN_READ,
            crate::api::plugin::gates::list_pending_gates,
        )
        .post(
            "/v1/orgs/{org}/plugins",
            &ops::PLUGIN_INSTALL,
            crate::api::plugin::admin::install_plugin,
        )
        .strict_body::<crate::api::plugin::admin::InstallPluginRequest>()
        .get(
            "/v1/orgs/{org}/plugins/{name}",
            &ops::SETTINGS_READ,
            crate::api::plugin::admin::get_plugin,
        )
        // Framed plugin UI: the web UI mints a frame session; the frame's
        // static files carry no credential, its data calls (`api/...`) the
        // session's token as a Bearer, never a cookie.
        .post(
            "/v1/runs/{id}/plugin-frames",
            &ops::PLUGIN_FRAME_MINT,
            crate::api::plugin::frame::mint_plugin_frame,
        )
        .get(
            "/v1/plugin-frames/{installation_id}/{*path}",
            &ops::SERVER_READ,
            crate::api::plugin::frame::plugin_frame,
        )
        .options(
            "/v1/plugin-frames/{installation_id}/{*path}",
            &ops::PLUGIN_FRAME_PREFLIGHT,
            crate::api::plugin::frame::plugin_frame_preflight,
        )
        // ADR-0086 §1: a plugin's endpoint, authenticated by the caller's
        // `oauth` token for it (`plugin_endpoint`).
        .post_limited(
            "/v1/orgs/{org}/plugin-installations/{id}/endpoints/{*endpoint_path}",
            &ops::PLUGIN_ENDPOINT,
            crate::api::plugin::endpoint::plugin_endpoint,
            crate::plugin::endpoint::MAX_ENDPOINT_REQUEST_BYTES,
        )
        .raw_body()
        // ADR-0102: the same endpoint at the address an org admin gave it.
        .post_limited(
            "/v1/plugins/{org}/{label}",
            &ops::PLUGIN_ENDPOINT,
            crate::api::plugin::endpoint::addressed_plugin_endpoint,
            crate::plugin::endpoint::MAX_ENDPOINT_REQUEST_BYTES,
        )
        .raw_body()
        .get(
            "/v1/orgs/{org}/plugin-addresses",
            &ops::SETTINGS_READ,
            crate::api::plugin::addresses::list_plugin_addresses,
        )
        .put(
            "/v1/orgs/{org}/plugin-addresses/{label}",
            &ops::PLUGIN_ADDRESS_SET,
            crate::api::plugin::addresses::set_plugin_address,
        )
        .post(
            "/v1/orgs/{org}/plugin-addresses/{label}/stop",
            &ops::PLUGIN_ADDRESS_STOP,
            crate::api::plugin::addresses::stop_plugin_address,
        )
        .get(
            "/v1/orgs/{org}/plugin-installations/{id}",
            &ops::SETTINGS_READ,
            crate::api::plugin::admin::get_plugin_by_id,
        )
        .delete(
            "/v1/orgs/{org}/plugins/{name}",
            &ops::PLUGIN_UNINSTALL,
            crate::api::plugin::admin::uninstall_plugin,
        )
        .post(
            "/v1/orgs/{org}/plugins/{name}/kill",
            &ops::PLUGIN_KILL,
            crate::api::plugin::admin::kill_plugin,
        )
        .post(
            "/v1/orgs/{org}/plugins/{name}/enable",
            &ops::PLUGIN_ENABLE,
            crate::api::plugin::admin::enable_plugin,
        )
        .post(
            "/v1/orgs/{org}/plugins/{name}/upgrade-fetch",
            &ops::PLUGIN_UPGRADE_FETCH,
            crate::api::plugin::admin::fetch_plugin_upgrade,
        )
        .post(
            "/v1/orgs/{org}/plugins/{name}/upgrade",
            &ops::PLUGIN_UPGRADE,
            crate::api::plugin::admin::upgrade_plugin,
        )
        .put(
            "/v1/orgs/{org}/plugins/{name}/storage",
            &ops::PLUGIN_STORAGE_PUT,
            crate::api::plugin::admin::put_plugin_storage,
        )
        .delete(
            "/v1/orgs/{org}/plugins/{name}/storage",
            &ops::PLUGIN_STORAGE_DELETE,
            crate::api::plugin::admin::delete_plugin_storage,
        )
        .get(
            "/v1/orgs/{org}/plugins/{name}/connections",
            &ops::SETTINGS_READ,
            crate::api::plugin::admin::connections::list_plugin_connections,
        )
        .get(
            "/v1/orgs/{org}/plugins/{name}/broker-journal",
            &ops::SECURITY_READ,
            crate::api::plugin::admin::plugin_broker_journal,
        )
        .put(
            "/v1/orgs/{org}/plugins/{name}/connections/{slot}",
            &ops::PLUGIN_CONNECTION_PUT,
            crate::api::plugin::admin::connections::put_plugin_connection,
        )
        .strict_body::<crate::api::plugin::admin::PutPluginConnectionRequest>()
        .delete(
            "/v1/orgs/{org}/plugins/{name}/connections/{slot}",
            &ops::PLUGIN_CONNECTION_DELETE,
            crate::api::plugin::admin::connections::delete_plugin_connection,
        )
        // A named connection in a slot (ADR 0097 §5): the same operations,
        // so the same step-up, over a path that names the connection.
        .put(
            "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
            &ops::PLUGIN_CONNECTION_PUT,
            crate::api::plugin::admin::connections::put_plugin_slot_connection,
        )
        .strict_body::<crate::api::plugin::admin::PutPluginConnectionRequest>()
        .delete(
            "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}",
            &ops::PLUGIN_CONNECTION_DELETE,
            crate::api::plugin::admin::connections::delete_plugin_slot_connection,
        )
        // ADR 0097 §7: suspending tightens (no step-up); resuming is the
        // inverse, as re-enabling a killed plugin is.
        .post(
            "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/suspend",
            &ops::PLUGIN_CONNECTION_SUSPEND,
            crate::api::plugin::admin::connections::suspend_plugin_connection,
        )
        .post(
            "/v1/orgs/{org}/plugins/{name}/slots/{slot}/connections/{connection}/resume",
            &ops::PLUGIN_CONNECTION_RESUME,
            crate::api::plugin::admin::connections::resume_plugin_connection,
        )
        .get(
            "/v1/orgs/{org}/plugins/{name}/open-waits",
            &ops::SETTINGS_READ,
            crate::api::plugin::admin::waits::list_plugin_open_waits,
        )
        .get(
            "/v1/orgs/{org}/plugins/{name}/links",
            &ops::SETTINGS_READ,
            crate::api::plugin::admin::links::list_plugin_links,
        )
        .put(
            "/v1/orgs/{org}/plugins/{name}/links/{slot}",
            &ops::PLUGIN_LINK_PUT,
            crate::api::plugin::admin::links::put_plugin_link,
        )
        .delete(
            "/v1/orgs/{org}/plugins/{name}/links/{slot}",
            &ops::PLUGIN_LINK_DELETE,
            crate::api::plugin::admin::links::delete_plugin_link,
        )
        // A link per connection (ADR 0097 §11): the same operations.
        .put(
            "/v1/orgs/{org}/plugins/{name}/links/{slot}/connections/{connection}",
            &ops::PLUGIN_LINK_PUT,
            crate::api::plugin::admin::links::put_plugin_link_connection,
        )
        .delete(
            "/v1/orgs/{org}/plugins/{name}/links/{slot}/connections/{connection}",
            &ops::PLUGIN_LINK_DELETE,
            crate::api::plugin::admin::links::delete_plugin_link_connection,
        )
        .get("/v1/connections", &ops::SETTINGS_READ, list_connections)
        .post(
            "/v1/connections",
            &ops::CONNECTION_CREATE,
            create_connection,
        )
        .strict_body::<crate::api::forge::connections::CreateConnectionRequest>()
        .delete(
            "/v1/connections/{id}",
            &ops::CONNECTION_DELETE,
            delete_connection,
        )
        .strict_query::<crate::api::forge::connections::DeleteConnectionQuery>()
        .put(
            "/v1/connections/{id}/org",
            &ops::CONNECTION_ASSIGN_ORG,
            assign_connection_org,
        )
        .strict_body::<crate::api::forge::connections::AssignConnectionOrgRequest>()
        .post(
            "/v1/connections/{id}/resync",
            &ops::CONNECTION_RESYNC,
            resync_connection,
        )
        .get(
            "/v1/connections/{id}/preflight",
            &ops::SETTINGS_READ,
            connection_preflight,
        )
        .get(
            "/v1/connections/{id}/installation",
            &ops::SETTINGS_READ,
            crate::api::forge::connections::connection_installation,
        )
        .get(
            "/v1/forges/github/app",
            &ops::SETTINGS_READ,
            github_app_info,
        )
        // GitHub Apps an org registers (git-bug 0765b19): members read
        // them, admins register, rotate and remove them with a passkey.
        .get(
            "/v1/orgs/{org}/github-apps",
            &ops::SETTINGS_READ,
            crate::api::forge::github_apps::list_github_apps,
        )
        .post(
            "/v1/orgs/{org}/github-apps",
            &ops::GITHUB_APP_REGISTER,
            crate::api::forge::github_apps::register_github_app,
        )
        .strict_body::<crate::api::forge::github_apps::RegisterGithubAppRequest>()
        .put(
            "/v1/orgs/{org}/github-apps/{app_id}/key",
            &ops::GITHUB_APP_REPLACE_KEY,
            crate::api::forge::github_apps::replace_github_app_key,
        )
        .strict_body::<crate::api::forge::github_apps::ReplaceGithubAppKeyRequest>()
        .post(
            "/v1/orgs/{org}/github-apps/{app_id}/webhook-secret",
            &ops::GITHUB_APP_ROTATE_WEBHOOK_SECRET,
            crate::api::forge::github_apps::rotate_github_app_webhook_secret,
        )
        .post(
            "/v1/orgs/{org}/github-apps/{app_id}/sync",
            &ops::GITHUB_APP_SYNC,
            crate::api::forge::github_apps::sync_github_app,
        )
        .delete(
            "/v1/orgs/{org}/github-apps/{app_id}",
            &ops::GITHUB_APP_DELETE,
            crate::api::forge::github_apps::delete_github_app,
        )
        .put(
            "/v1/connections/{id}/github-app",
            &ops::CONNECTION_SET_GITHUB_APP,
            crate::api::forge::github_apps::set_connection_github_app,
        )
        .strict_body::<crate::api::forge::github_apps::SetConnectionGithubAppRequest>()
        .get(
            "/v1/connections/{id}/available-repos",
            &ops::SETTINGS_READ,
            available_repos,
        )
        .get("/v1/orgs/{org}/repos", &ops::REPO_READ, org_repos)
        .post(
            "/v1/connections/{id}/repos",
            &ops::CONNECTION_BIND_REPO,
            bind_repo,
        )
        .strict_body::<crate::api::forge::repos::BindRepoRequest>()
        .delete(
            "/v1/connections/{id}/repos/{owner}/{name}",
            &ops::CONNECTION_UNBIND_REPO,
            unbind_repo,
        )
        .post(
            "/v1/connections/{id}/repos/{owner}/{name}/webhook",
            &ops::CONNECTION_WEBHOOK,
            register_repo_webhook,
        )
        .get(
            "/v1/repos/{org}/{repo}/secrets/matrix",
            &ops::SECRET_NAMES_READ,
            secret_matrix,
        )
        .put(
            "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
            &ops::SECRET_CELL_SILENCE,
            silence_secret_cell,
        )
        .delete(
            "/v1/repos/{org}/{repo}/secrets/matrix/silenced",
            &ops::SECRET_CELL_UNSILENCE,
            unsilence_secret_cell,
        )
        .get("/v1/repos/{org}/{repo}/refs", &ops::REPO_READ, list_refs)
        .get(
            "/v1/repos/{org}/{repo}/pipelines",
            &ops::REPO_READ,
            list_pipelines,
        )
        .get(
            "/v1/repos/{org}/{repo}/pipelines/{name}/interface",
            &ops::REPO_READ,
            pipeline_interface,
        )
        .post("/v1/repos/{org}/{repo}/dispatch", &ops::DISPATCH, dispatch)
        // The handler reads the body itself, capped at the upload limit, after
        // it authorized the caller: a plain `post`, since `DefaultBodyLimit`
        // does not apply to a raw `Body`.
        .post("/v1/repos/{org}/{repo}/uploads", &ops::REPO_UPLOAD, upload)
        .raw_body()
        .strict_query::<UploadQuery>()
        .post("/webhooks/github", &ops::WEBHOOK_GITHUB, github_webhook)
        .raw_body()
        .post("/webhooks/forgejo", &ops::WEBHOOK_FORGEJO, forgejo_webhook)
        .raw_body()
        .post(
            "/webhooks/forgejo/{connection}",
            &ops::WEBHOOK_FORGEJO_CONNECTION,
            forgejo_connection_webhook,
        )
        .raw_body()
}

// The strict bodies of crown jewels whose handlers refuse nothing more
// before reading a store: an unknown field is their one shape refusal.
// `PutSecretRequest` states its own rules beside its handler.
impl BodyRules for crate::api::auth::tokens::MintOwnTokenRequest {}
impl BodyRules for crate::api::auth::tokens::MintTokenRequest {}
impl BodyRules for crate::api::auth::rbac::BindingRequest {}
impl BodyRules for crate::api::auth::rbac::ImportBindingsRequest {}
impl BodyRules for lib::TrustSourceRequest {}
impl BodyRules for lib::ChooseLibraryIdentityRequest {}
impl BodyRules for crate::api::plugin::admin::InstallPluginRequest {}
impl BodyRules for crate::api::plugin::admin::PutPluginConnectionRequest {}
impl BodyRules for crate::api::forge::connections::CreateConnectionRequest {}
impl BodyRules for crate::api::forge::connections::AssignConnectionOrgRequest {}
impl BodyRules for crate::api::forge::repos::BindRepoRequest {}

#[cfg(test)]
mod plugin_api_tests {
    use std::collections::BTreeSet;

    use crate::plugin::api::PLUGIN_GATE_PATHS;
    use crate::serve::routes::{route_table, Routes};
    use crate::step_up::ops::{self, Class};

    /// The routes PluginApi serves, as `(METHOD, path)`.
    fn plugin_api_served() -> BTreeSet<(String, &'static str)> {
        Routes::plugin_api_table()
            .iter()
            .map(|e| (e.method.to_string(), e.path))
            .collect()
    }

    /// PluginApi serves exactly the public routes whose ApiOperation is on
    /// the closed delegable list, minus the three gate routes the broker
    /// serves to a gate-resolving plugin. Nothing that can need a step-up, a
    /// passkey or a browser is among them, every listed operation is served
    /// by some route (a misspelt id on the list would name nothing), and the
    /// routes a plugin must never reach for its caller are absent.
    #[test]
    fn plugin_api_serves_exactly_the_routes_of_the_delegable_operations() {
        let served = plugin_api_served();
        let expected: BTreeSet<(String, &'static str)> = route_table()
            .iter()
            .filter(|e| {
                ops::DELEGABLE_OPERATIONS.contains(&e.op.id) && !PLUGIN_GATE_PATHS.contains(&e.path)
            })
            .map(|e| (e.method.to_string(), e.path))
            .collect();
        assert_eq!(served, expected);

        let table = Routes::plugin_api_table();
        for e in &table {
            assert!(
                matches!(
                    e.op.class,
                    Class::Read | Class::Exempt(_) | Class::NotGoverned(_)
                ),
                "{} {} ({}) can need a step-up or a ceremony",
                e.method,
                e.path,
                e.op.id
            );
            assert!(
                matches!(e.op.machine, ops::StepUpMachineUse::Requestable),
                "{} {} ({}) is browser-only or not by token",
                e.method,
                e.path,
                e.op.id
            );
        }
        for id in ops::DELEGABLE_OPERATIONS {
            assert!(
                table.iter().any(|e| e.op.id == id),
                "`{id}` is delegable but PluginApi serves no route of it"
            );
        }

        for (method, path) in [
            ("POST", "/v1/runs/{id}/gates/{step}/approve"),
            ("POST", "/v1/runs/{id}/gates/{step}/release"),
            ("POST", "/v1/runs/{id}/gates/{step}/note"),
            ("GET", "/v1/orgs/{org}/gates"),
            ("GET", "/v1/runs/{id}/steps/{step}/attach"),
            ("GET", "/v1/runs/{id}/steps/{step}/debug-pod"),
            ("POST", "/v1/runs"),
            ("POST", "/v1/secrets"),
            ("POST", "/v1/orgs/{org}/tokens"),
            ("GET", "/v1/me"),
            ("GET", "/v1/me/tokens"),
            ("POST", "/v1/auth/login"),
            ("GET", "/v1/auth/callback"),
            ("GET", "/healthz"),
        ] {
            assert!(
                !served.contains(&(method.to_string(), path)),
                "PluginApi serves {method} {path}"
            );
        }
        for path in served.iter().map(|(_, p)| *p) {
            assert!(
                !path.starts_with("/v1/auth/")
                    && !path.starts_with("/.well-known/")
                    && !path.contains("/oauth")
                    && !path.contains("webhook"),
                "PluginApi serves {path}, a route that authenticates no Principal"
            );
        }
    }

    /// The MCP plugin's tests map each PluginApi call they observe to an
    /// ApiOperation through its `tests/fixtures/plugin_api_routes.json`.
    /// The plugin lives in github.com/scarab-ci/plugin-mcp, so this is a
    /// copy of that file. Every entry must be a route of this server with that operation,
    /// served on PluginApi: a change here that fails this test breaks the
    /// plugin, and the copy changes only when the plugin's file does.
    #[test]
    fn the_mcp_plugin_s_route_fixture_matches_this_server() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/plugins/mcp-plugin-api-routes.json"
        ))
        .unwrap();
        let served = plugin_api_served();
        for entry in fixture.as_array().unwrap() {
            let method = entry["method"].as_str().unwrap();
            let path = entry["path"].as_str().unwrap();
            let operation = entry["operation"].as_str().unwrap();
            let route = route_table()
                .iter()
                .find(|e| e.method.as_str() == method && e.path == path)
                .unwrap_or_else(|| panic!("{method} {path} is not a route"));
            assert_eq!(route.op.id, operation, "{method} {path}");
            assert!(
                served.contains(&(method.to_string(), route.path)),
                "{method} {path} is not served on PluginApi"
            );
        }
    }
}
