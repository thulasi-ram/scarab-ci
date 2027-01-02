//! The reads: one [`Op`] for each kind of data a GET shows.

use super::{op, ANYONE};
use crate::step_up::ops::{Access, Class, Op, OrgOf, Recorded};
use Access::{Ordinary, Sensitive};

// ADR-0086 §5: every GET names the ApiOperation of the data it exposes. The
// ids are a public contract: a token's operation list, and later OAuth
// consent and a Plugin endpoint's `may`, name them. Renaming one breaks
// every token that lists it.

/// A read operation: never governed by step-up. `access`: whether the server
/// writes down who read it.
const fn read(id: &'static str, label: &'static str, access: Access) -> Op {
    let mut op = op(
        id,
        label,
        Class::Read,
        Recorded::No("a read changes nothing"),
        "reads are never governed; ADR-0086 §5 names each by the data it exposes",
        ANYONE,
        OrgOf::None,
        &[],
        &[],
    );
    op.access = access;
    op
}

/// Health, version, metrics, the OpenAPI document and sign-in settings:
/// the routes that need no Principal.
pub static SERVER_READ: Op = read(
    "server.read",
    "Read the server's health, version and sign-in settings",
    Ordinary("needs no Principal, and is the same for everybody"),
);

/// The caller's own account: profile, identities, passkeys, own tokens, own
/// security events and the StepUpConfirmationRequests it raised.
pub static ACCOUNT_READ: Op = read(
    "account.read",
    "Read your own account",
    Ordinary("one's own"),
);

/// Repositories, their refs, Pipelines with their typed inputs, and
/// schedules.
pub static REPO_READ: Op = read(
    "repo.read",
    "Read repositories, refs, Pipelines and schedules",
    Ordinary("what the forge shows the same people"),
);

/// Runs and Steps: status, events, the step graph, results, what an Attempt
/// consumed, refused deliveries, pending gate waits and a Run's Policy
/// decisions.
pub static RUN_READ: Op = read(
    "run.read",
    "Read Runs and Steps",
    Ordinary("an open page asks every second or so, and each line would hide the others"),
);

/// The logs of Steps and of their service containers.
pub static STEP_LOGS_READ: Op = read("step.logs.read", "Read Step logs", Sensitive);

/// A Step's workspace files.
pub static STEP_WORKSPACE_READ: Op = read(
    "step.workspace.read",
    "Read a Step's workspace files",
    Sensitive,
);

/// A Run's artifacts: the list and the files.
pub static RUN_ARTIFACTS_READ: Op = read("run.artifacts.read", "Read a Run's artifacts", Sensitive);

/// The file a Run took for a `type: file` input, downloaded. Seeing that a
/// Run has a file (its name, size and SHA-256) is `run.read`.
pub static RUN_FILES_READ: Op = read("run.files.read", "Download a Run's file inputs", Sensitive);

/// Role bindings, members, Principal search and the org's API tokens.
pub static ACCESS_READ: Op = read(
    "access.read",
    "Read role bindings, members and API tokens",
    Ordinary("the pages of an org show it to its members all day"),
);

/// Who has access to an org or to the whole install, with the names of
/// everyone: its own operation, so a token that lists members cannot read it.
pub static ACCESS_REVIEW_READ: Op = {
    let mut op = read(
        "access_review.read",
        "Read who has access, for a review",
        Sensitive,
    );
    op.recorded = Recorded::ByHandler;
    op
};

/// What every repository of an org sets differently from it. Its own operation:
/// one answer has the exceptions of all of them, and for an Admin the names of
/// their secrets.
pub static REPOSITORY_DIFFERENCES_READ: Op = {
    let mut op = read(
        "repository_differences.read",
        "Read what repositories set differently from the org",
        Sensitive,
    );
    op.recorded = Recorded::ByHandler;
    op
};

/// Security events, their summary, leak check limits and a plugin's broker
/// journal.
pub static SECURITY_READ: Op = read("security.read", "Read security events", Sensitive);

/// Secret names and where each is set. Never a value: no route returns one.
pub static SECRET_NAMES_READ: Op = read(
    "secret.names.read",
    "Read secret names",
    Ordinary("names only: no route returns a value"),
);

/// Environments, Policies and their decisions, libraries, plugins, forge
/// connections and the org's Fork Run approval setting.
pub static SETTINGS_READ: Op = read(
    "settings.read",
    "Read Environments, Policies, libraries, plugins and connections",
    Ordinary("settings hold no credential, and every change of one is recorded"),
);
