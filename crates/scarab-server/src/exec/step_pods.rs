//! The step Pod sweep (git-bug 986542a): deletes the Pods, Services and
//! NetworkPolicies a finished Run left in the step namespace.
//!
//! The k8s executor keeps a step's Pod after the step ends (its Secrets are
//! deleted then, the Pod is not), so finished Pods piled up: 472 on the demo
//! box, 9 of them Pending for 72 days behind a dead-lettered Run. This sweep
//! runs in the retention sweeper's loop, under its leader lease, and deletes an
//! object only when all of these hold:
//!
//! - it carries `app.kubernetes.io/managed-by=scarab` and a `scarab.io/run`
//!   label;
//! - that Run exists in THIS server's database. Several installs can share one
//!   step namespace (the kind stack's dev, dogfood, e2e and chaos modes each
//!   have their own database), so a Pod whose Run this database does not know
//!   belongs to another install and is left alone;
//! - the Run is terminal (succeeded, failed, cancelled or dead-lettered). A
//!   live Run's Pods are what readoption after a restart reads;
//! - the Run finished more than the grace period ago
//!   (`SCARAB_RETENTION_STEP_POD_MINUTES`, default 60). The grace lets log
//!   capture finish and leaves a failed Pod to `kubectl describe` for a while;
//! - it is not a debug Pod that is still running: a debug Pod is started for a
//!   finished step on purpose, and someone may be in its shell;
//! - for a shared service's k8s Service: every Pod was listed in this pass and
//!   none of the Run's step Pods that `uses:` the service is still Pending or
//!   Running. Such a Pod's hosts entry holds the Service's ClusterIP, which
//!   the cluster could give to another Run's Service once this one is gone
//!   (git-bug 4f40f09). The Pods are listed first, so a Service whose last
//!   such Pod this pass deletes goes on the next pass. The Service's delete
//!   holds only while it is as it was listed: a Rerun's launch that takes it
//!   over in between leaves it to the Rerun.
//!
//! A Pod's Secrets are owner-referenced to it, so Kubernetes deletes them with
//! the Pod. Work is bounded per pass: pages of [`PAGE_SIZE`] objects, at most
//! [`MAX_PAGES`] pages per kind, at most [`DELETE_CAP`] deletions. A list or
//! delete error is logged and the pass goes on; nothing here stops the loop.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use scarab_engine::{Clock, Db, RunId, RunSettlement, Timestamp};
use scarab_executor_k8s::{run_label_value, ManagedKind, ManagedObject, ManagedPage};

/// Objects requested per list call.
pub const PAGE_SIZE: u32 = 250;
/// Pages read per kind per pass. Together with [`PAGE_SIZE`] this caps one
/// pass at 5,000 objects of each kind.
pub const MAX_PAGES: u32 = 20;
/// Deletions per pass, across all kinds. At the sweeper's five-minute cadence
/// this clears a backlog of a few hundred in a few passes.
pub const DELETE_CAP: usize = 200;

const MANAGED_BY: &str = "app.kubernetes.io/managed-by";
const RUN_LABEL: &str = "scarab.io/run";
const DEBUG_LABEL: &str = "scarab.io/debug";
const SERVICE_LABEL: &str = "scarab.io/service";
/// The prefix of the label a step Pod carries for each shared service it
/// `uses:` (`scarab.io/uses.<service>=true`).
const USES_PREFIX: &str = "scarab.io/uses.";

/// The step namespace, as the sweep sees it. Implemented for the k8s
/// executor; a deployment with another executor passes no cluster and the
/// sweep does not run.
#[async_trait::async_trait]
pub trait StepPodCluster: Send + Sync {
    /// One page of the objects of `kind` that carry the managed-by label.
    async fn list(
        &self,
        kind: ManagedKind,
        continue_token: Option<String>,
        limit: u32,
    ) -> Result<ManagedPage, String>;
    /// Delete one object. Already gone is success (`true`). With
    /// `resource_version`, only while the object is still at that version;
    /// `false` when it changed since it was listed, and it is left.
    async fn delete(
        &self,
        kind: ManagedKind,
        name: &str,
        resource_version: Option<&str>,
    ) -> Result<bool, String>;
}

#[async_trait::async_trait]
impl StepPodCluster for scarab_executor_k8s::K8sExecutor {
    async fn list(
        &self,
        kind: ManagedKind,
        continue_token: Option<String>,
        limit: u32,
    ) -> Result<ManagedPage, String> {
        self.list_managed(kind, continue_token, limit)
            .await
            .map_err(|e| e.to_string())
    }

    async fn delete(
        &self,
        kind: ManagedKind,
        name: &str,
        resource_version: Option<&str>,
    ) -> Result<bool, String> {
        self.delete_managed(kind, name, resource_version)
            .await
            .map_err(|e| e.to_string())
    }
}

/// What the sweeper loop needs to run the sweep: the cluster and the grace.
#[derive(Clone)]
pub struct StepPodSweep {
    pub cluster: Arc<dyn StepPodCluster>,
    pub grace_ms: i64,
}

/// One object [`select_leftovers`] chose, with the Run it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leftover {
    pub kind: ManagedKind,
    pub name: String,
    pub run: RunId,
    /// For a Service, the version it was listed at: its delete holds only
    /// while it is unchanged. `None` for the other kinds.
    pub resource_version: Option<String>,
}

/// The `scarab.io/run` label values of the managed objects in `objects`,
/// deduplicated: the ids to ask the database about. A label is used as a Run
/// id as it stands; every id the server mints is a lowercase UUID, which the
/// executor stamps unchanged.
pub fn candidate_runs(objects: &[ManagedObject]) -> Vec<RunId> {
    let labels: BTreeSet<&str> = objects
        .iter()
        .filter(|o| o.labels.get(MANAGED_BY).map(String::as_str) == Some("scarab"))
        .filter_map(|o| o.labels.get(RUN_LABEL).map(String::as_str))
        .collect();
    labels.into_iter().map(|l| RunId(l.to_string())).collect()
}

/// The shared services a step Pod in `objects` may still reach: the
/// `(run, service)` label values of each `uses:` label on a Pod that is
/// Pending or Running ([`ManagedObject::active`]). The sweep keeps such a
/// service's k8s Service ([`select_leftovers`]).
pub fn service_consumers(objects: &[ManagedObject]) -> BTreeSet<(String, String)> {
    let mut out = BTreeSet::new();
    for o in objects
        .iter()
        .filter(|o| o.kind == ManagedKind::Pod && o.active)
    {
        let Some(run) = o.labels.get(RUN_LABEL) else {
            continue;
        };
        for (key, value) in &o.labels {
            if let Some(service) = key.strip_prefix(USES_PREFIX) {
                if value == "true" {
                    out.insert((run.clone(), service.to_string()));
                }
            }
        }
    }
    out
}

/// Whether no step Pod may still reach the Service `o`, given `consumers`
/// ([`service_consumers`] over every Pod listed this pass), or `None` when
/// the Pods were not all listed, and then whether one does is not known.
/// A Service without a `scarab.io/service` label is kept while any step
/// Pod of its Run uses a service.
fn unreached(o: &ManagedObject, consumers: Option<&BTreeSet<(String, String)>>) -> bool {
    let (Some(consumers), Some(run)) = (consumers, o.labels.get(RUN_LABEL)) else {
        return false;
    };
    match o.labels.get(SERVICE_LABEL) {
        Some(service) => !consumers.contains(&(run.clone(), service.clone())),
        None => !consumers.iter().any(|(r, _)| r == run),
    }
}

/// Which of `objects` to delete, given what this database knows about their
/// Runs (`runs`, as [`RetentionStore::run_settlements`] returned it), the time `now`, the
/// grace period, how many deletions are left this pass, and `consumers`,
/// the shared services a listed step Pod may still reach (`None` when the
/// Pods were not all listed this pass: then no Service is deleted). Pure;
/// see the module docs for the rules. A Run is matched to an object only when the
/// executor's label for that Run's id equals the object's label, so an id the
/// label mapping would change never matches anything.
///
/// [`RetentionStore::run_settlements`]: scarab_engine::stores::RetentionStore::run_settlements
pub fn select_leftovers(
    objects: &[ManagedObject],
    runs: &[RunSettlement],
    now: Timestamp,
    grace_ms: i64,
    cap: usize,
    consumers: Option<&BTreeSet<(String, String)>>,
) -> Vec<Leftover> {
    // A Run matches a label only when the label is its id unchanged: an id the
    // label mapping would lowercase or truncate could share its label with
    // another Run, so its objects are kept.
    let by_label: HashMap<&str, &RunSettlement> = runs
        .iter()
        .filter(|s| run_label_value(&s.run) == s.run.0)
        .map(|s| (s.run.0.as_str(), s))
        .collect();
    objects
        .iter()
        .filter(|o| o.labels.get(MANAGED_BY).map(String::as_str) == Some("scarab"))
        .filter(|o| !(o.active && o.labels.get(DEBUG_LABEL).map(String::as_str) == Some("true")))
        .filter(|o| o.kind != ManagedKind::Service || unreached(o, consumers))
        .filter_map(|o| {
            let run = by_label.get(o.labels.get(RUN_LABEL)?.as_str())?;
            (run.status.is_terminal() && now.0 - run.settled_at.0 > grace_ms).then(|| Leftover {
                kind: o.kind,
                name: o.name.clone(),
                run: run.run.clone(),
                resource_version: (o.kind == ManagedKind::Service)
                    .then(|| o.resource_version.clone())
                    .flatten(),
            })
        })
        .take(cap)
        .collect()
}

/// What one sweep pass deleted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct StepPodSweepReport {
    pub deleted: Vec<Leftover>,
}

/// One sweep pass over the step namespace, under the lease `lease` (held
/// for `lease_ttl_ms`): the caller's, so the sweep runs on the one replica
/// that runs the caller's other passes. A replica that does not hold it
/// returns an empty report without listing anything. A
/// database error ends the pass with `Err`; a list or delete error is logged
/// and the pass moves on.
pub async fn sweep_step_pods(
    db: &Arc<dyn Db>,
    cluster: &dyn StepPodCluster,
    clock: &Arc<dyn Clock>,
    lease: &str,
    lease_ttl_ms: i64,
    owner: &str,
    grace_ms: i64,
) -> Result<StepPodSweepReport, String> {
    let lease = db
        .lease(lease, owner, lease_ttl_ms)
        .await
        .map_err(|e| e.to_string())?;
    if lease.owner != owner {
        return Ok(StepPodSweepReport::default());
    }
    let now = clock.now().await;
    let mut report = StepPodSweepReport::default();
    // `ManagedKind::ALL` lists Pods first: by the Services, the step Pods
    // that may still reach one are known, or not all were listed.
    let mut consumers: BTreeSet<(String, String)> = BTreeSet::new();
    let mut pods_listed = false;
    'kinds: for kind in ManagedKind::ALL {
        if kind == ManagedKind::Service && !pods_listed {
            tracing::warn!(
                "step pod sweep: the Pod list did not finish (a list error, or more than \
                 {MAX_PAGES} pages); every Service is kept this pass, since a Step that \
                 uses one may be among the Pods not listed"
            );
        }
        let mut token: Option<String> = None;
        for _ in 0..MAX_PAGES {
            if report.deleted.len() >= DELETE_CAP {
                break 'kinds;
            }
            let page = match cluster.list(kind, token.take(), PAGE_SIZE).await {
                Ok(page) => page,
                Err(e) => {
                    tracing::warn!(?kind, error = %e, "step pod sweep: list failed");
                    continue 'kinds;
                }
            };
            let candidates = candidate_runs(&page.objects);
            let runs = if candidates.is_empty() {
                Vec::new()
            } else {
                db.run_settlements(&candidates)
                    .await
                    .map_err(|e| e.to_string())?
            };
            if kind == ManagedKind::Pod {
                consumers.extend(service_consumers(&page.objects));
                pods_listed = page.continue_token.is_none();
            }
            let cap = DELETE_CAP - report.deleted.len();
            let listed = pods_listed.then_some(&consumers);
            for leftover in select_leftovers(&page.objects, &runs, now, grace_ms, cap, listed) {
                let version = leftover.resource_version.as_deref();
                match cluster.delete(leftover.kind, &leftover.name, version).await {
                    Ok(true) => report.deleted.push(leftover),
                    Ok(false) => tracing::info!(
                        ?kind,
                        name = %leftover.name,
                        run = %leftover.run.0,
                        "step pod sweep: changed since it was listed, left (the next pass decides again)"
                    ),
                    Err(e) => tracing::warn!(
                        ?kind,
                        name = %leftover.name,
                        run = %leftover.run.0,
                        error = %e,
                        "step pod sweep: delete failed (the next pass retries)"
                    ),
                }
            }
            match page.continue_token {
                Some(t) => token = Some(t),
                None => continue 'kinds,
            }
        }
    }
    if !report.deleted.is_empty() {
        let runs: BTreeSet<&str> = report.deleted.iter().map(|l| l.run.0.as_str()).collect();
        tracing::info!(
            deleted = report.deleted.len(),
            runs = ?runs,
            "step pod sweep: deleted objects of finished runs"
        );
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_engine::RunStatus;
    use std::collections::BTreeMap;

    const GRACE: i64 = 60 * 60 * 1000;
    const NOW: Timestamp = Timestamp(10 * GRACE);

    fn obj(kind: ManagedKind, name: &str, run: Option<&str>) -> ManagedObject {
        let mut labels = BTreeMap::from([(MANAGED_BY.to_string(), "scarab".to_string())]);
        if let Some(run) = run {
            labels.insert(RUN_LABEL.to_string(), run.to_string());
        }
        ManagedObject {
            kind,
            name: name.to_string(),
            labels,
            active: false,
            resource_version: None,
        }
    }

    fn pod(name: &str, run: &str) -> ManagedObject {
        obj(ManagedKind::Pod, name, Some(run))
    }

    fn settled(run: &str, status: RunStatus, at: i64) -> RunSettlement {
        RunSettlement {
            run: RunId(run.to_string()),
            status,
            settled_at: Timestamp(at),
        }
    }

    fn names(l: &[Leftover]) -> Vec<&str> {
        l.iter().map(|l| l.name.as_str()).collect()
    }

    const OLD: i64 = NOW.0 - GRACE - 1;

    static NO_CONSUMERS: BTreeSet<(String, String)> = BTreeSet::new();

    /// Every Pod listed, and none that uses a shared service still running.
    fn none_live() -> Option<&'static BTreeSet<(String, String)>> {
        Some(&NO_CONSUMERS)
    }

    #[test]
    fn a_pod_of_a_run_this_database_does_not_know_is_left_alone() {
        let objects = [pod("p", "other-install-run")];
        assert!(select_leftovers(&objects, &[], NOW, GRACE, 10, none_live()).is_empty());
    }

    #[test]
    fn a_pod_of_a_non_terminal_run_is_left_alone_whatever_its_age() {
        for status in [RunStatus::Pending, RunStatus::Running, RunStatus::Suspended] {
            let objects = [pod("p", "r")];
            let runs = [settled("r", status, 0)];
            assert!(
                select_leftovers(&objects, &runs, NOW, GRACE, 10, none_live()).is_empty(),
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_terminal_run_inside_the_grace_keeps_its_pods() {
        let objects = [pod("p", "r")];
        for at in [NOW.0, NOW.0 - 1, NOW.0 - GRACE] {
            let runs = [settled("r", RunStatus::Failed, at)];
            assert!(
                select_leftovers(&objects, &runs, NOW, GRACE, 10, none_live()).is_empty(),
                "settled at {at}"
            );
        }
    }

    #[test]
    fn every_terminal_status_past_the_grace_is_deleted() {
        for status in [
            RunStatus::Succeeded,
            RunStatus::Failed,
            RunStatus::Cancelled,
            RunStatus::DeadLettered,
        ] {
            let objects = [pod("p", "r")];
            let runs = [settled("r", status, OLD)];
            assert_eq!(
                select_leftovers(&objects, &runs, NOW, GRACE, 10, none_live()),
                vec![Leftover {
                    kind: ManagedKind::Pod,
                    name: "p".into(),
                    run: RunId("r".into()),
                    resource_version: None,
                }],
                "{status:?}"
            );
        }
    }

    #[test]
    fn a_pending_pod_of_a_dead_lettered_run_is_deleted() {
        // The demo's 9 Pending Pods (Run 01a04915, dead-lettered 72 days ago).
        let mut p = pod("scarab-image-a1-x", "01a04915-31b0-7b91-aede-5a842d3244cb");
        p.active = true;
        let runs = [settled(
            "01a04915-31b0-7b91-aede-5a842d3244cb",
            RunStatus::DeadLettered,
            NOW.0 - 72 * 24 * GRACE,
        )];
        assert_eq!(
            names(&select_leftovers(&[p], &runs, NOW, GRACE, 10, none_live())),
            ["scarab-image-a1-x"]
        );
    }

    #[test]
    fn an_object_without_the_managed_by_label_is_left_alone() {
        let mut p = pod("p", "r");
        p.labels.remove(MANAGED_BY);
        let mut q = pod("q", "r");
        q.labels.insert(MANAGED_BY.into(), "helm".into());
        let runs = [settled("r", RunStatus::Succeeded, OLD)];
        assert!(select_leftovers(&[p, q], &runs, NOW, GRACE, 10, none_live()).is_empty());
    }

    #[test]
    fn an_object_without_a_run_label_is_left_alone() {
        let objects = [obj(ManagedKind::Pod, "p", None)];
        let runs = [settled("r", RunStatus::Succeeded, OLD)];
        assert!(select_leftovers(&objects, &runs, NOW, GRACE, 10, none_live()).is_empty());
    }

    #[test]
    fn a_running_debug_pod_is_left_alone_and_a_finished_one_is_deleted() {
        let mut running = pod("debug-running", "r");
        running.labels.insert(DEBUG_LABEL.into(), "true".into());
        running.active = true;
        let mut done = running.clone();
        done.name = "debug-done".into();
        done.active = false;
        let runs = [settled("r", RunStatus::Succeeded, OLD)];
        assert_eq!(
            names(&select_leftovers(
                &[running, done],
                &runs,
                NOW,
                GRACE,
                10,
                none_live()
            )),
            ["debug-done"]
        );
    }

    #[test]
    fn service_leftovers_are_deleted_with_the_run() {
        let objects = [
            obj(ManagedKind::Pod, "scarab-svc-db-1-t0", Some("r")),
            obj(ManagedKind::Service, "db", Some("r")),
            obj(ManagedKind::NetworkPolicy, "scarab-svc-db-1-t0", Some("r")),
        ];
        let runs = [settled("r", RunStatus::Cancelled, OLD)];
        let kinds: Vec<ManagedKind> =
            select_leftovers(&objects, &runs, NOW, GRACE, 10, none_live())
                .into_iter()
                .map(|l| l.kind)
                .collect();
        assert_eq!(kinds, ManagedKind::ALL);
    }

    /// A finished Run's k8s Service stays while a step Pod of that Run
    /// that `uses:` the service is Pending or Running (cancelled, in its
    /// termination grace), and while not every Pod was listed this pass;
    /// the step Pods themselves go. A finished such Pod, or a live one of
    /// another Run or another service, does not hold it.
    /// Kills: the sweep deleting the Service in the pass that found the
    /// Run finished (git-bug 4f40f09), while a Step that still had its
    /// ClusterIP in its hosts file could connect to whatever Service the
    /// cluster gave that address next.
    #[test]
    fn a_service_stays_while_a_step_pod_that_uses_it_may_run() {
        let consumer = |run: &str, service: &str, active: bool| {
            let mut p = pod(&format!("step-{run}-{service}-{active}"), run);
            p.labels
                .insert(format!("{USES_PREFIX}{service}"), "true".into());
            p.active = active;
            p
        };
        let mut svc = obj(ManagedKind::Service, "scarab-svc-db-x", Some("r"));
        svc.labels.insert(SERVICE_LABEL.into(), "db".into());
        let runs = [
            settled("r", RunStatus::Cancelled, OLD),
            settled("other", RunStatus::Cancelled, OLD),
        ];
        let kept = |pods: &[ManagedObject]| {
            let live = service_consumers(pods);
            let mut objects = pods.to_vec();
            objects.push(svc.clone());
            !names(&select_leftovers(
                &objects,
                &runs,
                NOW,
                GRACE,
                10,
                Some(&live),
            ))
            .contains(&"scarab-svc-db-x")
        };
        assert!(
            kept(&[consumer("r", "db", true)]),
            "a live step Pod uses it"
        );
        assert!(
            !kept(&[consumer("r", "db", false)]),
            "that step Pod finished"
        );
        assert!(
            !kept(&[consumer("other", "db", true)]),
            "another Run's Step"
        );
        assert!(
            !kept(&[consumer("r", "cache", true)]),
            "another service's Step"
        );
        assert!(!kept(&[]));
        // The live step Pod itself is a leftover of the finished Run.
        let live = consumer("r", "db", true);
        assert_eq!(
            names(&select_leftovers(
                std::slice::from_ref(&live),
                &runs,
                NOW,
                GRACE,
                10,
                Some(&service_consumers(std::slice::from_ref(&live)))
            )),
            ["step-r-db-true"]
        );
        // Not every Pod listed: no Service goes.
        assert!(select_leftovers(&[svc.clone()], &runs, NOW, GRACE, 10, None).is_empty());
    }

    /// The delete of a Service carries the version it was listed at, so a
    /// Rerun's launch that takes the Service over after the listing makes
    /// the delete a no-op; the other kinds are deleted by name.
    /// Kills: the sweep deleting by name a Service a Rerun's new Take had
    /// just taken over, whose next Steps then found no Service of their
    /// Run and dead-lettered it (git-bug 4f40f09).
    #[test]
    fn only_a_services_delete_is_tied_to_the_listed_version() {
        let mut svc = obj(ManagedKind::Service, "s", Some("r"));
        svc.resource_version = Some("41".into());
        let mut p = pod("p", "r");
        p.resource_version = Some("42".into());
        let runs = [settled("r", RunStatus::Succeeded, OLD)];
        let versions: Vec<(&str, Option<String>)> =
            select_leftovers(&[svc, p], &runs, NOW, GRACE, 10, none_live())
                .iter()
                .map(|l| {
                    (
                        if l.kind == ManagedKind::Pod {
                            "pod"
                        } else {
                            "svc"
                        },
                        l.resource_version.clone(),
                    )
                })
                .collect();
        assert_eq!(versions, [("svc", Some("41".to_string())), ("pod", None)]);
    }

    #[test]
    fn the_cap_bounds_the_deletions() {
        let objects: Vec<ManagedObject> = (0..5).map(|i| pod(&format!("p{i}"), "r")).collect();
        let runs = [settled("r", RunStatus::Succeeded, OLD)];
        assert_eq!(
            names(&select_leftovers(
                &objects,
                &runs,
                NOW,
                GRACE,
                3,
                none_live()
            )),
            ["p0", "p1", "p2"]
        );
        assert!(select_leftovers(&objects, &runs, NOW, GRACE, 0, none_live()).is_empty());
    }

    #[test]
    fn a_run_id_the_label_mapping_changes_never_matches() {
        // The executor lowercases a label; an id with capitals is stamped as a
        // different string, so the database row for it must not claim a Pod
        // labelled with the lowercase form.
        let objects = [pod("p", "run-a")];
        let runs = [settled("Run-A", RunStatus::Succeeded, OLD)];
        assert!(select_leftovers(&objects, &runs, NOW, GRACE, 10, none_live()).is_empty());
    }

    #[test]
    fn mixed_page_deletes_only_what_the_rules_allow() {
        let objects = [
            pod("done-old", "done"),
            pod("done-fresh", "fresh"),
            pod("live", "live"),
            pod("foreign", "foreign"),
        ];
        let runs = [
            settled("done", RunStatus::Succeeded, OLD),
            settled("fresh", RunStatus::Succeeded, NOW.0 - 10),
            settled("live", RunStatus::Running, 0),
        ];
        assert_eq!(
            names(&select_leftovers(
                &objects,
                &runs,
                NOW,
                GRACE,
                10,
                none_live()
            )),
            ["done-old"]
        );
    }

    #[test]
    fn candidate_runs_are_the_distinct_run_labels_of_managed_objects() {
        let mut unmanaged = pod("u", "unmanaged-run");
        unmanaged.labels.remove(MANAGED_BY);
        let objects = [
            pod("a", "r1"),
            pod("b", "r1"),
            pod("c", "r2"),
            obj(ManagedKind::Pod, "d", None),
            unmanaged,
        ];
        assert_eq!(
            candidate_runs(&objects),
            vec![RunId("r1".into()), RunId("r2".into())]
        );
    }
}
