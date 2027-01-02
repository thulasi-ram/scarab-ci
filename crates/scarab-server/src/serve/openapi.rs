//! The OpenAPI document: every path and schema of the public API, the
//! tag groups, the security schemes and the step-up responses added to it.

use utoipa::OpenApi;

use crate::api;
use crate::api::auth::identities::{
    ConfirmIdentityMergeRequest, IdentityMergeDto, IdentityMergedDto, LinkIdentityRequest,
    LinkIdentityResponse,
};
use crate::api::auth::login::AuthProviderDto;
use crate::api::auth::me::{MaintainedEnvironmentDto, MeResponse};
use crate::api::auth::members::{MemberVia, OrgMemberDto};
use crate::api::auth::rbac::{MemberDto, PrincipalDto, PrincipalIdentityDto};
use crate::api::auth::tokens::{
    ApiTokenDto, MintOwnTokenRequest, MintTokenRequest, MintedTokenDto, TokenSort,
};
use crate::api::auth::visitors::OrgVisitorDto;
use crate::api::cloud_identities::plugins::{
    CloudIdentityPluginDto, CloudIdentityPluginSettingDto, CloudIdentityPluginStateDto,
};
use crate::api::cloud_identities::{
    CloudIdentityDto, CloudIdentityFormDto, CloudIdentityTrustDto, CreateCloudIdentityRequest,
    UpdateCloudIdentityRequest,
};
use crate::api::forge::connections::{
    AssignConnectionOrgRequest, CapabilityRequirementDto, ConnectionDto, ConnectionOrgDto,
    ConnectionPreflightDto, CreateConnectionRequest, CreatedConnectionDto, GithubAppDto,
    GrantedPermissionDto, ResyncResultDto,
};
use crate::api::forge::given_roles::{OrgForgeRolesDto, UncheckedReason, UncheckedRolesDto};
use crate::api::forge::repos::{
    AvailableRepoDto, BindRepoRequest, BindRepoResultDto, BindWebhookDto, OrgRepoDto,
    OrgReposPageDto, RepoWebhookDto, UnlistedConnectionDto,
};
use crate::api::org_environments;
use crate::api::policies;
use crate::api::runs::browse::{
    ArtifactDto, ConsumedDto, StepResultDto, WorkspaceEntryDto, WorkspaceListing,
};
use crate::api::runs::create::start::CreateRunResponse;
use crate::api::runs::create::{CreateRunRequest, DispatchRequest, PipelineDto, StepDto};
use crate::api::runs::gate_lists::{
    GateApprovalsDto, GateFailureDto, GateFailuresPage, GatePluginDto, GateRunDto, GateWaitDto,
    GateWaitsPage,
};
use crate::api::runs::gates::{
    ApproveGateRequest, ExternalGateVerdict, GateApprovalDto, RejectGateRequest,
};
use crate::api::runs::pipelines::catalog::{
    CatalogEntry, PipelineCatalogResponse, PipelineInterfaceResponse, RefDto, RefsResponse,
};
use crate::api::runs::read::credentials::{
    GivenCloudIdentityDto, GivenForgeTokenDto, StepCredentialsDto,
};
use crate::api::runs::read::file_params::{RunFileParamDto, RunRefDto};
use crate::api::runs::read::gate_view::{
    DelegationTrailDto, GateConditionDto, GateFailureOutcome, GateNoteDto, GateResolutionDto,
    GateStateDto, GateVerdictDto, RunFailedGateDto,
};
use crate::api::runs::read::secret_params::RunSecretParamDto;
use crate::api::runs::read::skip_condition::{SkipConditionDto, SkipConditionState};
use crate::api::runs::read::{withheld, withheld_config};
use crate::api::runs::read::{
    AttemptDto, HeldByDto, RunListResponse, RunStatusResponse, RunSummaryDto, ServiceStatusDto,
    SnapshotRetentionDto, StepServiceDto, StepStatusDto, WaitingForDto, WaitingGateDto,
};
use crate::api::runs::rerun::{ExpiredInputDto, PlanReasonDto, PlannedStepDto, RerunPlanResponse};
use crate::api::runs::uploads::UploadResponse;
use crate::api::runs::{fork_run_approval, refused_runs, run_origin};
use crate::api::schedules;
use crate::api::secrets::secret_match;
use crate::api::secrets::{
    OrgSecretMatrix, OrgSecretMatrixRow, OrgSecretStored, PutSecretRequest, SecretListResponse,
    SecretMatrix, SecretMatrixRow, SilenceCellRequest,
};
use crate::api::system::AboutDto;
use crate::base::error::CodedError;
use crate::base::people;
use crate::govern::libraries;
use crate::launch::admission::{CompileErrorDto, CompileErrorResponse};
use crate::launch::persist::DispatchKind;
use crate::serve::routes::route_table;
use crate::step_up;

/// The curated operation groups carried by the spec, in sidebar display order.
///
/// The docs site (`ui/scarab-docs-ui/src/lib/api.ts`) lists the operations by
/// tag and fails its build on an untagged one. Tagging happens here rather than on 53 `#[utoipa::path]`
/// annotations so the grouping is one curated list a reviewer can read, and a
/// newly-added route inherits its group from its path instead of silently
/// landing untagged (`operation_tags_cover_every_operation` asserts that).
const TAG_GROUPS: &[(&str, &str)] = &[
    (
        "Runs",
        "Launch, read, cancel, rerun and retry Runs; their events, logs, \
         results, workspace, artifacts and gates.",
    ),
    (
        "Repositories",
        "The governed repos Scarab knows about, their pipeline catalog, refs, \
         launch interface and manual dispatch, and their Diagnoses and \
         Repairs.",
    ),
    (
        "Environments",
        "Org-level Environments and their governance; per-repo \
         Environments and their protection rules.",
    ),
    (
        "Plugins",
        "PluginInstallations: fetch a manifest to review, install \
         and uninstall, the kill switch, the readable addresses of their endpoints, the PluginConnections the \
         CredentialBroker proxies to and its journal of what each plugin \
         asked for, the base URLs of the links a plugin's page may open, and \
         the sessions of plugin pages on the Run page.",
    ),
    (
        "Libraries",
        "Org-installed libraries: fetch a version to review, \
         install, upgrade and remove, yanks, and the sources trusted with forge \
         credentials.",
    ),
    (
        "Policies",
        "Policies: org Policies and Project typed settings with \
         their version history, the PolicyDecision logs, and the policy test \
         API.",
    ),
    (
        "Secrets",
        "Scoped secrets (org / repo / environment) and the effective-status \
         matrix that resolves them.",
    ),
    (
        "Cloud Identities",
        "Named cloud roles defined at a secret scope, which a Step in an \
         Environment-governed Run asks for by name.",
    ),
    (
        "Webhooks",
        "Forge delivery endpoints. Called by the forge, not by clients; each \
         verifies its own signature.",
    ),
    (
        "Forge Connections",
        "The ForgeConnections Scarab authenticates to a forge with, the GitHub \
         Apps an org registered, and the reconciliation that refreshes what \
         they can see.",
    ),
    (
        "Auth & Identity",
        "Login/session, issued API tokens, the current principal, RBAC role \
         bindings, and the groups and forge teams an Environment's approvers \
         may name.",
    ),
    ("System", "Liveness, readiness and Prometheus metrics."),
];

/// Which [`TAG_GROUPS`] entry an operation belongs to, decided by its path.
///
/// First match wins, so the order is load-bearing: `/…/bindings/import` is
/// access control rather than a repo operation, and `/…/repos/…/runs` is a Run
/// listing rather than a repo one. Returns `None` for a path no rule claims —
/// a test turns that into a build failure rather than an untagged operation.
fn tag_for_path(path: &str) -> Option<&'static str> {
    let group = if path.starts_with("/oauth/") || path.contains("/oauth/") {
        "Auth & Identity"
    } else if path.starts_with("/webhooks/") {
        "Webhooks"
    } else if path.starts_with("/v1/connections")
        || path.starts_with("/v1/forges/")
        || path.contains("/github-apps")
    {
        "Forge Connections"
    } else if path.starts_with("/.well-known/")
        || path.starts_with("/v1/auth/")
        || path == "/v1/me"
        || path.starts_with("/v1/me/")
        || path.starts_with("/v1/step-up/")
        || path.starts_with("/v1/security/")
        || path == "/v1/sign-ins"
        || path.contains("/security/")
        || path.contains("/passkeys/")
        || path.contains("bindings")
        || path.starts_with("/v1/all-orgs-roles")
        || path.contains("/principals")
        || path == "/v1/removed-people"
        || path == "/v1/access-review"
        || path.contains("/members/")
        || path.ends_with("/members")
        || path.ends_with("/visitors")
        || path.ends_with("/forge-roles")
        || path.contains("/tokens")
        || path.contains("/service-accounts")
        || path.contains("/groups")
        || path.contains("/forge-groups")
        || path.contains("/forge-teams")
    {
        "Auth & Identity"
    } else if matches!(
        path,
        "/healthz" | "/livez" | "/readyz" | "/metrics" | "/v1/about"
    ) {
        "System"
    } else if path.contains("/policies")
        || path.contains("/project-policies")
        || path.contains("/policy-")
    {
        // Before Runs: `/v1/runs/{id}/policy-decisions` is a Policy read.
        "Policies"
    } else if path.contains("/cloud-identities") {
        // Before Plugins: `…/cloud-identities/plugins` is a cloud identity
        // read.
        "Cloud Identities"
    } else if path.contains("/plugins")
        || path.contains("/plugin-fetch")
        || path.contains("/plugin-installations")
        || path.contains("/plugin-addresses")
        || path.contains("/plugin-frames")
        || path == "/v1/orgs/{org}/gates"
    {
        "Plugins"
    } else if path.contains("/libraries") || path.contains("/library-") {
        "Libraries"
    } else if path.contains("/environments") || path.contains("/environment-migration-report") {
        "Environments"
    } else if path.contains("/secrets") {
        "Secrets"
    } else if path.contains("/runs") || path.starts_with("/v1/gates/") {
        "Runs"
    } else if path.starts_with("/v1/repos")
        || path == "/v1/orgs/{org}/repos"
        || path.ends_with("/repository-differences")
        || path.contains("/diagnoses")
    {
        "Repositories"
    } else {
        return None;
    };
    Some(group)
}

/// Every operation a `PathItem` actually declares. `utoipa` models the methods
/// as separate `Option` fields rather than a map, so walking them needs this.
fn path_item_operations(
    item: &mut utoipa::openapi::path::PathItem,
) -> impl Iterator<Item = &mut utoipa::openapi::path::Operation> {
    [
        &mut item.get,
        &mut item.put,
        &mut item.post,
        &mut item.delete,
        &mut item.options,
        &mut item.head,
        &mut item.patch,
        &mut item.trace,
    ]
    .into_iter()
    .flatten()
}

/// Stamps the curated group onto every operation and declares the groups
/// top-level, so the canonical `openapi.json` carries its own grouping.
struct TagGroups;

impl utoipa::Modify for TagGroups {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        let mut used = std::collections::HashSet::new();
        for (path, item) in &mut openapi.paths.paths {
            let Some(group) = tag_for_path(path) else {
                continue;
            };
            for op in path_item_operations(item) {
                op.tags = Some(vec![group.to_owned()]);
            }
            used.insert(group);
        }
        // Declare only the groups actually in use, in TAG_GROUPS order — an
        // empty group would render as an empty sidebar section.
        openapi.tags = Some(
            TAG_GROUPS
                .iter()
                .filter(|(name, _)| used.contains(name))
                .map(|(name, description)| {
                    utoipa::openapi::tag::TagBuilder::new()
                        .name(*name)
                        .description(Some(*description))
                        .build()
                })
                .collect(),
        );
    }
}

/// Is this path reachable **without** a Scarab credential?
///
/// Liveness/readiness/metrics are probes; the auth endpoints are how a caller
/// gets a credential in the first place; a webhook is called by the forge and
/// authenticates itself by signature, not by anything of ours; a plugin's page
/// in a frame is asked for with a token of that frame. Everything else
/// needs one, and [`SecuritySchemes`] says so per operation rather than only
/// once at the top — a generated client reads the operation.
fn is_public_path(path: &str) -> bool {
    path.starts_with("/webhooks/")
        || path.starts_with("/.well-known/")
        || path.starts_with("/oauth/")
        || path.starts_with("/v1/auth/")
        || path.starts_with("/v1/plugin-frames/")
        || matches!(
            path,
            "/healthz" | "/livez" | "/readyz" | "/metrics" | "/openapi.json"
        )
}

/// Declares HOW to authenticate to this API — which `openapi.json` did not say
/// at all before issued API tokens existed, because there was nothing to say:
/// the only credential was a browser session id.
struct SecuritySchemes;

impl utoipa::Modify for SecuritySchemes {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::security::{
            ApiKey, ApiKeyValue, HttpAuthScheme, HttpBuilder, SecurityScheme,
        };
        let components = openapi.components.get_or_insert_with(Default::default);
        components.add_security_scheme(
            "apiToken",
            SecurityScheme::Http(
                HttpBuilder::new()
                    .scheme(HttpAuthScheme::Bearer)
                    .bearer_format("scarab_pat")
                    .description(Some(
                        "An issued API token: `Authorization: Bearer scarab_pat_…`. \
                         Mint one at `POST /v1/orgs/{org}/tokens`; it is scoped to one \
                         Org or Project, carries a role ceiling, and expires. This is \
                         what `scarab --token` / `SCARAB_TOKEN` sends. A service \
                         account's token, `scarab_sat_…`, is sent the same way; an org \
                         admin creates it on the org's Service accounts page.",
                    ))
                    .build(),
            ),
        );
        components.add_security_scheme(
            "sessionCookie",
            SecurityScheme::ApiKey(ApiKey::Cookie(ApiKeyValue::with_description(
                "scarab_session",
                "A browser login session. Set by the OAuth flow, and — \
                 unlike a Bearer token — it rides ambiently, so every mutation must \
                 also double-submit the `scarab_csrf` cookie as `x-csrf-token`.",
            ))),
        );

        let required = vec![
            utoipa::openapi::security::SecurityRequirement::new::<&str, [&str; 0], &str>(
                "apiToken",
                [],
            ),
            utoipa::openapi::security::SecurityRequirement::new::<&str, [&str; 0], &str>(
                "sessionCookie",
                [],
            ),
        ];
        for (path, item) in &mut openapi.paths.paths {
            // An EMPTY list is not the same as saying nothing: it declares the
            // operation as deliberately unauthenticated, so a reader can tell a
            // public endpoint from one whose security someone forgot.
            let security = if is_public_path(path) {
                Vec::new()
            } else {
                required.clone()
            };
            for op in path_item_operations(item) {
                op.security = Some(security.clone());
            }
        }
    }
}

/// Documents the step-up guard (ADR-0073) on every operation it governs,
/// from the route table itself — so the spec cannot drift from what the
/// guard enforces: each crown jewel (and each conditional one) can answer
/// `403 step_up_required` with a [`step_up::StepUpRefusal`] body, a machine
/// caller `429` when it has too many requests waiting, and a conditional
/// Environment write `409` when the state changed under it.
struct StepUpResponses;

impl utoipa::Modify for StepUpResponses {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use axum::http::Method;
        use utoipa::openapi::schema::AnyOfBuilder;
        use utoipa::openapi::{ContentBuilder, Ref, RefOr, ResponseBuilder};
        const STEP_UP: &str = "`step_up_required`: a crown-jewel operation needs a \
             fresh StepUpConfirmation — a passkey in the caller's own browser (`mode` `window` \
             or `action`; `enroll` when there is no passkey yet). An API token or a Bearer \
             session gets `confirmation_url` instead: a one-time StepUpConfirmationRequest its \
             human confirms.";
        const TOO_MANY: &str = "an API token or Bearer session already has 10 step-up \
             confirmation requests waiting";
        const CHANGED: &str = "the governed state changed between this request's read and its \
             write (reload and retry), or the request conflicts with the current state";
        let plain = |d: &str| RefOr::T(ResponseBuilder::new().description(d).build());
        for entry in route_table() {
            let conditional = matches!(entry.op.class, step_up::Class::Conditional { .. });
            if !(conditional || matches!(entry.op.class, step_up::Class::CrownJewel(_))) {
                continue;
            }
            let Some(item) = openapi.paths.paths.get_mut(entry.path) else {
                continue;
            };
            let op = match entry.method {
                Method::POST => item.post.as_mut(),
                Method::PUT => item.put.as_mut(),
                Method::DELETE => item.delete.as_mut(),
                _ => None,
            };
            let Some(op) = op else { continue };
            // Any other coded 403, such as a token that may not use the operation.
            let refusal = ContentBuilder::new()
                .schema(Some(
                    AnyOfBuilder::new()
                        .item(Ref::from_schema_name("StepUpRefusal"))
                        .item(Ref::from_schema_name("CodedError")),
                ))
                .build();
            let responses = &mut op.responses.responses;
            match responses.get_mut("403") {
                Some(RefOr::T(resp)) => {
                    if !resp.description.contains("step_up_required") {
                        resp.description = format!("{} — or {STEP_UP}", resp.description);
                    }
                    resp.content.insert("application/json".to_string(), refusal);
                }
                Some(RefOr::Ref(_)) => {}
                None => {
                    let resp = ResponseBuilder::new()
                        .description(format!("{STEP_UP} Or the caller's role is insufficient."))
                        .content("application/json", refusal)
                        .build();
                    responses.insert("403".to_string(), RefOr::T(resp));
                }
            }
            responses
                .entry("429".to_string())
                .or_insert_with(|| plain(TOO_MANY));
            if conditional {
                responses
                    .entry("409".to_string())
                    .or_insert_with(|| plain(CHANGED));
            }
        }
    }
}

/// The refusals the server gives on many operations before or around the
/// handler, so that no handler has to list them, and the type of every error's
/// body. What an operation wrote itself stays.
///
/// - 401 and 403 where a credential is needed;
/// - 400 where there is a path, a query or a body to read, 413 where there is
///   a body, and 415 where that body is JSON;
/// - 404 where the path names something;
/// - 414 where there is a path or a query that can be too long;
/// - an error's body is text, or JSON with a `code` ([`CodedError`]). Both are
///   listed: a client that reads only one of them misses some refusals.
///
/// A 500 is never added: it is a bug, and a test of the API against this
/// document has to see it as one.
struct ErrorResponses;

impl ErrorResponses {
    /// The refusals written once, under `components.responses`: each one's
    /// status, name there, text, and whether it can have a `code`.
    const SHARED: [(&str, &str, &str, bool); 7] = [
        (
            "401",
            "NotSignedIn",
            "no credential, or one that is unknown, expired or revoked",
            false,
        ),
        (
            "403",
            "NotAllowed",
            "the caller's role or token does not allow this",
            true,
        ),
        (
            "400",
            "Unreadable",
            "the path, the query or the body cannot be read, or holds the NUL character",
            true,
        ),
        (
            "404",
            "NotHere",
            "what the path names is not here, or this server has the feature turned off",
            true,
        ),
        (
            "413",
            "TooLarge",
            "the body is larger than the server reads",
            true,
        ),
        (
            "414",
            "UrlTooLong",
            "the URL is longer than the server reads: about 64 KiB, and less behind some proxies. No body",
            false,
        ),
        (
            "415",
            "NotJson",
            "the body is not sent as `application/json`",
            false,
        ),
    ];

    /// Lists in `response` the bodies an error can have and it does not name.
    fn name_bodies(response: &mut utoipa::openapi::Response, coded: bool) {
        use utoipa::openapi::schema::{ObjectBuilder, Type};
        use utoipa::openapi::{ContentBuilder, Ref};
        let content = &mut response.content;
        content.entry("text/plain".to_string()).or_insert_with(|| {
            ContentBuilder::new()
                .schema(Some(ObjectBuilder::new().schema_type(Type::String)))
                .build()
        });
        if coded {
            content
                .entry("application/json".to_string())
                .or_insert_with(|| {
                    ContentBuilder::new()
                        .schema(Some(Ref::from_schema_name("CodedError")))
                        .build()
                });
        }
    }
}

impl utoipa::Modify for ErrorResponses {
    fn modify(&self, openapi: &mut utoipa::openapi::OpenApi) {
        use utoipa::openapi::{Ref, RefOr, ResponseBuilder};
        let components = openapi.components.get_or_insert_with(Default::default);
        for (_, name, text, coded) in Self::SHARED {
            let mut response = ResponseBuilder::new().description(text).build();
            // The HTTP library answers it, before a route is found.
            if name != "UrlTooLong" {
                Self::name_bodies(&mut response, coded);
            }
            components
                .responses
                .insert(name.to_string(), RefOr::T(response));
        }
        for (path, item) in &mut openapi.paths.paths {
            let public = is_public_path(path);
            for op in path_item_operations(item) {
                let body = op.request_body.as_ref();
                let takes_json = body.is_some_and(|b| b.content.contains_key("application/json"));
                let takes_body = body.is_some();
                let responses = &mut op.responses.responses;
                // `/oauth/` answers errors in the form RFC 6749 gives them.
                if !path.starts_with("/oauth/") {
                    for (status, response) in responses.iter_mut() {
                        if let (true, RefOr::T(response)) =
                            (status.starts_with(['4', '5']), response)
                        {
                            Self::name_bodies(response, !matches!(status.as_str(), "401" | "415"));
                        }
                    }
                }
                for (status, name, _, _) in Self::SHARED {
                    let applies = match status {
                        "401" | "403" => !public,
                        // Any URL can hold a NUL or be too long, also one
                        // with a query the operation does not read.
                        "400" | "414" => true,
                        "404" => path.contains('{'),
                        "413" => takes_body,
                        _ => takes_json,
                    };
                    if applies {
                        responses
                            .entry(status.to_string())
                            .or_insert_with(|| Ref::from_response_name(name).into());
                    }
                }
            }
        }
    }
}

/// The generated OpenAPI document. The pipeline request schema is the IR subset.
#[derive(OpenApi)]
#[openapi(
    modifiers(&TagGroups, &SecuritySchemes, &StepUpResponses, &ErrorResponses),
    paths(
        api::system::healthz,
        api::system::livez,
        api::system::readyz,
        api::system::metrics,
        api::auth::login::login,
        api::auth::rbac::search_principals,
        api::auth::login::oauth_login_redirect,
        api::auth::login::oauth_callback,
        api::auth::login::auth_providers,
        api::auth::login::sign_in_page,
        api::auth::identities::begin_link_identity,
        api::auth::identities::identity_merge,
        api::auth::identities::confirm_identity_merge,
        api::auth::identities::unlink_identity,
        api::auth::login::logout,
        api::auth::me::me,
        api::system::about,
        api::auth::tokens::mint_api_token,
        api::auth::tokens::list_api_tokens,
        api::auth::tokens::revoke_api_token,
        api::plugin::endpoint::plugin_endpoint,
        api::plugin::endpoint::addressed_plugin_endpoint,
        api::plugin::frame::mint_plugin_frame,
        api::plugin::frame::plugin_frame,
        api::plugin::frame::plugin_frame_preflight,
        api::plugin::oauth_server::authorization_server_metadata,
        api::plugin::oauth_server::protected_resource_metadata,
        api::plugin::oauth_server::describe_authorization_request,
        api::plugin::oauth_server::consent,
        api::plugin::oauth_server::token,
        api::plugin::oauth_server::address_protected_resource_metadata,
        api::plugin::addresses::list_plugin_addresses,
        api::plugin::addresses::set_plugin_address,
        api::plugin::addresses::stop_plugin_address,
        api::plugin::oauth_server::list_connected_apps,
        api::plugin::oauth_server::revoke_connected_app,
        api::plugin::oauth_server::list_client_metadata_hosts,
        api::plugin::oauth_server::put_client_metadata_host,
        api::plugin::oauth_server::delete_client_metadata_host,
        api::plugin::oauth_server::get_loopback_redirects,
        api::plugin::oauth_server::put_loopback_redirects,
        api::auth::tokens::mint_own_api_token,
        api::auth::tokens::list_own_api_tokens,
        api::auth::tokens::revoke_own_api_token,
        api::auth::rbac::list_bindings,
        api::auth::members::list_members,
        api::forge::given_roles::org_forge_roles,
        api::auth::visitors::list_visitors,
        api::auth::rbac::get_member,
        api::auth::rbac::put_binding,
        api::auth::rbac::delete_binding,
        api::auth::rbac::import_bindings,
        api::forge::webhooks::github_webhook,
        api::forge::webhooks::forgejo_webhook,
        api::forge::webhooks::forgejo_connection_webhook,
        api::secrets::put_environment,
        api::secrets::get_environment,
        api::secrets::list_environments,
        api::secrets::delete_environment,
        org_environments::list_org_environments,
        org_environments::get_org_environment,
        org_environments::put_org_environment,
        org_environments::delete::delete_org_environment,
        org_environments::delete::list_orphaned_secrets,
        org_environments::duplicate::duplicate_org_environment,
        org_environments::chart_approvers::confirm_environment_approver,
        org_environments::maintainers::list_environment_maintainers,
        org_environments::maintainers::grant_environment_maintainer,
        org_environments::maintainers::revoke_environment_maintainer,
        org_environments::governance::get_environment_eligibility,
        org_environments::governance::put_environment_eligibility,
        org_environments::governance::get_environment_protection,
        org_environments::governance::put_environment_protection,
        org_environments::governance::list_environment_projects,
        org_environments::governance::get_environment_project_overlay,
        org_environments::governance::put_environment_project_overlay,
        org_environments::governance::delete_environment_project_overlay,
        org_environments::governance::get_environment_project_privilege_grant,
        org_environments::governance::put_environment_project_privilege_grant,
        org_environments::governance::delete_environment_project_privilege_grant,
        api::libraries::list_libraries,
        api::libraries::get_library_installation,
        api::libraries::fetch_library,
        api::libraries::install_library,
        api::libraries::remove_library,
        api::libraries::yank_library,
        api::libraries::unyank_library,
        api::libraries::trust_library_source,
        api::libraries::untrust_library_source,
        api::libraries::choose_library_identity,
        api::libraries::clear_library_identity,
        api::libraries::get_yank_impact,
        run_origin::get_step_origin,
        run_origin::get_run_manifest,
        refused_runs::list_refused_runs,
        schedules::list_schedules,
        policies::list_org_policies,
        policies::create_org_policy,
        policies::get_org_policy,
        policies::update_org_policy,
        policies::delete_org_policy,
        policies::list_org_policy_versions,
        policies::list_org_project_policies,
        policies::list_project_policies,
        policies::create_project_policy,
        policies::get_project_policy,
        policies::update_project_policy,
        policies::delete_project_policy,
        policies::list_project_policy_versions,
        policies::dry_run::policy_test,
        policies::replay::policy_test_replay,
        policies::check::check_org_policy,
        policies::import::plan_org_policy_import,
        policies::check::list_policy_checkpoints,
        policies::list_org_policy_decisions,
        policies::org_policy_decision_counts,
        policies::list_run_policy_decisions,
        api::plugin::admin::fetch_plugin_manifest,
        api::plugin::admin::list_plugins,
        api::plugin::admin::install_plugin,
        api::plugin::admin::get_plugin,
        api::plugin::admin::get_plugin_by_id,
        api::plugin::admin::uninstall_plugin,
        api::plugin::admin::kill_plugin,
        api::plugin::admin::enable_plugin,
        api::plugin::admin::fetch_plugin_upgrade,
        api::plugin::admin::upgrade_plugin,
        api::plugin::admin::put_plugin_storage,
        api::plugin::admin::delete_plugin_storage,
        api::plugin::admin::connections::list_plugin_connections,
        api::plugin::admin::plugin_broker_journal,
        api::plugin::admin::connections::put_plugin_connection,
        api::plugin::admin::connections::delete_plugin_connection,
        api::plugin::admin::connections::put_plugin_slot_connection,
        api::plugin::admin::connections::delete_plugin_slot_connection,
        api::plugin::admin::connections::suspend_plugin_connection,
        api::plugin::admin::connections::resume_plugin_connection,
        api::plugin::admin::waits::list_plugin_open_waits,
        api::plugin::admin::links::list_plugin_links,
        api::plugin::admin::links::put_plugin_link,
        api::plugin::admin::links::delete_plugin_link,
        api::plugin::admin::links::put_plugin_link_connection,
        api::plugin::admin::links::delete_plugin_link_connection,
        api::secrets::secret_matrix,
        api::secrets::org_secret_matrix,
        secret_match::org_secret_match,
        secret_match::get_leak_check_limits,
        secret_match::put_leak_check_limits,
        fork_run_approval::get_fork_run_approval,
        fork_run_approval::put_fork_run_approval,
        api::groups::member_groups::list_groups,
        api::groups::member_groups::create_group,
        api::groups::member_groups::rename_group,
        api::groups::member_groups::delete_group,
        api::groups::member_groups::add_group_members,
        api::groups::member_groups::remove_group_member,
        api::auth::service_accounts::list_service_accounts,
        api::auth::service_accounts::create_service_account,
        api::auth::service_accounts::delete_service_account,
        api::auth::service_accounts::put_service_account_contact,
        api::auth::service_accounts::give_service_account_role,
        api::auth::service_accounts::remove_service_account_role,
        api::auth::service_accounts::disable_service_account,
        api::auth::service_accounts::enable_service_account,
        api::auth::service_accounts::mint_service_account_token,
        api::groups::forge_groups::list_forge_teams,
        api::groups::forge_groups::list_forge_groups,
        api::groups::forge_groups::add_forge_group,
        api::repairs::list_diagnoses,
        api::repairs::get_diagnosis,
        api::repairs::repair_diagnosis,
        api::repairs::connection_move::check_move,
        api::repairs::bulk_moves::check_moves,
        api::repairs::bulk_moves::repair_moves,
        api::secrets::silence_secret_cell,
        api::secrets::unsilence_secret_cell,
        api::forge::connections::list_connections,
        api::forge::connections::create_connection,
        api::forge::connections::delete_connection,
        api::forge::connections::assign_connection_org,
        api::forge::connections::resync_connection,
        api::forge::connections::connection_preflight,
        api::forge::connections::github_app_info,
        api::forge::github_apps::list_github_apps,
        api::forge::github_apps::register_github_app,
        api::forge::github_apps::replace_github_app_key,
        api::forge::github_apps::rotate_github_app_webhook_secret,
        api::forge::github_apps::sync_github_app,
        api::forge::github_apps::delete_github_app,
        api::forge::github_apps::set_connection_github_app,
        api::forge::connections::connection_installation,
        api::forge::repos::available_repos,
        api::forge::repos::org_repos,
        api::forge::repos::bind_repo,
        api::forge::repos::register_repo_webhook,
        api::forge::repos::unbind_repo,
        api::runs::results::ingest_step_results,
        api::runs::create::create_run,
        api::runs::create::dispatch,
        api::runs::uploads::upload,
        api::runs::pipelines::catalog::list_refs,
        api::runs::pipelines::catalog::list_pipelines,
        api::runs::pipelines::catalog::pipeline_interface,
        api::runs::read::list_runs,
        api::runs::gate_lists::list_waiting_gates,
        api::runs::gate_lists::list_failed_gates,
        api::forge::repos::list_projects,
        api::runs::read::list_repo_runs,
        api::runs::pipelines::recent::recent_runs,
        api::runs::read::get_run,
        api::runs::read::get_events,
        api::runs::logs::get_logs,
        api::runs::logs::get_step_logs,
        api::runs::logs::get_step_logs_raw,
        api::runs::logs::get_service_logs_raw,
        api::runs::logs::get_services,
        api::runs::logs::get_service_logs,
        api::runs::attach::attach_step,
        api::runs::attach::debug_pod_step,
        api::runs::rerun::rerun_step,
        api::runs::rerun::retry_step,
        api::runs::rerun::ask_anyway,
        api::runs::rerun::rerun_plan,
        api::runs::rerun::pin_run_snapshots,
        api::runs::rerun::unpin_run_snapshots,
        api::runs::file_deletions::delete_run_files,
        api::runs::file_deletions::list_file_deletions,
        api::runs::file_deletions::preview_file_deletion,
        api::runs::rerun::cancel_run,
        api::runs::browse::list_artifacts,
        api::runs::browse::download_artifact,
        api::runs::browse::download_file_input,
        api::runs::browse::get_step_results,
        api::runs::browse::get_attempt_consumed,
        api::runs::browse::list_workspace,
        api::runs::browse::get_workspace_file,
        api::runs::gates::approve_gate,
        api::runs::gates::reject_gate,
        api::runs::gates::release_gate_external,
        api::plugin::gates::list_pending_gates,
        api::secrets::put_secret,
        api::secrets::list_secrets,
        api::secrets::delete_secret,
        api::cloud_identities::list_cloud_identities,
        api::cloud_identities::create_cloud_identity,
        api::cloud_identities::get_cloud_identity,
        api::cloud_identities::update_cloud_identity,
        api::cloud_identities::delete_cloud_identity,
        api::cloud_identities::cloud_identity_trust,
        api::cloud_identities::plugins::list_cloud_identity_plugins,
        api::step_up::ceremony::me_security,
        api::step_up::ceremony::passkey_registration_options,
        api::step_up::ceremony::passkey_registration,
        api::step_up::ceremony::remove_passkey,
        api::step_up::ceremony::step_up_options,
        api::step_up::ceremony::step_up_confirm,
        api::step_up::requests::get_request,
        api::step_up::requests::request_options,
        api::step_up::requests::confirm_request,
        api::step_up::events::my_security_events,
        api::step_up::events::security_events,
        api::auth::sign_ins::sign_ins,
        api::auth::end_sessions::end_sessions_of_person,
        api::auth::end_sessions::end_my_other_sessions,
        api::auth::all_orgs::put_all_orgs_role,
        api::auth::all_orgs::delete_all_orgs_role,
        api::auth::access::review::access_review,
        api::org_environments::repository_differences::repository_differences,
        api::auth::access::removal::person_access,
        api::auth::access::removal::remove_person,
        api::auth::access::removal::restore_person,
        api::auth::access::removal::removed_people,
        api::step_up::events::org_security_events,
        api::step_up::events::org_security_summary,
        api::step_up::admin::reset_member_passkeys
    ),
    components(schemas(
        CreateRunRequest,
        DispatchRequest,
        DispatchKind,
        PipelineCatalogResponse,
        CatalogEntry,
        RefsResponse,
        RefDto,
        PipelineInterfaceResponse,
        api::runs::pipelines::steps::PipelineStepDto,
        api::runs::pipelines::steps::PipelineEnvironmentDto,
        api::runs::pipelines::recent::PipelineRecentRunsResponse,
        api::runs::pipelines::recent::PipelineRecentRunsDto,
        api::runs::pipelines::recent::PipelineRecentRunDto,
        api::runs::pipelines::recent::OwnPipelineDto,
        api::runs::pipelines::recent::OwnRefDto,
        PipelineDto,
        StepDto,
        CreateRunResponse,
        UploadResponse,
        RunListResponse,
        RunSummaryDto,
        WaitingGateDto,
        RunStatusResponse,
        RunFileParamDto,
        RunSecretParamDto,
        RunRefDto,
        SnapshotRetentionDto,
        RerunPlanResponse,
        PlannedStepDto,
        PlanReasonDto,
        ExpiredInputDto,
        StepStatusDto,
        GateResolutionDto,
        GateStateDto,
        GateNoteDto,
        GateConditionDto,
        SkipConditionDto,
        SkipConditionState,
        DelegationTrailDto,
        GateRunDto,
        GateWaitDto,
        GateWaitsPage,
        GateApprovalsDto,
        GatePluginDto,
        GateFailureDto,
        GateFailureOutcome,
        GateFailuresPage,
        StepServiceDto,
        AttemptDto,
        HeldByDto,
        ServiceStatusDto,
        StepResultDto,
        ConsumedDto,
        ArtifactDto,
        WorkspaceEntryDto,
        WorkspaceListing,
        PutSecretRequest,
        CloudIdentityDto,
        CloudIdentityFormDto,
        CloudIdentityTrustDto,
        CloudIdentityPluginDto,
        CloudIdentityPluginSettingDto,
        CloudIdentityPluginStateDto,
        CreateCloudIdentityRequest,
        UpdateCloudIdentityRequest,
        ApproveGateRequest,
        RejectGateRequest,
        ExternalGateVerdict,
        api::plugin::gates::PluginGateRelease,
        api::plugin::gates::PendingGateDto,
        api::plugin::gates::PendingGatesPage,
        SecretListResponse,
        OrgSecretStored,
        SecretMatrix,
        SecretMatrixRow,
        OrgSecretMatrix,
        OrgSecretMatrixRow,
        secret_match::SecretMatchRequest,
        secret_match::SecretMatchResponse,
        secret_match::SecretMatch,
        secret_match::SecretMatchScope,
        secret_match::SecretMatchConnectionKind,
        secret_match::SecretMatchSearched,
        secret_match::SecretMatchRefusal,
        secret_match::LeakCheckLimitsDto,
        secret_match::LeakCheckLimitsUpdate,
        secret_match::LeakCheckCallerRole,
        fork_run_approval::ForkRunApprovalDto,
        fork_run_approval::ForkRunApprovalSettingDto,
        fork_run_approval::ForkRunApprovalUpdate,
        api::auth::service_accounts::ServiceAccountDto,
        api::auth::service_accounts::ServiceAccountContactDto,
        api::auth::service_accounts::ServiceAccountRoleDto,
        api::auth::service_accounts::CreateServiceAccountRequest,
        api::auth::service_accounts::ServiceAccountContactRequest,
        api::auth::service_accounts::ServiceAccountRoleRequest,
        api::auth::service_accounts::MintServiceAccountTokenRequest,
        api::groups::member_groups::MemberGroupDto,
        api::groups::member_groups::GroupMemberDto,
        api::groups::member_groups::GroupUseDto,
        api::groups::member_groups::MemberGroupNameRequest,
        api::groups::member_groups::AddGroupMembersRequest,
        api::groups::forge_groups::ForgeTeamDto,
        api::groups::forge_groups::ForgeGroupDto,
        api::groups::forge_groups::ForgeGroupMemberDto,
        api::groups::forge_groups::AddForgeGroupRequest,
        api::plugin::oauth_server::LoopbackRedirectsDto,
        api::repairs::DiagnosisFactsDto,
        api::repairs::DiagnosisDto,
        api::repairs::DiagnosisListDto,
        api::repairs::DiagnosisReviewDto,
        api::repairs::DiagnosisDetailDto,
        api::repairs::RepairRequest,
        api::repairs::MoveRequest,
        api::repairs::CheckMovesRequest,
        api::repairs::CheckMovesResultDto,
        api::repairs::CheckedMoveDto,
        api::repairs::CheckedMoveOutcome,
        api::repairs::ConfirmedMove,
        api::repairs::RepairMovesRequest,
        api::repairs::RepairMovesResultDto,
        api::repairs::MovedProjectDto,
        api::repairs::MoveOutcome,
        api::repairs::RepairResultDto,
        SilenceCellRequest,
        ConnectionDto,
        CreateConnectionRequest,
        AssignConnectionOrgRequest,
        ConnectionOrgDto,
        CreatedConnectionDto,
        AvailableRepoDto,
        OrgRepoDto,
        OrgReposPageDto,
        RepoWebhookDto,
        UnlistedConnectionDto,
        BindRepoRequest,
        BindRepoResultDto,
        BindWebhookDto,
        ResyncResultDto,
        ConnectionPreflightDto,
        GithubAppDto,
        api::forge::github_apps::OrgGithubAppDto,
        api::forge::github_apps::OrgGithubAppsDto,
        api::forge::github_apps::RegisterGithubAppRequest,
        api::forge::github_apps::ReplaceGithubAppKeyRequest,
        api::forge::github_apps::AppInstallationResultDto,
        api::forge::github_apps::GithubAppInstallationsDto,
        api::forge::github_apps::SetConnectionGithubAppRequest,
        api::forge::connections::ConnectionInstallationDto,
        CapabilityRequirementDto,
        GrantedPermissionDto,
        MeResponse,
        MaintainedEnvironmentDto,
        AboutDto,
        AuthProviderDto,
        api::auth::login::SignInPageDto,
        LinkIdentityRequest,
        LinkIdentityResponse,
        IdentityMergeDto,
        ConfirmIdentityMergeRequest,
        IdentityMergedDto,
        PrincipalDto,
        MemberDto,
        OrgMemberDto,
        OrgForgeRolesDto,
        UncheckedReason,
        UncheckedRolesDto,
        OrgVisitorDto,
        MemberVia,
        people::PersonDto,
        people::ApproverDto,
        people::ApproverKindDto,
        PrincipalIdentityDto,
        MintTokenRequest,
        MintOwnTokenRequest,
        MintedTokenDto,
        ApiTokenDto,
        TokenSort,
        org_environments::OrgEnvironmentDto,
        org_environments::ConfirmApproverRequest,
        org_environments::EnvironmentMaintainerDto,
        org_environments::GrantEnvironmentMaintainerRequest,
        crate::api::org_environments::chart_items::ManagedByChartDto,
        crate::api::org_environments::chart_items::WaitingApproverDto,
        crate::api::org_environments::chart_items::WaitingApproverWhy,
        org_environments::OrphanedSecretsDto,
        org_environments::EnvironmentDeleteBlockersDto,
        org_environments::EnvironmentProjectSecretKeysDto,
        org_environments::EnvironmentCloudIdentityDto,
        org_environments::PutOrgEnvironmentRequest,
        org_environments::DuplicateOrgEnvironmentRequest,
        org_environments::DuplicateOrgEnvironmentResponse,
        org_environments::DuplicateCopiedDto,
        org_environments::DuplicatedSecretsDto,
        org_environments::DuplicateNotCopiedDto,
        org_environments::DuplicatePolicyDto,
        org_environments::EnvironmentEligibilityDto,
        org_environments::ProjectEnvironmentDto,
        org_environments::EnvironmentProtectionRulesDto,
        org_environments::EffectiveProtectionDto,
        org_environments::ApprovalGateRulesDto,
        org_environments::MissingGateModeDto,
        org_environments::EnvironmentProjectPrivilegeGrantDto,
        org_environments::ImageGrantDto,
        org_environments::PutEnvironmentProtectionRequest,
        org_environments::PutApprovalGateRules,
        GateApprovalDto,
        org_environments::PutEnvironmentProjectOverlayRequest,
        org_environments::EnvironmentProjectOverlayDto,
        org_environments::PutEnvironmentProjectPrivilegeGrantRequest,
        org_environments::EnvironmentProjectDto,
        api::libraries::OrgLibrariesDto,
        api::libraries::LibraryInstallationDto,
        api::libraries::LibraryYankDto,
        api::libraries::FetchLibraryRequest,
        api::libraries::FetchedLibraryDto,
        api::libraries::InstalledVersionDto,
        api::libraries::InstallLibraryRequest,
        api::libraries::YankLibraryRequest,
        libraries::YankImpactDto,
        CompileErrorDto,
        CodedError,
        CompileErrorResponse,
        refused_runs::RefusedRunDto,
        refused_runs::RefusedRunListResponse,
        schedules::ScheduleDto,
        schedules::ScheduleFireDto,
        schedules::ScheduleListResponse,
        libraries::YankImpactRunDto,
        run_origin::OriginLinkDto,
        run_origin::RunYankDto,
        StepCredentialsDto,
        GivenCloudIdentityDto,
        GivenForgeTokenDto,
        withheld::WithheldDto,
        withheld::RunWithheldDto,
        withheld_config::PrivilegedPlacementDto,
        run_origin::RunEnvironmentDto,
        run_origin::GateOutputDto,
        run_origin::PluginGateViewDto,
        run_origin::BoundInputDto,
        run_origin::RenderedSpecDto,
        run_origin::StepOriginDto,
        run_origin::InvokedDto,
        WaitingForDto,
        GateVerdictDto,
        RunFailedGateDto,
        run_origin::RunManifestDto,
        api::libraries::TrustedSourceDto,
        api::libraries::TrustGrantDto,
        api::libraries::TrustSourceRequest,
        api::libraries::LibraryCloudIdentityDto,
        api::libraries::ChooseLibraryIdentityRequest,
        api::libraries::permissions::LibraryPermissionsDto,
        api::libraries::permissions::LibraryPermissionDto,
        api::libraries::permissions::GonePermissionDto,
        api::libraries::permissions::InnerLibraryDto,
        api::libraries::permissions::PermissionKindDto,
        api::libraries::permissions::PermissionChangeDto,
        policies::PolicyDto,
        policies::PolicyVersionDto,
        policies::CreatePolicyRequest,
        policies::UpdatePolicyRequest,
        policies::PolicyDecisionRecordDto,
        policies::PolicyDecisionPageDto,
        policies::PolicyTestRequest,
        policies::PolicyTestPipeline,
        policies::PolicyTestTrigger,
        policies::PolicyTestResponse,
        policies::PolicyReadsDto,
        policies::PolicyTestCompiledDto,
        policies::RuleReadsDto,
        policies::PolicyCheckRequest,
        policies::PolicyCheckResponse,
        policies::PolicyDiagnosticDto,
        policies::PolicyCheckpointDto,
        policies::PolicyImportPlanRequest,
        policies::PolicyImportPlanDto,
        policies::PolicyImportDocumentDto,
        policies::PolicyImportExistingDto,
        policies::PolicyReplayRequest,
        policies::PolicyReplayResponse,
        policies::ReplayChangeDto,
        policies::PolicyDecisionCountsDto,
        policies::PolicyCountsDto,
        api::plugin::admin::PluginCapabilityDto,
        api::plugin::admin::RequestRuleDto,
        api::plugin::admin::ConnectionSlotDto,
        api::plugin::admin::PluginManifestDto,
        api::plugin::admin::PluginUiContributionDto,
        api::plugin::frame::MintPluginFrameRequest,
        api::plugin::frame::MintPluginFrameResponse,
        crate::plugin::frame::PluginFrameDto,
        api::plugin::admin::GateDefinitionDto,
        api::plugin::admin::GateFieldDto,
        api::plugin::admin::FetchPluginManifestRequest,
        api::plugin::admin::FetchedPluginManifestDto,
        api::plugin::admin::InstalledPluginManifestDto,
        api::plugin::admin::FetchPluginUpgradeRequest,
        api::plugin::admin::ManifestDiffGroupDto,
        api::plugin::admin::ManifestDiffDto,
        api::plugin::admin::FetchedPluginUpgradeDto,
        api::plugin::admin::UpgradePluginRequest,
        api::plugin::admin::InstallationStateDto,
        api::plugin::admin::RuntimeStatusDto,
        api::plugin::admin::PluginInstallationDto,
        api::plugin::admin::UnreadablePluginDto,
        api::plugin::admin::PluginStorageDto,
        api::plugin::admin::PluginStorageRequest,
        api::plugin::admin::InstallPluginRequest,
        api::plugin::admin::UninstalledPluginDto,
        api::plugin::admin::PluginConnectionDto,
        api::plugin::admin::PluginSlotConnectionDto,
        api::plugin::admin::PluginLinkDto,
        api::plugin::admin::PluginLinkConnectionDto,
        api::plugin::admin::PluginOpenWaitDto,
        api::plugin::admin::PluginOpenWaitsDto,
        api::plugin::admin::PluginLinkBindingDto,
        api::plugin::admin::PutPluginLinkRequest,
        api::plugin::admin::LinkSlotDto,
        api::plugin::admin::LinkSlotChangeDto,
        api::plugin::admin::ManifestItemDto,
        api::plugin::admin::ManifestItemChangeDto,
        api::plugin::admin::PutPluginConnectionRequest,
        api::plugin::admin::BrokerJournalPhaseDto,
        api::plugin::admin::BrokerJournalEntryDto,
        api::plugin::admin::BrokerJournalPage,
        step_up::OpSummary,
        step_up::StepUpRefusal,
        step_up::WebauthnChallengeDto,
        api::step_up::ceremony::PasskeyDto,
        api::step_up::ceremony::MeSecurityResponse,
        api::step_up::ceremony::PasskeyRegistrationOptionsRequest,
        api::step_up::ceremony::PasskeyRegistrationRequest,
        api::step_up::ceremony::StepUpConfirmRequest,
        api::step_up::ceremony::StepUpConfirmResponse,
        api::step_up::requests::StepUpRequestDto,
        api::step_up::requests::StepUpRequestResultDto,
        api::step_up::events::SecurityEventDto,
        api::step_up::events::SecurityEventsResponse,
        api::auth::sign_ins::SignInDto,
        api::auth::sign_ins::SignInsResponse,
        api::auth::end_sessions::SessionsEndedDto,
        api::auth::all_orgs::PutAllOrgsRoleRequest,
        api::auth::access::review::AccessReviewDto,
        api::auth::access::review::AccessReviewRow,
        api::org_environments::repository_differences::RepositoryDifferencesDto,
        api::org_environments::repository_differences::DifferenceDto,
        api::org_environments::repository_differences::DifferencesSummaryDto,
        api::org_environments::repository_differences::LeftRepositoryDto,
        api::org_environments::repository_differences::PartState,
        api::auth::access::removal::PersonAccessDto,
        api::auth::access::removal::HeldRoleDto,
        api::auth::access::removal::NamedInDto,
        api::auth::access::removal::AccessRemovedDto,
        api::auth::access::removal::RemovedPersonDto,
        api::step_up::events::OrgSecuritySummary,
        step_up::admin::PasskeyResetDto
    ))
)]
pub struct ApiDoc;

/// The generated OpenAPI document as pretty JSON — the stable artifact clients
/// generate from and CI diffs against (ADR-0012, 0028). This is the exact
/// document served at `/openapi.json`.
pub fn openapi_json() -> String {
    ApiDoc::openapi()
        .to_pretty_json()
        .expect("OpenAPI document serializes")
}
