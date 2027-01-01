-- no-transaction
--
-- The newest Runs of each pipeline of a repository, for the Run pipeline page
-- (`GET /v1/repos/{org}/{repo}/pipelines/recent-runs`). The query walks the
-- pipeline names in this index and reads the newest Runs of each, so its cost
-- follows how many pipelines there are and not how many Runs. The Project name
-- is folded as `runs_tenant_project_key_idx` (0132) has it. Only names of up to
-- 200 characters, which is what a Run is stamped with: an index entry has a
-- size limit, and a Run from before the names were cut could pass it. The query
-- repeats both expressions word for word. `rollback/0187_revert.sql` undoes it.
--
-- Built CONCURRENTLY, one statement in this file, and built again at start
-- when a build left it invalid: see 0160.
CREATE INDEX CONCURRENTLY IF NOT EXISTS runs_pipeline_recent_idx
    ON runs (tenant_org, lower(tenant_project COLLATE "C"), pipeline, created_at DESC, id DESC)
    WHERE length(pipeline) <= 200;
