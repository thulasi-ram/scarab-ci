-- no-transaction
--
-- A repository's runs list (`GET /v1/repos/{org}/{repo}/runs`) compares the
-- Project name ignoring ASCII case, as a role on the Project does (0129):
-- `lower(tenant_project COLLATE "C") = lower($2 COLLATE "C")`, so the Runs
-- of `Web-API` are listed for `web-api`, and Runs recorded under an older
-- spelling are listed with the newer ones. `runs_tenant_idx` is on the name
-- as written, so this index is on the folded name, with `created_at` for
-- the list's newest-first order. The list's query repeats the expression
-- word for word so the planner uses it.
--
-- Built CONCURRENTLY, so Runs are created and updated while it builds; that
-- cannot run in a transaction, hence the directive on the first line and one
-- statement in this file. A build that fails or is stopped leaves an invalid
-- index behind, which `IF NOT EXISTS` passes over when this file runs again;
-- the server drops it and builds it again at start, after the migrations
-- (`CONCURRENT_INDEXES` in src/lib.rs).
CREATE INDEX CONCURRENTLY IF NOT EXISTS runs_tenant_project_key_idx
    ON runs (tenant_org, lower(tenant_project COLLATE "C"), created_at);
