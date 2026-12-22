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

use scarab_engine::{DbError, LibraryIdentity, LibraryStep, Withheld, WithheldCause, WithheldKind};
use scarab_pipeline::{
    GuardedOff, LibraryRequest, OriginKind, PermissionKey, PermissionKind, PipelineIr,
};
use scarab_policy::library::{trust_key, trust_match_key, TrustGrant};

use crate::exec::cloud_identity::{IdentityLookup, IdentityMissing};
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
/// The sandbox and the secrets are not here: a sandbox is refused for every
/// library alike, and a secret is looked up when the Step launches. A store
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
    let mut trusted: Option<BTreeSet<(String, TrustGrant)>> = None;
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
        for request in step.library_requests.clone() {
            let missing = match request.kind {
                PermissionKind::CloudIdentity if fork => Some(fork_code(&request)),
                PermissionKind::CloudIdentity => {
                    identity_missing(&request, link.kind, org, &mut identities)
                        .await
                        .map_err(|e| store(format!("cloud identity store: {e}")))?
                }
                PermissionKind::RegistryCredential | PermissionKind::ForgeCredentials => {
                    if trusted.is_none() {
                        trusted = Some(trusted_with(ports, org).await.map_err(store)?);
                    }
                    let grant = if request.kind == PermissionKind::ForgeCredentials {
                        TrustGrant::ForgeCredentials
                    } else {
                        TrustGrant::RegistryCredential
                    };
                    let held = trusted
                        .as_ref()
                        .is_some_and(|t| t.contains(&(trust_match_key(source), grant)));
                    if held {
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
                // Not written by the compiler.
                PermissionKind::Secret | PermissionKind::BuildSandbox => None,
            };
            let Some(missing) = missing else {
                if let (PermissionKind::CloudIdentity, Some(entry), Some(identity)) =
                    (request.kind, &request.name, &request.identity)
                {
                    decided.identities.push(LibraryIdentity {
                        org: org.to_string(),
                        source: source.to_string(),
                        request: entry.clone(),
                        identity: identity.clone(),
                        optional: request.optional,
                    });
                }
                continue;
            };
            // A fork's Run is not refused for what the org did not set up. Its
            // forge token is the exception: today's rule refuses it as well.
            let runs_without =
                request.optional || (fork && request.kind != PermissionKind::ForgeCredentials);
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
        (PermissionKind::RegistryCredential, _, _) => "the registry credential".to_string(),
        (PermissionKind::ForgeCredentials, _, _) => "the forge credentials".to_string(),
        (kind, _, _) => format!("`{}`", kind.as_str()),
    };
    format!("{what} ({})", request.reason)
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
    }
}

/// Why the Step has no identity for `request`, or `None` when it has the one
/// the org chose. An entry with no choice is never looked up by its own name.
async fn identity_missing(
    request: &LibraryRequest,
    library: OriginKind,
    org: &str,
    identities: &mut IdentityLookup<'_>,
) -> Result<Option<Missing>, String> {
    let kind = WithheldKind::CloudIdentity;
    let Some(identity) = &request.identity else {
        return Ok(Some(if library == OriginKind::Library {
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
            }
        } else {
            let why = "an org chooses one only for an installed library, and this is a file of \
                       the repository";
            Missing {
                refused: why.to_string(),
                withheld: withheld(request, kind, WithheldCause::NotChosen, why),
            }
        }));
    };
    Ok(identities.missing(identity).await?.map(|m| {
        let why = identities.why(identity, &m);
        Missing {
            // The other causes say themselves what is wrong and where.
            refused: match m {
                IdentityMissing::NotDefined => format!(
                    "{why}. An org admin defines it, or chooses another {ON_THE_LIBRARY_PAGE}"
                ),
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
    }
}

/// The sources `org` trusts, each with a grant, by their match key.
async fn trusted_with(
    ports: AdmissionPorts<'_>,
    org: &str,
) -> Result<BTreeSet<(String, TrustGrant)>, String> {
    let Some(libraries) = ports.libraries else {
        return Ok(BTreeSet::new());
    };
    Ok(libraries
        .trusted_sources(org)
        .await
        .map_err(|e| format!("library store: {e}"))?
        .into_iter()
        .map(|t| (trust_match_key(&t.source), t.grant))
        .collect())
}
