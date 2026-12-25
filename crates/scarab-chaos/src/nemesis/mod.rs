//! The nemesis (ADR-0077 §3): submit the workload, wait for the trigger on
//! the planned run's Pod, wait the planned delay, fire the fault, then wait
//! for every Run to end or the quiesce bound to run out. Everything it did
//! goes into the scenario file. The faults: rank 1 deletes the planned Depot
//! replica with grace 0; ranks 2 and 4 signal a server replica from the
//! kind node (`crate::servers`); `pause-node` pauses the whole kind node
//! container past the lease TTL and short of the Pod's grace period; rank 3
//! cuts Postgres off through toxiproxy (`crate::partition`);
//! `depot-down` scales the workspace StatefulSet to zero while a consumer
//! fetches and back after `scenario::DEPOT_DOWN_SECS`; `two-replicas` fires
//! nothing.

mod settle;

use std::path::{Path, PathBuf};
use std::time::Duration;

use k8s_openapi::api::apps::v1::StatefulSet;
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api as KubeApi, DeleteParams, ListParams, LogParams, Patch, PatchParams};

use crate::env::{fence_pack_rows, log, Stack, TERMINAL_RUN_STATUSES};
use crate::fault::{Fault, NodePause, Trigger};
use crate::node::Node;
use crate::pods::{self, PodView, Views};
use crate::probes::depot_authz::pods::Depots;
use crate::scenario::{classify, Kind, Scenario};
use crate::time::now_ms;

/// How long to wait for the trigger before giving up on the fault.
const TRIGGER_TIMEOUT: Duration = Duration::from_secs(600);

/// Run `scenario` (fresh or a replay) and write `<dir>/scenario.json`,
/// `<dir>/pods.jsonl` and `<dir>/depot-authz.json`. Returns the filled scenario.
pub async fn run(stack: &Stack, mut scenario: Scenario, dir: &Path) -> Result<Scenario, String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let file = dir.join("scenario.json");
    let pods_api: KubeApi<Pod> = KubeApi::namespaced(stack.kube.clone(), &stack.namespace);
    let step_pods: KubeApi<Pod> = KubeApi::namespaced(stack.kube.clone(), &stack.step_namespace);

    if scenario.kind == Kind::PauseNode {
        // Before anything can pause the node: Ctrl-C or SIGTERM unpauses it.
        crate::node::unpause_on_signal()?;
    }
    if scenario.kind.cut_proxy().is_some() {
        crate::partition::toxi::heal_on_signal()?;
    }
    // Every scenario: a harness killed during a cut leaves Postgres cut off.
    crate::partition::toxi::Toxi::from_env()?
        .start_clear()
        .await?;

    // One watcher on the step namespace (step Pods), one on the release
    // namespace (Depot Pods), into one `pods.jsonl` and one map of views.
    let views: Views = Default::default();
    let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
    let watchers = [
        tokio::spawn(pods::watch(
            step_pods.clone(),
            dir.join("pods.jsonl"),
            views.clone(),
            stop_rx.clone(),
            pods::step_pod,
        )),
        tokio::spawn(pods::watch(
            pods_api.clone(),
            dir.join("pods.jsonl"),
            views.clone(),
            stop_rx,
            pods::depot_pod,
        )),
    ];

    // The stack must be at the scenario's topology before anything runs: a
    // replay of a 2+2 file on a 1-server release is not the same scenario.
    if scenario.kind.targets_servers() && scenario.server_replicas < 2 {
        return Err(format!(
            "{} needs at least 2 server replicas; the release has {}",
            scenario.kind.as_str(),
            scenario.server_replicas
        ));
    }
    let servers =
        wait_servers_ready(&pods_api, &stack.release, scenario.server_replicas as usize).await?;
    let depots = wait_depots_ready(&views, scenario.depot_replicas as usize).await?;
    log(&format!(
        "{} seed {}: servers {:?}; Depot replicas {:?}; plan {:?}",
        scenario.kind.as_str(),
        scenario.seed,
        servers,
        depots,
        scenario.plan
    ));
    // Before the first Run: B1 judges every read the scenario causes.
    let depots = Depots::new(stack.kube.clone(), &stack.namespace, &stack.release);
    let authz = depots.watch(depots.start().await?);

    // kill-tailer's pipeline goes into the Forgejo repo before the Cache
    // probe's seed, which commits to the same repo.
    if let Some(lp) = scenario.logs.as_ref() {
        let fj = crate::probes::cache::Forgejo::from_env()
            .map_err(|e| format!("kill-tailer needs the in-cluster Forgejo: {e}"))?;
        crate::probes::logs::write_pipeline(&fj, lp).await?;
    }

    // The Cache probe's seed Run (`crate::probes::cache`), before the workload and
    // waited for, so the probe Run below has a Cache to restore. A probe that
    // cannot run is a note, never a harness failure: C1 is then reported as
    // not exercised.
    if let Some(probe) = scenario.cache.as_mut() {
        let salt = format!("{}-{}-{}", scenario.kind.as_str(), scenario.seed, now_ms());
        let seeded = match crate::probes::cache::Forgejo::from_env() {
            Ok(fj) => crate::probes::cache::seed(&stack.api, &fj, probe, salt).await,
            Err(e) => Err(e),
        };
        match seeded {
            Ok(()) => log(&format!(
                "cache probe: seed run {:?} {:?}",
                probe.seed_run, probe.seed_status
            )),
            Err(e) => {
                log(&format!("cache probe skipped: {e}"));
                probe.skipped = Some(e);
            }
        }
        scenario.write(&file)?;
    }

    // kill-tailer's Runs are dispatched in a Project, in an Environment that
    // holds the planted secret; the others are inline Runs.
    let log_project = match scenario.logs.as_mut() {
        Some(lp) => {
            let fj = crate::probes::cache::Forgejo::from_env()
                .map_err(|e| format!("kill-tailer needs the in-cluster Forgejo: {e}"))?;
            let cache_project = scenario.cache.as_ref().and_then(|c| c.project.clone());
            let project =
                crate::probes::logs::prepare(&stack.api, &fj, lp, cache_project.as_deref()).await?;
            log(&format!(
                "kill-tailer: Project {}/{} in Environment {} with secret {}",
                project.0,
                project.1,
                crate::probes::logs::ENVIRONMENT,
                crate::probes::logs::SECRET_NAME
            ));
            Some(project)
        }
        None => None,
    };
    scenario.started_at_ms = now_ms();
    let body = scenario.workload.pipeline();
    for _ in 0..scenario.workload.runs {
        let id = match &log_project {
            Some((org, project)) => crate::probes::logs::dispatch(&stack.api, org, project).await?,
            None => stack.api.create_run(&body).await?,
        };
        log(&format!("created run {id}"));
        scenario.runs.push(id);
    }
    // The probe Run goes in with the workload, so its restore runs under the
    // fault.
    if let Some(probe) = scenario.cache.as_mut() {
        if let Err(e) = crate::probes::cache::dispatch_probe(&stack.api, probe).await {
            log(&format!("cache probe not dispatched: {e}"));
            probe.skipped = Some(format!("the probe run was not dispatched: {e}"));
        } else if let Some(run) = &probe.probe_run {
            log(&format!("cache probe: dispatched probe run {run}"));
        }
    }
    scenario.write(&file)?;

    let target_run = scenario
        .runs
        .get(scenario.plan.target_run as usize)
        .cloned()
        .ok_or("plan.target_run is past the last run")?;
    let kind = scenario.kind;
    let servers_before = crate::servers::server_pods(&pods_api, &stack.release).await?;
    if kind.has_fault() {
        let holds = move |p: &PodView| match kind {
            Kind::MidDrain
            | Kind::KillServer
            | Kind::PgServers
            | Kind::PgDepot
            | Kind::PauseNode => pods::drain_in_flight(p),
            Kind::MidFeed | Kind::DepotDown => pods::feed_in_flight(p),
            Kind::StopLeader | Kind::KillTailer => pods::step_running(p),
            Kind::TwoReplicas => false,
        };
        let mut trigger =
            wait_trigger(stack, &views, &scenario.runs, &target_run, kind, &holds).await;
        // kill-tailer: the tail must be appending, not about to start. Test the
        // kind first: `take()` in a tuple pattern would empty every other
        // kind's trigger, and its scenario would fire no fault.
        if matches!(kind, Kind::KillTailer) {
            if let Some(t) = trigger.take() {
                let lines = scenario.logs.as_ref().map_or(0, |l| l.lines);
                trigger =
                    crate::probes::logs::wait_output_rows(&stack.pg, &views, t, &holds, lines)
                        .await?;
            }
        }
        match trigger {
            None => {
                scenario.notes.push(format!(
                    "trigger never held on run {target_run}; no fault fired"
                ));
                log("trigger never held; no fault fired");
            }
            Some(t) => {
                log(&format!(
                    "trigger on {} ({}); firing in {} ms",
                    t.pod, t.condition, scenario.plan.delay_ms
                ));
                tokio::time::sleep(Duration::from_millis(scenario.plan.delay_ms)).await;
                let fault = match kind {
                    Kind::MidDrain | Kind::MidFeed => {
                        delete_depot(stack, &pods_api, &views, t, &scenario, &holds).await?
                    }
                    Kind::KillServer => {
                        crate::servers::kill_server(
                            stack,
                            &Node::from_env(),
                            &views,
                            &t,
                            &scenario.plan,
                            &holds,
                        )
                        .await?
                    }
                    Kind::KillTailer => {
                        crate::servers::kill_tailer(
                            stack,
                            &Node::from_env(),
                            &views,
                            &t,
                            &scenario.plan,
                            &holds,
                        )
                        .await?
                    }
                    Kind::PgServers | Kind::PgDepot => {
                        let (fault, notes) = crate::partition::cut_postgres(
                            stack,
                            &views,
                            t,
                            kind,
                            &servers_before,
                            &holds,
                        )
                        .await?;
                        scenario.notes.extend(notes);
                        fault
                    }
                    Kind::StopLeader => {
                        crate::servers::stop_leader(
                            stack,
                            &Node::from_env(),
                            &views,
                            &t,
                            &scenario.plan,
                            &holds,
                        )
                        .await?
                    }
                    Kind::PauseNode => {
                        pause_node(stack, &pods_api, &views, t, &Node::from_env(), &holds).await?
                    }
                    Kind::DepotDown => depot_down(stack, &views, t, &scenario, &holds).await?,
                    Kind::TwoReplicas => unreachable!("two-replicas has no fault"),
                };
                scenario.faults.push(fault);
            }
        }
    }
    scenario.write(&file)?;

    // --- quiesce --------------------------------------------------------------
    let deadline_ms = scenario.quiesce_deadline_ms();
    // The probe Run is waited for too (its Pod logs are read below), under
    // the same bound.
    let mut waited = scenario.runs.clone();
    waited.extend(scenario.cache.as_ref().and_then(|c| c.probe_run.clone()));
    loop {
        if all_terminal(stack, &waited).await {
            scenario.quiesced_at_ms = Some(now_ms());
            log("every run is terminal");
            break;
        }
        if now_ms() > deadline_ms {
            scenario.notes.push(format!(
                "quiesce bound ({} s) ran out",
                scenario.quiesce_bound_secs
            ));
            log("quiesce bound ran out");
            break;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    // kill-tailer: every stream of the Runs has left `open` (its final read
    // happens after its unit settles), under the same bound.
    if scenario.logs.is_some() {
        loop {
            match crate::probes::logs::open_streams(&stack.pg, &scenario.runs).await {
                Ok(0) => break,
                Ok(n) if now_ms() > deadline_ms => {
                    scenario.notes.push(format!(
                        "{n} log stream(s) still open when the quiesce bound ran out"
                    ));
                    break;
                }
                Ok(_) => {}
                Err(e) => {
                    scenario
                        .notes
                        .push(format!("could not read the log streams: {e}"));
                    break;
                }
            }
            tokio::time::sleep(Duration::from_secs(2)).await;
        }
    }
    // The watchers record until the teardown is over, for I8.
    // A leader resumed after its stop may still launch a Pod it had decided on.
    let quiet = match kind {
        Kind::StopLeader => Duration::from_secs(5),
        _ => Duration::ZERO,
    };
    let note = settle::wait(stack, &views, &waited, quiet).await;
    scenario.notes.extend(note);
    // Again: a server may have restarted after it had recovered.
    if let Some(cut) = scenario.faults.iter_mut().find_map(|f| f.pg_cut.as_mut()) {
        let after = crate::servers::server_pods(&pods_api, &stack.release).await?;
        cut.restarted_servers = crate::partition::restarted(&servers_before, &after);
    }
    let _ = stop_tx.send(true);
    for watcher in watchers {
        watcher
            .await
            .map_err(|e| format!("watcher task: {e}"))?
            .map_err(|e| format!("watcher: {e}"))?;
    }

    // Now, and not after the recipe has switched the release back: that
    // restarts the Depot, and its counters start again from zero.
    let mut authz = authz.stop();
    depots.close(&mut authz).await?;
    authz.write(&dir.join(crate::probes::depot_authz::FILE))?;

    // The release's own log lines about the scenario's step Pods and the
    // fault's target: what the drains, feeds and the fault did, for whoever
    // reads the scenario later, and for the checks that read it (D1). Every
    // scenario writes it, `two-replicas` included.
    let records = pods::read_records(&dir.join("pods.jsonl"))?;
    let since = ((now_ms() - scenario.started_at_ms) / 1000 + 60).max(60);
    let mut needles: Vec<String> = records
        .iter()
        .filter(|r| {
            r.pod
                .run
                .as_ref()
                .is_some_and(|x| scenario.runs.contains(x))
        })
        .map(|r| r.pod.name.clone())
        .collect();
    for f in &scenario.faults {
        needles.extend(f.trigger.as_ref().map(|t| t.pod.clone()));
        needles.push(f.pod.clone());
        needles.extend(f.claim.as_ref().and_then(|c| c.owner.clone()));
        needles.extend(f.lease.as_ref().map(|l| l.owner_before.clone()));
        needles.extend(f.tail.as_ref().and_then(|l| l.owner.clone()));
    }
    // The CAS GC's lines name no Pod, and a GC pass that forgets a root
    // erases a Step's snapshot from under the scenario: a `depot-down` run
    // once failed that way with nothing in this log to show it.
    needles.push("cas gc:".to_string());
    needles.sort();
    needles.dedup();
    let needles: Vec<&str> = needles
        .iter()
        .map(String::as_str)
        .filter(|n| !n.is_empty())
        .collect();
    let text = release_log_lines(&pods_api, since, &needles).await;
    let _ = std::fs::write(dir.join(RELEASE_LOG), text);
    if let Some(t) = scenario.faults.iter().find_map(|f| f.trigger.as_ref()) {
        if matches!(kind, Kind::MidFeed | Kind::DepotDown) {
            // The fetcher's own account of the fault (retries, resets).
            let lp = LogParams {
                container: Some(pods::INIT_CONTAINER.into()),
                ..Default::default()
            };
            let text = match step_pods.logs(&t.pod, &lp).await {
                Ok(t) => t,
                Err(e) => format!("could not read the fetcher's log: {e}\n"),
            };
            let _ = std::fs::write(dir.join("fetcher-log.txt"), text);
        }
    }

    // The Cache probe: each cached Step's fetcher log, while the Pods exist.
    if let Some(probe) = scenario.cache.as_mut() {
        crate::probes::cache::observe(&stack.api, &step_pods, &stack.pg, probe).await;
        let text: String = probe
            .restores
            .iter()
            .map(|r| {
                format!(
                    "{} run {} pod {}: {}\n",
                    r.role,
                    r.run,
                    r.pod,
                    r.line.as_deref().unwrap_or("no `cache restore` line")
                )
            })
            .collect();
        let _ = std::fs::write(dir.join("cache-log.txt"), text);
    }

    // --- where it landed --------------------------------------------------------
    for fault in &mut scenario.faults {
        if let (Some(t), Some(w)) = (&fault.trigger, kind.window()) {
            let (start, end) = window(w, &records, &t.pod_uid);
            fault.landing = Some(classify(w, fault.fired_at_ms, start, end));
        }
    }
    scenario.write(&file)?;
    Ok(scenario)
}

/// The release's log lines about the scenario, beside `scenario.json`.
pub const RELEASE_LOG: &str = "release-log.txt";

/// The window on the target Pod, from the watcher's record: for a drain,
/// the step container's exit to the first record with the root annotation;
/// for a feed, the fetcher's start to its exit. `kind` is a window
/// (`Kind::window`); any other kind has none.
pub fn window(kind: Kind, records: &[pods::PodRecord], uid: &str) -> (Option<i64>, Option<i64>) {
    let of_pod: Vec<&pods::PodRecord> = records.iter().filter(|r| r.pod.uid == uid).collect();
    match kind {
        Kind::MidDrain => {
            let start = of_pod
                .iter()
                .filter_map(|r| r.pod.container(pods::STEP_CONTAINER)?.finished_at_ms)
                .min();
            let end = of_pod
                .iter()
                .filter(|r| r.pod.has_root)
                .map(|r| r.at_ms)
                .min();
            (start, end)
        }
        Kind::MidFeed => {
            let c = |r: &&pods::PodRecord| r.pod.container(pods::INIT_CONTAINER).cloned();
            let start = of_pod.iter().filter_map(|r| c(r)?.started_at_ms).min();
            let end = of_pod.iter().filter_map(|r| c(r)?.finished_at_ms).min();
            (start, end)
        }
        Kind::TwoReplicas
        | Kind::KillServer
        | Kind::KillTailer
        | Kind::PgServers
        | Kind::PgDepot
        | Kind::StopLeader
        | Kind::PauseNode
        | Kind::DepotDown => (None, None),
    }
}

/// Wait (up to `TRIGGER_TIMEOUT`, or until every Run has ended) for `holds`
/// on a Pod of `target_run`'s target step.
async fn wait_trigger(
    stack: &Stack,
    views: &Views,
    runs: &[String],
    target_run: &str,
    kind: Kind,
    holds: &impl Fn(&PodView) -> bool,
) -> Option<Trigger> {
    let deadline = std::time::Instant::now() + TRIGGER_TIMEOUT;
    loop {
        if let Some(p) = find_target(views, target_run, kind.target_step(), holds) {
            return Some(Trigger {
                run: target_run.to_string(),
                step: kind.target_step().into(),
                attempt: p.attempt.clone(),
                pod: p.name.clone(),
                pod_uid: p.uid.clone(),
                condition: match kind {
                    Kind::MidDrain
                    | Kind::KillServer
                    | Kind::PgServers
                    | Kind::PgDepot
                    | Kind::PauseNode => {
                        "step exited 0, egress running, no workspace-root annotation".into()
                    }
                    Kind::MidFeed | Kind::DepotDown => "scarab-workspace-init running".into(),
                    Kind::StopLeader | Kind::KillTailer => "step container running".into(),
                    Kind::TwoReplicas => String::new(),
                },
                observed_at_ms: now_ms(),
            });
        }
        if std::time::Instant::now() > deadline || all_terminal(stack, runs).await {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Rank 1: delete the planned Depot replica with grace 0.
async fn delete_depot(
    stack: &Stack,
    pods_api: &KubeApi<Pod>,
    views: &Views,
    t: Trigger,
    scenario: &Scenario,
    holds: &impl Fn(&PodView) -> bool,
) -> Result<Fault, String> {
    let victim = format!(
        "{}-workspace-{}",
        stack.release, scenario.plan.victim_ordinal
    );
    let held = views
        .lock()
        .expect("views lock")
        .get(&t.pod_uid)
        .is_some_and(holds);
    let fence_rows = match (&t.attempt, scenario.kind) {
        (Some(a), Kind::MidDrain) => fence_pack_rows(&stack.pg, &t.run, &t.step, a).await,
        _ => None,
    };
    let victim_uid = views
        .lock()
        .expect("views lock")
        .values()
        .find(|p| p.name == victim && !p.deleting)
        .map(|p| p.uid.clone());
    let fired_at_ms = now_ms();
    pods_api
        .delete(
            &victim,
            &DeleteParams {
                grace_period_seconds: Some(0),
                ..Default::default()
            },
        )
        .await
        .map_err(|e| format!("delete {victim}: {e}"))?;
    log(&format!(
        "deleted {victim} (uid {victim_uid:?}) with grace 0; condition held: {held}; fence pack rows: {fence_rows:?}"
    ));
    Ok(Fault {
        action: "delete-pod".into(),
        pod: victim,
        pod_uid: victim_uid,
        grace_seconds: 0,
        trigger: Some(t),
        condition_held_at_fire: held,
        fence_pack_rows_at_fire: fence_rows,
        fired_at_ms,
        ..Default::default()
    })
}

/// `depot-down` (GH 298): scale the workspace StatefulSet to zero, keep it
/// there for [`crate::scenario::DEPOT_DOWN_SECS`], then scale it back to the
/// scenario's Depot replicas. Every Depot Pod is gone meanwhile, so each
/// fetch and drain fails until they are back. A harness stopped while the
/// Depot is down leaves it at zero; `deploy/kind/chaos.sh` scales it back
/// on exit.
async fn depot_down(
    stack: &Stack,
    views: &Views,
    t: Trigger,
    scenario: &Scenario,
    holds: &impl Fn(&PodView) -> bool,
) -> Result<Fault, String> {
    let name = format!("{}-workspace", stack.release);
    let sets: KubeApi<StatefulSet> = KubeApi::namespaced(stack.kube.clone(), &stack.namespace);
    let held = views
        .lock()
        .expect("views lock")
        .get(&t.pod_uid)
        .is_some_and(holds);
    let fired_at_ms = now_ms();
    scale_statefulset(&sets, &name, 0).await?;
    let down = crate::scenario::DEPOT_DOWN_SECS;
    log(&format!(
        "scaled {name} to 0 for {down} s; condition held: {held}"
    ));
    tokio::time::sleep(Duration::from_secs(down)).await;
    let replicas = scenario.depot_replicas;
    let mut up = scale_statefulset(&sets, &name, replicas).await;
    if up.is_err() {
        tokio::time::sleep(Duration::from_secs(5)).await;
        up = scale_statefulset(&sets, &name, replicas).await;
    }
    let resumed_at_ms = now_ms();
    up?;
    log(&format!(
        "scaled {name} back to {replicas} after {} ms",
        resumed_at_ms - fired_at_ms
    ));
    Ok(Fault {
        action: "scale-depot-to-zero".into(),
        pod: name,
        trigger: Some(t),
        condition_held_at_fire: held,
        fired_at_ms,
        resumed_at_ms: Some(resumed_at_ms),
        ..Default::default()
    })
}

/// Set `name`'s `spec.replicas`.
async fn scale_statefulset(
    sets: &KubeApi<StatefulSet>,
    name: &str,
    replicas: u32,
) -> Result<(), String> {
    let patch = serde_json::json!({ "spec": { "replicas": replicas } });
    sets.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
        .await
        .map(|_| ())
        .map_err(|e| format!("scale {name} to {replicas}: {e}"))
}

/// `pause-node`: `docker pause` the kind node for `scenario::pause_secs` (past
/// the lease TTL and the claim window, short of the target Pod's grace),
/// then `docker unpause` it, then re-open the harness's port-forwards and
/// wait until Postgres and the kube API answer again. The node is unpaused
/// on every path out of here (`UnpauseGuard`, and the signal handler
/// `run` installed).
async fn pause_node(
    stack: &Stack,
    pods_api: &KubeApi<Pod>,
    views: &Views,
    t: Trigger,
    node: &Node,
    holds: &impl Fn(&PodView) -> bool,
) -> Result<Fault, String> {
    let view = views.lock().expect("views lock").get(&t.pod_uid).cloned();
    let held = view.as_ref().is_some_and(holds);
    let grace = view.as_ref().and_then(|p| p.grace_secs);
    let planned_secs = crate::scenario::pause_secs(grace);
    let grace_secs = crate::scenario::grace_or_default(grace);
    let floor_secs = crate::scenario::pause_floor_secs();
    let fence_rows = match &t.attempt {
        Some(a) => fence_pack_rows(&stack.pg, &t.run, &t.step, a).await,
        None => None,
    };
    let mut pause = NodePause {
        node: node.name.clone(),
        grace_secs,
        floor_secs,
        planned_secs,
        ..Default::default()
    };
    let mut errors = Vec::new();

    let mut guard = crate::node::UnpauseGuard::new(node);
    let fired_at_ms = now_ms();
    node.docker("pause").await?;
    match node.is_paused().await {
        Ok(p) => pause.paused = p,
        Err(e) => errors.push(format!("after the pause: {e}")),
    }
    log(&format!(
        "paused {} for {planned_secs} s (floor {floor_secs} s, grace {grace_secs} s); paused: {}; \
         condition held: {held}; fence pack rows: {fence_rows:?}",
        node.name, pause.paused
    ));
    tokio::time::sleep(Duration::from_secs(planned_secs)).await;
    let unpaused = node.docker("unpause").await;
    let resumed_at_ms = now_ms();
    match (unpaused, node.is_paused().await) {
        (Ok(()), Ok(false)) => {
            pause.unpaused = true;
            guard.disarm();
        }
        (u, p) => errors.push(format!("the unpause: {u:?}, paused after it: {p:?}")),
    }
    // A failed unpause is retried by the guard here, before anything waits on
    // the node.
    drop(guard);
    log(&format!(
        "unpaused {} after {} ms; unpaused: {}",
        node.name,
        resumed_at_ms - fired_at_ms,
        pause.unpaused
    ));

    // The port-forwards ran over the paused API server; re-open them, then
    // wait for what the rest of the run reads.
    restart_forwards();
    if let Err(e) = wait_reachable(stack, pods_api).await {
        errors.push(e);
    }
    if !errors.is_empty() {
        pause.error = Some(errors.join("; "));
    }
    Ok(Fault {
        action: "pause-node".into(),
        pod: node.name.clone(),
        trigger: Some(t),
        condition_held_at_fire: held,
        fence_pack_rows_at_fire: fence_rows,
        fired_at_ms,
        resumed_at_ms: Some(resumed_at_ms),
        pause: Some(pause),
        ..Default::default()
    })
}

/// End each `kubectl port-forward` the recipe keeps (`SCARAB_CHAOS_FORWARD_PIDFILES`,
/// colon-separated files that hold the current PID of each). The recipe's
/// loop starts it again on the same local port: one that ran across the
/// pause may still be up with a dead stream to the API server.
fn restart_forwards() {
    let Ok(files) = std::env::var("SCARAB_CHAOS_FORWARD_PIDFILES") else {
        log("SCARAB_CHAOS_FORWARD_PIDFILES is not set; the port-forwards are not restarted");
        return;
    };
    for f in files.split(':').filter(|f| !f.is_empty()) {
        let pid = std::fs::read_to_string(f)
            .ok()
            .and_then(|t| crate::node::parse_pid(&t));
        match pid {
            Some(pid) => {
                let res = std::process::Command::new("kill")
                    .arg(pid.to_string())
                    .output();
                log(&format!(
                    "restarting the port-forward in {f} (PID {pid}): {:?}",
                    res.map(|o| o.status)
                ));
            }
            None => log(&format!(
                "{f} holds no PID; its port-forward is not restarted"
            )),
        }
    }
}

/// Wait (up to 300 s) until Postgres answers through its port-forward and the
/// kube API answers a list.
async fn wait_reachable(stack: &Stack, pods_api: &KubeApi<Pod>) -> Result<(), String> {
    let deadline = std::time::Instant::now() + Duration::from_secs(300);
    loop {
        let pg = tokio::time::timeout(
            Duration::from_secs(20),
            sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&stack.pg),
        )
        .await;
        let kube = tokio::time::timeout(
            Duration::from_secs(20),
            pods_api.list(&ListParams::default().limit(1)),
        )
        .await;
        match (pg, kube) {
            (Ok(Ok(_)), Ok(Ok(_))) => {
                log("Postgres and the kube API answer again");
                return Ok(());
            }
            (pg, kube) => {
                let last = format!(
                    "postgres: {:?}; kube: {:?}",
                    pg.map(|r| r.map(|_| ()).map_err(|e| e.to_string())),
                    kube.map(|r| r.map(|_| ()).map_err(|e| e.to_string()))
                );
                if std::time::Instant::now() > deadline {
                    return Err(format!("not reachable 300 s after the unpause: {last}"));
                }
            }
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

fn find_target(
    views: &Views,
    run: &str,
    step: &str,
    holds: &impl Fn(&PodView) -> bool,
) -> Option<PodView> {
    views
        .lock()
        .expect("views lock")
        .values()
        .find(|p| p.run.as_deref() == Some(run) && p.step.as_deref() == Some(step) && holds(p))
        .cloned()
}

async fn wait_depots_ready(views: &Views, want: usize) -> Result<Vec<String>, String> {
    for _ in 0..240 {
        let ready: Vec<String> = {
            let map = views.lock().expect("views lock");
            let mut v: Vec<String> = map
                .values()
                .filter(|p| p.is_depot() && p.ready && !p.deleting)
                .map(|p| p.name.clone())
                .collect();
            v.sort();
            v
        };
        if ready.len() == want {
            return Ok(ready);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(format!("expected {want} ready Depot Pods within 120 s"))
}

/// Wait until exactly `want` server Pods of the release (the Deployment, not
/// the Depot) are ready and not being deleted.
async fn wait_servers_ready(
    pods: &KubeApi<Pod>,
    release: &str,
    want: usize,
) -> Result<Vec<String>, String> {
    let lp = ListParams::default().labels(&format!(
        "app.kubernetes.io/name=scarab,app.kubernetes.io/instance={release}"
    ));
    let mut ready = Vec::new();
    for _ in 0..240 {
        let list = pods
            .list(&lp)
            .await
            .map_err(|e| format!("list server Pods: {e}"))?;
        ready = list
            .items
            .iter()
            .filter(|p| p.metadata.deletion_timestamp.is_none())
            .filter(|p| {
                p.status
                    .as_ref()
                    .and_then(|s| s.conditions.as_ref())
                    .is_some_and(|c| c.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
            })
            .filter_map(|p| p.metadata.name.clone())
            .collect();
        ready.sort();
        if ready.len() == want {
            return Ok(ready);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(format!(
        "expected {want} ready server Pods within 120 s; ready: {ready:?}"
    ))
}

async fn all_terminal(stack: &Stack, runs: &[String]) -> bool {
    for id in runs {
        match stack.api.run_status(id).await {
            Ok(s) if TERMINAL_RUN_STATUSES.contains(&s.as_str()) => {}
            _ => return false,
        }
    }
    true
}

/// Lines from every server and Depot Pod's log in the last `since_secs`
/// that mention any of `needles`, prefixed with the Pod name.
async fn release_log_lines(pods: &KubeApi<Pod>, since_secs: i64, needles: &[&str]) -> String {
    let mut out = String::new();
    let list = match pods
        .list(&ListParams::default().labels("app.kubernetes.io/instance=scarab"))
        .await
    {
        Ok(l) => l,
        Err(e) => return format!("could not list release Pods: {e}\n"),
    };
    for p in list.items {
        let name = p.metadata.name.unwrap_or_default();
        let lp = LogParams {
            since_seconds: Some(since_secs),
            ..Default::default()
        };
        match pods.logs(&name, &lp).await {
            Ok(text) => {
                for line in text
                    .lines()
                    .filter(|l| needles.iter().any(|n| l.contains(n)))
                {
                    out.push_str(&format!("{name}: {line}\n"));
                }
            }
            Err(e) => out.push_str(&format!("{name}: could not read the log: {e}\n")),
        }
    }
    out
}

/// `<root>/<UTC-ish stamp>-<kind>-s<seed>`: one directory per scenario run.
pub fn run_dir(root: &Path, kind: Kind, seed: u64, replay: bool) -> PathBuf {
    let tag = if replay { "-replay" } else { "" };
    root.join(format!("{}-{}-s{seed}{tag}", now_ms(), kind.as_str()))
}
