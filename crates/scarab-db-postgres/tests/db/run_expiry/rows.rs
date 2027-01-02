//! Every table of the schema is either in [`RUN_ROWS`], with how its rows are tied
//! to a Run, or in [`NO_RUN`]. A search for column names would not do: some tables
//! hold a Run's id under another name or inside a text.
//!
//! What this cannot find is a Run's id written into the text of a table in
//! [`NO_RUN`]. Nor does it see `secrets`: scarab-secrets-postgres creates that table
//! at start, outside the migrations. It holds no Run's id.

use std::collections::BTreeSet;

use crate::common::migrated_db;
use scarab_db_postgres::run_expiry::RUN_TABLES;
use scarab_db_postgres::PostgresDb;

/// How the rows of a table are tied to a Run, and so what would have to happen
/// to them if the Run went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RunRows {
    /// A foreign key takes them along with the `runs` row.
    Cascade,
    /// This column holds the Run's id, and no foreign key does.
    ByRun(&'static str),
    /// The Run's id is part of the text in this column.
    ByText(&'static str),
    /// A shorter period deletes them. The Run waits until they are gone.
    Before,
    /// They have a period of their own, whatever becomes of the Run.
    OwnPeriod,
    /// They stay, for the reason given.
    Stay(&'static str),
}

/// How the rows of each table of [`RUN_TABLES`] are tied to a Run.
///
/// Three columns name another Run and may name one that is gone:
/// `runs.superseded_by`, `runs.replaced_by` and `run_file_inputs.from_run`.
const RUN_ROWS: &[(&str, RunRows)] = &[
    ("step_runs", RunRows::Cascade),
    ("attempts", RunRows::Cascade),
    ("run_services", RunRows::Cascade),
    ("run_file_inputs", RunRows::Cascade),
    ("run_secret_inputs", RunRows::Cascade),
    ("concurrency_slots", RunRows::Cascade),
    ("events", RunRows::ByRun("run_id")),
    ("policy_decisions", RunRows::ByRun("run_id")),
    ("outbox", RunRows::ByRun("run_id")),
    ("log_streams", RunRows::ByRun("run_id")),
    ("log_units", RunRows::ByRun("run_id")),
    ("log_unit_values", RunRows::ByRun("run_id")),
    ("log_legacy_units", RunRows::ByRun("run_id")),
    ("uploads", RunRows::ByRun("claimed_by_run")),
    // `tail2:`, `tail:`, `append:` or `identity-refresh:`, then the Run's id.
    ("leases", RunRows::ByText("resource")),
    ("log_chunks", RunRows::Before),
    ("log_prune_pending", RunRows::Before),
    ("log_redeletes", RunRows::Before),
    ("artifacts", RunRows::Before),
    ("depot_drain_records", RunRows::Before),
    ("depot_fence_borrows", RunRows::Before),
    // By `fence_key`, a hash of the Run, the Step and the Attempt.
    ("depot_packs", RunRows::Before),
    ("depot_pack_members", RunRows::Before),
    ("depot_fence_writes", RunRows::OwnPeriod),
    ("webhook_delivery_pipelines", RunRows::OwnPeriod),
    ("schedule_fires", RunRows::OwnPeriod),
    ("plugin_frame_sessions", RunRows::OwnPeriod),
    ("step_credential_exchanges", RunRows::OwnPeriod),
    // In the path of a request, which can name a Run.
    ("delegated_call_journal", RunRows::OwnPeriod),
    ("plugin_broker_journal", RunRows::OwnPeriod),
    ("step_up_requests", RunRows::OwnPeriod),
    // In `summary`, the parts of the path that a person confirms.
    ("webauthn_challenges", RunRows::OwnPeriod),
    (
        "org_security_events",
        RunRows::Stay("the audit log refuses a delete"),
    ),
    (
        "run_file_deletions",
        RunRows::Stay("who deleted a Run's files, and why: it refuses a delete"),
    ),
    (
        "run_file_deletion_kinds",
        RunRows::Stay("it refuses a delete, as run_file_deletions does"),
    ),
    // By `deletion_id`. They go when the deletion is finished.
    ("run_file_deletion_objects", RunRows::Before),
    (
        "run_file_deletion_rechecks",
        RunRows::Stay("the last line of the record of a deletion"),
    ),
    (
        "cache_entries",
        RunRows::Stay("a cache outlives the Run that saved it, whose id is only shown"),
    ),
    (
        "event_relay_refused",
        RunRows::Stay("it names an event by its number, not the Run"),
    ),
];

/// The tables whose rows know no Run.
const NO_RUN: &[&str] = &[
    "all_orgs_roles",
    "api_token_mint_keys",
    "api_tokens",
    "chart_applies",
    "chart_items",
    "cloud_identities",
    "delegated_caller_handles",
    "depot_borrow_tracking_epoch",
    "diagnoses",
    "environment_maintainers",
    "environment_project_case_duplicates",
    "environment_project_eligibility",
    "environment_project_overlays",
    "environment_project_privilege_grants",
    "event_relay_cursors",
    "forge_connections",
    "forge_groups",
    "forge_org_memberships",
    "forge_repos",
    "github_apps",
    "library_cloud_identities",
    "library_installations",
    "library_source_grants",
    "library_trust_case_duplicates",
    "library_trusted_sources",
    "library_versions",
    "library_yanks",
    "log_store_epoch",
    "oauth_authorization_codes",
    "oauth_client_metadata_hosts",
    "oauth_grants",
    "oauth_loopback_redirects",
    "org_environments",
    "org_fork_run_approval",
    "org_group_members",
    "org_groups",
    "org_leak_check_limits",
    "org_visits",
    "orgs",
    "passkey_users",
    "passkeys",
    "periodic_claims",
    "pipeline_schedules",
    "plugin_endpoint_addresses",
    "plugin_installation_names",
    "plugin_installation_versions",
    "plugin_installations",
    "plugin_last_storages",
    "plugin_link_bindings",
    "plugin_link_last_base_urls",
    "plugin_slot_connections",
    "policies",
    "policy_versions",
    "principal_identities",
    "principals",
    "rbac_binding_case_duplicates",
    "rbac_bindings",
    "refused_runs",
    "repo_run_counters",
    "secret_project_case_duplicates",
    "secret_unset_markers",
    "service_account_roles",
    "service_accounts",
    "sessions",
    "sign_ins",
    "step_up_confirmations",
    "webhook_deliveries",
];

/// Columns of [`NO_RUN`] named like a Run that hold none.
const NOT_A_RUN: &[(&str, &str)] = &[("org_environments", "replace_waiting_runs")];

/// Kills: a new table with rows of Runs that nobody thought of when old Runs are
/// to go; a Run's id added to a table on [`NO_RUN`]; a table said to go along
/// with its Run by a foreign key that does not say so; a column of [`RUN_ROWS`]
/// renamed.
#[tokio::test]
async fn every_table_says_how_its_rows_are_tied_to_a_run() {
    let Some(tdb) = migrated_db().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    PostgresDb::with_pool(tdb.pool.clone())
        .migrate()
        .await
        .unwrap();
    let columns: Vec<(String, String)> = sqlx::query_as(
        "SELECT c.table_name::text, c.column_name::text
         FROM information_schema.columns c
         JOIN information_schema.tables t USING (table_schema, table_name)
         WHERE c.table_schema = 'public' AND t.table_type = 'BASE TABLE'
           AND c.table_name <> '_sqlx_migrations'",
    )
    .fetch_all(&tdb.pool)
    .await
    .unwrap();
    let has = |table: &str, column: &str| columns.iter().any(|(t, c)| t == table && c == column);

    let there: BTreeSet<&str> = columns.iter().map(|(t, _)| t.as_str()).collect();
    let listed: Vec<&str> = std::iter::once("runs")
        .chain(RUN_TABLES.iter().copied())
        .chain(NO_RUN.iter().copied())
        .collect();
    let known: BTreeSet<&str> = listed.iter().copied().collect();
    assert_eq!(known.len(), listed.len(), "a table is listed twice");
    let new: Vec<_> = there.difference(&known).collect();
    assert!(
        new.is_empty(),
        "say in RUN_ROWS how the rows of {new:?} are tied to a Run and add them to RUN_TABLES, \
         or add them to NO_RUN"
    );
    let gone: Vec<_> = known.difference(&there).collect();
    assert!(gone.is_empty(), "no such table: {gone:?}");

    let like_a_run: Vec<_> = columns
        .iter()
        .map(|(t, c)| (t.as_str(), c.as_str()))
        .filter(|(t, c)| NO_RUN.contains(t) && c.split('_').any(|w| w == "run" || w == "runs"))
        .collect();
    assert_eq!(like_a_run, NOT_A_RUN, "named like a Run, on NO_RUN");

    let placed: Vec<&str> = RUN_ROWS.iter().map(|(table, _)| *table).collect();
    assert_eq!(placed, RUN_TABLES);
    for (table, rows) in RUN_ROWS {
        if let RunRows::ByRun(column) | RunRows::ByText(column) = rows {
            assert!(has(table, column), "{table} has no column {column}");
        }
    }

    // The tables that go with a `runs` row, and those that would keep it.
    let by_key: Vec<(String, bool)> = sqlx::query_as(
        "WITH RECURSIVE tied AS (
             SELECT conrelid, confdeltype = 'c' AS cascades FROM pg_constraint
             WHERE contype = 'f' AND confrelid = 'runs'::regclass
             UNION
             SELECT f.conrelid, f.confdeltype = 'c' FROM pg_constraint f
             JOIN tied ON f.confrelid = tied.conrelid WHERE f.contype = 'f')
         SELECT conrelid::regclass::text, cascades FROM tied",
    )
    .fetch_all(&tdb.pool)
    .await
    .unwrap();
    assert!(by_key.iter().all(|(_, cascades)| *cascades), "{by_key:?}");
    let by_key: BTreeSet<&str> = by_key.iter().map(|(t, _)| t.as_str()).collect();
    let cascade: BTreeSet<&str> = RUN_ROWS
        .iter()
        .filter(|(_, rows)| *rows == RunRows::Cascade)
        .map(|(table, _)| *table)
        .collect();
    assert_eq!(by_key, cascade);
    tdb.cleanup().await;
}
