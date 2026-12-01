//! `impl RunFactStore for InMemoryDb`: the facts a Run is created with.

use std::collections::HashMap;

use async_trait::async_trait;
use scarab_engine::stores::RunFactStore;
use scarab_engine::{DbError, RunId, StepId};

use super::InMemoryDb;

#[async_trait]
impl RunFactStore for InMemoryDb {
    async fn set_run_tenant(&self, run: &RunId, org: &str, project: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_tenant
            .insert(run.clone(), (org.to_string(), project.to_string()));
        Ok(())
    }

    async fn run_tenant(&self, run: &RunId) -> Result<Option<(String, String)>, DbError> {
        Ok(self.state.lock().unwrap().run_tenant.get(run).cloned())
    }

    async fn run_tenants(
        &self,
        runs: &[RunId],
    ) -> Result<HashMap<RunId, (String, String)>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(runs
            .iter()
            .filter_map(|run| Some((run.clone(), st.run_tenant.get(run)?.clone())))
            .collect())
    }

    async fn allocate_run_number(
        &self,
        run: &RunId,
        org: &str,
        project: &str,
    ) -> Result<i64, DbError> {
        let mut st = self.state.lock().unwrap();
        if !st.runs.contains_key(run) {
            return Err(DbError::Other(format!(
                "allocate_run_number: no run {}",
                run.0
            )));
        }
        // A Run keeps the number it has: the counter is not bumped again.
        if let Some(n) = st.run_number.get(run) {
            return Ok(*n);
        }
        let key = (org.to_string(), project.to_string());
        let n = st.repo_run_counters.get(&key).copied().unwrap_or(0) + 1;
        st.repo_run_counters.insert(key, n);
        st.run_number.insert(run.clone(), n);
        Ok(n)
    }

    async fn run_number(&self, run: &RunId) -> Result<Option<i64>, DbError> {
        Ok(self.state.lock().unwrap().run_number.get(run).copied())
    }

    #[allow(clippy::too_many_arguments)]
    async fn set_run_origin(
        &self,
        run: &RunId,
        trigger_kind: &str,
        actor: Option<&str>,
        git_ref: Option<&str>,
        sha: Option<&str>,
        pr_number: Option<i64>,
        pr_base: Option<&str>,
        pr_head: Option<&str>,
    ) -> Result<(), DbError> {
        self.state.lock().unwrap().run_origin.insert(
            run.clone(),
            (
                trigger_kind.to_string(),
                actor.map(str::to_string),
                git_ref.map(str::to_string),
                sha.map(str::to_string),
                pr_number,
                pr_base.map(str::to_string),
                pr_head.map(str::to_string),
            ),
        );
        Ok(())
    }

    async fn run_pr_base(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_origin
            .get(run)
            .and_then(|o| o.5.clone()))
    }

    async fn run_pr_head(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_origin
            .get(run)
            .and_then(|o| o.6.clone()))
    }

    async fn set_run_pipeline(&self, run: &RunId, pipeline: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_pipeline
            .insert(run.clone(), pipeline.to_string());
        Ok(())
    }

    async fn run_pipeline(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self.state.lock().unwrap().run_pipeline.get(run).cloned())
    }

    async fn set_run_pipeline_source(
        &self,
        run: &RunId,
        source: &scarab_engine::RunPipelineSource,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_pipeline_source
            .insert(run.clone(), source.clone());
        Ok(())
    }

    async fn run_pipeline_source(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunPipelineSource>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_pipeline_source
            .get(run)
            .cloned())
    }

    async fn set_run_trigger_title(&self, run: &RunId, title: &str) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_trigger_title
            .insert(run.clone(), title.to_string());
        Ok(())
    }

    async fn run_trigger_title(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_trigger_title
            .get(run)
            .cloned())
    }

    async fn set_run_origin_via(
        &self,
        run: &RunId,
        via: &scarab_engine::DelegationTrail,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_origin_via
            .insert(run.clone(), via.clone());
        Ok(())
    }

    async fn run_origin_via(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DelegationTrail>, DbError> {
        Ok(self.state.lock().unwrap().run_origin_via.get(run).cloned())
    }

    async fn store_run_ir(&self, run: &RunId, ir: &serde_json::Value) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_ir
            .insert(run.clone(), ir.clone());
        Ok(())
    }

    async fn run_ir(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self.state.lock().unwrap().run_ir.get(run).cloned())
    }

    async fn set_run_event_facts(
        &self,
        run: &RunId,
        facts: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_event_facts
            .insert(run.clone(), facts.clone());
        Ok(())
    }

    async fn run_event_facts(
        &self,
        run: &RunId,
    ) -> Result<serde_json::Map<String, serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_event_facts
            .get(run)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_run_params(
        &self,
        run: &RunId,
        params: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.interleave_point("set_run_params").await;
        self.state
            .lock()
            .unwrap()
            .run_params
            .insert(run.clone(), params.clone());
        Ok(())
    }

    async fn run_params(
        &self,
        run: &RunId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        Ok(self
            .state
            .lock()
            .unwrap()
            .run_params
            .get(run)
            .cloned()
            .unwrap_or_default())
    }

    async fn set_run_deploy_context(
        &self,
        run: &RunId,
        ctx: &scarab_engine::DeployContext,
    ) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .run_deploy
            .insert(run.clone(), ctx.clone());
        Ok(())
    }

    async fn run_deploy_context(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DeployContext>, DbError> {
        Ok(self.state.lock().unwrap().run_deploy.get(run).cloned())
    }

    async fn mark_deploy_run(&self, run: &RunId, steps: &[StepId]) -> Result<(), DbError> {
        self.state
            .lock()
            .unwrap()
            .deploy_runs
            .insert(run.clone(), steps.to_vec());
        Ok(())
    }

    async fn deploy_steps_of_run(&self, run: &RunId) -> Result<Vec<StepId>, DbError> {
        let st = self.state.lock().unwrap();
        Ok(st.deploy_runs.get(run).cloned().unwrap_or_default())
    }
}
