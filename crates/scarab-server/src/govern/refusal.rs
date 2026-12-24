//! Why a Run, or a gate of one, may not proceed: the sentences Run admission,
//! a dispatch and a gate release all answer with, written once.

use std::fmt;

/// A governance refusal, as the sentence a caller reads. Admission renders
/// it for a refused Run, a dispatch for its error, and a gate release after
/// its own `held` prefix for the two Environment refusals.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Refusal<'a> {
    /// The Run names an Environment its org does not have (ADR-0071 §10).
    UnknownEnvironment {
        org: &'a str,
        project: &'a str,
        environment: &'a str,
    },
    /// The Environment does not admit the Project (ADR-0071 §2).
    NotEligible {
        org: &'a str,
        project: &'a str,
        environment: &'a str,
    },
    /// A `run.create` Policy denied the Run; `decision_id` is the recorded
    /// decision.
    PolicyDenied {
        decision_id: &'a str,
        messages: &'a [String],
    },
    /// The Run uses a library version yanked in its org (ADR-0076 §6).
    LibraryYanked(&'a [String]),
    /// The Run reads a trigger value it cannot use (ADR-0076 §9).
    EventField(&'a [String]),
    /// A Step asks for a forge credential it may not have (ADR-0076 §9).
    ForgeToken(&'a [String]),
    /// A Step asks for a sandbox it may not have.
    Sandbox(&'a [String]),
    /// A Step asks for the registry credential, which it may not have.
    RegistryCredential(&'a [String]),
    /// A Step asks for a cloud identity the Run cannot have, or for ones that
    /// set a variable twice (ADR-0090).
    CloudIdentity(&'a [String]),
    /// A library of the Run requires a permission it does not have, or was
    /// given cloud identities that set a variable twice (ADR 0099 §6).
    LibraryPermission(&'a [String]),
}

impl fmt::Display for Refusal<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Refusal::UnknownEnvironment {
                org,
                project,
                environment,
            } => write!(
                f,
                "environment `{environment}` does not exist in org `{org}`: an org admin must create \
                 it and make `{project}` eligible for `{environment}` (ADR-0071)"
            ),
            Refusal::NotEligible {
                org,
                project,
                environment,
            } => write!(
                f,
                "project `{project}` may not deploy to environment `{environment}` in org `{org}`: an \
                 org admin must make `{project}` eligible for `{environment}` (ADR-0071)"
            ),
            Refusal::PolicyDenied {
                decision_id,
                messages,
            } => write!(
                f,
                "a run.create Policy refused this Run (decision {decision_id}): {}",
                messages.join("; ")
            ),
            Refusal::LibraryYanked(messages) => write!(
                f,
                "this Run uses a yanked library: {}",
                messages.join("; ")
            ),
            Refusal::EventField(messages) => write!(
                f,
                "this Run reads a trigger value it cannot use: {}",
                messages.join("; ")
            ),
            Refusal::ForgeToken(messages) => write!(
                f,
                "this Run asks for a forge credential it may not have: {}",
                messages.join("; ")
            ),
            Refusal::Sandbox(messages) => write!(
                f,
                "this Run asks for a sandbox it may not have: {}",
                messages.join("; ")
            ),
            Refusal::RegistryCredential(messages) => write!(
                f,
                "this Run asks for a registry credential it may not have: {}",
                messages.join("; ")
            ),
            Refusal::CloudIdentity(messages) => write!(
                f,
                "this Run asks for a cloud identity it cannot have: {}",
                messages.join("; ")
            ),
            Refusal::LibraryPermission(messages) => write!(
                f,
                "a library of this Run cannot run with the permissions it was given: {}",
                messages.join("; ")
            ),
        }
    }
}
