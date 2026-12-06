//! What a Run gets less of than its Pipeline declares because of this
//! server's config or the Run's stored settings, derived when the Run is
//! read (git-bug 869e9e3): `resources:` an operator placement layer replaces
//! (P3), `results:` a server without results egress never collects (RS4),
//! and a `cancel-in-progress` a governed or deploy Run waits its turn
//! instead of (X1). The rest of the Run page's list is in
//! [`super::withheld`].
//!
//! A derivation from the server's config says what the config says now,
//! not what it said when the Step launched; the launch logs what it applied.

use scarab_engine::{
    ConcurrencyPolicy, Db, DbError, RunId, StepSpec, Withheld, WithheldCause, WithheldKind,
};

use super::withheld::{RunWithheldDto, WithheldDto};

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
        out.extend(spec.and_then(|spec| resources_replaced(spec, self.placement?)));
        if !results.is_empty() && !self.collects_results {
            out.push(results_not_collected());
        }
        out.into_iter().map(WithheldDto::from).collect()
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

/// A Step whose declared `resources:` an operator layer of `placement`
/// replaces (P3): the layers are merged after the Step's own values, and
/// nothing limits what they set.
fn resources_replaced(
    spec: &StepSpec,
    placement: &scarab_executor_k8s::PlacementConfig,
) -> Option<Withheld> {
    let layers = placement.layers_replacing_resources(spec);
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

/// The kind of the run-level entry [`concurrency_overridden`] builds.
pub(crate) const CONCURRENCY: &str = "concurrency";
/// Its cause: the Run waits its turn instead of cancelling.
pub(crate) const QUEUED: &str = "queued";

/// The run-level entry for a `concurrency:` whose `cancel-in-progress` the
/// Run does not get (X1): a Run an Environment governs, or a deploy Run,
/// waits its turn in the group instead, because an in-flight deploy is never
/// cancelled by a newer Run. `declared` is the stored Pipeline's policy,
/// `stored` the one the Run holds.
pub(crate) fn concurrency_overridden(
    declared: Option<&str>,
    stored: Option<ConcurrencyPolicy>,
) -> Option<RunWithheldDto> {
    let asked =
        declared.map(ConcurrencyPolicy::from_wire) == Some(ConcurrencyPolicy::CancelInProgress);
    (asked && stored == Some(ConcurrencyPolicy::Queue)).then(|| RunWithheldDto {
        kind: CONCURRENCY.to_string(),
        cause: QUEUED.to_string(),
        steps: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only a `cancel-in-progress` the Run holds as queue is named.
    #[test]
    fn a_cancel_in_progress_held_as_queue_is_named() {
        let named =
            concurrency_overridden(Some("cancel-in-progress"), Some(ConcurrencyPolicy::Queue));
        assert_eq!(
            named.map(|e| (e.kind, e.cause, e.steps.len())),
            Some(("concurrency".into(), "queued".into(), 0))
        );
        assert!(concurrency_overridden(
            Some("cancel-in-progress"),
            Some(ConcurrencyPolicy::CancelInProgress)
        )
        .is_none());
        assert!(concurrency_overridden(Some("queue"), Some(ConcurrencyPolicy::Queue)).is_none());
        assert!(concurrency_overridden(None, None).is_none());
    }
}
