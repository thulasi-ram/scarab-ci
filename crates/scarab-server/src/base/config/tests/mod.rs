mod access_log;
mod client_address;
mod connections;
mod event_webhook;
mod keys;
mod login;
mod metrics_listener;
mod plugins;

use base64::Engine;
use clap::Parser;

use super::*;
use crate::base::config::cli::{AdminCommand, Cli, ExecutorKind, Role, ServerCommand};
use crate::base::config::error::ConfigError;
use crate::base::config::stores::{cache_home_from_env, BlobAuthzMode, DepotExpiry, StoreConfig};

use crate::base::config::tests::keys::key_env;

/// Sign-in records are kept 400 days by default; under a day refuses to
/// start.
#[test]
fn sign_in_retention_defaults_to_400_and_refuses_0() {
    const DAYS: &str = "SCARAB_RETENTION_SIGN_IN_DAYS";
    let url = Some("postgres://localhost/scarab");
    let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
    assert_eq!(c.retention_sign_in_days, 400);
    let c = Config::resolve_from(&cli(url), dev_env(&[(DAYS, "1")])).unwrap();
    assert_eq!(c.retention_sign_in_days, 1);
    let err = Config::resolve_from(&cli(url), dev_env(&[(DAYS, "0")])).unwrap_err();
    assert!(matches!(err, ConfigError::InvalidSignInRetention), "{err}");
}

/// ADR-0083 §8: webhook deliveries are kept 30 days by default; 7 is the
/// floor and is accepted; 6 refuses to start, naming the floor.
#[test]
fn webhook_delivery_retention_defaults_to_30_and_refuses_under_7() {
    let url = Some("postgres://localhost/scarab");
    let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
    assert_eq!(c.retention_webhook_delivery_days, 30);
    let c = Config::resolve_from(
        &cli(url),
        dev_env(&[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "7")]),
    )
    .unwrap();
    assert_eq!(c.retention_webhook_delivery_days, 7);
    for bad in ["6", "0", "seven"] {
        let err = Config::resolve_from(
            &cli(url),
            dev_env(match bad {
                "6" => &[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "6")],
                "0" => &[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "0")],
                _ => &[("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "seven")],
            }),
        )
        .unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidWebhookDeliveryRetention),
            "{bad}: {err}"
        );
        assert!(err.to_string().contains("at least 7"), "{err}");
    }
}

/// `SCARAB_DEPOT_EXPIRY`: the three words, `on` when it is unset or blank, and
/// any other word refuses to start. A typo in `off` must not delete.
#[test]
fn a_wrong_expiry_word_stops_the_start() {
    let read = |vars: &'static [(&'static str, &'static str)]| {
        Config::resolve_from(&cli(Some("postgres://localhost/scarab")), dev_env(vars))
            .map(|c| c.depot_expiry)
    };
    assert_eq!(read(&[]).unwrap(), DepotExpiry::On);
    for (vars, want) in [
        (&[("SCARAB_DEPOT_EXPIRY", " ")], DepotExpiry::On),
        (&[("SCARAB_DEPOT_EXPIRY", "on")], DepotExpiry::On),
        (&[("SCARAB_DEPOT_EXPIRY", "report")], DepotExpiry::Report),
        (&[("SCARAB_DEPOT_EXPIRY", "off")], DepotExpiry::Off),
    ] {
        assert_eq!(read(vars).unwrap(), want, "{vars:?}");
    }
    for bad in [
        &[("SCARAB_DEPOT_EXPIRY", "of")],
        &[("SCARAB_DEPOT_EXPIRY", "false")],
        &[("SCARAB_DEPOT_EXPIRY", "Report")],
    ] {
        let err = read(bad).unwrap_err();
        assert!(matches!(err, ConfigError::InvalidDepotExpiry(_)), "{err}");
        assert!(err.to_string().contains(bad[0].1), "{err}");
    }
}

/// The report on old Runs is on by default with 400 days. `on` is refused in
/// words of its own, and 0 days too, which would count every Run that ended.
/// Kills: `on` accepted, or taken for `report`, by a server that deletes no Run.
#[test]
fn the_report_on_old_runs_has_two_modes_and_no_on() {
    let read = |vars: &'static [(&'static str, &'static str)]| {
        Config::resolve_from(&cli(Some("postgres://localhost/scarab")), dev_env(vars))
            .map(|c| (c.run_expiry, c.retention_run_days))
    };
    assert_eq!(read(&[]).unwrap(), (RunExpiry::Report, 400));
    let set = &[
        ("SCARAB_RUN_EXPIRY", "off"),
        ("SCARAB_RETENTION_RUN_DAYS", "30"),
    ];
    assert_eq!(read(set).unwrap(), (RunExpiry::Off, 30));
    let on = read(&[("SCARAB_RUN_EXPIRY", "on")]).unwrap_err();
    assert!(on.to_string().contains("cannot delete Runs"), "{on}");
    let typo = read(&[("SCARAB_RUN_EXPIRY", "of")]).unwrap_err();
    assert!(matches!(typo, ConfigError::InvalidRunExpiry(_)), "{typo}");
    let deletion = |vars: &'static [(&'static str, &'static str)]| {
        Config::resolve_from(&cli(Some("postgres://localhost/scarab")), dev_env(vars))
            .map(|c| c.run_file_deletion)
    };
    assert!(deletion(&[]).unwrap());
    assert!(!deletion(&[("SCARAB_RUN_FILE_DELETION", "off")]).unwrap());
    let typo = deletion(&[("SCARAB_RUN_FILE_DELETION", "of")]).unwrap_err();
    assert!(
        matches!(typo, ConfigError::InvalidRunFileDeletion(_)),
        "{typo}"
    );
    let zero = read(&[("SCARAB_RETENTION_RUN_DAYS", "0")]).unwrap_err();
    assert!(
        matches!(zero, ConfigError::InvalidRunRetention(_)),
        "{zero}"
    );
}

/// `SCARAB_DEPOT_EXPIRY_BATCH`: 100 when it is unset or blank, 1 to 1000, and
/// anything else refuses to start. 0 would read as "no limit" to some.
#[test]
fn a_wrong_expiry_batch_stops_the_start() {
    let read = |vars: &'static [(&'static str, &'static str)]| {
        Config::resolve_from(&cli(Some("postgres://localhost/scarab")), dev_env(vars))
            .map(|c| c.depot_expiry_batch)
    };
    assert_eq!(read(&[]).unwrap(), 100);
    assert_eq!(read(&[("SCARAB_DEPOT_EXPIRY_BATCH", " ")]).unwrap(), 100);
    assert_eq!(read(&[("SCARAB_DEPOT_EXPIRY_BATCH", "1")]).unwrap(), 1);
    assert_eq!(
        read(&[("SCARAB_DEPOT_EXPIRY_BATCH", "1000")]).unwrap(),
        1000
    );
    for bad in [
        &[("SCARAB_DEPOT_EXPIRY_BATCH", "0")],
        &[("SCARAB_DEPOT_EXPIRY_BATCH", "1001")],
        &[("SCARAB_DEPOT_EXPIRY_BATCH", "ten")],
    ] {
        let err = read(bad).unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidDepotExpiryBatch(_)),
            "{err}"
        );
    }
}

/// git-bug dc03e80: the server reads what the chart did about the node
/// metadata service, reports it without a claim that it is out of reach, and
/// refuses a value it does not know.
#[test]
fn node_metadata_is_reported_as_the_chart_set_it() {
    let read = |vars: &'static [(&'static str, &'static str)]| {
        Config::resolve_from(&cli(Some("postgres://localhost/scarab")), dev_env(vars))
            .map(|c| c.node_metadata)
    };
    let unset = read(&[]).unwrap();
    assert_eq!(unset, NodeMetadata::default());
    assert!(unset.report().contains("does not know"));
    let open = read(&[("SCARAB_NODE_METADATA", "open")]).unwrap();
    assert_eq!(open.blocked, Some(false));
    let blocked = read(&[
        ("SCARAB_NODE_METADATA", "blocked"),
        ("SCARAB_NODE_METADATA_ORGS", "acme, Other-Org,"),
    ])
    .unwrap();
    assert_eq!(blocked.blocked, Some(true));
    assert_eq!(blocked.orgs, ["acme", "Other-Org"]);
    let line = blocked.report();
    assert!(
        line.contains("except the Pods of acme, Other-Org"),
        "{line}"
    );
    assert!(line.contains("did not check"), "{line}");
    let err = read(&[("SCARAB_NODE_METADATA", "true")]).unwrap_err();
    assert!(matches!(err, ConfigError::InvalidNodeMetadata(_)), "{err}");
}

/// git-bug dfa1b5f: BuildKit's process sandbox is on unless the operator
/// sets `SCARAB_BUILDKIT_PROCESS_SANDBOX=off`. `true` and `false`, the values
/// of 0.11.2 to 0.15 (and what an unquoted YAML `on` or `off` becomes), keep
/// working; any other value refuses to start, so a typo does not pick a mode.
#[test]
fn buildkit_process_sandbox_defaults_on_and_takes_on_off_true_false() {
    let url = Some("postgres://localhost/scarab");
    let on = |value: Option<&'static str>| {
        let base = dev_env(&[]);
        Config::resolve_from(&cli(url), move |k: &str| {
            if k == "SCARAB_BUILDKIT_PROCESS_SANDBOX" {
                value.map(String::from)
            } else {
                base(k)
            }
        })
        .map(|c| c.buildkit_process_sandbox)
    };
    for (value, want) in [
        (None, true),
        (Some(""), true),
        (Some("  "), true),
        (Some("on"), true),
        (Some(" on "), true),
        (Some("On"), true),
        (Some("true"), true),
        (Some("TRUE"), true),
        (Some("off"), false),
        (Some(" off "), false),
        (Some("OFF"), false),
        (Some("false"), false),
        (Some("False"), false),
    ] {
        assert_eq!(on(value).unwrap(), want, "{value:?}");
    }
    for bad in ["0", "1", "yes", "no", "auto", "required", "\"off\""] {
        let err = on(Some(bad)).unwrap_err();
        assert!(
            matches!(err, ConfigError::InvalidBuildkitProcessSandbox(_)),
            "{bad}: {err}"
        );
        assert!(err.to_string().contains("want on or off"), "{err}");
    }
}

fn cli(database_url: Option<&str>) -> Cli {
    Cli {
        role: Role::Converged,
        dry_run: false,
        serve: false,
        addr: "0.0.0.0:8080".into(),
        database_url: database_url.map(String::from),
        object_dir: Some("./.scarab/objects".into()),
        namespace: "scarab".into(),
        executor: ExecutorKind::K8s,
        emit_openapi: None,
        command: None,
    }
}

fn no_env(_: &str) -> Option<String> {
    None
}

/// A valid base64 32-byte master key for tests.
fn key_b64() -> String {
    base64::engine::general_purpose::STANDARD.encode([7u8; 32])
}

/// Env with the security knobs satisfied (master key set, dev flag off →
/// still refuses on auth until ADR-0049; use `dev_env` to boot).
fn dev_env(extra: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
    move |k: &str| {
        if k == "SCARAB_DEV_INSECURE" {
            return Some("1".to_string());
        }
        extra
            .iter()
            .find(|(key, _)| *key == k)
            .map(|(_, v)| v.to_string())
    }
}

/// git-bug afa9f07: the driver limits default to 60s/90s, follow a
/// raised cutoff, and refuse values that would cut working cycles or
/// restart a cycle that was just cut off.
#[test]
fn driver_limits_default_and_refuse_unsafe_values() {
    let url = Some("postgres://localhost/scarab");
    let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
    assert_eq!(
        (c.driver_stall_cutoff_secs, c.driver_stalled_after_secs),
        (60, 90)
    );
    let c = Config::resolve_from(
        &cli(url),
        dev_env(&[("SCARAB_DRIVER_STALL_CUTOFF_SECS", "120")]),
    )
    .unwrap();
    assert_eq!(
        (c.driver_stall_cutoff_secs, c.driver_stalled_after_secs),
        (120, 150)
    );
    let c = Config::resolve_from(
        &cli(url),
        dev_env(&[
            ("SCARAB_DRIVER_STALL_CUTOFF_SECS", "30"),
            ("SCARAB_DRIVER_STALLED_AFTER_SECS", "600"),
        ]),
    )
    .unwrap();
    assert_eq!(
        (c.driver_stall_cutoff_secs, c.driver_stalled_after_secs),
        (30, 600)
    );

    for bad in ["29", "0", "3601", "soon"] {
        let env: &'static [(&str, &str)] =
            Box::leak(Box::new([("SCARAB_DRIVER_STALL_CUTOFF_SECS", bad)]));
        let err = Config::resolve_from(&cli(url), dev_env(env)).unwrap_err();
        assert_eq!(err, ConfigError::InvalidDriverStallCutoff(bad.into()));
    }
    let err = Config::resolve_from(
        &cli(url),
        dev_env(&[("SCARAB_DRIVER_STALLED_AFTER_SECS", "89")]),
    )
    .unwrap_err();
    assert_eq!(
        err,
        ConfigError::InvalidDriverStalledAfter("89".into(), 90, 60)
    );
    assert!(err.to_string().contains("at least 30 more"), "{err}");
}

/// `SCARAB_LOG_AUTOMATA_BUDGET_MIB`: default 128, a set value, and the
/// bounds. Kills: the setting ignored; no lower bound.
#[test]
fn the_log_automata_budget_is_a_setting() {
    let url = Some("postgres://localhost/scarab");
    let c = Config::resolve_from(&cli(url), dev_env(&[])).unwrap();
    assert_eq!(c.log_automata_budget_mib, 128);
    let c = Config::resolve_from(
        &cli(url),
        dev_env(&[("SCARAB_LOG_AUTOMATA_BUDGET_MIB", "2048")]),
    )
    .unwrap();
    assert_eq!(c.log_automata_budget_mib, 2048);
    for bad in ["15", "0", "65537", "lots"] {
        let env: &'static [(&str, &str)] =
            Box::leak(Box::new([("SCARAB_LOG_AUTOMATA_BUDGET_MIB", bad)]));
        let err = Config::resolve_from(&cli(url), dev_env(env)).unwrap_err();
        assert_eq!(err, ConfigError::InvalidLogAutomataBudget(bad.into()));
    }
}

#[test]
fn missing_database_url_refuses_to_boot() {
    let err = Config::resolve_from(&cli(None), no_env).unwrap_err();
    assert_eq!(err, ConfigError::MissingDatabaseUrl);
    // The operator-facing message says what to fix and names the carve-out.
    let msg = err.to_string();
    assert!(msg.contains("SCARAB_DATABASE_URL"), "{msg}");
    assert!(msg.contains("--emit-openapi"), "{msg}");
}

#[test]
fn empty_database_url_also_refuses() {
    let err = Config::resolve_from(&cli(Some("")), no_env).unwrap_err();
    assert_eq!(err, ConfigError::MissingDatabaseUrl);
}

#[test]
fn dev_insecure_does_not_relax_the_database_requirement() {
    let err = Config::resolve_from(&cli(None), dev_env(&[])).unwrap_err();
    assert_eq!(err, ConfigError::MissingDatabaseUrl);
}

/// ADR-0067 part 2: the workspace role now REQUIRES Postgres (it reads and
/// writes the drain-record and write-ledger rows), while the KEK carve-out
/// survives — the role still decrypts nothing. The env here deliberately
/// does NOT set `SCARAB_DEV_INSECURE`, so a missing master key passing is
/// the carve-out itself, not the dev escape hatch.
#[test]
fn the_workspace_role_requires_postgres_but_not_a_kek() {
    let mut no_db = cli(None);
    no_db.role = Role::Workspace;
    let ws_env = |k: &str| (k == "SCARAB_WORKSPACE_TOKEN_SECRET").then(|| "ws-secret".to_string());
    assert_eq!(
        Config::resolve_from(&no_db, ws_env).unwrap_err(),
        ConfigError::MissingDatabaseUrl,
        "ADR-0067 part 2: a Depot without Postgres is misconfigured"
    );

    let mut cli = cli(Some("postgres://scarab:pw@db/scarab"));
    cli.role = Role::Workspace;
    let config =
        Config::resolve_from(&cli, ws_env).expect("the data-plane role needs Postgres but no KEK");
    assert_eq!(config.database_url, "postgres://scarab:pw@db/scarab");
    assert!(config.master_keys.is_none());
    assert_eq!(
        config.workspace.as_ref().map(|w| w.token_secret.clone()),
        Some(b"ws-secret".to_vec())
    );
    // And the report states the narrowed boundary out loud.
    assert!(config
        .startup_report()
        .iter()
        .any(|l| l.contains("never migrates")));
}

/// The Depot is asked for what it uses (git-bug 9615349): settings of the
/// server that are half set or wrong, each of which stops a server, do not
/// stop it, and none of them reaches its config. Its own are still checked.
///
/// Mutation killed: read the environment unfiltered for the workspace role.
#[test]
fn the_workspace_role_ignores_the_servers_settings() {
    const WRONG: &[(&str, &str)] = &[
        ("SCARAB_MASTER_KEY", "not base64"),
        ("SCARAB_OAUTH_CLIENT_ID", "only-the-id"),
        ("SCARAB_OAUTH_PROVIDERS", "not json"),
        ("SCARAB_CONNECTIONS_FILE", "/nonexistent/connections.yaml"),
        ("SCARAB_CLOUD_IDENTITY_ISSUER", "https://ci.example.com"),
        ("SCARAB_NODE_METADATA", "maybe"),
        ("SCARAB_RETENTION_WEBHOOK_DELIVERY_DAYS", "1"),
        ("SCARAB_STEP_UP", "sometimes"),
    ];
    let with = |bad: (&'static str, &'static str)| {
        move |k: &str| match k {
            "SCARAB_WORKSPACE_TOKEN_SECRET" => Some("ws-secret".to_string()),
            "SCARAB_S3_BUCKET" => Some("b".to_string()),
            _ if k == bad.0 => Some(bad.1.to_string()),
            _ => None,
        }
    };
    let mut depot = cli(Some("postgres://l/scarab"));
    depot.role = Role::Workspace;
    for bad in WRONG {
        assert!(
            Config::resolve_from(&depot, with(*bad)).is_ok(),
            "{} stops the Depot",
            bad.0
        );
        // `SCARAB_DEV_INSECURE` turns step-up off whatever its value; the
        // login tests show that a wrong one stops a server without it.
        if bad.0 == "SCARAB_STEP_UP" {
            continue;
        }
        // The value does stop a server, so ignoring it means something.
        let server = |k: &str| match k {
            "SCARAB_DEV_INSECURE" => Some("1".to_string()),
            _ => with(*bad)(k),
        };
        assert!(
            Config::resolve_from(&cli(Some("postgres://l/scarab")), server).is_err(),
            "{} does not stop a server",
            bad.0
        );
    }
    assert_eq!(
        Config::resolve_from(&depot, with(("SCARAB_DEPOT_BLOB_AUTHZ", "maybe"))).unwrap_err(),
        ConfigError::InvalidBlobAuthzMode("maybe".into())
    );
    let report = Config::resolve_from(&depot, with(("", "")))
        .unwrap()
        .startup_report()
        .join("\n");
    assert!(!report.contains("EPHEMERAL"), "{report}");
}

/// The Depot names, at its start, the `SCARAB_*` variables it ignores: not
/// its own, not what the image sets, and not the addresses Kubernetes adds
/// for a Service.
#[test]
fn the_depot_names_the_variables_it_ignores() {
    let set = [
        "SCARAB_S3_BUCKET",
        "SCARAB_STEP_UP",
        "SCARAB_MASTER_KEY",
        "SCARAB_UI_DIR",
        "RUST_LOG",
        "SCARAB_WORKSPACE_SERVICE_HOST",
        "SCARAB_WORKSPACE_SERVICE_PORT_HTTP",
        "SCARAB_WORKSPACE_PORT",
        "SCARAB_WORKSPACE_PORT_8080_TCP_ADDR",
        "SCARAB_WORKSPACE_URL",
    ];
    assert_eq!(
        ignored_by_the_depot(set.map(String::from)),
        [
            "SCARAB_MASTER_KEY",
            "SCARAB_STEP_UP",
            "SCARAB_WORKSPACE_URL"
        ]
    );
}

/// Every role requires Postgres — the workspace role included since
/// ADR-0067 part 2. If `Api` ever passes without one, the ADR-0048
/// "no API-only mode" rule has been quietly repealed.
#[test]
fn every_role_requires_postgres() {
    for role in [
        Role::Converged,
        Role::Api,
        Role::Scheduler,
        Role::Executor,
        Role::Webhook,
        Role::Workspace,
    ] {
        let mut cli = cli(None);
        cli.role = role;
        assert_eq!(
            Config::resolve_from(&cli, dev_env(&[])).unwrap_err(),
            ConfigError::MissingDatabaseUrl,
            "{role:?} must require Postgres"
        );
    }
}

/// A workspace service with no token secret would serve every step's inputs
/// to anyone who can reach the port. That is not a dev convenience.
#[test]
fn the_workspace_role_refuses_to_boot_without_a_token_secret() {
    let mut cli = cli(Some("postgres://l/scarab"));
    cli.role = Role::Workspace;
    assert_eq!(
        Config::resolve_from(&cli, dev_env(&[])).unwrap_err(),
        ConfigError::MissingWorkspaceTokenSecret,
    );
}

/// The workspace token secret is NOT the results-egress secret: sharing one
/// would turn a results-write credential into a content read+write
/// credential and let the workspace service forge step results.
#[test]
fn the_workspace_and_results_secrets_are_separate_knobs() {
    let config = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[("SCARAB_RESULTS_TOKEN_SECRET", "results-secret")]),
    )
    .unwrap();
    assert!(config.results_egress.is_some());
    assert!(
        config.workspace.is_none(),
        "the results secret must not enable the workspace service"
    );
}

#[test]
fn github_app_pem_env_and_file_populate_for_bootstrap_free_auth() {
    // enh 245a99c: the App PEM can be supplied at boot (inline or via a
    // mounted file), so a fresh DB / GitOps deploy needs no reseed PUT.
    let cfg = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[
            ("SCARAB_GITHUB_APP_ID", "12345"),
            (
                "SCARAB_GITHUB_APP_PEM",
                "-----BEGIN RSA PRIVATE KEY-----\nk\n-----END RSA PRIVATE KEY-----",
            ),
            ("SCARAB_GITHUB_APP_PEM_FILE", "/etc/scarab/app.pem"),
        ]),
    )
    .unwrap();
    assert_eq!(cfg.github_app_id.as_deref(), Some("12345"));
    assert!(cfg
        .github_app_pem
        .as_deref()
        .unwrap()
        .contains("BEGIN RSA PRIVATE KEY"));
    assert_eq!(
        cfg.github_app_pem_file.as_deref(),
        Some("/etc/scarab/app.pem")
    );
}

#[test]
fn github_app_pem_is_absent_by_default() {
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
    assert!(cfg.github_app_pem.is_none());
    assert!(cfg.github_app_pem_file.is_none());
}

/// The wsfetch helper resource envs are unset by default (e140121 review
/// fix on ticket 16a7768): unset, the config carries `None` and the
/// executor applies its own defaults (git-bug e8b5967: requests, a 4096Mi
/// memory limit, no CPU limit) and no derived budget env. A defaulted 512Mi
/// limit was rejected because it could OOM-loop any workspace holding one
/// file above it. The wsfetch binary's own 256 MiB transfer budget is
/// client-side and unconditional. Setting the env applies that value;
/// `0` is the same as unset; garbage refuses.
#[test]
fn wsfetch_helper_resources_are_unset_in_config_by_default() {
    let ws = |extra: &'static [(&'static str, &'static str)]| {
        let mut base = vec![("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret")];
        base.extend_from_slice(extra);
        let leaked: &'static [(&'static str, &'static str)] = Box::leak(base.into_boxed_slice());
        Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(leaked))
            .unwrap()
            .workspace
            .unwrap()
    };
    let unset = ws(&[]);
    assert_eq!(
        unset.helper_memory_mib, None,
        "unset: the executor's default memory applies"
    );
    assert_eq!(
        unset.helper_cpu_millis, None,
        "unset: the executor's default cpu request applies"
    );

    let set = ws(&[
        ("SCARAB_WSFETCH_MEMORY_MIB", "512"),
        ("SCARAB_WSFETCH_CPU_MILLIS", "0"),
    ]);
    assert_eq!(set.helper_memory_mib, Some(512), "the operator's value");
    assert_eq!(set.helper_cpu_millis, None, "0 = explicitly unset");

    let err = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[
            ("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret"),
            ("SCARAB_WSFETCH_MEMORY_MIB", "lots"),
        ]),
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("SCARAB_WSFETCH_MEMORY_MIB"),
        "{err}"
    );
}

/// The blob-authz mode (ticket 52ef3aa): unset or blank is `enforce`, a mode
/// the operator spelled is kept, and garbage refuses the boot — a typo must
/// not run a mode the operator did not name.
#[test]
fn blob_authz_defaults_to_enforce_and_garbage_refuses() {
    let ws = |extra: &'static [(&'static str, &'static str)]| {
        let mut base = vec![("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret")];
        base.extend_from_slice(extra);
        let leaked: &'static [(&'static str, &'static str)] = Box::leak(base.into_boxed_slice());
        Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(leaked))
            .unwrap()
            .workspace
            .unwrap()
    };
    assert_eq!(
        ws(&[]).blob_authz,
        BlobAuthzMode::Enforce,
        "the shipped default"
    );
    assert_eq!(
        ws(&[("SCARAB_DEPOT_BLOB_AUTHZ", " ")]).blob_authz,
        BlobAuthzMode::Enforce
    );
    assert_eq!(
        ws(&[("SCARAB_DEPOT_BLOB_AUTHZ", "log")]).blob_authz,
        BlobAuthzMode::Log
    );
    assert_eq!(
        ws(&[("SCARAB_DEPOT_BLOB_AUTHZ", "off")]).blob_authz,
        BlobAuthzMode::Off
    );
    assert_eq!(
        ws(&[("SCARAB_DEPOT_BLOB_AUTHZ", "enforce")]).blob_authz,
        BlobAuthzMode::Enforce
    );

    let err = Config::resolve_from(
        &cli(Some("postgres://l/scarab")),
        dev_env(&[
            ("SCARAB_WORKSPACE_TOKEN_SECRET", "s3cret"),
            ("SCARAB_DEPOT_BLOB_AUTHZ", "yes"),
        ]),
    )
    .unwrap_err();
    assert_eq!(err, ConfigError::InvalidBlobAuthzMode("yes".into()));
}

/// Env: dev-insecure on, plus computed (owned) master-key vars.
/// git-bug 12e2f6b: one replica (the default) or no template = no cache
/// home; a template without `{ordinal}` or a garbled count refuses the
/// boot rather than routing every Cache to one address.
#[test]
fn the_cache_home_needs_replicas_and_an_ordinal_template() {
    let t = "http://scarab-workspace-{ordinal}.ns.svc".to_string();
    let home = |pairs: Vec<(&'static str, String)>| cache_home_from_env(&key_env(pairs));
    assert_eq!(home(vec![]).unwrap(), None);
    assert_eq!(
        home(vec![("SCARAB_WORKSPACE_HOME_URL_TEMPLATE", t.clone())]).unwrap(),
        None
    );
    assert_eq!(
        home(vec![("SCARAB_WORKSPACE_REPLICAS", "3".into())]).unwrap(),
        None
    );
    let got = home(vec![
        ("SCARAB_WORKSPACE_REPLICAS", "3".into()),
        ("SCARAB_WORKSPACE_HOME_URL_TEMPLATE", t.clone()),
    ])
    .unwrap()
    .expect("three replicas and a template route caches");
    assert_eq!(got.replicas, 3);
    assert!(home(vec![
        ("SCARAB_WORKSPACE_REPLICAS", "3".into()),
        (
            "SCARAB_WORKSPACE_HOME_URL_TEMPLATE",
            "http://one.ns.svc".into()
        ),
    ])
    .is_err());
    assert!(home(vec![("SCARAB_WORKSPACE_REPLICAS", "two".into())]).is_err());
    assert!(home(vec![("SCARAB_WORKSPACE_REPLICAS", "0".into())]).is_err());
}

#[test]
fn no_authenticator_and_no_dev_flag_refuses_to_boot() {
    let k = key_b64();
    let env = move |key: &str| (key == "SCARAB_MASTER_KEY").then(|| k.clone());
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
    assert_eq!(err, ConfigError::NoAuthenticator);
}

#[test]
fn s3_bucket_with_half_a_key_pair_refuses_even_under_dev_insecure() {
    let env = dev_env(&[
        ("SCARAB_S3_BUCKET", "scarab-logs"),
        ("SCARAB_S3_ACCESS_KEY", "k"),
        ("SCARAB_S3_SECRET_KEY", ""),
    ]);
    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap_err();
    assert_eq!(err, ConfigError::PartialS3Credentials);
}

#[test]
fn s3_bucket_without_keys_uses_ambient_aws_credentials() {
    let env = dev_env(&[("SCARAB_S3_BUCKET", "scarab-logs")]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    match &cfg.store {
        StoreConfig::S3(s3) => assert_eq!(s3.static_keys, None),
        other => panic!("expected S3 store, got {other:?}"),
    }
    let report = cfg.startup_report().join("\n");
    assert!(report.contains("creds=ambient"), "{report}");
}

/// A setting of the removed per-step OIDC issuer is not read and is named
/// in a boot warning, as `SCARAB_CLONE_IMAGE` is reported. Kills: a server
/// that ignores the old settings with nothing said, so Steps lose their
/// token unnoticed.
#[test]
fn a_removed_oidc_setting_is_a_boot_warning() {
    let env = dev_env(&[
        ("SCARAB_OIDC_ISSUER", "https://scarab.example"),
        ("SCARAB_OIDC_SIGNING_KEY_FILE", "/etc/scarab/oidc.pem"),
        ("SCARAB_OIDC_AUDIENCE", " "),
    ]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(
        cfg.removed_oidc_settings,
        ["SCARAB_OIDC_ISSUER", "SCARAB_OIDC_SIGNING_KEY_FILE"]
    );
    let warnings = cfg.boot_warnings().join("\n");
    assert!(
        warnings.contains("SCARAB_OIDC_ISSUER, SCARAB_OIDC_SIGNING_KEY_FILE is set and not read"),
        "{warnings}"
    );
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
    assert!(cfg.removed_oidc_settings.is_empty());
}

/// Cloud identities take all four settings or none: three of four names
/// the missing one, and the issuer must be `https://`. Kills: a server that
/// boots with tokens but no CA (a certificate identity would fail at
/// launch, not at boot).
#[test]
fn cloud_identities_take_all_four_settings_or_none() {
    const ALL: &[(&str, &str)] = &[
        ("SCARAB_CLOUD_IDENTITY_ISSUER", "https://scarab.example"),
        (
            "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE",
            "/keys/token-key.pem",
        ),
        ("SCARAB_CLOUD_IDENTITY_CA_FILE", "/keys/ca.pem"),
        ("SCARAB_CLOUD_IDENTITY_CA_KEY_FILE", "/keys/ca-key.pem"),
    ];
    const HTTP: &[(&str, &str)] = &[
        ("SCARAB_CLOUD_IDENTITY_ISSUER", "http://scarab.example"),
        (
            "SCARAB_CLOUD_IDENTITY_TOKEN_KEY_FILE",
            "/keys/token-key.pem",
        ),
        ("SCARAB_CLOUD_IDENTITY_CA_FILE", "/keys/ca.pem"),
        ("SCARAB_CLOUD_IDENTITY_CA_KEY_FILE", "/keys/ca-key.pem"),
    ];
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(ALL)).unwrap();
    let ci = cfg.cloud_identity.expect("on");
    assert_eq!(ci.issuer, "https://scarab.example");
    assert_eq!(ci.ca_key_file, "/keys/ca-key.pem");

    let err =
        Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&ALL[..3])).unwrap_err();
    assert_eq!(
        err,
        ConfigError::PartialCloudIdentity("SCARAB_CLOUD_IDENTITY_CA_KEY_FILE".into())
    );

    let err = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(HTTP)).unwrap_err();
    assert!(matches!(err, ConfigError::InvalidCloudIdentityIssuer(_)));

    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), dev_env(&[])).unwrap();
    assert!(cfg.cloud_identity.is_none());
}

#[test]
fn an_explicit_object_dir_resolves_to_a_local_store_and_no_optional_features() {
    // `cli()` passes --object-dir explicitly; that is the ONLY way a
    // LocalDir store exists since ADR-0067 part 1.
    let cfg =
        Config::resolve_from(&cli(Some("postgres://u:pw@localhost/scarab")), dev_env(&[])).unwrap();
    assert!(matches!(cfg.store, StoreConfig::LocalDir(ref d) if d == "./.scarab/objects"));
    assert!(cfg.results_egress.is_none());
    assert!(cfg.github_webhook_secret.is_none());
    assert!(cfg.gate_token_secret.is_none());
}

/// A set-but-empty HMAC secret (`SCARAB_FORGEJO_WEBHOOK_SECRET=` in an env
/// file) is unset, not a zero-length key anyone can sign with (review RT-L3).
#[test]
fn an_empty_webhook_or_gate_secret_is_unset() {
    let env = dev_env(&[
        ("SCARAB_GITHUB_WEBHOOK_SECRET", ""),
        ("SCARAB_FORGEJO_WEBHOOK_SECRET", ""),
        ("SCARAB_GATE_TOKEN_SECRET", ""),
    ]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert!(cfg.github_webhook_secret.is_none());
    assert!(cfg.forgejo_webhook_secret.is_none());
    assert!(cfg.gate_token_secret.is_none());

    let env = dev_env(&[("SCARAB_FORGEJO_WEBHOOK_SECRET", "s3cret")]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    assert_eq!(cfg.forgejo_webhook_secret.as_deref(), Some(&b"s3cret"[..]));
}

/// ADR-0067 part 1: the object store is a hard requirement. No bucket and
/// no explicit local dir is a refusal at the gate — never a silent
/// `./.scarab/objects` that nobody chose.
#[test]
fn no_bucket_and_no_object_dir_refuses_the_boot() {
    let mut c = cli(Some("postgres://u:pw@localhost/scarab"));
    c.object_dir = None;
    let err = Config::resolve_from(&c, dev_env(&[])).unwrap_err();
    assert_eq!(err, ConfigError::MissingObjectStore);

    // An empty value is "unset", matching how the chart renders absent
    // keys — not a LocalDir("") that fails at first use.
    c.object_dir = Some(String::new());
    let err = Config::resolve_from(&c, dev_env(&[])).unwrap_err();
    assert_eq!(err, ConfigError::MissingObjectStore);
}

/// `SCARAB_CAS_CONCURRENCY` (ADR-0061 s2) is a real knob, not an ambient env
/// read in the adapter: it defaults, it is reported, and — the part that was
/// wrong — a junk value FAILS THE BOOT instead of silently substituting 32.
/// An operator who typos this knob is asking for a specific throughput; the
/// old fallback answered "sure" and served a different one.
#[test]
fn cas_concurrency_defaults_is_reported_and_refuses_junk() {
    let base = cli(Some("postgres://l/scarab"));

    let cfg = Config::resolve_from(&base, dev_env(&[])).unwrap();
    assert_eq!(
        cfg.cas_concurrency,
        scarab_storage_s3::DEFAULT_CAS_CONCURRENCY
    );
    // Reported, so the live value is answerable from the boot log alone.
    let report = cfg.startup_report().join("\n");
    assert!(
        report.contains("cas leg concurrency: 32 in-flight round-trips (default)"),
        "the default must be in the startup report: {report}"
    );

    let cfg = Config::resolve_from(&base, dev_env(&[("SCARAB_CAS_CONCURRENCY", " 96 ")]))
        .expect("a padded integer is still an integer");
    assert_eq!(cfg.cas_concurrency, 96);
    assert!(cfg
        .startup_report()
        .join("\n")
        .contains("cas leg concurrency: 96 in-flight round-trips (SCARAB_CAS_CONCURRENCY)"));

    // Empty is "unset" (a Helm `casConcurrency: ""` renders no key, but an
    // explicit empty env var must not be a boot failure either).
    assert_eq!(
        Config::resolve_from(&base, dev_env(&[("SCARAB_CAS_CONCURRENCY", "")]))
            .unwrap()
            .cas_concurrency,
        scarab_storage_s3::DEFAULT_CAS_CONCURRENCY
    );

    // Junk and zero both refuse. Zero especially: `with_concurrency` clamps
    // it to 1, i.e. the serial behaviour ADR-0061 s2 exists to remove — a
    // 30× slowdown is not a reasonable reading of a typo.
    for vars in [
        &[("SCARAB_CAS_CONCURRENCY", "nonsense")] as &'static [(&str, &str)],
        &[("SCARAB_CAS_CONCURRENCY", "0")],
        &[("SCARAB_CAS_CONCURRENCY", "-4")],
        &[("SCARAB_CAS_CONCURRENCY", "32.5")],
    ] {
        let bad = vars[0].1;
        let err = Config::resolve_from(&base, dev_env(vars))
            .expect_err("junk CAS concurrency must refuse the boot");
        assert!(
            matches!(err, ConfigError::InvalidCasConcurrency),
            "{bad:?} gave {err:?}"
        );
    }
}

#[test]
fn s3_bucket_selects_s3_store() {
    let env = dev_env(&[
        ("SCARAB_S3_BUCKET", "scarab-logs"),
        ("SCARAB_S3_ENDPOINT", "http://127.0.0.1:9000"),
        ("SCARAB_S3_ACCESS_KEY", "k"),
        ("SCARAB_S3_SECRET_KEY", "s"),
    ]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    match cfg.store {
        StoreConfig::S3(s3) => {
            assert_eq!(s3.bucket, "scarab-logs");
            assert_eq!(s3.endpoint, "http://127.0.0.1:9000");
            assert_eq!(s3.region, "us-east-1"); // default
            assert_eq!(s3.static_keys, Some(("k".into(), "s".into())));
        }
        other => panic!("expected S3 store, got {other:?}"),
    }
}

#[test]
fn results_egress_needs_only_the_token_secret() {
    let env = dev_env(&[("SCARAB_RESULTS_TOKEN_SECRET", "hmac")]);
    let cfg = Config::resolve_from(&cli(Some("postgres://l/scarab")), env).unwrap();
    let egress = cfg.results_egress.expect("egress enabled");
    assert_eq!(egress.token_secret, b"hmac");
    assert_eq!(egress.api_url, "http://scarab-server"); // default
}

#[test]
fn startup_report_redacts_the_database_password() {
    let cfg = Config::resolve_from(
        &cli(Some("postgres://scarab:hunter2@db:5432/scarab")),
        dev_env(&[]),
    )
    .unwrap();
    let report = cfg.startup_report().join("\n");
    assert!(!report.contains("hunter2"), "{report}");
    assert!(
        report.contains("postgres://scarab:***@db:5432/scarab"),
        "{report}"
    );
    // The insecure posture is visible in the report, not hidden.
    assert!(report.contains("auth: DISABLED"), "{report}");
    assert!(report.contains("KEK EPHEMERAL"), "{report}");
}

/// ADR-0073 §10: the break-glass is a server-binary subcommand that
/// needs only the database URL — given before or after the subcommand.
#[test]
fn the_break_glass_parses_with_only_a_database_url() {
    let cli = Cli::try_parse_from([
        "scarab-server",
        "admin",
        "reset-passkeys",
        "--principal",
        "github:42",
        "--reason",
        "lost laptop",
        "--database-url",
        "postgres://db/scarab",
    ])
    .unwrap();
    assert_eq!(
        cli.command,
        Some(ServerCommand::Admin {
            command: AdminCommand::ResetPasskeys {
                principal: "github:42".into(),
                reason: Some("lost laptop".into()),
            }
        })
    );
    assert_eq!(cli.database_url.as_deref(), Some("postgres://db/scarab"));
    // A principal is mandatory.
    assert!(Cli::try_parse_from(["scarab-server", "admin", "reset-passkeys"]).is_err());
    // No subcommand: serve, as before.
    assert_eq!(
        Cli::try_parse_from(["scarab-server"]).unwrap().command,
        None
    );
}

/// `scarab-server admin end-access` takes a reason, and changes something
/// unless told not to.
#[test]
fn end_access_parses_with_a_reason() {
    let parse = |more: &[&str]| {
        let args = ["scarab-server", "admin", "end-access"];
        Cli::try_parse_from(args.iter().chain(more)).map(|cli| cli.command)
    };
    for (args, dry_run) in [
        (vec!["--reason", "r"], false),
        (vec!["--reason", "r", "--dry-run"], true),
    ] {
        let command = AdminCommand::EndAccess {
            reason: "r".into(),
            dry_run,
        };
        assert_eq!(
            parse(&args).unwrap(),
            Some(ServerCommand::Admin { command })
        );
    }
    assert!(parse(&["--dry-run"]).is_err());
}

/// `scarab-server admin grant`: org, subject and role are mandatory.
#[test]
fn the_operator_grant_parses() {
    let cli = Cli::try_parse_from([
        "scarab-server",
        "admin",
        "grant",
        "--org",
        "acme",
        "--subject",
        "github:alice",
        "--role",
        "member",
        "--reason",
        "staging seed",
    ])
    .unwrap();
    assert_eq!(
        cli.command,
        Some(ServerCommand::Admin {
            command: AdminCommand::Grant {
                org: "acme".into(),
                subject: "github:alice".into(),
                role: "member".into(),
                if_absent: false,
                reason: Some("staging seed".into()),
            }
        })
    );
    let seeded = Cli::try_parse_from([
        "scarab-server",
        "admin",
        "grant",
        "--org",
        "acme",
        "--subject",
        "github:alice",
        "--role",
        "member",
        "--if-absent",
    ])
    .unwrap();
    assert!(matches!(
        seeded.command,
        Some(ServerCommand::Admin {
            command: AdminCommand::Grant {
                if_absent: true,
                ..
            }
        })
    ));
    for missing in [
        ["--org", "acme", "--subject", "github:alice"],
        ["--org", "acme", "--role", "member"],
        ["--subject", "github:alice", "--role", "member"],
    ] {
        let mut argv = vec!["scarab-server", "admin", "grant"];
        argv.extend(missing);
        assert!(Cli::try_parse_from(argv).is_err(), "{missing:?}");
    }
}
