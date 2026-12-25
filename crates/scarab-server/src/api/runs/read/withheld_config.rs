//! What a Run gets less of than its Pipeline declares because of this
//! server's config or the Run's stored settings, derived when the Run is
//! read (git-bug 869e9e3): `resources:` an operator placement layer replaces
//! (P3), the ServiceAccount of an operator placement layer that a Step with
//! `identities:` does not get (git-bug 5eeceea), `results:` a server without
//! results egress never collects (RS4), and a `cancel-in-progress` or `replace-waiting` the Run does not get (X1,
//! ADR-0092). The rest of the Run page's list is in
//! [`super::withheld`]. Beside them: which nodes a Step with a privileged
//! grant runs on (git-bug 625c337).
//!
//! A derivation from the server's config says what the config says now,
//! not what it said when the Step launched; the launch logs what it applied.

use scarab_engine::{
    ConcurrencyPolicy, Db, DbError, RunId, StepSpec, Withheld, WithheldCause, WithheldKind,
};

use super::withheld::{RunWithheldDto, WithheldDto};

/// The privileged-only placement profile a Step with a privileged grant gets.
#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct PrivilegedPlacementDto {
    /// The profile's name.
    pub profile: String,
    /// Scarab added it: the step does not name it.
    pub added: bool,
    /// The grants that need it: `privileged`, or a capability beyond Docker's
    /// default set, as the Pipeline spells it.
    pub because: Vec<String>,
}

/// What this server's config says of every Run it shows.
pub(crate) struct ServerFacts<'a> {
    /// The k8s executor's placement config: `None` on a server that runs
    /// the local executor.
    placement: Option<&'a scarab_executor_k8s::PlacementConfig>,
    /// Whether results written under `/scarab/results` reach the server: a
    /// k8s server needs results egress (the sidecar and its ingest), the
    /// local executor hands them over in-process.
    collects_results: bool,
}

impl<'a> ServerFacts<'a> {
    pub(crate) fn of(st: &'a crate::state::AppState) -> Self {
        Self {
            placement: st.placement.as_deref(),
            collects_results: st.placement.is_none() || st.results_token_secret.is_some(),
        }
    }

    /// What a Step with stored `spec` (`None` for a gate), declaring
    /// `results` in its stored Pipeline, gets less of because of this config.
    pub(crate) fn step_withheld(
        &self,
        spec: Option<&StepSpec>,
        results: &[String],
    ) -> Vec<WithheldDto> {
        let mut out: Vec<Withheld> = Vec::new();
        if let (Some(spec), Some(placement)) = (spec, self.placement) {
            let taken = placement.taken_from(spec);
            out.extend(resources_replaced(&taken.resources_replaced_by));
            out.extend(taken.service_account.as_ref().map(service_account_left_out));
        }
        if !results.is_empty() && !self.collects_results {
            out.push(results_not_collected());
        }
        out.into_iter().map(WithheldDto::from).collect()
    }

    /// The privileged-only profile a Step with stored `spec` gets. `None` on
    /// a server that runs the local executor.
    pub(crate) fn privileged_placement(
        &self,
        spec: Option<&StepSpec>,
    ) -> Option<PrivilegedPlacementDto> {
        let placed = self.placement?.privileged_placement(spec?)?;
        Some(PrivilegedPlacementDto {
            profile: placed.profile,
            added: placed.added,
            because: placed.because,
        })
    }

    /// Whether a Step with stored `spec` has a privileged grant and runs on
    /// the nodes other Pods run on, which the placement config allows.
    pub(crate) fn privileged_on_shared_nodes(&self, spec: Option<&StepSpec>) -> bool {
        matches!((self.placement, spec), (Some(placement), Some(spec))
            if placement.runs_privileged_on_shared_nodes(spec))
    }

    /// Whether reading a Step's declared `results:` can change what
    /// [`step_withheld`](Self::step_withheld) says: only on a server that
    /// collects none.
    pub(crate) fn needs_declared_results(&self) -> bool {
        !self.collects_results
    }
}

/// A Run's stored Pipeline, read once and only when a derivation needs it:
/// most Run pages need none of it.
#[derive(Default)]
pub(crate) struct StoredPipeline {
    ir: Option<Option<scarab_pipeline::PipelineIr>>,
}

impl StoredPipeline {
    /// The Run's stored Pipeline; `None` when none is stored, or it does not
    /// decode.
    pub(crate) async fn get(
        &mut self,
        db: &dyn Db,
        run: &RunId,
    ) -> Result<Option<&scarab_pipeline::PipelineIr>, DbError> {
        if self.ir.is_none() {
            let ir = db
                .run_ir(run)
                .await?
                .and_then(|ir| serde_json::from_value::<scarab_pipeline::PipelineIr>(ir).ok());
            self.ir = Some(ir);
        }
        Ok(self.ir.as_ref().and_then(Option::as_ref))
    }
}

/// A Step whose declared `resources:` the operator's `layers` replace (P3):
/// they are merged after the Step's own values, and nothing limits what they
/// set.
fn resources_replaced(layers: &[String]) -> Option<Withheld> {
    (!layers.is_empty()).then(|| {
        Withheld::new(
            WithheldKind::Resources,
            WithheldCause::Overridden,
            format!(
                "{} sets the step container's resources, which replace the `resources:` this \
                 step declares",
                layers.join(" and ")
            ),
        )
    })
}

/// A Step with `identities:` that runs without `account`, which an operator
/// layer sets for every Step (git-bug 5eeceea). Said
/// from the Run's creation on, before the Step starts. It names the
/// ServiceAccount, which only a person who can view the Run reads here. The
/// version is in the sentence because an Attempt an earlier one launched had
/// the ServiceAccount.
fn service_account_left_out(account: &scarab_executor_k8s::SharedServiceAccount) -> Withheld {
    Withheld::new(
        WithheldKind::ServiceAccount,
        WithheldCause::CloudIdentity,
        format!(
            "since Scarab 0.26.0 a step that asks for cloud identities does not get the \
             ServiceAccount `{}` that {} sets. This step runs with its identities alone: without \
             that ServiceAccount's cloud role, Kubernetes API rights and imagePullSecrets",
            account.name, account.layer
        ),
    )
}

/// A Step that declares `results:` on a k8s server with no results egress
/// (RS4): nothing it writes reaches the server, so the settle fails it for
/// the results it declares.
fn results_not_collected() -> Withheld {
    Withheld::new(
        WithheldKind::Results,
        WithheldCause::NotCollected,
        "this server collects no results (results egress is not configured), so the results \
         this step declares do not reach it, and the step fails for them",
    )
}

/// The kinds of the run-level entry [`concurrency_withheld`] builds: a
/// declared `cancel-in-progress`, or a declared `replace-waiting`.
pub(crate) const CONCURRENCY: &str = "concurrency";
pub(crate) const REPLACE_WAITING: &str = "replace_waiting";
/// Its causes: a Run an Environment governs, or a deploy Run, waits its
/// turn instead of cancelling (X1); the Run does not build the repository's
/// own code (fork code, a comment trigger); the Run's Environment refuses
/// replacing (ADR-0092 §3).
pub(crate) const QUEUED: &str = "queued";
pub(crate) const NOT_REPOSITORY_CODE: &str = "not_repository_code";
pub(crate) const ENVIRONMENT_REFUSES: &str = "environment_refuses";

/// What the Run is, for [`concurrency_withheld`].
pub(crate) struct ConcurrencyFacts {
    /// The stored Pipeline's policy.
    pub(crate) declared: Option<ConcurrencyPolicy>,
    /// The policy the Run holds.
    pub(crate) stored: Option<ConcurrencyPolicy>,
    /// Whether the Run builds the repository's own code.
    pub(crate) own_code: bool,
    /// Whether the Run's Environment refuses replacing.
    pub(crate) refused: bool,
}

/// The run-level entry for a `concurrency:` policy the Run does not get:
/// a `cancel-in-progress` or `replace-waiting` held as `queue` (a governed
/// or deploy Run never cancels with the first, and a Run that does not build
/// the repository's own code cancels with neither), or a `replace-waiting`
/// the Run's Environment refuses.
pub(crate) fn concurrency_withheld(f: &ConcurrencyFacts) -> Option<RunWithheldDto> {
    use ConcurrencyPolicy::{CancelInProgress, Queue, ReplaceWaiting};
    let (kind, cause) = match (f.declared, f.stored) {
        (Some(CancelInProgress), Some(Queue)) if !f.own_code => (CONCURRENCY, NOT_REPOSITORY_CODE),
        (Some(CancelInProgress), Some(Queue)) => (CONCURRENCY, QUEUED),
        (Some(ReplaceWaiting), Some(Queue)) if !f.own_code => {
            (REPLACE_WAITING, NOT_REPOSITORY_CODE)
        }
        (_, Some(ReplaceWaiting)) if f.refused => (REPLACE_WAITING, ENVIRONMENT_REFUSES),
        _ => return None,
    };
    Some(RunWithheldDto {
        kind: kind.to_string(),
        cause: cause.to_string(),
        steps: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConcurrencyPolicy::{CancelInProgress, Queue, ReplaceWaiting};

    fn entry(
        declared: ConcurrencyPolicy,
        stored: ConcurrencyPolicy,
        own_code: bool,
        refused: bool,
    ) -> Option<(String, String)> {
        concurrency_withheld(&ConcurrencyFacts {
            declared: Some(declared),
            stored: Some(stored),
            own_code,
            refused,
        })
        .map(|e| (e.kind, e.cause))
    }

    /// A policy the Run holds as queue is named with why; one it holds is not.
    #[test]
    fn a_policy_held_as_queue_or_refused_is_named_with_why() {
        let named = |k: &str, c: &str| Some((k.to_string(), c.to_string()));
        assert_eq!(
            entry(CancelInProgress, Queue, true, false),
            named("concurrency", "queued")
        );
        assert_eq!(
            entry(CancelInProgress, Queue, false, false),
            named("concurrency", "not_repository_code")
        );
        assert_eq!(
            entry(ReplaceWaiting, Queue, false, false),
            named("replace_waiting", "not_repository_code")
        );
        assert_eq!(
            entry(ReplaceWaiting, ReplaceWaiting, true, true),
            named("replace_waiting", "environment_refuses")
        );
        assert_eq!(entry(CancelInProgress, CancelInProgress, true, false), None);
        assert_eq!(entry(ReplaceWaiting, ReplaceWaiting, true, false), None);
        assert_eq!(entry(Queue, Queue, true, false), None);
    }
}
