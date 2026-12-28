//! The catalogue: one [`Op`] for each governed route, and [`ALL`] of them.

mod repairs;

pub use repairs::*;

use scarab_identity::Role;

use crate::step_up::ops::describe::{
    describe_cloud_identity, describe_generic, describe_library_install, describe_library_trust,
    describe_library_unyank, describe_secret_match,
};
use crate::step_up::ops::{
    Class, Mode, Op, OrgOf, ProjectOf, Recorded, StepUpMachineUse, DEFAULT_MAX_REQUEST_BODY,
};

#[allow(clippy::too_many_arguments)]
const fn op(
    id: &'static str,
    label: &'static str,
    class: Class,
    recorded: Recorded,
    adr: &'static str,
    min_role: Option<Role>,
    org_of: OrgOf,
    redact: &'static [&'static str],
    target: &'static [&'static str],
) -> Op {
    Op {
        id,
        label,
        class,
        recorded,
        adr,
        min_role,
        org_of,
        project_of: ProjectOf::None,
        redact,
        target,
        describe: describe_generic,
        machine: StepUpMachineUse::Requestable,
        takes_idempotency_key: false,
        max_request_body: DEFAULT_MAX_REQUEST_BODY,
        digest_without_redacted: false,
    }
}

const ADMIN: Option<Role> = Some(Role::Admin);

const MEMBER: Option<Role> = Some(Role::Member);

const VIEWER: Option<Role> = Some(Role::Viewer);

const ANYONE: Option<Role> = None;

const W: Mode = Mode::Window;

const A: Mode = Mode::AlwaysAsk;

// --- reads ------------------------------------------------------------------
//
// ADR-0086 §5: every GET names the ApiOperation of the data it exposes. The
// ids are a public contract: a token's operation list, and later OAuth
// consent and a Plugin endpoint's `may`, name them. Renaming one breaks
// every token that lists it.

/// A read operation: never governed by step-up.
const fn read(id: &'static str, label: &'static str) -> Op {
    op(
        id,
        label,
        Class::Read,
        Recorded::No("a read changes nothing"),
        "reads are never governed; ADR-0086 §5 names each by the data it exposes",
        ANYONE,
        OrgOf::None,
        &[],
        &[],
    )
}

/// Health, version, metrics, the OpenAPI document and sign-in settings:
/// the routes that need no Principal.
pub static SERVER_READ: Op = read(
    "server.read",
    "Read the server's health, version and sign-in settings",
);

/// The caller's own account: profile, identities, passkeys, own tokens, own
/// security events and the StepUpConfirmationRequests it raised.
pub static ACCOUNT_READ: Op = read("account.read", "Read your own account");

/// Repositories, their refs, Pipelines with their typed inputs, and
/// schedules.
pub static REPO_READ: Op = read(
    "repo.read",
    "Read repositories, refs, Pipelines and schedules",
);

/// Runs and Steps: status, events, the step graph, results, what an Attempt
/// consumed, refused deliveries, pending gate waits and a Run's Policy
/// decisions.
pub static RUN_READ: Op = read("run.read", "Read Runs and Steps");

/// The logs of Steps and of their service containers.
pub static STEP_LOGS_READ: Op = read("step.logs.read", "Read Step logs");

/// A Step's workspace files.
pub static STEP_WORKSPACE_READ: Op = read("step.workspace.read", "Read a Step's workspace files");

/// A Run's artifacts: the list and the files.
pub static RUN_ARTIFACTS_READ: Op = read("run.artifacts.read", "Read a Run's artifacts");

/// The file a Run took for a `type: file` input, downloaded. Seeing that a
/// Run has a file (its name, size and SHA-256) is `run.read`.
pub static RUN_FILES_READ: Op = read("run.files.read", "Download a Run's file inputs");

/// Role bindings, members, Principal search and the org's API tokens.
pub static ACCESS_READ: Op = read("access.read", "Read role bindings, members and API tokens");

/// Security events, their summary, leak check limits and a plugin's broker
/// journal.
pub static SECURITY_READ: Op = read("security.read", "Read security events");

/// Secret names and where each is set. Never a value: no route returns one.
pub static SECRET_NAMES_READ: Op = read("secret.names.read", "Read secret names");

/// Environments, Policies and their decisions, libraries, plugins, forge
/// connections and the org's Fork Run approval setting.
pub static SETTINGS_READ: Op = read(
    "settings.read",
    "Read Environments, Policies, libraries, plugins and connections",
);

// --- not governed -----------------------------------------------------------

pub static AUTH_LOGIN: Op = op(
    "auth.login",
    "Log in",
    Class::NotGoverned("authentication; a login never counts as a step-up"),
    Recorded::No("signing in changes nothing but the session it starts"),
    "§1",
    ANYONE,
    OrgOf::None,
    &["/credential", "/code_verifier"],
    &[],
);

pub static AUTH_LOGOUT: Op = op(
    "auth.logout",
    "Log out",
    Class::NotGoverned("ends the session"),
    Recorded::No("signing out changes nothing but the session it ends"),
    "-",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static RUN_CREATE: Op = op(
    "run.create",
    "Create a run",
    Class::NotGoverned("dispatching a run is off the list"),
    Recorded::InRunLog,
    "§3 not on the list",
    MEMBER,
    OrgOf::None,
    &[],
    &[],
);

pub static STEP_RERUN: Op = op(
    "step.rerun",
    "Rerun a step",
    Class::NotGoverned("a run write"),
    Recorded::InRunLog,
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);

pub static STEP_RETRY: Op = op(
    "step.retry",
    "Retry a step",
    Class::NotGoverned("re-asks its gates, never releases one"),
    Recorded::InRunLog,
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);

pub static SNAPSHOTS_PIN: Op = op(
    "run.snapshots_pin",
    "Pin a run's snapshots",
    Class::NotGoverned("extends retention"),
    Recorded::InRunLog,
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id"],
);

pub static GATE_RELEASE: Op = op(
    "gate.release_external",
    "Release an external or plugin gate",
    Class::NotGoverned(
        "the external-gate HMAC token is the approval (ADR-0034), or a plugin's scarab-api \
         token answers a gate that names it (ADR-0076 §7); a machine, no session",
    ),
    Recorded::InRunLog,
    "§5",
    ANYONE,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);

pub static STEP_RESULTS: Op = op(
    "step.results_ingest",
    "Ingest step results",
    Class::NotGoverned("the sidecar's fence token (ADR-0042)"),
    Recorded::No("a machine sends what its own Attempt produced; the Run keeps it"),
    "-",
    ANYONE,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);

pub static ENV_LEGACY_PUT: Op = op(
    "environment.legacy_put",
    "Write a per-repo environment",
    Class::NotGoverned("retired, always 410 (ADR-0071)"),
    Recorded::No("retired: it changes nothing"),
    "-",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &[],
);

pub static ENV_LEGACY_DELETE: Op = op(
    "environment.legacy_delete",
    "Delete a per-repo environment",
    Class::NotGoverned("retired, always 410 (ADR-0071)"),
    Recorded::No("retired: it changes nothing"),
    "-",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &[],
);

pub static CONNECTION_RESYNC: Op = op(
    "connection.resync",
    "Resync a forge connection",
    // Moves this org's Projects off connections that do not serve it through
    // the same store call as `connection.bind_repo`, so it is governed the
    // same way (else it is a bulk bypass of that crown jewel).
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits (AMBIG)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id"],
);

pub static CONNECTION_WEBHOOK: Op = op(
    "connection.webhook_register",
    "Register a repo webhook",
    Class::NotGoverned("idempotent re-registration for an already-bound repo"),
    Recorded::ByGuard,
    "§3 ForgeConnection edits (AMBIG)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id", "path:owner", "path:name"],
);

pub static SECRET_CELL_SILENCE: Op = op(
    "secret_matrix.silence",
    "Silence a secret-matrix cell",
    Class::NotGoverned("an advisory annotation"),
    Recorded::ByGuard,
    "-",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
);

pub static SECRET_CELL_UNSILENCE: Op = op(
    "secret_matrix.unsilence",
    "Unsilence a secret-matrix cell",
    Class::NotGoverned("an advisory annotation"),
    Recorded::ByGuard,
    "-",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
);

pub static DISPATCH: Op = op(
    "repo.dispatch",
    "Dispatch a pipeline",
    Class::NotGoverned("dispatching a Deploy Run is off the list; its Environment governs it"),
    Recorded::InRunLog,
    "§3 not on the list",
    MEMBER,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
);

/// A file for a later Run's `type: file` input (ADR-0096 §3). Not on
/// [`DELEGABLE_OPERATIONS`](crate::step_up::ops::DELEGABLE_OPERATIONS): an
/// app never uploads.
pub static REPO_UPLOAD: Op = op(
    "repo.upload",
    "Upload a file for a Run",
    Class::NotGoverned("a file for a later Run; nothing runs, and the body streams"),
    Recorded::No("the Upload's own row says who sent the file, and the Run that takes it logs it"),
    "§3 not on the list",
    MEMBER,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:repo"],
)
.in_project(ProjectOf::Path("repo"));

pub static WEBHOOK_GITHUB: Op = op(
    "webhook.github",
    "GitHub webhook delivery",
    Class::NotGoverned("an HMAC-verified machine delivery"),
    Recorded::No("a machine delivery; its own row keeps it and what came of it"),
    "-",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static WEBHOOK_FORGEJO: Op = op(
    "webhook.forgejo",
    "Forgejo webhook delivery",
    Class::NotGoverned("an HMAC-verified machine delivery"),
    Recorded::No("a machine delivery; its own row keeps it and what came of it"),
    "-",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static WEBHOOK_FORGEJO_CONNECTION: Op = op(
    "webhook.forgejo.connection",
    "Forgejo webhook delivery for one connection",
    Class::NotGoverned("an HMAC-verified machine delivery"),
    Recorded::No("a machine delivery; its own row keeps it and what came of it"),
    "-",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

// --- exempt (tightening) ----------------------------------------------------

pub static TOKEN_REVOKE: Op = op(
    "token.revoke",
    "Revoke an API token",
    Class::Exempt("revocation tightens"),
    Recorded::InTransaction,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static TOKEN_REVOKE_OWN: Op = op(
    "token.revoke_own",
    "Revoke one of your API tokens",
    Class::Exempt("revocation tightens"),
    Recorded::InTransaction,
    "§3 not on the list",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:id"],
)
// Its handler checks ownership only, so it refuses a token: a leaked
// read-only token must not revoke its owner's other tokens.
.not_by_token();

pub static RUN_CANCEL: Op = op(
    "run.cancel",
    "Cancel a run",
    Class::Exempt("cancelling a Run"),
    Recorded::InRunLog,
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id"],
);

pub static GATE_REJECT: Op = op(
    "gate.reject",
    "Reject a gate",
    Class::Exempt("a reject can only fail a Gate, never release one"),
    Recorded::InRunLog,
    "§3 not on the list",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);

pub static PRIVILEGE_GRANT_DELETE: Op = op(
    "environment.privilege_grant.delete",
    "Withdraw a privilege grant",
    Class::Exempt("withdrawing a grant tightens"),
    Recorded::InTransaction,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
);

pub static PLUGIN_UNINSTALL: Op = op(
    "plugin.uninstall",
    "Uninstall a plugin",
    Class::Exempt("uninstall"),
    Recorded::InTransaction,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);

pub static PLUGIN_KILL: Op = op(
    "plugin.kill",
    "Kill a plugin",
    Class::Exempt("the kill switch"),
    Recorded::InTransaction,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);

pub static PLUGIN_CONNECTION_DELETE: Op = op(
    "plugin_connection.delete",
    "Remove a plugin connection",
    Class::Exempt("removes an outbound channel"),
    Recorded::ByGuard,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "path:slot", "path:connection"],
);

pub static PLUGIN_LINK_DELETE: Op = op(
    "plugin_link.delete",
    "Clear a plugin link",
    Class::Exempt("the plugin's page loses a link"),
    Recorded::ByGuard,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "path:slot", "path:connection"],
);

// ADR 0097 §7: the broker refuses a suspended connection's calls, as the
// kill switch refuses an installation's; the binding stays.
pub static PLUGIN_CONNECTION_SUSPEND: Op = op(
    "plugin_connection.suspend",
    "Suspend a plugin connection",
    Class::Exempt("suspending tightens"),
    Recorded::InTransaction,
    "§3 not on the list (as plugin.kill)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "path:slot", "path:connection"],
);

pub static PLUGIN_STORAGE_DELETE: Op = op(
    "plugin.storage.delete",
    "Stop mounting a plugin's storage",
    Class::Exempt("the plugin loses access to the claim; the claim and its data stay"),
    Recorded::ByGuard,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);

// --- crown jewels, the window satisfies them ---------------------------------

pub static IDENTITY_LINK: Op = op(
    "identity.link",
    "Link a login identity",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 identity links",
    ANYONE,
    OrgOf::None,
    &[],
    &["body:/provider"],
)
.browser_only();

pub static IDENTITY_UNLINK: Op = op(
    "identity.unlink",
    "Unlink a login identity",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 identity links (AMBIG)",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:provider"],
)
.browser_only();

pub static BINDING_PUT: Op = op(
    "binding.put",
    "Change a role binding",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 role changes",
    ADMIN,
    OrgOf::KnownPath("org"),
    &[],
    &["path:org", "body:/project", "body:/subject"],
);

pub static BINDING_DELETE: Op = op(
    "binding.delete",
    "Revoke a role binding",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 role changes (AMBIG: a revoke is a lock-out vector)",
    ADMIN,
    OrgOf::KnownPath("org"),
    &[],
    &["path:org", "query:project", "query:subject"],
);

pub static BINDINGS_IMPORT: Op = op(
    "binding.import",
    "Import role bindings from the forge",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 role changes",
    ADMIN,
    OrgOf::KnownPath("org"),
    &[],
    &["path:org", "path:repo"],
)
.in_project(ProjectOf::Path("repo"));

pub static SECRET_PUT: Op = op(
    "secret.put",
    "Write a secret",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 secret writes",
    ADMIN,
    OrgOf::Body("/org"),
    &["/value"],
    &["body:/org", "body:/repo", "body:/environment", "body:/name"],
)
.in_project(ProjectOf::Body("/repo"))
// A secret value (a certificate chain, a kubeconfig) may be bigger.
.max_request_body(256 * 1024);

pub static SECRET_DELETE: Op = op(
    "secret.delete",
    "Delete a secret",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 secret writes; irreversible destruction",
    ADMIN,
    OrgOf::Query("org"),
    &[],
    &["query:org", "query:repo", "query:environment", "query:name"],
)
.in_project(ProjectOf::Query("repo"));

pub static CLOUD_IDENTITY_CREATE: Op = op(
    "cloud_identity.create",
    "Define a cloud identity",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0090: a cloud identity is Environment authority, changed like a secret",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &[
        "path:org",
        "body:/project",
        "body:/environment",
        "body:/name",
    ],
)
.in_project(ProjectOf::Body("/project"))
.describe_with(describe_cloud_identity);

// The Project of an identity addressed by id is in the stored record, which
// the guard reads, so a token scoped to that Project may raise a step-up
// request for these two, as for a create.
pub static CLOUD_IDENTITY_UPDATE: Op = op(
    "cloud_identity.update",
    "Change a cloud identity",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0090: a cloud identity is Environment authority, changed like a secret",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
)
.in_project(ProjectOf::CloudIdentity)
.describe_with(describe_cloud_identity);

pub static CLOUD_IDENTITY_DELETE: Op = op(
    "cloud_identity.delete",
    "Delete a cloud identity",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0090: a cloud identity is Environment authority; irreversible destruction",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
)
.in_project(ProjectOf::CloudIdentity);

pub static SECRET_MATCH: Op = op(
    "secret.match",
    "Check a value against secrets",
    // Every check asks for a passkey confirmation of its own; a window
    // opened for another operation does not count. Conditional only so the
    // handler asks after it has checked the request (role, size, the org's
    // limits), so a refused check costs no confirmation.
    Class::Conditional {
        mode: A,
        rule: "always, once the request is checked",
    },
    Recorded::ByHandler,
    "§3 secret reads: compares pasted text with every stored value of the org",
    ADMIN,
    OrgOf::Path("org"),
    &["/text"],
    &["path:org"],
)
.describe_with(describe_secret_match)
// Only a human in a browser: no API token or Bearer session may check, so
// no request is raised and no body is parked or sealed.
.browser_only()
// The pasted text is not digested either: the confirmation's challenge
// commits to the org and the operation only.
.digest_without_redacted();

pub static LEAK_CHECK_LIMITS_PUT: Op = op(
    "secret.match_limits",
    "Change the org's leak check limits",
    // Every change asks for a passkey confirmation of its own. Conditional
    // so the summary can show the old and the new limits, which only the
    // handler knows; a request that changes nothing is exempt.
    Class::Conditional {
        mode: A,
        rule: "always, unless the request changes nothing",
    },
    Recorded::InTransaction,
    "§3 not on the list: the limits on secret.match (owner decision 2026-11-25)",
    Some(Role::Owner),
    OrgOf::Path("org"),
    &[],
    &["path:org"],
)
.browser_only();

pub static MEMBER_GROUP_CREATE: Op = op(
    "member_group.create",
    "Create a member group",
    Class::NotGoverned("a new group has no members"),
    Recorded::InTransaction,
    "ADR-0098: a group is an Environment approver only",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/name"],
);

pub static MEMBER_GROUP_RENAME: Op = op(
    "member_group.rename",
    "Rename a member group",
    Class::Conditional {
        mode: W,
        rule: "the Helm chart names an approver group of the new name that was not found",
    },
    Recorded::InTransaction,
    "ADR-0101 §4: that name makes the group's people approvers; otherwise ADR-0098, an \
     Environment names a group by id",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static MEMBER_GROUP_DELETE: Op = op(
    "member_group.delete",
    "Delete a member group",
    Class::Exempt("refused while an Environment names the group"),
    Recorded::InTransaction,
    "ADR-0098",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static MEMBER_GROUP_MEMBER_ADD: Op = op(
    "member_group.member.add",
    "Add people to a member group",
    // Conditional only so the handler can name the group and the people in
    // the confirmation: the request has the group's id.
    Class::Conditional {
        mode: W,
        rule: "always, once the request is checked",
    },
    Recorded::InTransaction,
    "ADR-0098: whoever is in a group may approve for each Environment that names it",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static MEMBER_GROUP_MEMBER_REMOVE: Op = op(
    "member_group.member.remove",
    "Remove a person from a member group",
    Class::Exempt("takes an approver away"),
    Recorded::InTransaction,
    "ADR-0098",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id", "path:principal"],
);

pub static FORGE_GROUP_ADD: Op = op(
    "forge_group.add",
    "Let approvers name a forge team",
    Class::Conditional {
        mode: W,
        rule: "the Helm chart names the team as an approver and it was not found",
    },
    Recorded::InTransaction,
    "ADR-0101 §4: that makes the team's people approvers; otherwise ADR-0098, naming it on an \
     Environment is judged there",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/connection", "body:/team_id"],
);

pub static FORK_RUN_APPROVAL_PUT: Op = op(
    "fork_run_approval.put",
    "Change the org's Fork Run approval setting",
    // A change that gates fewer Runs of fork code (`all` → `agent_started`,
    // `all` → `off`, `agent_started` → `off`) asks for a passkey
    // confirmation of its own. One that gates more, or a request that
    // changes nothing, is exempt.
    Class::Conditional {
        mode: A,
        rule: "the new setting gates fewer Runs of fork code",
    },
    Recorded::InTransaction,
    "ADR-0086 §9: loosening the setting needs a step-up",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
)
// Only a human in a browser: no API token, Bearer session or app acting
// for someone may change it, so no request is raised for a machine.
.browser_only();

pub static ENVIRONMENT_DELETE: Op = op(
    "environment.delete",
    "Delete an Environment",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 irreversible destruction",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);

pub static ENVIRONMENT_APPROVER_CONFIRM: Op = op(
    "environment.approver.confirm",
    "Confirm a person the Helm chart names as an approver",
    // Conditional only so the handler can name the person in the
    // confirmation: the request has their id.
    Class::Conditional {
        mode: W,
        rule: "always, once the request is checked",
    },
    Recorded::InTransaction,
    "ADR-0101 §4: the person may approve for the Environment",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "body:/name"],
);

pub static ENVIRONMENT_MAINTAINER_GRANT: Op = op(
    "environment.maintainer.grant",
    "Make a person a maintainer of an Environment",
    // Conditional only so the handler can name the person in the
    // confirmation: the request may have their id.
    Class::Conditional {
        mode: W,
        rule: "always, once the request is checked",
    },
    Recorded::InTransaction,
    "ADR-0103: the person may change the Environment's protection rules",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "body:/person"],
);

pub static ENVIRONMENT_MAINTAINER_REVOKE: Op = op(
    "environment.maintainer.revoke",
    "Remove a maintainer of an Environment",
    Class::Exempt("takes access away"),
    Recorded::InTransaction,
    "ADR-0103",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:principal"],
);

pub static ENVIRONMENT_DUPLICATE: Op = op(
    "environment.duplicate",
    "Duplicate an Environment",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 secret writes; EnvironmentProjectEligibility (copies both)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);

pub static OVERLAY_DELETE: Op = op(
    "environment.overlay.delete",
    "Delete a project's Environment overlay",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 Environment loosening (back to the baseline)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
)
.in_project(ProjectOf::Path("project"));

pub static PLUGIN_ENABLE: Op = op(
    "plugin.enable",
    "Re-enable a killed plugin",
    Class::CrownJewel(W),
    Recorded::InTransaction,
    "§3 plugin install (AMBIG: the inverse of the kill switch)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);

pub static PLUGIN_CONNECTION_RESUME: Op = op(
    "plugin_connection.resume",
    "Resume a suspended plugin connection",
    Class::CrownJewel(W),
    Recorded::InTransaction,
    "§3 plugin install (as plugin.enable: the inverse of a suspend)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "path:slot", "path:connection"],
);

pub static CONNECTION_CREATE: Op = op(
    "connection.create",
    "Add a forge connection",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::BodyTrimmed("/org"),
    &["/credential"],
    &["body:/org", "body:/kind", "body:/base_url"],
);

pub static CONNECTION_DELETE: Op = op(
    "connection.delete",
    "Delete a forge connection",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits; Project deletion",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id"],
);

pub static CONNECTION_ASSIGN_ORG: Op = op(
    "connection.assign_org",
    "Assign a forge connection to an org",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::BodyTrimmed("/org"),
    &[],
    &["path:id", "body:/org"],
)
// Global admins only, and a token is never global (git-bug 19b0a45): a
// request a token raised could only ever be confirmed into a 403.
.not_by_token();

pub static CONNECTION_BIND_REPO: Op = op(
    "connection.bind_repo",
    "Bind a repository",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits (AMBIG)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id", "body:/owner", "body:/name"],
);

pub static CONNECTION_UNBIND_REPO: Op = op(
    "connection.unbind_repo",
    "Unbind a repository (delete its Project)",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 irreversible destruction (Project)",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id", "path:owner", "path:name"],
);

// GitHub Apps an org registers (git-bug 0765b19). Registering one or
// replacing its key hands Scarab a credential, so the key is redacted from
// summaries and events and never parked for a token.
pub static GITHUB_APP_REGISTER: Op = op(
    "github_app.register",
    "Register a GitHub App",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Path("org"),
    &["/private_key"],
    &["path:org", "body:/app_id"],
)
.not_by_token();

pub static GITHUB_APP_REPLACE_KEY: Op = op(
    "github_app.replace_key",
    "Replace a GitHub App's private key",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Path("org"),
    &["/private_key"],
    &["path:org", "path:app_id"],
)
.not_by_token();

pub static GITHUB_APP_ROTATE_WEBHOOK_SECRET: Op = op(
    "github_app.rotate_webhook_secret",
    "Rotate a GitHub App's webhook secret",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:app_id"],
);

pub static GITHUB_APP_SYNC: Op = op(
    "github_app.sync",
    "Register a GitHub App's installations",
    // Creates connections, as `connection.create` does: governed the same
    // way, so it is not a bulk way around that crown jewel.
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    // `confirm` names the installation the admin confirms: the passkey
    // confirms that one.
    &["path:org", "path:app_id", "query:confirm"],
);

pub static GITHUB_APP_DELETE: Op = op(
    "github_app.delete",
    "Remove a GitHub App",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:app_id"],
);

pub static CONNECTION_SET_GITHUB_APP: Op = op(
    "connection.set_github_app",
    "Move a GitHub connection to another App",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 ForgeConnection edits",
    ADMIN,
    OrgOf::Connection,
    &[],
    &["path:id", "body:/app_id"],
);

// The debug shell (git-bug 606102b): a WebSocket GET, governed like a write.
// A shell into a step Pod reads its environment and acts with its
// credentials. A WebSocket upgrade cannot be held and replayed, so no
// machine caller can raise a request for it: browser sessions only.
pub static STEP_ATTACH: Op = op(
    "step.attach",
    "Open a shell in a running step's Pod",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 a shell into a step Pod (git-bug 606102b)",
    ADMIN,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
)
.browser_only();

pub static STEP_DEBUG_POD: Op = op(
    "step.debug_pod",
    "Open a shell in a fresh Pod of a step",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "§3 a shell into a step Pod (git-bug 606102b)",
    ADMIN,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
)
.browser_only();

// Deleting a snapshot pin shortens how long a Run's snapshots are kept: a
// loosening, so a step-up (git-bug 9bbaa1d). Pinning extends it and is not
// governed.
pub static SNAPSHOTS_UNPIN: Op = op(
    "run.snapshots_unpin",
    "Unpin a run's snapshots",
    Class::CrownJewel(W),
    Recorded::InRunLog,
    "§3 shortening retention (git-bug 9bbaa1d)",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id"],
);

// --- crown jewels, always ask ------------------------------------------------

// Any human may mint a personal token up to the role they hold in its scope
// (git-bug a4cb94f), so the lowest role the handler accepts is Viewer.
pub static TOKEN_MINT: Op = op(
    "token.mint",
    "Create an API token",
    Class::CrownJewel(A),
    Recorded::ByGuard,
    "§3/§4 API token creation",
    VIEWER,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/project", "body:/name"],
)
.not_by_token()
.with_idempotency_key();

pub static TOKEN_MINT_OWN: Op = op(
    "token.mint_own",
    "Create a personal API token",
    Class::CrownJewel(A),
    Recorded::ByGuard,
    "§3/§4 API token creation",
    VIEWER,
    OrgOf::Body("/org"),
    &[],
    &["body:/org", "body:/project", "body:/name"],
)
.not_by_token()
.with_idempotency_key();

// The endpoint extension point (ADR-0086 §1): a caller's own `oauth` token
// for that endpoint authenticates it, never a session or an issued token.
pub static PLUGIN_ENDPOINT: Op = op(
    "plugin.endpoint",
    "Call a plugin's endpoint",
    Class::NotGoverned(
        "the caller's oauth token for this endpoint is the authority, held to the operations \
         it was granted; nothing it does can raise or satisfy a step-up",
    ),
    Recorded::No("a call to the plugin; what the plugin changes for its caller is recorded as that operation"),
    "ADR-0086 §1-§2",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id", "path:endpoint_path"],
);

// Framed Plugin UI: the web UI mints a frame session for the viewer's own
// browser, and the frame's data calls answer a CORS preflight.
pub static PLUGIN_FRAME_MINT: Op = op(
    "plugin.frame.mint",
    "Open a plugin's page on a Run page",
    Class::NotGoverned(
        "a session to show a plugin's page for a Run the viewer can already read; it \
         grants the plugin nothing and the viewer nothing new",
    ),
    Recorded::No("it changes nothing but the page session it starts, which ends with the viewer's"),
    "framed plugin UI",
    VIEWER,
    OrgOf::Run,
    &[],
    &["path:id", "body:/installation_id", "body:/point"],
)
.browser_only();

pub static PLUGIN_FRAME_PREFLIGHT: Op = op(
    "plugin.frame.preflight",
    "Answer a plugin frame's CORS preflight",
    Class::NotGoverned("a CORS preflight: it reads and grants nothing"),
    Recorded::No("it changes nothing"),
    "framed plugin UI",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

// The OAuth authorization server (ADR-0086 §7).
pub static OAUTH_AUTHORIZATION_REQUEST: Op = op(
    "oauth.authorization_request",
    "Check an OAuth authorization request",
    Class::NotGoverned("reads the client's metadata and describes the request; grants nothing"),
    Recorded::No("it changes nothing"),
    "ADR-0086 §7",
    ANYONE,
    OrgOf::None,
    &[],
    &["body:/client_id", "body:/resource"],
)
.browser_only();

// Every consent asks for a passkey of its own, bound to this client, this
// endpoint and these operations (the digest covers the whole body).
pub static OAUTH_CONSENT: Op = op(
    "oauth.consent",
    "Connect an app to a plugin endpoint",
    Class::CrownJewel(A),
    Recorded::ByGuard,
    "ADR-0086 §7: granting a token is a crown jewel, as minting one is",
    VIEWER,
    OrgOf::Resource("/resource"),
    &[],
    &["body:/client_id", "body:/resource"],
)
.browser_only();

pub static OAUTH_TOKEN: Op = op(
    "oauth.token",
    "Exchange an OAuth code or refresh secret",
    Class::NotGoverned("the code verifier or the refresh secret is the credential; a machine call"),
    Recorded::No("it renews what a recorded consent granted"),
    "ADR-0086 §7",
    ANYONE,
    OrgOf::None,
    &["/code", "/code_verifier", "/refresh_token"],
    &[],
);

pub static OAUTH_GRANT_REVOKE_OWN: Op = op(
    "oauth.grant.revoke_own",
    "Disconnect one of your connected apps",
    Class::Exempt("revocation tightens"),
    Recorded::InTransaction,
    "ADR-0086 §7",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:id"],
)
// Its handler checks ownership only, so it refuses a token.
.not_by_token();

pub static OAUTH_CLIENT_METADATA_HOST_ADD: Op = op(
    "oauth.client_metadata_host.add",
    "Allow a host to serve OAuth client metadata",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0086 §7: adding a host loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:host"],
);

pub static OAUTH_CLIENT_METADATA_HOST_REMOVE: Op = op(
    "oauth.client_metadata_host.remove",
    "Stop allowing a host to serve OAuth client metadata",
    Class::Exempt("removing a host tightens"),
    Recorded::ByGuard,
    "ADR-0086 §7",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:host"],
);

pub static OAUTH_LOOPBACK_REDIRECTS_PUT: Op = op(
    "oauth.loopback_redirects.put",
    "Allow or refuse apps on a person's computer (OAuth loopback redirects)",
    // Turning it on lets apps on people's computers connect, and asks for a
    // step-up. Turning it off, or a request that changes nothing, is exempt.
    Class::Conditional {
        mode: W,
        rule: "turning it on",
    },
    Recorded::InTransaction,
    "ADR-0086 §7: allowing loopback redirects loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static PLUGIN_FETCH: Op = op(
    "plugin.fetch",
    "Fetch a plugin manifest to review",
    Class::NotGoverned("reads a manifest for review; installs nothing"),
    Recorded::No("it changes nothing"),
    "ADR-0072 §1-2",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
);

pub static PLUGIN_UPGRADE_FETCH: Op = op(
    "plugin.upgrade_fetch",
    "Fetch a plugin manifest to review an upgrade",
    Class::NotGoverned("reads a manifest and compares it with the installed one; changes nothing"),
    Recorded::No("it changes nothing"),
    "ADR-0072 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name"],
);

pub static PLUGIN_INSTALL: Op = op(
    "plugin.install",
    "Install a plugin",
    Class::CrownJewel(A),
    Recorded::ByGuard,
    "§3/§4 plugin install",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/name"],
);

// Always asked, and Conditional only so the handler asks once it has checked
// the request and can name what the address pointed at before, as
// `library.install` does.
pub static PLUGIN_ADDRESS_SET: Op = op(
    "plugin.address.set",
    "Point an address at a plugin",
    Class::Conditional {
        mode: A,
        rule: "always, once the request is checked",
    },
    Recorded::InTransaction,
    "ADR-0102 §1: apps people connected keep the address and get the plugin it points at",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:label"],
);

pub static PLUGIN_ADDRESS_STOP: Op = op(
    "plugin.address.stop",
    "Stop using a plugin's address",
    Class::Conditional {
        mode: A,
        rule: "always, once the request is checked",
    },
    Recorded::InTransaction,
    "ADR-0102 §1: ends the connection of everybody who uses the address",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:label"],
);

pub static PLUGIN_CONNECTION_PUT: Op = op(
    "plugin_connection.put",
    "Set a plugin connection",
    Class::CrownJewel(A),
    Recorded::ByGuard,
    "§3/§4 PluginConnection create/edit and its destination",
    ADMIN,
    OrgOf::Path("org"),
    &["/credential"],
    &["path:org", "path:name", "path:slot", "path:connection"],
);

// The second half of a link that folds in a Principal holding passkeys
// (ADR-0079 §2): the request is itself a passkey ceremony, answered by a
// passkey of the folded Principal, like `step_up.confirm`.
pub static IDENTITY_MERGE_CONFIRM: Op = op(
    "identity.merge_confirm",
    "Confirm an identity merge with the merged account's passkey",
    Class::Ceremony,
    Recorded::ByGuard,
    "§3 identity links; ADR-0079 §2",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static PASSKEY_REMOVE: Op = op(
    "passkey.remove",
    "Remove a passkey",
    Class::CrownJewel(A),
    Recorded::InTransaction,
    "§2/§4 passkey removal",
    ANYONE,
    OrgOf::None,
    &[],
    &["path:id"],
);

pub static PASSKEY_RESET: Op = op(
    "passkey.reset",
    "Reset a member's passkeys",
    Class::CrownJewel(A),
    Recorded::InTransaction,
    "§2/§4 passkey reset (an Owner's; the operator break-glass has no route)",
    Some(Role::Owner),
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:subject"],
);

// --- conditional (the handler decides) ---------------------------------------

pub static GATE_APPROVE: Op = op(
    "gate.approve",
    "Approve a gate",
    Class::Conditional {
        mode: W,
        rule: "the run's Environment has approvers, or an API token approves (any gate)",
    },
    Recorded::InRunLog,
    "§3 approvals on Gates of Environments with approvers; ADR-0086 §6: a token never \
     approves a gate by itself",
    MEMBER,
    OrgOf::Run,
    &[],
    &["path:id", "path:step"],
);

pub static ENVIRONMENT_PUT: Op = op(
    "environment.put",
    "Write an Environment",
    Class::NotGoverned(
        "a name, a display name and a description; the deployment sources it once governed \
         (E3) went with ADR-0074",
    ),
    Recorded::ByGuard,
    "§3 not on the list",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);

pub static ELIGIBILITY_PUT: Op = op(
    "environment.eligibility.put",
    "Change an Environment's eligible projects",
    Class::Conditional {
        mode: W,
        rule: "E2: widens eligibility",
    },
    Recorded::InTransaction,
    "§3 EnvironmentProjectEligibility",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);

pub static PROTECTION_PUT: Op = op(
    "environment.protection.put",
    "Change an Environment's protection rules",
    Class::Conditional {
        mode: W,
        rule: "E1: loosens the protection rules; for a maintainer of the Environment, any \
               change, each confirmed on its own (as always-ask)",
    },
    Recorded::InTransaction,
    "§3 protection rules; ADR-0103",
    // A maintainer below this role passes the handler's check. It must stay
    // conditional: the guard does not ask a crown jewel's caller below the
    // role, trusting the handler to refuse them.
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env"],
);

pub static OVERLAY_PUT: Op = op(
    "environment.overlay.put",
    "Change a project's Environment overlay",
    Class::Conditional {
        mode: W,
        rule: "E1 (+ gate deadline): loosens the overlay",
    },
    Recorded::InTransaction,
    "§3 protection rules (overlay)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
)
.in_project(ProjectOf::Path("project"));

pub static PRIVILEGE_GRANT_PUT: Op = op(
    "environment.privilege_grant.put",
    "Change a project's privilege grant",
    Class::Conditional {
        mode: W,
        rule: "E4: widens the privilege whitelist",
    },
    Recorded::InTransaction,
    "§3 privilege whitelist",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:env", "path:project"],
);

pub static PLUGIN_UPGRADE: Op = op(
    "plugin.upgrade",
    "Upgrade a plugin",
    Class::Conditional {
        mode: A,
        rule: "the image is not the installed one (a new digest is new code), or the new \
               manifest asks for a capability, connection slot, auth scheme, read rule, gate, \
               endpoint operation, UI contribution, step credential setting, request or variable, \
               or link slot the installed one did not, or \
               stops naming its image or names another, or (the image and manifest installed) \
               records another manifest source or connection than the installed one; a \
               same-or-narrower manifest on the installed image is exempt",
    },
    Recorded::ByGuard,
    "§3 plugin upgrade (ADR-0072 §8, §10: a new digest is new code; only a narrowing on the \
     same digest is exempt)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "body:/image"],
);

// A plugin installation's storage: the claim its Pod reads and writes.
// Re-pointing it to another claim or mount path changes what data the plugin
// sees. Each change asks for its own confirmation, as a link slot's base URL
// does, and a removal keeps the last storage, so removing and setting again
// is a change too.
pub static PLUGIN_STORAGE_PUT: Op = op(
    "plugin.storage.put",
    "Set a plugin's storage",
    Class::Conditional {
        mode: A,
        rule: "sets a claim or mount path other than the one the installation has, or had \
               last (a removal keeps it); setting storage on an installation that never had \
               any, or to the claim and mount path it has or had last, is exempt",
    },
    Recorded::ByGuard,
    "§3 ADR-0074 §7 plugin storage (as plugin_link.put: removing and setting again is a \
     change)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "body:/claim"],
);

// A plugin link slot's base URL: what the plugin's page may ask the Run page
// to open, for everyone who views a Run. Setting it, the first time
// included, sends every viewer who clicks the plugin's link there. Each
// change asks for its own confirmation, as a plugin connection's
// destination does.
pub static PLUGIN_LINK_PUT: Op = op(
    "plugin_link.put",
    "Set a plugin link",
    Class::Conditional {
        mode: A,
        rule: "sets a base URL other than the one the slot has, or had last (a clear, or an \
               upgrade that dropped the slot, keeps it), a slot's first base URL included; \
               setting a slot to the base URL it has or had last is exempt",
    },
    Recorded::ByGuard,
    "framed plugin UI (as plugin_connection.put: a link is a destination every viewer \
     follows)",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:name", "path:slot", "path:connection"],
);

pub static PASSKEY_ADD: Op = op(
    "passkey.add",
    "Add a passkey",
    Class::Conditional {
        mode: A,
        rule: "a later passkey is always-ask; the first needs a fresh browser login instead",
    },
    Recorded::No("it only starts an enrollment; finishing one is recorded"),
    "§2/§4 passkey add after the first",
    ANYONE,
    OrgOf::None,
    &[],
    &["body:/label"],
)
.browser_only();

// --- the ceremony endpoints ----------------------------------------------------

pub static PASSKEY_REGISTRATION: Op = op(
    "passkey.registration",
    "Finish enrolling a passkey",
    Class::Ceremony,
    Recorded::ByHandler,
    "§2 (consumes the challenge minted under the passkey.add rule)",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static STEP_UP_OPTIONS: Op = op(
    "step_up.options",
    "Begin a step-up",
    Class::Ceremony,
    Recorded::No("it only starts a confirmation; making one is recorded"),
    "§4",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static STEP_UP_CONFIRM: Op = op(
    "step_up.confirm",
    "Confirm a step-up",
    Class::Ceremony,
    Recorded::ByHandler,
    "§4",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static STEP_UP_REQUEST_OPTIONS: Op = op(
    "step_up.request_options",
    "Begin confirming a step-up request",
    Class::Ceremony,
    Recorded::No("it only starts a confirmation; making one is recorded"),
    "§6 (only the request's own human, in a browser)",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

pub static STEP_UP_REQUEST_CONFIRM: Op = op(
    "step_up.request_confirm",
    "Confirm a step-up request",
    Class::Ceremony,
    Recorded::ByHandler,
    "§6 (only the request's own human, in a browser; the replay is guarded as the op itself)",
    ANYONE,
    OrgOf::None,
    &[],
    &[],
);

// --- Policies (ADR-0075 §10) ------------------------------------------------
//
// Op ids say `policy.*`, never a checkpoint name: `run.create` is already the
// id of POST /v1/runs.

// A Policy may be sent as YAML of up to 64 KiB, which grows when the request
// body escapes it as a JSON string.
const POLICY_BODY: usize = 256 * 1024;

pub static POLICY_CREATE: Op = op(
    "policy.create",
    "Add an org Policy",
    Class::Conditional {
        mode: W,
        rule: "an enforced Policy that grants (a plugins_allowed setting); none for any \
               other, since adding a Policy tightens",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/policy/name"],
)
.max_request_body(POLICY_BODY);

pub static POLICY_UPDATE: Op = op(
    "policy.update",
    "Change an org Policy",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: any change to an enforced Policy, its YAML alone included; \
               none to an audit-mode one unless the change makes it grant",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
)
.max_request_body(POLICY_BODY);

pub static POLICY_DELETE: Op = op(
    "policy.delete",
    "Delete an org Policy",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: deleting an enforced Policy; not an audit-mode one",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static PROJECT_POLICY_CREATE: Op = op(
    "project_policy.create",
    "Add a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "an enforced plugins_allowed setting, as at the org; none for any other, \
               since adding a Policy tightens",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "body:/policy/name"],
)
.in_project(ProjectOf::Path("project"))
.max_request_body(POLICY_BODY);

pub static PROJECT_POLICY_UPDATE: Op = op(
    "project_policy.update",
    "Change a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: any change to an enforced Policy, its YAML alone included; \
               none to an audit-mode one unless the change makes it grant",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "path:id"],
)
.in_project(ProjectOf::Path("project"))
.max_request_body(POLICY_BODY);

pub static PROJECT_POLICY_DELETE: Op = op(
    "project_policy.delete",
    "Delete a Project typed setting",
    Class::Conditional {
        mode: W,
        rule: "ADR-0075 §10: deleting an enforced Policy; not an audit-mode one",
    },
    Recorded::ByGuard,
    "ADR-0075 §10",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:project", "path:id"],
)
.in_project(ProjectOf::Path("project"));

pub static POLICY_TEST: Op = op(
    "policy.test",
    "Test Policies",
    Class::NotGoverned("evaluates without enforcing or recording"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §9",
    ANYONE,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static POLICY_CHECK: Op = op(
    "policy.check",
    "Check a draft org Policy",
    Class::NotGoverned("compiles a draft; saves nothing"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static POLICY_IMPORT_PLAN: Op = op(
    "policy.import_plan",
    "Plan an import of org Policies",
    Class::NotGoverned("reads a file and saves nothing"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static POLICY_REPLAY: Op = op(
    "policy.replay",
    "Replay a draft Policy over recorded decisions",
    Class::NotGoverned("evaluates without enforcing or recording"),
    Recorded::No("it changes nothing"),
    "ADR-0075 §9",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static LIBRARY_FETCH: Op = op(
    "library.fetch",
    "Fetch a library version to review",
    Class::NotGoverned("stores a version for review; installs nothing"),
    Recorded::ByGuard,
    "ADR-0076 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
);

pub static LIBRARY_INSTALL: Op = op(
    "library.install",
    "Install or upgrade a library",
    // Every install, upgrade and move to another commit asks for a passkey
    // confirmation of its own; a window opened for another operation does
    // not count (git-bug bb78b79). Conditional only so the handler asks
    // after it has checked the request (git-bug 9c54b46: a wrong
    // `carry_grants` is a 400 that costs no confirmation).
    Class::Conditional {
        mode: A,
        rule: "always, once the request is checked",
    },
    Recorded::ByGuard,
    "ADR-0076 §4: installing and upgrading loosen",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/name", "body:/content_hash"],
)
.describe_with(describe_library_install);

pub static LIBRARY_REMOVE: Op = op(
    "library.remove",
    "Remove a library",
    Class::Exempt("removing a library tightens"),
    Recorded::InTransaction,
    "ADR-0076 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:id"],
);

pub static LIBRARY_YANK: Op = op(
    "library.yank",
    "Yank a library version",
    Class::Exempt("yanking tightens"),
    Recorded::InTransaction,
    "ADR-0076 §6",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/content_hash"],
);

pub static LIBRARY_UNYANK: Op = op(
    "library.unyank",
    "Lift a library yank",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0076 §6: un-yanking loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "path:hash"],
)
.describe_with(describe_library_unyank);

pub static LIBRARY_TRUST: Op = op(
    "library.trust",
    "Trust a library source",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0076 §9: trusting a source loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source"],
)
.describe_with(describe_library_trust);

pub static LIBRARY_UNTRUST: Op = op(
    "library.untrust",
    "Stop trusting a library source",
    Class::Exempt("removing trust tightens"),
    Recorded::InTransaction,
    "ADR-0076 §9",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org"],
);

pub static LIBRARY_IDENTITY_CHOOSE: Op = op(
    "library.identity.choose",
    "Choose the cloud identity a library gets",
    Class::CrownJewel(W),
    Recorded::ByGuard,
    "ADR-0099 §4: giving a library an identity loosens",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "body:/source", "body:/request"],
);

pub static LIBRARY_IDENTITY_CLEAR: Op = op(
    "library.identity.clear",
    "Take back the cloud identity a library gets",
    Class::Exempt("taking an identity back tightens"),
    Recorded::ByGuard,
    "ADR-0099 §4",
    ADMIN,
    OrgOf::Path("org"),
    &[],
    &["path:org", "query:source", "query:request"],
);

/// Every operation declared here, in declaration order. `crate::serve::routes`
/// registers each route with one of them; its tests hold this list and the
/// route table to the same set, so an operation cannot be declared without
/// a route, or registered without being here.
pub static ALL: [&Op; 142] = [
    &SERVER_READ,
    &ACCOUNT_READ,
    &REPO_READ,
    &RUN_READ,
    &STEP_LOGS_READ,
    &STEP_WORKSPACE_READ,
    &RUN_ARTIFACTS_READ,
    &RUN_FILES_READ,
    &ACCESS_READ,
    &SECURITY_READ,
    &SECRET_NAMES_READ,
    &SETTINGS_READ,
    &AUTH_LOGIN,
    &AUTH_LOGOUT,
    &RUN_CREATE,
    &STEP_RERUN,
    &STEP_RETRY,
    &SNAPSHOTS_PIN,
    &GATE_RELEASE,
    &STEP_RESULTS,
    &ENV_LEGACY_PUT,
    &ENV_LEGACY_DELETE,
    &CONNECTION_RESYNC,
    &CONNECTION_WEBHOOK,
    &SECRET_CELL_SILENCE,
    &SECRET_CELL_UNSILENCE,
    &DISPATCH,
    &REPO_UPLOAD,
    &WEBHOOK_GITHUB,
    &WEBHOOK_FORGEJO,
    &WEBHOOK_FORGEJO_CONNECTION,
    &TOKEN_REVOKE,
    &TOKEN_REVOKE_OWN,
    &RUN_CANCEL,
    &GATE_REJECT,
    &PRIVILEGE_GRANT_DELETE,
    &PLUGIN_UNINSTALL,
    &PLUGIN_KILL,
    &PLUGIN_CONNECTION_DELETE,
    &PLUGIN_LINK_DELETE,
    &PLUGIN_CONNECTION_SUSPEND,
    &PLUGIN_STORAGE_DELETE,
    &IDENTITY_LINK,
    &IDENTITY_UNLINK,
    &BINDING_PUT,
    &BINDING_DELETE,
    &BINDINGS_IMPORT,
    &SECRET_PUT,
    &SECRET_DELETE,
    &CLOUD_IDENTITY_CREATE,
    &CLOUD_IDENTITY_UPDATE,
    &CLOUD_IDENTITY_DELETE,
    &SECRET_MATCH,
    &LEAK_CHECK_LIMITS_PUT,
    &FORK_RUN_APPROVAL_PUT,
    &MEMBER_GROUP_CREATE,
    &MEMBER_GROUP_RENAME,
    &MEMBER_GROUP_DELETE,
    &MEMBER_GROUP_MEMBER_ADD,
    &MEMBER_GROUP_MEMBER_REMOVE,
    &FORGE_GROUP_ADD,
    &DIAGNOSIS_REPAIR,
    &DIAGNOSIS_MOVE_CHECK,
    &DIAGNOSIS_MOVES_REPAIR,
    &DIAGNOSIS_MOVES_CHECK,
    &ENVIRONMENT_DELETE,
    &ENVIRONMENT_APPROVER_CONFIRM,
    &ENVIRONMENT_MAINTAINER_GRANT,
    &ENVIRONMENT_MAINTAINER_REVOKE,
    &ENVIRONMENT_DUPLICATE,
    &OVERLAY_DELETE,
    &PLUGIN_ENABLE,
    &PLUGIN_CONNECTION_RESUME,
    &CONNECTION_CREATE,
    &CONNECTION_DELETE,
    &CONNECTION_ASSIGN_ORG,
    &CONNECTION_BIND_REPO,
    &CONNECTION_UNBIND_REPO,
    &GITHUB_APP_REGISTER,
    &GITHUB_APP_REPLACE_KEY,
    &GITHUB_APP_ROTATE_WEBHOOK_SECRET,
    &GITHUB_APP_SYNC,
    &GITHUB_APP_DELETE,
    &CONNECTION_SET_GITHUB_APP,
    &STEP_ATTACH,
    &STEP_DEBUG_POD,
    &SNAPSHOTS_UNPIN,
    &TOKEN_MINT,
    &TOKEN_MINT_OWN,
    &PLUGIN_ENDPOINT,
    &PLUGIN_FRAME_MINT,
    &PLUGIN_FRAME_PREFLIGHT,
    &OAUTH_AUTHORIZATION_REQUEST,
    &OAUTH_CONSENT,
    &OAUTH_TOKEN,
    &OAUTH_GRANT_REVOKE_OWN,
    &OAUTH_CLIENT_METADATA_HOST_ADD,
    &OAUTH_CLIENT_METADATA_HOST_REMOVE,
    &OAUTH_LOOPBACK_REDIRECTS_PUT,
    &PLUGIN_FETCH,
    &PLUGIN_UPGRADE_FETCH,
    &PLUGIN_INSTALL,
    &PLUGIN_ADDRESS_SET,
    &PLUGIN_ADDRESS_STOP,
    &PLUGIN_CONNECTION_PUT,
    &IDENTITY_MERGE_CONFIRM,
    &PASSKEY_REMOVE,
    &PASSKEY_RESET,
    &GATE_APPROVE,
    &ENVIRONMENT_PUT,
    &ELIGIBILITY_PUT,
    &PROTECTION_PUT,
    &OVERLAY_PUT,
    &PRIVILEGE_GRANT_PUT,
    &PLUGIN_UPGRADE,
    &PLUGIN_STORAGE_PUT,
    &PLUGIN_LINK_PUT,
    &PASSKEY_ADD,
    &PASSKEY_REGISTRATION,
    &STEP_UP_OPTIONS,
    &STEP_UP_CONFIRM,
    &STEP_UP_REQUEST_OPTIONS,
    &STEP_UP_REQUEST_CONFIRM,
    &POLICY_CREATE,
    &POLICY_UPDATE,
    &POLICY_DELETE,
    &PROJECT_POLICY_CREATE,
    &PROJECT_POLICY_UPDATE,
    &PROJECT_POLICY_DELETE,
    &POLICY_TEST,
    &POLICY_CHECK,
    &POLICY_IMPORT_PLAN,
    &POLICY_REPLAY,
    &LIBRARY_FETCH,
    &LIBRARY_INSTALL,
    &LIBRARY_REMOVE,
    &LIBRARY_YANK,
    &LIBRARY_UNYANK,
    &LIBRARY_TRUST,
    &LIBRARY_UNTRUST,
    &LIBRARY_IDENTITY_CHOOSE,
    &LIBRARY_IDENTITY_CLEAR,
];
