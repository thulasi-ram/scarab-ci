//! The boot steps the server binary runs once its configuration is
//! resolved: the org settings the Helm chart owns, the background loops it starts, the CredentialBroker's own
//! listener, the sign-in wiring of the [`AppState`], and the shutdown
//! signal every listener drains on.

use std::sync::Arc;
use std::time::Duration;

use scarab_db_postgres::{ChartApplied, ChartApply, ChartApplyError, PostgresDb};
use scarab_engine::{Clock, Db};
use scarab_executor_k8s::K8sExecutor;
use scarab_org_settings::{Comparison, OrgSettings};
use scarab_storage::ObjectStore;

use crate::api::org_environments::new_environment_id;
use crate::config::{Config, ExecutorKind, RunExpiry, SignInReads, StepUpMode};
use crate::depot_expiry::RetentionRegistry;
use crate::forge::router::RegistryForge;
use crate::serve::relay::EventRelay;
use crate::AppState;

/// The loop that sends events to the operator's webhook, on a replica that
/// drives Runs, until `stop`. `None` without an address, and then nothing of
/// it runs: no task, no query and no lease.
pub fn spawn_event_relay(
    config: &Config,
    pg: &Arc<PostgresDb>,
    clock: &Arc<dyn Clock>,
    replica_id: &str,
    stop: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<Option<tokio::task::JoinHandle<()>>, String> {
    let Some(webhook) = config
        .event_webhook
        .clone()
        .filter(|_| config.role.runs_driver())
    else {
        return Ok(None);
    };
    let relay = EventRelay::new(
        pg.clone(),
        clock.clone(),
        replica_id.to_string(),
        webhook,
        &config.public_url,
    )?;
    Ok(Some(relay.spawn_until(stop)))
}

/// How long the retention sweeper keeps each kind of file: `profiles` over the days
/// of `config`.
pub(crate) fn retention_config(
    config: &Config,
    profiles: &RetentionRegistry,
) -> crate::retention::RetentionConfig {
    crate::retention::RetentionConfig {
        logs: profiles.log_periods(config.retention_log_days),
        artifacts: profiles.artifact_periods(config.retention_artifact_days),
        secret_inputs: profiles.pack_periods(),
        webhook_delivery_ttl_ms: i64::from(config.retention_webhook_delivery_days)
            * 24
            * 60
            * 60
            * 1000,
    }
}

/// The retention sweeper (ADR-0050), the Depot's committed-fence expiry and the
/// daily report on old Runs, on a replica that drives Runs. An error when the file
/// with the retention profiles cannot be used. `depot_index` is the
/// sweeper's Depot durable-index probe; `None` without a Depot.
#[allow(clippy::too_many_arguments)]
pub async fn spawn_retention(
    config: &Config,
    database_url: &str,
    db: &Arc<dyn Db>,
    pg: &Arc<PostgresDb>,
    store: &Arc<dyn ObjectStore>,
    workspace_cas: &Arc<dyn scarab_storage::Cas>,
    widening_cas: &Option<Arc<dyn scarab_storage::Cas>>,
    clock: &Arc<dyn Clock>,
    replica_id: &str,
    secrets: &Arc<dyn scarab_secrets::SecretProvider>,
    depot_index: Option<Arc<dyn crate::retention::DepotDurableIndex>>,
) -> Result<(), Box<dyn std::error::Error>> {
    // Read before anything starts: a file that is wrong deletes nothing.
    let profiles = RetentionRegistry::from_config(config)?;
    let (log_days, artifact_days) = (config.retention_log_days, config.retention_artifact_days);
    for line in profiles.sooner_than_the_server(log_days, artifact_days) {
        tracing::warn!("{line}");
    }
    // The step Pod sweep (git-bug 986542a) needs the step namespace: a
    // kube client of its own, like the debug shell's below. Any other
    // executor leaves no Pods, so the sweep does not run; no reachable
    // cluster means the driver is off too (reported there).
    let step_pods = match config.executor {
        ExecutorKind::K8s => match K8sExecutor::connect(config.namespace.clone()).await {
            Ok(exec) => Some(crate::step_pods::StepPodSweep {
                cluster: Arc::new(
                    exec.with_buildkit_process_sandbox(config.buildkit_process_sandbox),
                ),
                grace_ms: i64::from(config.retention_step_pod_minutes) * 60 * 1000,
            }),
            Err(e) => {
                tracing::warn!(error = %e, "step pod sweep off: no kubernetes cluster reachable");
                None
            }
        },
        ExecutorKind::Local => None,
    };
    let step_pod_sweep_on = step_pods.is_some();
    crate::retention::Sweeper {
        db: db.clone(),
        // The strict handle: a Depot outage aborts a GC pass rather than
        // reading as "every root is missing".
        cas: widening_cas
            .clone()
            .unwrap_or_else(|| workspace_cas.clone()),
        store: Arc::clone(store),
        clock: clock.clone(),
        owner: replica_id.to_string(),
        cfg: retention_config(config, &profiles),
        gc: crate::retention::GcConfig {
            workspace_ttl_ms: (config.retention_workspace_days as i64) * 24 * 60 * 60 * 1000,
            // Never sweep objects younger than a day: protects an
            // in-flight ingest whose root is not yet recorded.
            grace_ms: 24 * 60 * 60 * 1000,
            // As long as the pause between two passes: an upgrade restarts
            // the Depot together with this server, and a walk of hours should
            // outlast a Depot restart.
            depot_wait_ms: 5 * 60 * 1000,
        },
        // The Depot durable-index probe; main.rs says why it is there.
        depot: depot_index,
        // The CredentialBroker journal (ADR-0072 §5): its retention window.
        plugins: pg.clone(),
        // PluginApi's expired handles and its journal (ADR-0086 §4).
        delegated_calls: pg.clone(),
        // Plugin frame sessions no longer live.
        frame_sessions: pg.clone(),
        // Orphaned PluginConnection credentials (git-bug 4711823).
        connection_secrets: secrets.clone(),
        // Step-up rows (ADR-0073): expired challenges and confirmations,
        // settled requests after 30 days. Nothing is deleted from the
        // security event log; the sweep appends `request.failed` to it
        // for a request left executing.
        step_up: crate::retention::StepUpStores {
            challenges: pg.clone(),
            confirmations: pg.clone(),
            events: pg.clone(),
        },
        step_pods,
        // Expired OAuth authorization codes (ADR-0086 §7), when the
        // authorization server is on.
        oauth: config
            .oauth_server
            .is_some()
            .then(|| pg.clone() as Arc<dyn scarab_identity::OAuthStore>),
        github_apps: pg.clone(),
        sign_ins: crate::retention::SignInRetention {
            log: pg.clone(),
            ttl_ms: i64::from(config.retention_sign_in_days) * 24 * 60 * 60 * 1000,
        },
        sessions: pg.clone(),
        api_tokens: pg.clone(),
    }
    .spawn(Duration::from_secs(300));
    if step_pod_sweep_on {
        tracing::info!(
            namespace = %config.namespace,
            grace_minutes = config.retention_step_pod_minutes,
            "step pod sweep on (deletes a finished Run's Pods after the grace; \
             Pods of Runs this database does not know are left alone)"
        );
    }
    tracing::info!(
        "retention sweeper on (logs {log_days}d and artifacts {artifact_days}d unless the Run's \
         retention profile says otherwise, workspace CAS {}d mark-sweep; metadata retained, \
         ADR-0050)",
        config.retention_workspace_days,
    );

    spawn_depot_expiry(config, profiles, database_url)?;
    crate::retention::spawn_run_expiry(
        pg.clone(),
        clock.clone(),
        config.run_expiry,
        config.retention_run_days,
    );
    match config.run_expiry {
        RunExpiry::Report => tracing::info!(
            "run expiry: report (once a day the Runs that ended more than {}d ago are counted; none \
             is deleted; SCARAB_RUN_EXPIRY)",
            config.retention_run_days,
        ),
        RunExpiry::Off => tracing::info!(
            "run expiry: off (old Runs are not counted, and none is deleted; SCARAB_RUN_EXPIRY)"
        ),
    }
    Ok(())
}

/// Committed-fence expiry (git-bug 6499fb1, ADR-0065/0067) in the mode of
/// `config`; `None` when that starts nothing. The control plane selects AND
/// executes — pointers only; the Depot's rowless reclaimer collects the bytes a
/// cadence later. On its own small pool (a composition-root concern: `PgDb`'s
/// pool stays private, and the pass holds one connection for the reclaimer's
/// advisory lock plus one per victim transaction), on the sweeper's cadence;
/// cross-replica and cross-pass serialization is the advisory lock itself, so
/// no lease is needed.
pub fn spawn_depot_expiry(
    config: &Config,
    profiles: RetentionRegistry,
    database_url: &str,
) -> Result<Option<tokio::task::JoinHandle<()>>, Box<dyn std::error::Error>> {
    let expiry_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect_lazy(database_url)
        .map_err(|e| format!("depot expiry pool: {e}"))?;
    let task = crate::depot_expiry::spawn_expiry(
        expiry_pool,
        profiles,
        config.depot_expiry,
        config.depot_expiry_batch,
        Duration::from_secs(300),
    );
    tracing::info!(
        "depot expiry: {} (packs are kept {}d unless the Run's retention profile says \
         otherwise; SCARAB_DEPOT_EXPIRY)",
        config.depot_expiry.as_str(),
        config.retention_pack_days,
    );
    Ok(task)
}

/// What signing in gives a person who holds no role (ADR-0111 §1): what the
/// operator set (`scarab.oauth.signInReads`), else what the database says. An
/// operator's `roles` is stored, with an event, so that it stays when the line
/// is lost. A database that does not answer fails the start: one replica that
/// guessed would refuse readers the others let in.
async fn sign_in_reads(
    set: Option<SignInReads>,
    pg: &PostgresDb,
) -> Result<SignInReads, scarab_identity::IdentityError> {
    let stored = pg.sign_in_reads().await?;
    if stored.as_deref().and_then(SignInReads::parse).is_none() {
        tracing::error!(
            ?stored,
            "login: the database does not say what signing in lets a person read; without \
             scarab.oauth.signInReads, reading needs a role"
        );
    }
    let choice = SignInReads::choose(set, stored.as_deref());
    if choice.store_roles {
        let mut event = crate::step_up::event(
            scarab_identity::security_event_kind::SIGN_IN_READS_ROLES,
            "server:config",
            "server:config".to_string(),
            None,
            crate::base::oauth::now_ms(),
        );
        event.target = Some("scarab.oauth.signInReads".into());
        event.detail = serde_json::json!({ "old": stored, "new": "roles" });
        pg.require_a_role_to_read(&event).await?;
    }
    tracing::info!(
        value = choice.in_use.as_str(),
        from = if set.is_some() {
            "scarab.oauth.signInReads"
        } else {
            "the database"
        },
        "login: what a person who signs in can read without a role (everyone: every org; \
         roles: nothing)"
    );
    Ok(choice.in_use)
}

/// Real authn (ADR-0049) wired into `state`: OAuth/OIDC login, PG-backed
/// sessions, scoped RBAC, issued API tokens and, under
/// `SCARAB_STEP_UP=enforce`, step-up. Called only when a login provider is
/// configured.
pub async fn wire_login(
    mut state: AppState,
    config: &Config,
    pg: &Arc<PostgresDb>,
    pg_secrets: &Arc<scarab_secrets_postgres::PostgresSecrets>,
    registry_forge: &Arc<RegistryForge>,
    replica_id: &str,
) -> Result<AppState, Box<dyn std::error::Error>> {
    // Someone the forge says left an org loses the roles a forge import
    // seeded there, their place on its Environments' approver lists and
    // their API tokens scoped to it (flow audit 0.14.0 M9).
    let left_org = Arc::new(crate::oauth::LeftOrg::new(pg.clone()));
    // Every sign-in is pinned to a Principal by the provider's immutable id
    // (ADR-0069), so a recycled login can never inherit someone's grants.
    let providers: Vec<_> = config
        .oauth
        .iter()
        .cloned()
        .map(|cfg| {
            Arc::new(
                crate::oauth::OAuthAuthenticator::new(cfg)
                    .with_identities(pg.clone())
                    // A forge's sign-in records the orgs the person
                    // belongs to there (git-bug 205c39b).
                    .with_forge_org_memberships(pg.clone(), registry_forge.clone())
                    .with_left_org(left_org.clone()),
            )
        })
        .collect();
    // A forge host with more than 5 GitHub org connections has its orgs'
    // members listed in the background instead of asked at each sign-in
    // (git-bug 14e1dd0): one replica, under its own lease.
    if config.role.runs_driver() {
        crate::oauth::OrgMemberListing::new(
            pg.clone(),
            registry_forge.clone(),
            pg.clone(),
            pg.clone(),
            providers
                .iter()
                .filter_map(|p| Some((p.provider_id().to_string(), p.forge_url()?.to_string())))
                .collect(),
            replica_id.to_string(),
        )
        .with_left_org(left_org)
        .spawn();
        tracing::info!(
            "org listing: loop started (lease {})",
            crate::oauth::ORG_LISTING_LEASE
        );
    }
    // The port-level authenticator is the DEFAULT sign-in provider (the
    // unqualified one if people sign in with it, else the first that
    // does; config refuses a set with none); every login path that names
    // its provider routes by id instead, and an unnamed login with
    // several providers and no default is refused by `sign_in_provider`.
    let default = providers
        .iter()
        .find(|p| p.unqualified_ids() && p.login())
        .or_else(|| providers.iter().find(|p| p.login()))
        .unwrap_or(&providers[0])
        .clone();
    // Who signed in through a provider that is link-only now: they
    // cannot sign in again until they sign in another way and link it,
    // and what they were issued before still works.
    let link_only: Vec<&str> = providers
        .iter()
        .filter(|p| !p.login())
        .map(|p| p.provider_id())
        .collect();
    if !link_only.is_empty() {
        match pg.principals_holding_only(&link_only).await {
            Ok(n) => tracing::info!(
                providers = %link_only.join(","),
                people = n,
                "login: link-only providers configured; {n} people hold only accounts on \
                 them and cannot sign in until they sign in another way and link them \
                 (their sessions and API tokens are not revoked)"
            ),
            Err(e) => {
                tracing::warn!(error = %e, "login: could not count people holding only link-only accounts")
            }
        }
    }
    state = state
        .with_auth(default, pg.clone())
        .with_sign_ins(pg.clone())
        // Admin-typed subjects must name a Principal (ADR-0069 §3).
        .with_identities(pg.clone());
    let owner_entries: Vec<String> = config
        .oauth
        .iter()
        .flat_map(|p| p.owners.iter().cloned())
        .collect();
    match crate::oauth::owners_nobody_signed_in_as(pg.as_ref(), &owner_entries).await {
        Ok(entries) => {
            for entry in entries {
                tracing::warn!(
                    %entry,
                    "login: nobody has signed in as this scarab.oauth.owners entry yet; whoever \
                     first signs in with that login becomes an owner of every org, so check its \
                     spelling"
                );
            }
        }
        Err(e) => {
            tracing::warn!(error = %e, "login: could not check whether the owners entries have signed in")
        }
    }
    for login in providers {
        state = state.with_oauth_login(login);
    }
    state = state.with_sign_in_reads(sign_in_reads(config.sign_in_reads, pg).await?);
    state = state
        // Scoped RBAC (ADR-0049 C2): per-request role-in-Org/Project from
        // the native bindings in Postgres.
        .with_rbac(pg.clone())
        // Issued API tokens (ADR-0049 amendment): the credential a machine
        // can hold. Gated on the SAME OAuth config as sessions, because a
        // token is a narrowing of a human's authority — with no login there
        // is no minter for it to be bounded by.
        .with_api_tokens(pg.clone())
        // Service accounts (ADR-0110), which only a signed-in admin creates.
        .with_service_accounts(pg.clone())
        // Operations record to the security event log even when
        // step-up is not enforced (the leaked-value check's record and
        // its hourly and daily limits).
        .with_security_events(pg.clone());
    tracing::info!(
        "authn: OAuth/OIDC login + PG sessions + scoped RBAC + issued API tokens wired (ADR-0049)"
    );
    // Step-up confirmation (ADR-0073): with a human to confirm (login
    // wired) and the mode enforce, every crown jewel needs a passkey.
    if config.step_up == StepUpMode::Enforce {
        // Passkeys bind to the origin people open the UI at.
        let rp = scarab_webauthn::RelyingParty::from_public_url(&config.ui_url, "Scarab")
            .map_err(|e| format!("SCARAB_UI_URL: {e}"))?;
        state = state.with_step_up(crate::step_up::StepUpService::new(
            pg.clone(),
            pg.clone(),
            pg.clone(),
            pg.clone(),
            pg_secrets.clone(),
            rp,
        ));
        // "step-up enforced; N admins have no passkey" (ADR-0073 §8):
        // every Admin/Owner binding holder plus the Principals the
        // bootstrap owners entries name, minus those holding a usable
        // passkey. An entry that only matches a verified email is
        // reported on its own line, never counted (git-bug 08d676d).
        let mut admins = pg.admin_subjects().await.unwrap_or_else(|e| {
            tracing::warn!(error = %e, "step-up: could not list admins for the boot count");
            Default::default()
        });
        let owners = crate::step_up::resolve_owner_entries(
            Some(pg.as_ref() as &dyn scarab_identity::IdentityStore),
            &owner_entries,
        )
        .await;
        admins.extend(owners.principals);
        let admins: Vec<String> = admins.into_iter().collect();
        let without = crate::step_up::admins_without_passkey(pg.as_ref(), &admins)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!(error = %e, "step-up: could not read passkeys for the boot count");
                admins.clone()
            })
            .len();
        let line = crate::step_up::step_up_boot_line(without);
        tracing::info!("startup: {line}");
        println!("startup: {line}");
        if let Some(line) = crate::step_up::step_up_owner_matchers_line(owners.email_matchers.len())
        {
            tracing::info!("startup: {line}");
            println!("startup: {line}");
        }
    }
    Ok(state)
}

/// Write the Environments and Policies the Helm chart owns (ADR-0101), all or
/// none, before the server serves anything, and log what an operator has to
/// know. With no settings at all nothing is written, and what the chart owns
/// stays its own. An error is why the server does not start.
pub async fn apply_org_settings(
    pg: &PostgresDb,
    settings: Option<&OrgSettings>,
    chart_version: &str,
    pod: Option<&str>,
    now_ms: i64,
) -> Result<(), String> {
    let Some(settings) = settings else {
        // What an empty list would release is what the chart owns.
        let plan = pg
            .plan_chart_items(&OrgSettings::default(), &[], now_ms)
            .await
            .map_err(|e| e.to_string())?;
        if let Some(line) = plan.as_ref().and_then(without_settings) {
            tracing::warn!("startup: {line}");
        }
        return Ok(());
    };
    let apply = ChartApply {
        now_ms,
        chart_version,
        pod,
        new_environment_id: &new_environment_id,
    };
    match pg.apply_chart_items(settings, &apply).await {
        Ok(ChartApplied::Written(did)) => {
            log_applied(&did);
            Ok(())
        }
        Ok(ChartApplied::AnotherPodIsLater) => {
            tracing::warn!(
                "startup: this Pod applied its org settings before, and another Pod has applied \
                 its own since; the settings of the other Pod stay"
            );
            Ok(())
        }
        Err(ChartApplyError::Refused(did)) => {
            let refused: Vec<String> = did.refused.iter().map(|r| format!("- {r}")).collect();
            Err(format!(
                "the Helm chart's org settings were not applied, none of them:\n{}",
                refused.join("\n")
            ))
        }
        Err(e @ ChartApplyError::Store(_)) => Err(e.to_string()),
    }
}

/// What a start without org settings leaves as it is: `released` is what an
/// empty list would release. `None` when the chart owns nothing.
pub(crate) fn without_settings(released: &Comparison) -> Option<String> {
    let owned: Vec<String> = released
        .released
        .iter()
        .map(|(key, _)| key.to_string())
        .collect();
    (!owned.is_empty()).then(|| {
        format!(
            "neither SCARAB_ORG_SETTINGS nor SCARAB_ORG_SETTINGS_FILE is set, and the \
             configuration owns items from before. They keep their settings and stay read-only. \
             If the values lost `scarab.orgSettings`, put it back. To hand the items back to the \
             UI, set `scarab.orgSettings: []` in the Helm values, or `org_settings: []` without \
             the chart. They are: {}",
            owned.join("; ")
        )
    })
}

/// What an apply did, and what an operator has to do after it.
fn log_applied(did: &Comparison) {
    for (what, changes) in [
        ("created", &did.created),
        ("taken over from the UI", &did.taken_over),
        ("changed", &did.changed),
    ] {
        for c in changes {
            tracing::info!(item = %c.key, "startup: org settings from the Helm chart: {what}");
        }
    }
    for edit in &did.edited_outside {
        tracing::warn!("startup: {edit}");
    }
    for (key, _) in &did.released {
        tracing::warn!(
            item = %key,
            "startup: the Helm chart no longer has this item. It keeps its settings and can be \
             edited in the UI"
        );
    }
    for line in did.left_waiting() {
        tracing::warn!("startup: {line}");
    }
    for w in &did.waiting {
        tracing::warn!(
            org = %w.org,
            environment = %w.environment,
            approver = %w.approver.name,
            kind = w.approver.kind.as_str(),
            "startup: nobody can approve through this approver yet. A group is found when an \
             admin creates it. A person who was not a member of the org is confirmed on the \
             Environment's page after they sign in"
        );
    }
    for line in &did.missing {
        tracing::warn!("startup: {line}");
    }
}

/// The CredentialBroker's own listener (ADR-0072 §11), bound to
/// `SCARAB_BROKER_ADDR` and served until the shutdown signal, its journal
/// written after a bounded drain.
pub async fn serve_broker(
    state: &AppState,
    config: &Config,
    database_url: &str,
) -> Result<tokio::task::JoinHandle<()>, Box<dyn std::error::Error>> {
    // Its own small pool (red-team F-1): a plugin flood exhausts THIS
    // one — answered 503 — never the pool the API, the engine and an
    // admin's kill switch use.
    let broker_pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(crate::broker::BROKER_POOL_MAX_CONNECTIONS)
        .acquire_timeout(crate::broker::BROKER_POOL_ACQUIRE_TIMEOUT)
        .connect_lazy(database_url)
        .map_err(|e| format!("broker pool: {e}"))?;
    // PluginApi (ADR-0086 §4) keeps its handles and journal on the same
    // small pool: a plugin's delegated calls exhaust only it.
    let broker_db = Arc::new(PostgresDb::with_pool(broker_pool));
    let (broker, broker_journal) = crate::broker::router_with_journal(
        state
            .clone()
            .with_broker_plugin_store(broker_db.clone())
            .with_step_credential_exchanges(broker_db.clone())
            .with_delegated_calls(broker_db),
    );
    let listener = tokio::net::TcpListener::bind(&config.plugins.broker_addr).await?;
    println!("broker listening on {}", config.plugins.broker_addr);
    Ok(tokio::spawn(async move {
        // Its own drain, bounded: 10s after the signal the broker
        // journal is written (git-bug 4711823) whether or not every
        // connection has closed, and whatever the public API's drain is
        // doing. A watch stream still open then loses only its end row.
        let served = axum::serve(listener, broker).with_graceful_shutdown(shutdown_signal());
        let drain_window = async {
            shutdown_signal().await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        };
        tokio::select! {
            served = served => {
                if let Err(e) = served {
                    tracing::error!(error = %e, "broker listener failed");
                }
            }
            _ = drain_window => {}
        }
        if let Some(journal) = broker_journal {
            // Long enough for a read still waiting on its upstream's
            // response head to send its row.
            if !journal.finish(Duration::from_secs(15)).await {
                tracing::warn!("shutdown: the broker journal was not written within 15s");
            }
        }
    }))
}

/// The flusher of what this process counts in memory, the API token calls
/// (git-bug a4cb94f) and the refused sign-ins, when login is wired: the sender
/// that stops it, and its task.
pub fn spawn_counts_flusher(
    state: &AppState,
) -> (
    tokio::sync::oneshot::Sender<()>,
    Option<tokio::task::JoinHandle<()>>,
) {
    let (counts_stop, mut counts_stopped) = tokio::sync::oneshot::channel::<()>();
    let counts_flusher = state.api_tokens.is_some().then(|| {
        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            let signal = shutdown_signal();
            tokio::pin!(signal);
            let mut signalled = false;
            loop {
                tokio::select! {
                    _ = tick.tick() => {}
                    _ = &mut signal, if !signalled => signalled = true,
                    _ = &mut counts_stopped => break,
                }
                // Each flush runs to the end: the stop is only seen between
                // flushes.
                crate::flush_api_token_uses(&st).await;
                // Only the hours that are over, also after the signal: to close
                // an hour early opens a new one, with ten more rows.
                crate::flush_sign_ins(&st, false).await;
            }
        })
    });
    (counts_stop, counts_flusher)
}

/// Resolves on SIGTERM (k8s rollout), ctrl-c (dev), or the converged
/// driver stopping (git-bug afa9f07).
pub async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        sig.recv().await;
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
        _ = super::converged::driver_stopped() => {},
    }
    tracing::info!("shutdown signal received — draining");
}
