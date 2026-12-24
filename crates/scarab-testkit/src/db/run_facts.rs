//! `impl RunFactStore for InMemoryDb`: the facts a Run is created with.

use std::collections::HashMap;

use async_trait::async_trait;
use scarab_engine::stores::RunFactStore;
use scarab_engine::{DbError, RunId, StepId};

use super::{InMemoryDb, InMemoryState};

impl InMemoryState {
    fn set_run_tenant(&mut self, run: &RunId, org: &str, project: &str) -> Result<(), DbError> {
        let repo = (org.to_string(), project.to_string());
        match self.forge_repo_ids.get(&repo) {
            Some((id, _)) => self.run_repository_id.insert(run.clone(), *id),
            None => self.run_repository_id.remove(run),
        };
        self.run_tenant.insert(run.clone(), repo);
        Ok(())
    }

    fn run_tenant(&self, run: &RunId) -> Result<Option<(String, String)>, DbError> {
        Ok(self.run_tenant.get(run).cloned())
    }

    fn run_repository_id(&self, run: &RunId) -> Result<Option<u64>, DbError> {
        Ok(self.run_repository_id.get(run).copied())
    }

    fn run_tenants(&self, runs: &[RunId]) -> Result<HashMap<RunId, (String, String)>, DbError> {
        Ok(runs
            .iter()
            .filter_map(|run| Some((run.clone(), self.run_tenant.get(run)?.clone())))
            .collect())
    }

    fn allocate_run_number(
        &mut self,
        run: &RunId,
        org: &str,
        project: &str,
    ) -> Result<i64, DbError> {
        if !self.runs.contains_key(run) {
            return Err(DbError::Other(format!(
                "allocate_run_number: no run {}",
                run.0
            )));
        }
        // A Run keeps the number it has: the counter is not bumped again.
        if let Some(n) = self.run_number.get(run) {
            return Ok(*n);
        }
        let key = (org.to_string(), project.to_string());
        let n = self.repo_run_counters.get(&key).copied().unwrap_or(0) + 1;
        self.repo_run_counters.insert(key, n);
        self.run_number.insert(run.clone(), n);
        Ok(n)
    }

    fn run_number(&self, run: &RunId) -> Result<Option<i64>, DbError> {
        Ok(self.run_number.get(run).copied())
    }

    #[allow(clippy::too_many_arguments)]
    fn set_run_origin(
        &mut self,
        run: &RunId,
        trigger_kind: &str,
        actor: Option<&str>,
        git_ref: Option<&str>,
        sha: Option<&str>,
        pr_number: Option<i64>,
        pr_base: Option<&str>,
        pr_head: Option<&str>,
    ) -> Result<(), DbError> {
        self.run_origin.insert(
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

    fn run_pr_base(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self.run_origin.get(run).and_then(|o| o.5.clone()))
    }

    fn run_pr_head(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self.run_origin.get(run).and_then(|o| o.6.clone()))
    }

    fn set_run_pipeline(&mut self, run: &RunId, pipeline: &str) -> Result<(), DbError> {
        self.run_pipeline.insert(run.clone(), pipeline.to_string());
        Ok(())
    }

    fn run_pipeline(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self.run_pipeline.get(run).cloned())
    }

    fn set_run_pipeline_source(
        &mut self,
        run: &RunId,
        source: &scarab_engine::RunPipelineSource,
    ) -> Result<(), DbError> {
        self.run_pipeline_source.insert(run.clone(), source.clone());
        Ok(())
    }

    fn run_pipeline_source(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunPipelineSource>, DbError> {
        Ok(self.run_pipeline_source.get(run).cloned())
    }

    fn set_run_trigger_title(&mut self, run: &RunId, title: &str) -> Result<(), DbError> {
        self.run_trigger_title
            .insert(run.clone(), title.to_string());
        Ok(())
    }

    fn run_trigger_title(&self, run: &RunId) -> Result<Option<String>, DbError> {
        Ok(self.run_trigger_title.get(run).cloned())
    }

    fn set_run_origin_via(
        &mut self,
        run: &RunId,
        via: &scarab_engine::DelegationTrail,
    ) -> Result<(), DbError> {
        self.run_origin_via.insert(run.clone(), via.clone());
        Ok(())
    }

    fn run_origin_via(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DelegationTrail>, DbError> {
        Ok(self.run_origin_via.get(run).cloned())
    }

    fn store_run_ir(&mut self, run: &RunId, ir: &serde_json::Value) -> Result<(), DbError> {
        self.run_ir.insert(run.clone(), ir.clone());
        Ok(())
    }

    fn run_ir(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        Ok(self.run_ir.get(run).cloned())
    }

    fn run_ir_and_org(
        &self,
        run: &RunId,
    ) -> Result<Option<(serde_json::Value, Option<String>)>, DbError> {
        let org = self.run_tenant.get(run).map(|(org, _)| org.clone());
        Ok(self.run_ir.get(run).cloned().map(|ir| (ir, org)))
    }

    fn set_run_event_facts(
        &mut self,
        run: &RunId,
        facts: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.run_event_facts.insert(run.clone(), facts.clone());
        Ok(())
    }

    fn run_event_facts(
        &self,
        run: &RunId,
    ) -> Result<serde_json::Map<String, serde_json::Value>, DbError> {
        Ok(self.run_event_facts.get(run).cloned().unwrap_or_default())
    }

    fn set_run_params(
        &mut self,
        run: &RunId,
        params: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.run_params.insert(run.clone(), params.clone());
        Ok(())
    }

    fn run_params(
        &self,
        run: &RunId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        Ok(self.run_params.get(run).cloned().unwrap_or_default())
    }

    fn set_run_deploy_context(
        &mut self,
        run: &RunId,
        ctx: &scarab_engine::DeployContext,
    ) -> Result<(), DbError> {
        self.run_deploy.insert(run.clone(), ctx.clone());
        Ok(())
    }

    fn run_deploy_context(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DeployContext>, DbError> {
        Ok(self.run_deploy.get(run).cloned())
    }

    fn mark_deploy_run(&mut self, run: &RunId, steps: &[StepId]) -> Result<(), DbError> {
        self.deploy_runs.insert(run.clone(), steps.to_vec());
        Ok(())
    }

    fn deploy_steps_of_run(&self, run: &RunId) -> Result<Vec<StepId>, DbError> {
        Ok(self.deploy_runs.get(run).cloned().unwrap_or_default())
    }
}

#[async_trait]
impl RunFactStore for InMemoryDb {
    async fn set_run_tenant(&self, run: &RunId, org: &str, project: &str) -> Result<(), DbError> {
        self.state().set_run_tenant(run, org, project)
    }

    async fn run_tenant(&self, run: &RunId) -> Result<Option<(String, String)>, DbError> {
        self.state().run_tenant(run)
    }

    async fn run_repository_id(&self, run: &RunId) -> Result<Option<u64>, DbError> {
        self.state().run_repository_id(run)
    }

    async fn run_tenants(
        &self,
        runs: &[RunId],
    ) -> Result<HashMap<RunId, (String, String)>, DbError> {
        self.state().run_tenants(runs)
    }

    async fn allocate_run_number(
        &self,
        run: &RunId,
        org: &str,
        project: &str,
    ) -> Result<i64, DbError> {
        self.state().allocate_run_number(run, org, project)
    }

    async fn run_number(&self, run: &RunId) -> Result<Option<i64>, DbError> {
        self.state().run_number(run)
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
        self.state().set_run_origin(
            run,
            trigger_kind,
            actor,
            git_ref,
            sha,
            pr_number,
            pr_base,
            pr_head,
        )
    }

    async fn run_pr_base(&self, run: &RunId) -> Result<Option<String>, DbError> {
        self.state().run_pr_base(run)
    }

    async fn run_pr_head(&self, run: &RunId) -> Result<Option<String>, DbError> {
        self.state().run_pr_head(run)
    }

    async fn set_run_pipeline(&self, run: &RunId, pipeline: &str) -> Result<(), DbError> {
        self.state().set_run_pipeline(run, pipeline)
    }

    async fn run_pipeline(&self, run: &RunId) -> Result<Option<String>, DbError> {
        self.state().run_pipeline(run)
    }

    async fn set_run_pipeline_source(
        &self,
        run: &RunId,
        source: &scarab_engine::RunPipelineSource,
    ) -> Result<(), DbError> {
        self.state().set_run_pipeline_source(run, source)
    }

    async fn run_pipeline_source(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::RunPipelineSource>, DbError> {
        self.state().run_pipeline_source(run)
    }

    async fn set_run_trigger_title(&self, run: &RunId, title: &str) -> Result<(), DbError> {
        self.state().set_run_trigger_title(run, title)
    }

    async fn run_trigger_title(&self, run: &RunId) -> Result<Option<String>, DbError> {
        self.state().run_trigger_title(run)
    }

    async fn set_run_origin_via(
        &self,
        run: &RunId,
        via: &scarab_engine::DelegationTrail,
    ) -> Result<(), DbError> {
        self.state().set_run_origin_via(run, via)
    }

    async fn run_origin_via(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DelegationTrail>, DbError> {
        self.state().run_origin_via(run)
    }

    async fn store_run_ir(&self, run: &RunId, ir: &serde_json::Value) -> Result<(), DbError> {
        self.state().store_run_ir(run, ir)
    }

    async fn run_ir(&self, run: &RunId) -> Result<Option<serde_json::Value>, DbError> {
        self.state().run_ir(run)
    }

    async fn run_ir_and_org(
        &self,
        run: &RunId,
    ) -> Result<Option<(serde_json::Value, Option<String>)>, DbError> {
        self.state().run_ir_and_org(run)
    }

    async fn set_run_event_facts(
        &self,
        run: &RunId,
        facts: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.state().set_run_event_facts(run, facts)
    }

    async fn run_event_facts(
        &self,
        run: &RunId,
    ) -> Result<serde_json::Map<String, serde_json::Value>, DbError> {
        self.state().run_event_facts(run)
    }

    async fn set_run_params(
        &self,
        run: &RunId,
        params: &std::collections::BTreeMap<String, serde_json::Value>,
    ) -> Result<(), DbError> {
        self.interleave_point("set_run_params").await;
        self.state().set_run_params(run, params)
    }

    async fn run_params(
        &self,
        run: &RunId,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, DbError> {
        self.state().run_params(run)
    }

    async fn set_run_deploy_context(
        &self,
        run: &RunId,
        ctx: &scarab_engine::DeployContext,
    ) -> Result<(), DbError> {
        self.state().set_run_deploy_context(run, ctx)
    }

    async fn run_deploy_context(
        &self,
        run: &RunId,
    ) -> Result<Option<scarab_engine::DeployContext>, DbError> {
        self.state().run_deploy_context(run)
    }

    async fn mark_deploy_run(&self, run: &RunId, steps: &[StepId]) -> Result<(), DbError> {
        self.state().mark_deploy_run(run, steps)
    }

    async fn deploy_steps_of_run(&self, run: &RunId) -> Result<Vec<StepId>, DbError> {
        self.state().deploy_steps_of_run(run)
    }
}
