//! Reading the recorded state into [`Facts`]: Postgres, the bucket, the kube
//! API and the watcher's records.

use std::collections::{HashMap, HashSet};

use futures::StreamExt as _;
use k8s_openapi::api::core::v1::{Pod, Secret, Service};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::api::{Api as KubeApi, ListParams};
use kube::ResourceExt as _;
use object_store::{path::Path as ObjPath, ObjectStoreExt as _};

use super::facts::{Facts, RunFileRow};
use crate::pods::PodRecord;
use crate::rows::{AttemptRow, EventRow, LiveObject, PackRow, RunRow, SnapshotCheck, StepRow};
use crate::scenario::Scenario;
use crate::time::now_ms;

/// The label the executor puts on every object of a Run.
const RUN_LABEL: &str = "scarab.io/run";

/// A pack member's byte range: (pack key, offset, length).
type RangeKey = (String, i64, i64);

pub struct Sources<'a> {
    /// `kill-tailer` reads each Run's log through it (LG3).
    pub api: &'a crate::env::Api,
    pub pg: &'a sqlx::PgPool,
    pub bucket: &'a object_store::aws::AmazonS3,
    pub kube: kube::Client,
    /// Where step Pods, their per-Pod Secrets, Services and NetworkPolicies
    /// live: the executor's namespace, not the release's.
    pub step_namespace: &'a str,
}

fn db_err(e: sqlx::Error) -> String {
    format!("postgres: {e}")
}

pub async fn gather(
    src: &Sources<'_>,
    scenario: &Scenario,
    pod_records: Vec<PodRecord>,
) -> Result<Facts, String> {
    let runs = &scenario.runs;
    // Only the scenario's own step Pods: the namespace also holds Pods of
    // earlier Runs and other modes.
    let pod_records = pod_records
        .into_iter()
        .filter(|r| r.pod.run.as_ref().is_none_or(|x| runs.contains(x)))
        .collect();
    let mut f = Facts {
        pod_records,
        quiesce_deadline_ms: scenario.quiesce_deadline_ms(),
        kind: Some(scenario.kind),
        faults: scenario.faults.clone(),
        expected_runs: scenario.workload.runs as usize,
        cache: scenario.cache.clone(),
        ..Default::default()
    };
    if let Some(p) = &scenario.logs {
        f.logs = Some(crate::probes::logs::gather(src.pg, src.bucket, src.api, runs, p).await?);
    }

    for (id, status, creating) in sqlx::query_as::<_, (String, String, bool)>(
        "SELECT id, status, creating FROM runs WHERE id = ANY($1)",
    )
    .bind(runs)
    .fetch_all(src.pg)
    .await
    .map_err(db_err)?
    {
        f.runs.push(RunRow {
            id,
            status,
            creating,
        });
    }
    for id in runs {
        if !f.runs.iter().any(|r| &r.id == id) {
            f.runs.push(RunRow {
                id: id.clone(),
                status: "missing".into(),
                creating: false,
            });
        }
    }
    for (run, seq, at, payload) in sqlx::query_as::<_, (String, i64, i64, serde_json::Value)>(
        "SELECT run_id, seq, at, payload FROM events WHERE run_id = ANY($1) ORDER BY run_id, seq",
    )
    .bind(runs)
    .fetch_all(src.pg)
    .await
    .map_err(db_err)?
    {
        f.events.push(EventRow {
            run,
            seq,
            at,
            payload,
        });
    }
    f.attempts = attempt_rows(src.pg, runs).await?;
    for (run, step, status, output_snapshot, evidence_attempt) in
        sqlx::query_as::<_, (String, String, String, Option<String>, Option<String>)>(
            "SELECT run_id, step_id, status, output_snapshot, evidence_attempt FROM step_runs WHERE run_id = ANY($1)",
        )
        .bind(runs)
        .fetch_all(src.pg)
        .await
        .map_err(db_err)?
    {
        f.steps.push(StepRow {
            run,
            step,
            status,
            output_snapshot,
            evidence_attempt,
        });
    }

    f.launch_claimers = sqlx::query_scalar::<_, String>(
        "SELECT DISTINCT claimed_by FROM outbox WHERE run_id = ANY($1) AND kind = $2 AND claimed_by IS NOT NULL",
    )
    .bind(runs)
    .bind(crate::servers::LAUNCH_STEP)
    .fetch_all(src.pg)
    .await
    .map_err(db_err)?
    .into_iter()
    .collect();

    f.run_files = run_file_rows(src.pg, runs).await?;

    let fences = scenario_fences(&f.attempts, &f.run_files);
    f.recorded_fences = sqlx::query_scalar::<_, String>(
        "SELECT fence_key FROM depot_drain_records WHERE fence_key = ANY($1)",
    )
    .bind(&fences)
    .fetch_all(src.pg)
    .await
    .map_err(db_err)?
    .into_iter()
    .collect();
    for (pack_key, fence_key, committed, created_at, bytes) in
        sqlx::query_as::<_, (String, String, bool, i64, i64)>(
            "SELECT pack_key, fence_key, committed, created_at, bytes FROM depot_packs WHERE fence_key = ANY($1)",
        )
        .bind(&fences)
        .fetch_all(src.pg)
        .await
        .map_err(db_err)?
    {
        let object = match src.bucket.head(&ObjPath::from(pack_key.as_str())).await {
            Ok(meta) => Ok(meta.size),
            Err(e) => Err(e.to_string()),
        };
        f.packs.push(PackRow {
            pack_key,
            fence_key,
            committed,
            created_at,
            bytes,
            object,
        });
    }

    let mut verified: HashMap<RangeKey, Result<(), String>> = HashMap::new();
    for (run, step, attempt, root) in snapshot_roots(&f.attempts, &f.steps, &f.run_files) {
        let check = walk_snapshot(src, &run, &step, &attempt, &root, &mut verified).await?;
        f.snapshots.push(check);
    }

    // I8: what still exists for the scenario's Runs.
    let pods_api: KubeApi<Pod> = KubeApi::namespaced(src.kube.clone(), src.step_namespace);
    let all_pods = pods_api
        .list(&ListParams::default())
        .await
        .map_err(|e| format!("list pods: {e}"))?;
    let scenario_runs: HashSet<&str> = runs.iter().map(String::as_str).collect();
    let mut scenario_pod_names = HashSet::new();
    for r in &f.pod_records {
        if r.pod
            .run
            .as_deref()
            .is_some_and(|x| scenario_runs.contains(x))
        {
            scenario_pod_names.insert(r.pod.name.clone());
        }
    }
    for p in &all_pods.items {
        let name = p.metadata.name.clone().unwrap_or_default();
        f.live_pod_names.insert(name.clone());
        let run = p
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(RUN_LABEL))
            .cloned();
        if run.as_deref().is_some_and(|x| scenario_runs.contains(x)) {
            f.live.push(LiveObject {
                kind: "Pod".into(),
                name,
                run,
                phase: p.status.as_ref().and_then(|s| s.phase.clone()),
            });
        }
    }
    let svcs: KubeApi<Service> = KubeApi::namespaced(src.kube.clone(), src.step_namespace);
    let nps: KubeApi<NetworkPolicy> = KubeApi::namespaced(src.kube.clone(), src.step_namespace);
    for (kind, of_runs) in [
        ("Service", labelled(&svcs, runs).await?),
        ("NetworkPolicy", labelled(&nps, runs).await?),
    ] {
        f.live
            .extend(of_runs.into_iter().map(|(run, name)| LiveObject {
                kind: kind.into(),
                name,
                run: Some(run),
                phase: None,
            }));
    }
    // Per-Pod workspace Secrets (`<pod>-workspace`, owned by the Pod): one
    // whose Pod is gone has outlived it.
    let secrets: KubeApi<Secret> = KubeApi::namespaced(src.kube.clone(), src.step_namespace);
    for s in secrets
        .list(&ListParams::default())
        .await
        .map_err(|e| format!("list secrets: {e}"))?
        .items
    {
        let name = s.metadata.name.unwrap_or_default();
        if let Some(pod) = name.strip_suffix("-workspace") {
            if scenario_pod_names.contains(pod) && !f.live_pod_names.contains(pod) {
                f.live.push(LiveObject {
                    kind: "Secret".into(),
                    name,
                    run: None,
                    phase: None,
                });
            }
        }
    }
    f.now_ms = now_ms();
    Ok(f)
}

/// The objects of `api` that carry the label of one of `runs`, as (Run, name).
pub(crate) async fn labelled<K>(
    api: &KubeApi<K>,
    runs: &[String],
) -> Result<Vec<(String, String)>, String>
where
    K: kube::Resource + Clone + std::fmt::Debug + serde::de::DeserializeOwned,
{
    let list = api
        .list(&ListParams::default().labels(RUN_LABEL))
        .await
        .map_err(|e| format!("list {}: {e}", api.resource_url()))?;
    Ok(list
        .items
        .into_iter()
        .filter_map(|o| {
            let run = o.labels().get(RUN_LABEL).filter(|r| runs.contains(r))?;
            Some((run.clone(), o.name_any()))
        })
        .collect())
}

async fn attempt_rows(pg: &sqlx::PgPool, runs: &[String]) -> Result<Vec<AttemptRow>, String> {
    let rows = sqlx::query_as::<_, (String, String, String, Option<String>, Option<String>)>(
        "SELECT run_id, step_id, attempt_id, outcome, output_snapshot FROM attempts WHERE run_id = ANY($1)",
    )
    .bind(runs)
    .fetch_all(pg)
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(
            |(run, step, attempt, outcome, output_snapshot)| AttemptRow {
                run,
                step,
                attempt,
                outcome,
                output_snapshot,
            },
        )
        .collect())
}

async fn run_file_rows(pg: &sqlx::PgPool, runs: &[String]) -> Result<Vec<RunFileRow>, String> {
    let rows = sqlx::query_as::<_, (String, String, String, String)>(
        "SELECT run_id, param, path, root FROM run_file_inputs WHERE run_id = ANY($1)",
    )
    .bind(runs)
    .fetch_all(pg)
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(|(run, param, path, root)| RunFileRow {
            run,
            param,
            path,
            root,
        })
        .collect())
}

/// The uncommitted packs of `runs` whose fence has a drain record, as (pack
/// key, `created_at`): what I10 fails once they are past the linger.
pub(crate) async fn uncommitted_recorded_packs(
    pg: &sqlx::PgPool,
    runs: &[String],
) -> Result<Vec<(String, i64)>, String> {
    let attempts = attempt_rows(pg, runs).await?;
    let run_files = run_file_rows(pg, runs).await?;
    sqlx::query_as(
        "SELECT p.pack_key, p.created_at FROM depot_packs p
          WHERE p.fence_key = ANY($1) AND NOT p.committed
            AND EXISTS (SELECT 1 FROM depot_drain_records r WHERE r.fence_key = p.fence_key)",
    )
    .bind(scenario_fences(&attempts, &run_files))
    .fetch_all(pg)
    .await
    .map_err(db_err)
}

#[derive(Debug, Clone)]
struct MemberRow {
    kind: String,
    pack_key: String,
    offset: i64,
    len: i64,
    fence_key: String,
    committed: bool,
}

/// Every pack row of one address, of either kind: [`pick`] says which count.
async fn members(pg: &sqlx::PgPool, hex: &str) -> Result<Vec<MemberRow>, String> {
    let rows = sqlx::query_as::<_, (String, String, i64, i64, String, bool)>(
        "SELECT m.kind, m.pack_key, m.byte_offset, m.byte_len, p.fence_key, p.committed \
         FROM depot_pack_members m JOIN depot_packs p ON p.pack_key = m.pack_key \
         WHERE m.address = $1",
    )
    .bind(scarab_storage::tagged_address(
        scarab_storage::HashAlgo::Sha256,
        hex,
    ))
    .fetch_all(pg)
    .await
    .map_err(db_err)?;
    Ok(rows
        .into_iter()
        .map(
            |(kind, pack_key, offset, len, fence_key, committed)| MemberRow {
                kind,
                pack_key,
                offset,
                len,
                fence_key,
                committed,
            },
        )
        .collect())
}

async fn read_member(
    bucket: &object_store::aws::AmazonS3,
    m: &MemberRow,
) -> Result<Vec<u8>, String> {
    let (off, len) = (
        u64::try_from(m.offset).map_err(|e| e.to_string())?,
        u64::try_from(m.len).map_err(|e| e.to_string())?,
    );
    bucket
        .get_range(&ObjPath::from(m.pack_key.as_str()), off..off + len)
        .await
        .map(|b| b.to_vec())
        .map_err(|e| format!("GET {}[{off}..+{len}]: {e}", m.pack_key))
}

/// Pick the committed member this snapshot stands on: one in its own fence's
/// pack, or one of the asked kind in a fence it has a borrow edge to (git-bug
/// ec294b7). An own row counts whatever its kind: a pack has one row per
/// address, so a file whose bytes are `[]` beside an empty directory is there
/// as one of the two. The Depot's `claim_closure` has the same rule.
fn pick<'m>(
    rows: &'m [MemberRow],
    kind: &str,
    own: &str,
    borrows: &HashSet<String>,
) -> Result<&'m MemberRow, String> {
    let committed: Vec<&MemberRow> = rows.iter().filter(|m| m.committed).collect();
    if committed.is_empty() {
        return Err(if rows.is_empty() {
            "in no pack".into()
        } else {
            format!(
                "only in uncommitted packs {:?}",
                rows.iter().map(|m| &m.pack_key).collect::<Vec<_>>()
            )
        });
    }
    committed
        .iter()
        .find(|m| m.fence_key == own)
        .or_else(|| {
            committed
                .iter()
                .find(|m| m.kind == kind && borrows.contains(&m.fence_key))
        })
        .copied()
        .ok_or_else(|| {
            format!(
                "only in other fences' packs {:?} with no depot_fence_borrows edge from this \
                 fence to one that holds it as a {kind}",
                committed
                    .iter()
                    .map(|m| (&m.fence_key, &m.kind))
                    .collect::<Vec<_>>()
            )
        })
}

async fn walk_snapshot(
    src: &Sources<'_>,
    run: &str,
    step: &str,
    attempt: &str,
    root: &str,
    verified: &mut HashMap<RangeKey, Result<(), String>>,
) -> Result<SnapshotCheck, String> {
    let mut out = SnapshotCheck {
        run: run.into(),
        step: step.into(),
        attempt: attempt.into(),
        root: root.into(),
        ..Default::default()
    };
    let own = scarab_workspace_client::drain_fence_key(run, step, attempt);
    let borrows: HashSet<String> = sqlx::query_scalar::<_, String>(
        "SELECT owner_fence FROM depot_fence_borrows WHERE borrower_fence = $1",
    )
    .bind(&own)
    .fetch_all(src.pg)
    .await
    .map_err(db_err)?
    .into_iter()
    .collect();
    let root_hex = scarab_storage::parse_address(root)
        .map(|(_, h)| h.to_string())
        .unwrap_or_else(|_| root.to_string());

    // Trees first, one level at a time; blobs collected and read after.
    let mut trees = vec![root_hex];
    let mut seen = HashSet::new();
    let mut blobs: Vec<String> = Vec::new();
    while let Some(hex) = trees.pop() {
        if !seen.insert(format!("t{hex}")) {
            continue;
        }
        out.objects += 1;
        let rows = members(src.pg, &hex).await?;
        let m = match pick(&rows, "tree", &own, &borrows) {
            Ok(m) => m.clone(),
            Err(e) => {
                out.problems.push(format!("tree {hex} is {e}"));
                continue;
            }
        };
        let bytes = match read_member(src.bucket, &m).await {
            Ok(b) => b,
            Err(e) => {
                out.problems.push(format!("tree {hex}: {e}"));
                continue;
            }
        };
        if scarab_storage::sha256_hex(&bytes) != hex {
            out.problems.push(format!(
                "tree {hex}: bytes at {}[{}..+{}] hash to something else",
                m.pack_key, m.offset, m.len
            ));
            continue;
        }
        out.bytes += bytes.len() as u64;
        let entries: Vec<scarab_storage::TreeEntry> = match serde_json::from_slice(&bytes) {
            Ok(e) => e,
            Err(e) => {
                out.problems.push(format!("tree {hex} does not parse: {e}"));
                continue;
            }
        };
        for e in entries {
            match e.target {
                scarab_storage::TreeTarget::Tree(t) => trees.push(t.0),
                scarab_storage::TreeTarget::Blob(b) => {
                    if seen.insert(format!("b{}", b.0)) {
                        blobs.push(b.0)
                    }
                }
            }
        }
    }
    let mut picked = Vec::new();
    for hex in blobs {
        out.objects += 1;
        let rows = members(src.pg, &hex).await?;
        match pick(&rows, "blob", &own, &borrows) {
            Ok(m) => picked.push((hex, m.clone())),
            Err(e) => out.problems.push(format!("blob {hex} is {e}")),
        }
    }
    // Read every blob range back and hash it, eight at a time; a range read
    // for an earlier snapshot is not read again.
    let todo: Vec<(String, MemberRow)> = picked
        .iter()
        .filter(|(_, m)| !verified.contains_key(&(m.pack_key.clone(), m.offset, m.len)))
        .cloned()
        .collect();
    let results: Vec<(RangeKey, Result<(), String>, u64)> = futures::stream::iter(todo)
        .map(|(hex, m)| async move {
            let key = (m.pack_key.clone(), m.offset, m.len);
            match read_member(src.bucket, &m).await {
                Ok(b) if scarab_storage::sha256_hex(&b) == hex => (key, Ok(()), b.len() as u64),
                Ok(_) => (
                    key,
                    Err(format!(
                        "blob {hex}: bytes at {}[{}..+{}] hash to something else",
                        m.pack_key, m.offset, m.len
                    )),
                    0,
                ),
                Err(e) => (key, Err(format!("blob {hex}: {e}")), 0),
            }
        })
        .buffer_unordered(8)
        .collect()
        .await;
    for (key, res, n) in results {
        out.bytes += n;
        verified.insert(key, res);
    }
    for (_, m) in &picked {
        if let Some(Err(e)) = verified.get(&(m.pack_key.clone(), m.offset, m.len)) {
            out.problems.push(e.clone());
        }
    }
    Ok(out)
}

/// Every fence the scenario could have drained into: each Attempt's, and
/// each Run-level file's (attempt `""`). I10 reads the drain records and
/// packs of these.
fn scenario_fences(attempts: &[AttemptRow], run_files: &[RunFileRow]) -> Vec<String> {
    attempts
        .iter()
        .map(|a| scarab_workspace_client::drain_fence_key(&a.run, &a.step, &a.attempt))
        .chain(run_files.iter().map(|r| {
            scarab_workspace_client::drain_fence_key(
                &r.run,
                &r.fence_step(),
                scarab_workspace_client::RUN_FILE_FENCE_ATTEMPT,
            )
        }))
        .collect()
}

/// The roots I4 walks, as (run, fence step, fence attempt, root): every
/// green Attempt's snapshot, each Step's evidence snapshot, and every
/// Run-level file root, without repeats.
fn snapshot_roots(
    attempts: &[AttemptRow],
    steps: &[StepRow],
    run_files: &[RunFileRow],
) -> Vec<(String, String, String, String)> {
    let mut roots: Vec<(String, String, String, String)> = Vec::new();
    let mut push = |key: (String, String, String, String)| {
        if !roots.contains(&key) {
            roots.push(key);
        }
    };
    for a in attempts {
        if a.outcome.as_deref() == Some("succeeded") {
            if let Some(root) = &a.output_snapshot {
                push((
                    a.run.clone(),
                    a.step.clone(),
                    a.attempt.clone(),
                    root.clone(),
                ));
            }
        }
    }
    for s in steps {
        if let (Some(root), Some(att)) = (&s.output_snapshot, &s.evidence_attempt) {
            push((s.run.clone(), s.step.clone(), att.clone(), root.clone()));
        }
    }
    for r in run_files {
        push((
            r.run.clone(),
            r.fence_step(),
            scarab_workspace_client::RUN_FILE_FENCE_ATTEMPT.to_string(),
            r.root.clone(),
        ));
    }
    roots
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_prefers_own_fence_then_borrows() {
        let row = |kind: &str, fence: &str, committed: bool| MemberRow {
            kind: kind.into(),
            pack_key: format!("packs/{fence}/p"),
            offset: 0,
            len: 1,
            fence_key: fence.into(),
            committed,
        };
        let none = HashSet::new();
        let b: HashSet<String> = ["x".to_string()].into();
        let blob = |rows: &[MemberRow], borrows: &HashSet<String>| {
            pick(rows, "blob", "own", borrows).map(|m| m.fence_key.clone())
        };
        assert!(blob(&[], &none).unwrap_err().contains("no pack"));
        assert!(blob(&[row("blob", "own", false)], &none)
            .unwrap_err()
            .contains("uncommitted"));
        let both = [row("blob", "x", true), row("blob", "own", true)];
        assert_eq!(blob(&both, &b).unwrap(), "own");
        assert!(blob(&[row("blob", "x", true)], &none)
            .unwrap_err()
            .contains("borrows"));
        assert_eq!(blob(&[row("blob", "x", true)], &b).unwrap(), "x");
        // The other kind counts in the own pack, not in an owner's.
        assert_eq!(blob(&[row("tree", "own", true)], &none).unwrap(), "own");
        assert!(blob(&[row("tree", "x", true)], &b)
            .unwrap_err()
            .contains("as a blob"));
    }

    fn attempt(step: &str, attempt: &str, outcome: &str, root: Option<&str>) -> AttemptRow {
        AttemptRow {
            run: "r1".into(),
            step: step.into(),
            attempt: attempt.into(),
            outcome: Some(outcome.into()),
            output_snapshot: root.map(Into::into),
        }
    }

    fn file(param: &str, path: &str, root: &str) -> RunFileRow {
        RunFileRow {
            run: "r1".into(),
            param: param.into(),
            path: path.into(),
            root: root.into(),
        }
    }

    /// A Run-level file adds its fence, attempt `""`, to the fences I10
    /// reads, and its root, under that fence, to the roots I4 walks; an
    /// Attempt's fence and root are as before.
    /// Kills: a gather that collects fences or roots from Attempts only (a
    /// lost file root would pass I4, and a stuck staging pack of its fence
    /// would pass I10), or that keys the file's fence with an Attempt's
    /// attempt id.
    #[test]
    fn scenario_fences_and_roots_include_run_level_files() {
        let attempts = vec![
            attempt("build", "a1", "succeeded", Some("t-build")),
            attempt("test", "a1", "failed", None),
        ];
        let files = vec![file("notes", "notes/release.md", "t-notes")];
        let fence = |step: &str, attempt: &str| {
            scarab_workspace_client::drain_fence_key("r1", step, attempt)
        };
        let step = "param:notes@notes/release.md";
        assert_eq!(
            scenario_fences(&attempts, &files),
            vec![fence("build", "a1"), fence("test", "a1"), fence(step, "")]
        );
        assert_eq!(scenario_fences(&attempts, &[]).len(), 2);

        let key = |step: &str, attempt: &str, root: &str| {
            (
                "r1".to_string(),
                step.to_string(),
                attempt.to_string(),
                root.to_string(),
            )
        };
        assert_eq!(
            snapshot_roots(&attempts, &[], &files),
            vec![key("build", "a1", "t-build"), key(step, "", "t-notes")]
        );
    }
}
