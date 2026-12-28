//! What a Run's library Steps get of the permissions their library's list
//! asks for (ADR 0099 §1, §6), decided when the Run is created. Run creation
//! and the policy test both call [`identity_if_ir`], beside the other values
//! taken from inputs, then [`decide`], once the Environment is known and
//! before its approval gate is added: a Step left without an optional
//! identity brings no gate.
//!
//! A Step of a library with no list has no `library_requests`, and nothing
//! here changes it.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use scarab_cloud_identity::TargetRefusal;
use scarab_engine::{DbError, LibraryIdentity, LibraryStep, Withheld, WithheldCause, WithheldKind};
use scarab_pipeline::{
    GuardedOff, LibraryRequest, OriginEntry, OriginKind, PermissionKey, PermissionKind, PipelineIr,
    StepSpec,
};
use scarab_policy::library::{trust_key, TrustGrant, VersionHolds};
use scarab_secrets::{SecretError, SecretProvider, SecretScope};

use crate::exec::cloud_identity::{IdentityLookup, IdentityMissing, SetBy, VariableClash};
use crate::govern::libraries::LibrariesHeld;
use crate::launch::governance::{AdmissionPorts, AdmissionRefusal, RunGovernance};
use crate::launch::origin::TriggerError;

/// `ir` with the `if` of each library Step's identity entry decided from the
/// Run's launch parameters
/// ([`scarab_pipeline::decide_library_identities`]); `ir` itself when no
/// entry has one.
pub(crate) fn identity_if_ir<'a>(
    ir: Cow<'a, PipelineIr>,
    params: Option<&BTreeMap<String, serde_json::Value>>,
) -> Cow<'a, PipelineIr> {
    let reads_an_input = ir
        .steps
        .iter()
        .any(|s| s.library_requests.iter().any(|r| r.only_if.is_some()));
    if !reads_an_input {
        return ir;
    }
    let mut ir = ir.into_owned();
    scarab_pipeline::decide_library_identities(&mut ir, params.unwrap_or(&BTreeMap::new()));
    Cow::Owned(ir)
}

/// A Run's library permissions, decided.
pub(crate) struct Decided<'a> {
    /// The Pipeline, each Step without what it is not given.
    pub(crate) ir: Cow<'a, PipelineIr>,
    /// What to store on each library Step, by Step id.
    pub(crate) steps: BTreeMap<String, LibraryStep>,
}

/// Decide each entry the Steps of `ir` ask for, but for those in
/// `guarded_off`, which never run (ADR 0093):
///
/// - a cloud identity the org chose none for, or whose name this Run cannot
///   have, and a registry or forge credential the org does not trust the
///   library's source with, is missing. A required one refuses the Run, each
///   message naming the Step, the library and who can fix it; an optional
///   one leaves the Step without it, with why;
/// - a forge credential is missing only on a connection that hands out one
///   long-lived token (`forge` `None`: not asked, so it is not missing);
/// - code from a fork is given no identity, and no required identity or
///   registry credential refuses its Run: that is about what the org set up.
///
/// - a secret is missing in a Run with no Environment, and one an installed
///   library lists also when no scope the Step reads has it. Only its name is
///   looked for ([`SecretNames`]), and not for a fork's Run, which gets none.
///   The secrets a library file of the repository lists are not looked for: its
///   author would read from the answer which names are set before anyone
///   approved the Run.
///
/// A Step whose identities set a variable twice ([`IdentityLookup::clashes`])
/// refuses the Run, optional entries included: the org chose both identities,
/// and leaving one out would run the Step with a role nobody picked.
///
/// So does a target that the identity the org chose does not have, one named
/// for an identity with no targets, and none named for one with targets (ADR
/// 0105), optional entries included: `optional` covers what the org did not
/// set up, and this is a mistake in the Pipeline file. Two entries of a Step
/// that get one identity for two targets refuse it too ([`two_targets`]).
///
/// What a missing optional secret leaves is final for the Run: the Step no
/// longer declares it, so it may need no approval gate, and one set later is
/// not given to it.
///
/// The sandbox is not here: it is refused for every library alike. A store
/// failure is an `Err`.
pub(crate) async fn decide<'a>(
    forge: Option<&dyn scarab_forge::ForgePort>,
    ports: AdmissionPorts<'_>,
    event: &scarab_forge::Event,
    repo: &scarab_forge::RepoRef,
    ir: Cow<'a, PipelineIr>,
    gov: &RunGovernance,
    guarded_off: &GuardedOff,
) -> Result<Result<Decided<'a>, AdmissionRefusal>, TriggerError> {
    let mut steps = BTreeMap::new();
    if !ir
        .steps
        .iter()
        .any(|s| !s.library_requests.is_empty() && !guarded_off.contains(&s.id))
    {
        return Ok(Ok(Decided { ir, steps }));
    }
    let store = |e: String| TriggerError::Db(DbError::Other(e));
    let org = repo.owner.as_str();
    let fork = event.is_fork_code() || gov.locked_out();
    let mut identities = IdentityLookup::new(
        ports.cloud_identities,
        ports.cloud_identity_signer,
        ports.plugins,
        (org, &repo.name),
        gov.environment(),
    );
    let held = LibrariesHeld::of_steps(
        ports.libraries,
        org,
        ir.steps.iter().filter(|s| !s.library_requests.is_empty()),
    )
    .await
    .map_err(store)?;
    let mut secrets = SecretNames::new(ports.secrets, org, &repo.name, gov.environment());
    let mut mints: Option<bool> = None;
    let mut ir = ir.into_owned();
    let mut refusals = Vec::new();
    for step in ir
        .steps
        .iter_mut()
        .filter(|s| !s.library_requests.is_empty() && !guarded_off.contains(&s.id))
    {
        let Some(link) = step.origin.last().cloned() else {
            continue;
        };
        let source = link.source.as_deref().map(trust_key).unwrap_or_default();
        let library = match link.kind {
            OriginKind::Library => format!("library `lib:{}`", link.name),
            _ => format!("library file `{}`", link.name),
        };
        let mut decided = LibraryStep::default();
        let refused = refusals.len();
        for request in step.library_requests.clone() {
            let missing = match request.kind {
                PermissionKind::CloudIdentity if fork => Some(fork_code(&request)),
                PermissionKind::CloudIdentity => identity_missing(
                    &request,
                    &step.origin,
                    org,
                    held.step(step),
                    &mut identities,
                )
                .await
                .map_err(|e| store(format!("cloud identity store: {e}")))?,
                PermissionKind::RegistryCredential | PermissionKind::ForgeCredentials => {
                    let grant = if request.kind == PermissionKind::ForgeCredentials {
                        TrustGrant::ForgeCredentials
                    } else {
                        TrustGrant::RegistryCredential
                    };
                    if held.trusted(step, grant).is_some() {
                        None
                    } else if grant == TrustGrant::ForgeCredentials {
                        // A minted token needs no grant.
                        if mints.is_none() {
                            mints = Some(match forge {
                                Some(f) => f.mints_repo_tokens(repo).await.unwrap_or(false),
                                None => true,
                            });
                        }
                        (mints == Some(false)).then(|| grant_missing(&request, link.kind, org))
                    } else {
                        Some(grant_missing(&request, link.kind, org))
                    }
                }
                PermissionKind::Secret => {
                    let look = !fork && link.kind == OriginKind::Library;
                    secrets
                        .missing(&request, look)
                        .await
                        .map_err(|e| store(format!("secret store: {e}")))?
                }
                // Not written by the compiler.
                PermissionKind::BuildSandbox => None,
            };
            let Some(missing) = missing else {
                if let (PermissionKind::CloudIdentity, Some(entry), Some(identity)) =
                    (request.kind, &request.name, &request.identity)
                {
                    decided.identities.push(LibraryIdentity {
                        org: org.to_string(),
                        source: source.to_string(),
                        version: link.content_hash.clone(),
                        request: entry.clone(),
                        identity: identity.clone(),
                        optional: request.optional,
                    });
                }
                if let (PermissionKind::Secret, true, Some(name)) =
                    (request.kind, request.optional, &request.name)
                {
                    decided.optional_secrets.push(name.clone());
                }
                continue;
            };
            // A fork's Run is not refused for what the org did not set up. Its
            // forge token is the exception: today's rule refuses it as well.
            let runs_without = !missing.pipeline_mistake
                && (request.optional || (fork && request.kind != PermissionKind::ForgeCredentials));
            if !runs_without {
                refusals.push(format!(
                    "step `{}`: {library} needs {}, and {}",
                    step.id,
                    asked_for(&request),
                    missing.refused
                ));
                continue;
            }
            step.run_without(&PermissionKey {
                kind: request.kind,
                name: request.name.clone(),
            });
            decided.withheld.extend(missing.withheld);
        }
        if refusals.len() == refused {
            if let Some(refusal) = two_targets(step, &library) {
                refusals.push(refusal);
            } else {
                let clashes = identities.clashes(step);
                refusals.extend(clashes.iter().map(|c| library_clash(step, &library, c)));
            }
        }
        steps.insert(step.id.clone(), decided);
    }
    if !refusals.is_empty() {
        return Ok(Err(AdmissionRefusal::LibraryPermission {
            messages: refusals,
        }));
    }
    Ok(Ok(Decided {
        ir: Cow::Owned(ir),
        steps,
    }))
}

/// An entry the Step cannot have.
struct Missing {
    /// The end of a refusal's sentence: why, and who can fix it.
    refused: String,
    /// What the Run page says of a Step that runs without it. `None` where
    /// the launch says it already: a `registry_auth` Step whose library is
    /// not trusted.
    withheld: Option<Withheld>,
    /// The Pipeline file names it wrong, so an optional entry refuses the Run
    /// too.
    pipeline_mistake: bool,
}

/// The refusal of `step`, which `library` wrote, when two of its entries get
/// one cloud identity for two targets: a Step gets an identity once.
fn two_targets(step: &StepSpec, library: &str) -> Option<String> {
    let given: Vec<(&str, &str, &str)> = step
        .library_requests
        .iter()
        .filter(|r| r.given)
        .filter_map(|r| {
            Some((
                r.identity.as_deref()?,
                r.name.as_deref()?,
                r.target.as_deref()?,
            ))
        })
        .collect();
    given
        .iter()
        .enumerate()
        .find_map(|(i, (identity, entry, target))| {
            let (_, other_entry, other_target) = given[i + 1..]
                .iter()
                .find(|(other, _, other_target)| other == identity && other_target != target)?;
            Some(format!(
                "step `{}`: {library} gets cloud identity `{identity}` with target `{target}` for \
             `{entry}` and with target `{other_target}` for `{other_entry}`, and a step gets an \
             identity once, for one target. Name one target for both, or an org admin chooses \
             another identity for one of them {ON_THE_LIBRARY_PAGE}",
                step.id
            ))
        })
}

/// `a cloud identity for `registry` (Pushes the image)`.
fn asked_for(request: &LibraryRequest) -> String {
    let what = match (request.kind, &request.name, &request.identity) {
        (PermissionKind::CloudIdentity, Some(entry), Some(identity)) => {
            format!("the cloud identity `{identity}` for `{entry}`")
        }
        (PermissionKind::CloudIdentity, Some(entry), None) => {
            format!("a cloud identity for `{entry}`")
        }
        (PermissionKind::Secret, Some(name), _) => format!("the secret `{name}`"),
        (PermissionKind::RegistryCredential, _, _) => "the registry credential".to_string(),
        (PermissionKind::ForgeCredentials, _, _) => "the forge credentials".to_string(),
        (kind, _, _) => format!("`{}`", kind.as_str()),
    };
    format!("{what} ({})", request.reason)
}

/// `clash` as the refusal of `step`, which `library` wrote: the org admin
/// chooses its identities, and only the library's author writes the rest of
/// the Step.
fn library_clash(step: &StepSpec, library: &str, clash: &VariableClash) -> String {
    // The identity with the entry it was chosen for.
    let chosen = |identity: &str| {
        let request = step
            .library_requests
            .iter()
            .find(|r| r.given && r.identity.as_deref() == Some(identity));
        match request.and_then(|r| r.name.as_deref()) {
            Some(entry) => format!("`{identity}` (for `{entry}`)"),
            None => format!("`{identity}`"),
        }
    };
    let (identity, variable) = (chosen(&clash.identity), &clash.variable);
    let what = match &clash.with {
        SetBy::Identity(other) => format!(
            "has cloud identities {identity} and {}, and both set `{variable}`. An org admin \
             chooses other identities {ON_THE_LIBRARY_PAGE}",
            chosen(other)
        ),
        SetBy::Env => format!(
            "has cloud identity {identity}, which sets `{variable}`, and the library's step sets \
             it too. The library's author must remove it there"
        ),
        SetBy::Secret => format!(
            "has cloud identity {identity}, which sets `{variable}`, and the library's step \
             reads secret `{variable}` as a variable of that name. The library's author must \
             read it as a file, or remove it"
        ),
    };
    format!("step `{}`: {library} {what}", step.id)
}

/// Where an org admin allows a grant or chooses an identity.
const ON_THE_LIBRARY_PAGE: &str = "on the library's page (Settings > Libraries)";

fn withheld(
    request: &LibraryRequest,
    kind: WithheldKind,
    cause: WithheldCause,
    why: &str,
) -> Option<Withheld> {
    Some(Withheld::new(
        kind,
        cause,
        format!("this step runs without {}: {why}", asked_for(request)),
    ))
}

fn fork_code(request: &LibraryRequest) -> Missing {
    let why = "the run is treated as code from a fork, which gets no cloud identity";
    Missing {
        refused: why.to_string(),
        withheld: withheld(
            request,
            WithheldKind::CloudIdentity,
            WithheldCause::ForkCode,
            why,
        ),
        pipeline_mistake: false,
    }
}

/// The names of the secrets that are set in the scopes a Run's Steps read,
/// read at most once per Run and never a value.
struct SecretNames<'a> {
    provider: Option<&'a dyn SecretProvider>,
    /// `None`: no Environment governs the Run, so no Step is given a secret.
    scope: Option<(SecretScope, &'a str)>,
    set: Option<BTreeSet<String>>,
}

impl<'a> SecretNames<'a> {
    fn new(
        provider: Option<&'a dyn SecretProvider>,
        org: &str,
        project: &str,
        environment: Option<&'a str>,
    ) -> Self {
        let scope = environment.map(|environment| {
            let scope = SecretScope::EnvironmentProject {
                org: org.to_string(),
                project: project.to_string(),
                environment: environment.to_string(),
            };
            (scope, environment)
        });
        Self {
            provider,
            scope,
            set: None,
        }
    }

    /// Why the Step has no secret for `request`; `None` when it has one, and
    /// when `look` is false in a Run an Environment governs: its launch
    /// decides.
    async fn missing(
        &mut self,
        request: &LibraryRequest,
        look: bool,
    ) -> Result<Option<Missing>, SecretError> {
        let missing = |cause, why: String| Missing {
            withheld: withheld(request, WithheldKind::Secrets, cause, &why),
            refused: why,
            pipeline_mistake: false,
        };
        let Some((scope, environment)) = &self.scope else {
            return Ok(Some(missing(
                WithheldCause::NoEnvironment,
                "the run names no Environment, and only a run an Environment governs is given \
                 secrets"
                    .to_string(),
            )));
        };
        let (Some(provider), Some(name), true) = (self.provider, &request.name, look) else {
            return Ok(None);
        };
        if self.set.is_none() {
            let mut set = BTreeSet::new();
            for s in scope.resolution_chain() {
                set.extend(provider.list_scoped(&s).await?);
            }
            self.set = Some(set);
        }
        if self.set.iter().any(|set| set.contains(name)) {
            return Ok(None);
        }
        let unset =
            format!("it is not set for Environment `{environment}`, this repository or its org");
        Ok(Some(Missing {
            refused: format!("{unset}. Set it, then start a new run"),
            ..missing(WithheldCause::NotSet, unset)
        }))
    }
}

/// Why the Step has no identity for `request`, or `None` when it has the one
/// the org chose, with the target the Pipeline names for it. `origin` is the
/// Step's: more than one link means that another library, or a file of the
/// repository, invokes the library. An entry with no choice is never looked up by its own name.
/// `written_by` is the installed version that wrote the Step, for an identity
/// limited to a library.
async fn identity_missing(
    request: &LibraryRequest,
    origin: &[OriginEntry],
    org: &str,
    written_by: Option<&VersionHolds>,
    identities: &mut IdentityLookup<'_>,
) -> Result<Option<Missing>, String> {
    let kind = WithheldKind::CloudIdentity;
    let installed = origin
        .last()
        .is_some_and(|link| link.kind == OriginKind::Library);
    let Some(identity) = &request.identity else {
        return Ok(Some(if installed {
            Missing {
                refused: format!(
                    "org `{org}` has not chosen one. An org admin chooses it \
                     {ON_THE_LIBRARY_PAGE}"
                ),
                withheld: withheld(
                    request,
                    kind,
                    WithheldCause::NotChosen,
                    "the org has chosen none",
                ),
                pipeline_mistake: false,
            }
        } else {
            let why = "an org chooses one only for an installed library, and this is a file of \
                       the repository";
            Missing {
                refused: why.to_string(),
                withheld: withheld(request, kind, WithheldCause::NotChosen, why),
                pipeline_mistake: false,
            }
        }));
    };
    let target = request.target.as_deref();
    let missing = identities.missing(identity, target, written_by).await?;
    Ok(missing.map(|m| {
        let why = identities.why(identity, &m);
        Missing {
            pipeline_mistake: matches!(m, IdentityMissing::Target(_)),
            // The other causes say themselves what is wrong and where.
            refused: match &m {
                IdentityMissing::NotDefined => format!(
                    "{why}. An org admin defines it, or chooses another {ON_THE_LIBRARY_PAGE}"
                ),
                IdentityMissing::Target(refusal) => {
                    let entry = request.name.as_deref().unwrap_or_default();
                    let fix = match (refusal, origin.len()) {
                        (TargetRefusal::NeedsTarget { .. }, 0 | 1) => {
                            format!(". Write `targets: {{ {entry}: <target> }}` on the invoke step")
                        }
                        (TargetRefusal::NeedsTarget { .. }, _) => format!(
                            ". A Pipeline names a target only for a library it invokes itself: \
                             invoke this one from the Pipeline file, or an org admin chooses an \
                             identity with no targets {ON_THE_LIBRARY_PAGE}"
                        ),
                        (TargetRefusal::NoTargets, _) => {
                            format!(". Remove `{entry}` from `targets` on the invoke step")
                        }
                        (TargetRefusal::Unknown { .. }, _) => String::new(),
                    };
                    format!("that identity {refusal}{fix}")
                }
                _ => why.clone(),
            },
            withheld: withheld(request, kind, m.cause(), &why),
        }
    }))
}

fn grant_missing(request: &LibraryRequest, library: OriginKind, org: &str) -> Missing {
    let forge = request.kind == PermissionKind::ForgeCredentials;
    let installed = library == OriginKind::Library;
    let repository_file = "an org gives it only to the source of an installed library, and this \
                           is a file of the repository";
    Missing {
        refused: if installed {
            format!(
                "org `{org}` does not trust its source with it. An org admin allows it \
                 {ON_THE_LIBRARY_PAGE}"
            )
        } else {
            repository_file.to_string()
        },
        withheld: forge
            .then(|| {
                withheld(
                    request,
                    WithheldKind::ForgeToken,
                    WithheldCause::NotTrusted,
                    if installed {
                        "the org does not trust its library with them"
                    } else {
                        repository_file
                    },
                )
            })
            .flatten(),
        pipeline_mistake: false,
    }
}
