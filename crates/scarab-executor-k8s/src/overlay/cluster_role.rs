//! The cloud role a cluster gives the Pod of a Step that asks for cloud
//! identities (git-bug 5eeceea): the placement gave the Pod no ServiceAccount
//! ([`PlacementConfig::step_layers`]), and an admission webhook can still add
//! a token of the one it runs as.

use crate::names::STEP_CONTAINER;
use crate::placement::service_account::DEFAULT_ACCOUNT;
use crate::placement::PlacementConfig;
use crate::pod::process_sandbox::SandboxCheck;
use k8s_openapi::api::core::v1::{Pod, Volume};
use scarab_engine::StepSpec;

/// Why a Step with `identities:` does not run in `pod`, as the cluster would
/// store it or stored it (`at`): the cluster gave the step container a token
/// of the Pod's ServiceAccount for an audience, which neither Scarab nor the
/// operator's `placement` put there. An admission webhook adds one to give the
/// Pod the ServiceAccount's cloud role. The token for the Kubernetes API names
/// no audience and is not one, and neither is a token only another container
/// mounts, such as a service mesh proxy's.
pub(crate) fn cluster_token_refusal(
    pod: &Pod,
    spec: &StepSpec,
    placement: &PlacementConfig,
    at: SandboxCheck,
) -> Option<String> {
    if spec.identities.is_empty() {
        return None;
    }
    let pod_spec = pod.spec.as_ref()?;
    let step = pod_spec
        .containers
        .iter()
        .find(|c| c.name == STEP_CONTAINER)?;
    let ours = placement.operator_token_volumes(spec);
    let audience = pod_spec
        .volumes
        .iter()
        .flatten()
        .filter(|v| !ours.contains(&v.name))
        .filter(|v| {
            step.volume_mounts
                .iter()
                .flatten()
                .any(|m| m.name == v.name)
        })
        .find_map(token_audience)?;
    let account = pod_spec
        .service_account_name
        .as_deref()
        .filter(|name| !name.is_empty())
        .unwrap_or(DEFAULT_ACCOUNT);
    let outcome = match at {
        SandboxCheck::Stored => "The Pod was deleted",
        SandboxCheck::Placed | SandboxCheck::DryRun => "No Pod was created",
    };
    Some(format!(
        "the step asks for cloud identities, and the cluster gives its Pod a token of the \
         ServiceAccount `{account}` for `{audience}`; the cloud role behind that token could be \
         used in place of the identity. {outcome}. An operator takes the cloud role off the \
         ServiceAccount `{account}` of the namespace steps run in"
    ))
}

/// The audience of the ServiceAccount token `volume` projects, if it
/// projects one for an audience.
fn token_audience(volume: &Volume) -> Option<&str> {
    volume
        .projected
        .as_ref()?
        .sources
        .iter()
        .flatten()
        .find_map(|s| s.service_account_token.as_ref()?.audience.as_deref())
        .filter(|audience| !audience.is_empty())
}

/// The ServiceAccount of `pod`, a Pod found for a Step with `identities:`,
/// when it is not `default`: a Scarab version before 0.26.0 made it.
pub(crate) fn made_with_service_account<'p>(pod: &'p Pod, spec: &StepSpec) -> Option<&'p str> {
    if spec.identities.is_empty() {
        return None;
    }
    pod.spec
        .as_ref()?
        .service_account_name
        .as_deref()
        .filter(|name| !name.is_empty() && *name != DEFAULT_ACCOUNT)
}
