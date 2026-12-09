//! A Step's cloud identities (ADR-0090), decided twice: at Run creation,
//! which refuses a Run whose Steps ask for identities it can never have
//! ([`cloud_identity_refusals`]), and at each launch, which resolves each
//! identity again and admits or withholds it ([`decide_cloud_identities`]).
//! The launch decision rides the launch spec as
//! [`AdmittedCloudIdentity`] values, which is where the credential is
//! signed and delivered from; this module signs nothing.

use std::collections::BTreeMap;
use std::sync::Arc;

use scarab_cloud_identity::signing::CloudIdentitySigner;
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityName, CloudIdentityStore,
};
use scarab_engine::{
    AdmittedCloudIdentity, Db, DeployContext, ExecError, StepRun, Withheld, WithheldCause as Cause,
};
use scarab_project::EnvironmentId;

use crate::base::run_facts::{own_code_run, NotOwnCode};
use crate::exec::withheld;

/// Why every identity of a Run cannot be given, when the server cannot give
/// any.
const NOT_SET_UP: &str = "cloud identities are not set up on this server";

/// What Run creation refuses in `ir`'s cloud identities, each message naming
/// its Step: a Step that asks for one on a server with no cloud identity
/// signer or store, a name that resolves to nothing for the Run's org,
/// Project and Environment (`tenant` and `environment`), and a `certificate`
/// identity whose plugin is not installed in the org (`plugins` `None`: no
/// plugin is). An identity defined at an Environment scope resolves to
/// nothing in a Run with no Environment. A store failure is an `Err`.
pub(crate) async fn cloud_identity_refusals(
    store: Option<&dyn CloudIdentityStore>,
    signer: Option<&CloudIdentitySigner>,
    plugins: Option<&dyn scarab_plugin::PluginStore>,
    (org, project): (&str, &str),
    environment: Option<&str>,
    ir: &scarab_pipeline::PipelineIr,
) -> Result<Vec<String>, String> {
    let asking = ir.steps.iter().filter(|s| !s.identities.is_empty());
    let (Some(store), Some(_)) = (store, signer) else {
        return Ok(asking
            .map(|s| {
                format!(
                    "step `{}`: asks for cloud identities, and {NOT_SET_UP}",
                    s.id
                )
            })
            .collect());
    };
    let mut resolved: BTreeMap<&str, Result<Option<CloudIdentity>, String>> = BTreeMap::new();
    let mut refusals = Vec::new();
    for step in asking {
        for name in &step.identities {
            if !resolved.contains_key(name.as_str()) {
                let found = match CloudIdentityName::parse(name) {
                    Ok(parsed) => Ok(store
                        .resolve_cloud_identity(org, project, environment, &parsed)
                        .await
                        .map_err(|e| e.to_string())?),
                    Err(e) => Err(e.to_string()),
                };
                resolved.insert(name, found);
            }
            let identity = match &resolved[name.as_str()] {
                Ok(Some(identity)) => identity,
                Ok(None) => {
                    refusals.push(not_defined(&step.id, name, org, project, environment));
                    continue;
                }
                Err(e) => {
                    refusals.push(format!("step `{}`: {e}", step.id));
                    continue;
                }
            };
            if identity.form() == CloudIdentityForm::Certificate {
                let plugin = identity.service.plugin().unwrap_or_default();
                let installed = match plugins {
                    Some(p) => p
                        .installation(org, plugin)
                        .await
                        .map_err(|e| format!("plugin store: {e}"))?
                        .is_some(),
                    None => false,
                };
                if !installed {
                    refusals.push(format!(
                        "step `{}`: cloud identity `{name}` is served by plugin `{plugin}`, \
                         which is not installed in org `{org}`",
                        step.id
                    ));
                }
            }
        }
    }
    Ok(refusals)
}

/// The refusal for a name that resolves to nothing.
fn not_defined(
    step: &str,
    name: &str,
    org: &str,
    project: &str,
    environment: Option<&str>,
) -> String {
    match environment {
        Some(environment) => format!(
            "step `{step}`: cloud identity `{name}` is not defined for Environment \
             `{environment}`, Project `{project}` or org `{org}`"
        ),
        None => format!(
            "step `{step}`: cloud identity `{name}` is not defined for Project `{project}` or \
             org `{org}`; an identity defined at an Environment scope needs the Pipeline to \
             name that Environment (`environment:`)"
        ),
    }
}

/// What the launch path holds to decide a Step's cloud identities: the
/// store each identity is resolved in again, and the signer, without which
/// no identity is given.
pub struct CloudIdentityLaunch {
    store: Arc<dyn CloudIdentityStore>,
    signer: Option<Arc<CloudIdentitySigner>>,
}

impl CloudIdentityLaunch {
    pub fn new(
        store: Arc<dyn CloudIdentityStore>,
        signer: Option<Arc<CloudIdentitySigner>>,
    ) -> Self {
        Self { store, signer }
    }
}

/// One launch's decision for one identity a Step asks for.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CloudIdentityDecision {
    /// The Step gets a credential for `identity`, naming `environment`
    /// (`None` in a Run with no Environment).
    Admitted {
        identity: CloudIdentity,
        environment: Option<EnvironmentId>,
    },
    /// The Step gets none, and its withheld list says why.
    Withheld(Withheld),
}

/// The decision for each of `names`, the cloud identities `step` asks for,
/// at this launch, in order. With `launch` `None` or no signer, each is
/// withheld.
///
/// - In an Environment-governed Run (deploy context `ctx`) an identity is the
///   Environment's authority. The launch passed the Environment's launch
///   admission before this is asked (a Step that uses the authority and
///   whose approval no longer holds was refused there), so each is admitted,
///   naming `admitted_in`, the id of the Environment that admitted the Step,
///   unless the Run is fork code (locked out) or no approval admits the Step
///   now (`before_approval`).
/// - In a Run with no Environment, each is admitted only when the Run builds
///   the repository's own code ([`own_code_run`]), naming no Environment.
///
/// Each name is resolved again, for the Run's org, Project and Environment:
/// one deleted since Run creation is withheld. A failed read is an error,
/// which fails the launch.
pub(crate) async fn decide_cloud_identities(
    launch: Option<&CloudIdentityLaunch>,
    db: &dyn Db,
    step: &StepRun,
    names: &[String],
    ctx: Option<&DeployContext>,
    before_approval: bool,
    admitted_in: Option<&EnvironmentId>,
) -> Result<Vec<CloudIdentityDecision>, ExecError> {
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let withhold_all = |cause: Cause, why: &dyn Fn(&str) -> String| {
        Ok(names
            .iter()
            .map(|n| CloudIdentityDecision::Withheld(withheld::cloud_identity(cause, why(n))))
            .collect())
    };
    let Some(launch) = launch.filter(|l| l.signer.is_some()) else {
        return withhold_all(Cause::NotSetUp, &|n| {
            format!("{NOT_SET_UP}, so this step gets no credential for cloud identity `{n}`")
        });
    };
    let (org, project, environment) = match ctx {
        Some(ctx) => {
            if ctx.locked_out {
                return withhold_all(Cause::ForkCode, &|n| {
                    format!(
                        "the run is treated as code from a fork, so this step gets no \
                         credential for cloud identity `{n}`"
                    )
                });
            }
            if before_approval {
                return withhold_all(Cause::BeforeApproval, &|n| {
                    format!(
                        "Environment `{}` does not admit this step now (no approval admits it, \
                         or the Run's ref is no longer allowed), so it gets no credential for \
                         cloud identity `{n}`",
                        ctx.environment
                    )
                });
            }
            let Some(id) = admitted_in.cloned() else {
                return withhold_all(Cause::NotSetUp, &|n| {
                    format!(
                        "this server does not check Environment `{}` at launch, so this step \
                         gets no credential for cloud identity `{n}`",
                        ctx.environment
                    )
                });
            };
            (
                ctx.org.clone(),
                ctx.project.clone(),
                Some((ctx.environment.as_str(), id)),
            )
        }
        None => {
            let trigger = crate::base::run_facts::run_trigger(db, &step.run)
                .await
                .map_err(|e| ExecError::Other(format!("reading the Run's trigger: {e}")))?
                .map(|(event, _actor)| event);
            match own_code_run(db, &step.run, trigger.as_ref())
                .await
                .map_err(ExecError::Other)?
            {
                Ok(run) => (run.org, run.project, None),
                Err(NotOwnCode::NoRef) => {
                    return withhold_all(Cause::NoRef, &|n| {
                        format!(
                            "the run names no branch or tag, so this step gets no credential \
                             for cloud identity `{n}`"
                        )
                    })
                }
                Err(NotOwnCode::ForkCode) => {
                    return withhold_all(Cause::ForkCode, &|n| {
                        format!(
                            "the run is treated as code from a fork and names no Environment, \
                             so this step gets no credential for cloud identity `{n}`"
                        )
                    })
                }
                Err(NotOwnCode::NoTenant | NotOwnCode::NoTrigger | NotOwnCode::Comment) => {
                    return withhold_all(Cause::NotRepositoryCode, &|n| {
                        format!(
                            "the run names no Environment and may not build the repository's \
                             own code (a comment started it, or it recorded no trigger), so \
                             this step gets no credential for cloud identity `{n}`"
                        )
                    })
                }
            }
        }
    };
    let mut decisions = Vec::with_capacity(names.len());
    for name in names {
        let found = match CloudIdentityName::parse(name) {
            Ok(parsed) => launch
                .store
                .resolve_cloud_identity(&org, &project, environment.as_ref().map(|e| e.0), &parsed)
                .await
                .map_err(|e| ExecError::Other(e.to_string()))?,
            Err(_) => None,
        };
        decisions.push(match found {
            Some(identity) => CloudIdentityDecision::Admitted {
                identity,
                environment: environment.as_ref().map(|e| e.1.clone()),
            },
            None => CloudIdentityDecision::Withheld(withheld::cloud_identity(
                Cause::NotSet,
                match &environment {
                    Some((env, _)) => format!(
                        "cloud identity `{name}` is not defined for Environment `{env}`, this \
                         repository or its org, so this step gets no credential for it"
                    ),
                    None => format!(
                        "cloud identity `{name}` is not defined for this repository or its org, \
                         so this step gets no credential for it"
                    ),
                },
            )),
        });
    }
    Ok(decisions)
}

/// The identities of `decisions` the launch admitted, as the launch spec
/// carries them; each withheld one is pushed onto `withheld`.
pub(crate) fn admitted_for_launch(
    decisions: Vec<CloudIdentityDecision>,
    withheld: &mut Vec<Withheld>,
) -> Vec<AdmittedCloudIdentity> {
    let mut admitted = Vec::new();
    for decision in decisions {
        match decision {
            CloudIdentityDecision::Admitted {
                identity,
                environment,
            } => admitted.push(AdmittedCloudIdentity {
                name: identity.name.to_string(),
                id: identity.id.to_string(),
                environment: environment.map(|e| e.to_string()),
            }),
            CloudIdentityDecision::Withheld(w) => withheld.push(w),
        }
    }
    admitted
}
