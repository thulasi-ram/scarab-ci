//! What each Step of a Run was given less of than its Pipeline declares,
//! and the Run's roll-up of it (git-bug 869e9e3). Two sources, never both
//! for one thing: a decision the stored Run says (its deploy context, a
//! Step's stored spec, the stored Pipeline) is derived here, the same way the
//! launch logs it (`exec::withheld`'s `stored_` functions); a decision made
//! from state read at launch is the launch's record on the event log
//! ([`scarab_engine::WithheldLog`]), for the Step's latest Attempt.

use scarab_engine::{DeployContext, StepCredentials, StepRun, StepSpec, Withheld, WithheldLog};
use serde::Serialize;
use utoipa::ToSchema;

use crate::exec::withheld as stored;

/// One thing a Step was given less of than its Pipeline declares.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct WithheldDto {
    /// What: `secrets` | `cloud_identity` | `forge_token` |
    /// `registry_credential` | `results` | `artifacts` | `resources` |
    /// `process_sandbox` | `service_account`, or
    /// `oidc_token` on a Run from 0.17 or earlier. Other values may follow;
    /// show one as it is.
    pub kind: String,
    /// Why, as a token: `fork_code` | `no_environment` | `before_approval` |
    /// `not_set` | `capped` | `unavailable` | `not_trusted` | `no_ref` |
    /// `skipped` | `no_match` | `unreadable` | `not_collected` |
    /// `overridden` | `too_large` | `not_set_up` | `not_repository_code` |
    /// `form_not_served` | `no_longer_admitted` | `changed` |
    /// `environment_replaced` | `cloud_identity`. (`no_environment` is said
    /// only of a Run created before Run creation refused such Steps.) Other
    /// values may follow.
    pub cause: String,
    /// The sentence the Run page shows. It names only what the Pipeline
    /// file names (secrets, steps, the Environment), and for
    /// `service_account` the ServiceAccount the Step does not get.
    pub reason: String,
}

impl From<Withheld> for WithheldDto {
    fn from(w: Withheld) -> Self {
        Self {
            kind: w.kind,
            cause: w.cause,
            reason: w.reason,
        }
    }
}

/// One kind of thing withheld from Steps of a Run, for one cause.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, ToSchema)]
pub struct RunWithheldDto {
    pub kind: String,
    pub cause: String,
    /// The Steps it was withheld from, in the Run's order.
    pub steps: Vec<String>,
}

/// What `step` (stored `spec`, `None` for a gate) was given less of: what
/// its stored Run says (in a Run with deploy context `ctx`, where it asked
/// `asked_forge_token` in the stored Pipeline, and is the repository's own
/// Step when `written_by_repository`), then what its latest Attempt's launch
/// recorded in `log`. Each once. `given` is that launch's record of what it
/// gave, when there is one: an identity the Step got and a refresh withheld
/// later is one it held.
pub(crate) fn step_withheld(
    step: &StepRun,
    spec: Option<&StepSpec>,
    ctx: Option<&DeployContext>,
    asked_forge_token: Option<scarab_pipeline::ForgeToken>,
    written_by_repository: bool,
    log: &WithheldLog,
    given: Option<&StepCredentials>,
) -> Vec<WithheldDto> {
    let mut out: Vec<Withheld> = Vec::new();
    let recorded = step
        .current_attempt()
        .map(|attempt| log.of_attempt(&step.step, &attempt.id))
        .unwrap_or_default();
    if let Some(spec) = spec {
        out.extend(stored::stored_secrets(spec, ctx));
        // What its library's list asks for and the Run was created without.
        out.extend(spec.library.withheld.iter().cloned());
        out.extend(stored::stored_forge_token(spec, asked_forge_token));
        out.extend(spec.registry_auth.as_ref().and_then(|c| {
            let held = match given {
                Some(given) => given
                    .cloud_identities
                    .iter()
                    .map(|i| i.name.as_str())
                    .collect(),
                None => stored::held_identities(&spec.identities, recorded),
            };
            stored::stored_registry_credential(c, written_by_repository, &held)
        }));
    }
    for w in recorded {
        if !out.contains(w) {
            out.push(w.clone());
        }
    }
    out.into_iter().map(WithheldDto::from).collect()
}

/// The Run's roll-up of its Steps' lists: one entry per kind and cause, in
/// the order first seen, naming each Step once.
pub(crate) fn roll_up<'a>(
    steps: impl IntoIterator<Item = (&'a str, &'a [WithheldDto])>,
) -> Vec<RunWithheldDto> {
    let mut out: Vec<RunWithheldDto> = Vec::new();
    for (step, list) in steps {
        for w in list {
            let entry = match out
                .iter_mut()
                .find(|e| e.kind == w.kind && e.cause == w.cause)
            {
                Some(e) => e,
                None => {
                    out.push(RunWithheldDto {
                        kind: w.kind.clone(),
                        cause: w.cause.clone(),
                        steps: Vec::new(),
                    });
                    out.last_mut().expect("just pushed")
                }
            };
            if !entry.steps.iter().any(|s| s == step) {
                entry.steps.push(step.to_string());
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dto(kind: &str, cause: &str, reason: &str) -> WithheldDto {
        WithheldDto {
            kind: kind.into(),
            cause: cause.into(),
            reason: reason.into(),
        }
    }

    /// One entry per kind and cause, the Steps in order, each once, though
    /// two Steps' reasons differ (they name their own secrets).
    #[test]
    fn the_roll_up_groups_by_kind_and_cause() {
        let build = vec![dto("secrets", "fork_code", "`A`")];
        let ship = vec![
            dto("secrets", "fork_code", "`B`"),
            dto("resources", "capped", "4 GiB"),
        ];
        let rolled = roll_up([("build", build.as_slice()), ("ship", ship.as_slice())]);
        assert_eq!(
            rolled,
            vec![
                RunWithheldDto {
                    kind: "secrets".into(),
                    cause: "fork_code".into(),
                    steps: vec!["build".into(), "ship".into()],
                },
                RunWithheldDto {
                    kind: "resources".into(),
                    cause: "capped".into(),
                    steps: vec!["ship".into()],
                },
            ]
        );
    }
}
