//! Driving a finished step Pod's workspace: running the drain, recording its
//! result on the Pod, and harvesting artifacts.

use super::K8sExecutor;
use crate::drain::{
    classify_drain, depot_full_evidence, depot_full_mark, drain_failure_verdict,
    evidence_lost_cause, pod_fence, select_drain_anchor, DrainDecision, DrainVerdict, DriveErr,
    DEPOT_WARM_FULL_CAUSE,
};
use crate::names::{
    pod_name_for, ANNOTATION_ARTIFACTS, ANNOTATION_ARTIFACT_GLOBS, ANNOTATION_CACHE_DIRS,
    ANNOTATION_CACHE_ROOTS, ANNOTATION_FILE_INPUTS, ANNOTATION_WS_DRAIN_DEPOT_FULL,
    ANNOTATION_WS_DRAIN_FIRST_FAILURE, ANNOTATION_WS_IDENTITY, ANNOTATION_WS_OUTPUTS,
    ANNOTATION_WS_ROOT, WORKSPACE_EGRESS_CONTAINER,
};
use crate::pod::workspace::{EGRESS_RELEASE_CMD, HARVEST_ARTIFACTS_CMD};
use crate::status::settle::{artifact_harvest_owed, init_container_running, step_terminated_exit};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, Patch, PatchParams};
use scarab_engine::FileInputRoot;

/// Whether `pod`'s step exited 0 and its workspace snapshot is not recorded.
fn snapshot_owed(pod: &Pod) -> bool {
    let recorded = pod
        .metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION_WS_ROOT))
        .is_some_and(|root| !root.is_empty());
    step_terminated_exit(pod) == Some(0) && !recorded
}

impl K8sExecutor {
    /// Drive the workspace lifecycle for `pod` (ADR-0029/0045/0061). **One**
    /// idempotent leg now, all state derived from the Pod itself:
    ///
    /// **Snapshot (drain)** — once the step container has terminated and the
    /// egress sidecar is still holding the Pod open, exec `scarab-wsfetch
    /// drain` in that sidecar (successful steps only). The helper ingests
    /// `/workspace` WARM-first into the Depot from inside the Pod (per-file
    /// merkle dedup — unchanged blobs upload nothing), prunes to the authored
    /// `outputs:`, computes the content identity, and POSTs a **drain record**
    /// to the Depot — the rendezvous this side then reads. Classification is
    /// RECORD-FIRST: the record on the Depot is the truth, the exec's exit
    /// code only a hint for when there is no record. A success record already
    /// MEANS durable (ADR-0067 part 4: the Depot commits the drain's packs
    /// and their index rows strictly before storing it), so on one this leg
    /// patches the root onto the Pod as an annotation, harvests the artifacts
    /// of record (EVERY terminated step, whatever its exit code — a28a173),
    /// and releases the sidecar. No workspace byte crosses the control plane
    /// any more: it exchanges root hashes and a record.
    ///
    /// # The feed leg used to be here, and is gone (ADR-0061 s3-feed)
    ///
    /// It materialised every input into a control-plane tempdir, tarred it, and
    /// streamed the tar into a `busybox` doorstop over `kubectl exec`. The
    /// fetcher init container ([`WorkspaceFetch`]) does it inside the Pod now, so
    /// this function's only remaining involvement in the feed is *nothing* —
    /// there is no marker to touch and no barrier to release. Three things
    /// improved, and only one of them is speed:
    ///
    /// - bulk data no longer crosses the **API server** (structural);
    /// - the control plane no longer writes then re-reads the whole workspace
    ///   through its page cache — s2 measured that tmpdir round-trip *growing* to
    ///   ~4.7 s as the CAS leg got faster, so it had to be removed rather than
    ///   accelerated;
    /// - a **partial** tree can no longer be published on the FEED side (git-bug
    ///   `a3e7845`): a failed fetch fails the init container and the Step never
    ///   runs. The drain side had the same hole and it was NOT closed by deleting
    ///   the feed — see below.
    ///
    /// s0 priced the deleted tunnel at 4–15% of a Step boundary, so this is not
    /// sold as a performance win. It is the prerequisite for lazy materialisation,
    /// which is.
    ///
    /// The **drain** tunnel is gone too (ADR-0061 s3-drain): the third `exec`
    /// tar inside [`harvest_artifacts`](Self::harvest_artifacts) is the LAST
    /// one, kept deliberately — artifacts ride an independent store with an
    /// independent lifecycle, and moving them onto the Depot is a follow-up
    /// ticket ("artifacts ride the Depot"), not this slice. The framing
    /// machinery ([`exec_capture_stdout`](Self::exec_capture_stdout)) survives
    /// for that one caller: a `tar` cut short is a withheld verdict rather
    /// than a green Attempt over a partial artifact index.
    ///
    /// `false` when all of it is recorded and the sidecar could not be told to
    /// stop. It has stopped already, or it is to be told again.
    pub(crate) async fn drive_workspace(
        &self,
        pods: &Api<Pod>,
        pod: &Pod,
    ) -> Result<bool, DriveErr> {
        let name = pod.metadata.name.clone().ok_or("pod has no name")?;
        let annotations = pod.metadata.annotations.clone().unwrap_or_default();
        // No "is this a workspace Pod?" guard here any more, and that is the
        // untangling git-bug 7f05f39 asked for. It used to be
        // `annotations.contains(ANNOTATION_WS_INPUTS)`, which conflated two
        // different questions — "is this a workspace Pod" (annotation *present*,
        // inserted even when empty) and "does it need a feed" (annotation
        // *non-empty*). The drain leg below already asks the only question that
        // matters, and asks it of the Pod's own containers rather than of an
        // annotation: a non-workspace Pod has no egress sidecar, so every branch
        // below is a no-op for it. `ANNOTATION_WS_INPUTS` is now written only
        // when there ARE inputs, and is evidence rather than control flow.

        // --- The one leg: snapshot after the step exits. --------------------
        let step_exit = step_terminated_exit(pod);
        if let Some(exit) = step_exit {
            if init_container_running(pod, WORKSPACE_EGRESS_CONTAINER) {
                if snapshot_owed(pod) {
                    // Per-path publishing (ADR-0007): the authored `outputs:`
                    // globs ride the Pod annotation, and the annotation is the
                    // truth — the argv handed to the helper below is only the
                    // TRANSPORT of that truth, so an adopted Pod drains
                    // identically after a control-plane restart. A declared
                    // path the step did not produce is a permanent contract
                    // violation, never a narrower publish.
                    let declared: Vec<String> = annotations
                        .get(ANNOTATION_WS_OUTPUTS)
                        .map(|csv| {
                            csv.split(',')
                                .map(str::trim)
                                .filter(|p| !p.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    // Cache dirs (ADR-0065 s1) ride their own annotation the
                    // same way: the drain excludes them from the published
                    // root and reports each present dir's subtree root.
                    let cache_dirs: Vec<String> = annotations
                        .get(ANNOTATION_CACHE_DIRS)
                        .map(|csv| {
                            csv.split(',')
                                .map(str::trim)
                                .filter(|p| !p.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    // The Run's file inputs (ADR 0096 §4) ride their own
                    // annotation the same way: at each path the drain
                    // publishes what the Step inherited, never the file. A
                    // value that does not parse is skew; draining without the
                    // flags would publish the file, so fail closed.
                    let inherited_paths =
                        inherited_paths(&annotations).map_err(DriveErr::OutputContract)?;
                    // ADR-0061 s3-drain: the Depot is the drain's rendezvous —
                    // the helper ingests to it and posts its record there, and
                    // this side reads the record back. No Depot handle means
                    // the drain structurally cannot happen, and that is a
                    // deployment configuration fact, not weather: fail as
                    // Config, promptly, never as a retry loop.
                    let Some(depot) = &self.workspace_depot else {
                        return Err(DriveErr::OutputContract(
                            "workspace drain requires the workspace service (Depot): \
                             the in-Pod helper ingests /workspace to it and posts its \
                             drain record there (ADR-0061 s3-drain). Configure \
                             SCARAB_WORKSPACE_URL / SCARAB_WORKSPACE_TOKEN_SECRET."
                                .to_string(),
                        ));
                    };
                    // The fence, verbatim off the step container's env — the
                    // SAME strings the workspace token was minted with, so the
                    // record GET below asks for exactly the fence the helper's
                    // token claimed. (The Pod labels are sanitized and must
                    // not be used for this.)
                    let Some(fence) = pod_fence(pod) else {
                        return Err(DriveErr::OutputContract(
                            "workspace pod carries no fence env (SCARAB_RUN/STEP/ATTEMPT) \
                             on its step container — probable control-plane/pod skew"
                                .to_string(),
                        ));
                    };
                    let (run, step_id, attempt) = &fence;
                    // The drain itself, in-Pod (ADR-0061 s3-drain): argv in,
                    // exit code out. The helper walks /workspace where it
                    // lives, `/have`-dedups against the Depot, prunes and
                    // folds the content identity in-process, and POSTs its
                    // DrainRecord LAST — so a record's existence implies the
                    // ingest completed.
                    let t_leg = std::time::Instant::now();
                    let (exec_outcome, helper_line) = self
                        .exec_drain(pods, &name, &declared, &cache_dirs, &inherited_paths)
                        .await;
                    let exec_drain_ms = t_leg.elapsed().as_millis();
                    // RECORD-FIRST classification: the record on the Depot is
                    // the truth about what the drain did; the exec outcome is
                    // only a hint for when there is no record (an exec status
                    // frame is torn down with its container — see
                    // `exec_with_stdin` — so "the exec looked bad" must never
                    // override "the record says it worked").
                    let record = match depot.drain_record(run, step_id, attempt).await {
                        Ok(record) => record,
                        Err(e) => {
                            let depot_full = depot_full_evidence(false, &exec_outcome);
                            return Err(self
                                .drain_failure(
                                    pods,
                                    &fence,
                                    &annotations,
                                    format!("drain record fetch: {e}"),
                                    depot_full,
                                )
                                .await);
                        }
                    };
                    let rec = match classify_drain(record.as_ref(), &exec_outcome) {
                        DrainDecision::Publish => {
                            record.as_ref().expect("Publish implies a success record")
                        }
                        // Permanent and author-fixable (ADR-0007 fail-closed):
                        // the helper's record carries the detail.
                        DrainDecision::OutputContract(detail) => {
                            return Err(DriveErr::OutputContract(detail))
                        }
                        // Permanent and operator-fixable: an image/control-plane
                        // skew (an egress image without the helper) must fail
                        // the Attempt as Config NOW — an old busybox image
                        // cannot be allowed to wedge the step to its budget.
                        DrainDecision::FatalConfig(cause) => {
                            tracing::error!(
                                pod = %name, %run, step = %step_id, %attempt,
                                exec = ?exec_outcome, helper = ?helper_line,
                                "workspace drain: the egress container did not run the helper"
                            );
                            return Err(DriveErr::OutputContract(cause));
                        }
                        // The Depot is full: re-driven like any transient
                        // failure, and marked on the Pod, so a snapshot lost
                        // to the sidecar's grace period names the full
                        // Depot (git-bug 6daae1d).
                        DrainDecision::DepotWarmFull => {
                            return Err(self
                                .drain_failure(
                                    pods,
                                    &fence,
                                    &annotations,
                                    DEPOT_WARM_FULL_CAUSE.to_string(),
                                    Some(true),
                                )
                                .await);
                        }
                        DrainDecision::Transient(cause) => {
                            // With no record, the helper's own last line is
                            // the only account of why (which 422, which POST
                            // error); keep it in the cause.
                            let cause = match (&record, &helper_line) {
                                (None, Some(line)) => format!("{cause}; the helper said: {line}"),
                                _ => cause,
                            };
                            return Err(self
                                .drain_failure(
                                    pods,
                                    &fence,
                                    &annotations,
                                    cause,
                                    depot_full_evidence(record.is_some(), &exec_outcome),
                                )
                                .await);
                        }
                    };
                    // Two coordinates leave this leg (ADR-0061 s8), both now
                    // computed in-Pod and carried by the record: the published
                    // ROOT (pruned to `outputs:` when declared — the effective
                    // root is `pruned_root` else `root`, the same rule the
                    // Depot validated the record's closure against), and its
                    // content IDENTITY. When a prune happened, the UNPRUNED
                    // remainder is deliberately cache-only: warm, evictable,
                    // NOT durable evidence (ADR-0067 part 6; only the
                    // published root's closure is packed and guaranteed).
                    let published = scarab_storage::TreeHash(
                        rec.pruned_root.clone().unwrap_or_else(|| rec.root.clone()),
                    );
                    let identity: Option<String> = rec.identity.clone();
                    // There is NO flush leg any more (ADR-0067 part 4): the
                    // drain record's 200 already meant the published closure
                    // was packed durable and its index transaction committed
                    // — the Depot refuses the record otherwise — so the
                    // record read above IS the durability gate, and the
                    // annotation patch below may run immediately.
                    //
                    // Record these on the Pod BEFORE releasing the sidecar:
                    // output()/output_identity() read them durably across
                    // control-plane restarts. One patch, so a crash between
                    // them cannot leave a root whose content nobody can
                    // compare. The root annotation is the durable claim
                    // `output()` reports, and the drain record it came from
                    // was only stored after the packs landed.
                    let mut annotation_patch = serde_json::Map::new();
                    annotation_patch.insert(
                        ANNOTATION_WS_ROOT.to_string(),
                        serde_json::Value::String(published.0.clone()),
                    );
                    annotation_patch.insert(
                        ANNOTATION_WS_IDENTITY.to_string(),
                        serde_json::Value::String(identity.unwrap_or_default()),
                    );
                    // Cache saves (ADR-0065 s1): the drain's dir → subtree-
                    // root map, in the SAME patch as the root so a crash
                    // cannot record an output without its saves (or vice
                    // versa). The Depot already ledger-verified every root
                    // in this map before accepting the record.
                    if !rec.cache_roots.is_empty() {
                        if let Ok(json) = serde_json::to_string(&rec.cache_roots) {
                            annotation_patch.insert(
                                ANNOTATION_CACHE_ROOTS.to_string(),
                                serde_json::Value::String(json),
                            );
                        }
                    }
                    let patch = serde_json::json!({
                        "metadata": { "annotations": annotation_patch }
                    });
                    pods.patch(&name, &PatchParams::default(), &Patch::Merge(&patch))
                        .await
                        .map_err(|e| format!("annotate root: {e}"))?;
                    // The drain made it: whatever transient laps preceded it,
                    // the escalation clock is over — drop the in-process
                    // fallback anchor so the map only ever holds live fences.
                    self.forget_drain_anchor(&name);
                    // ws-timing v2 (ADR-0061 s3-drain). CP-side clocks:
                    // `exec_drain_ms` (the whole in-Pod helper run, wall
                    // clock) and `total_ms`. Everything else —
                    // files, tree_bytes, blobs_uploaded, bytes_uploaded,
                    // have_hits, ingest_ms, prune_ms — comes off the helper's
                    // DrainRecord, measured where the work now happens.
                    // `tar_bytes`, `tar_unpack_ms` and `walk_ms` DIED with the
                    // tunnel: there is no tar, no CP tempdir and no CP walk any
                    // more. The s1 win this line evidences is control-plane
                    // RAM — the old path buffered the entire workspace tar in
                    // a CP Vec and unpacked it into a CP tempdir per drain —
                    // not a measured latency claim.
                    tracing::info!(
                        pod = %name,
                        leg = "drain",
                        files = rec.files,
                        tree_bytes = rec.tree_bytes,
                        blobs_uploaded = rec.blobs_uploaded,
                        bytes_uploaded = rec.bytes_uploaded,
                        have_hits = rec.have_hits,
                        ingest_ms = rec.ingest_ms,
                        prune_ms = rec.prune_ms,
                        exec_drain_ms,
                        outputs = declared.len(),
                        total_ms = t_leg.elapsed().as_millis(),
                        "ws-timing"
                    );
                }
                // Harvest artifacts of record (ADR-0052): everything the
                // step wrote to /scarab/artifacts, filtered by its authored
                // globs, uploaded as plain object blobs (NOT the CAS — an
                // independent lifecycle) and indexed on the Pod annotation.
                //
                // Unlike the snapshot above this runs for EVERY terminated step,
                // whatever its exit code (a28a173). A failing step's artifacts
                // are the ones a human most wants — the JUnit XML of the suite
                // that just went red, the crash log, the screenshot — and the
                // scheduler has always had an `ExecState::Failed` harvest branch
                // waiting for them ("often THE evidence", ADR-0056). Gating this
                // on `exit == 0` made that branch dead code on k8s and threw the
                // evidence away.
                //
                // The upload is a real, already-committed effect, so its INDEX
                // must be equally durable: a harvest error is TRANSIENT, exactly
                // like the workspace snapshot above, and returns before the
                // sidecar is released. That keeps the settle barrier closed, so
                // the next poll re-harvests (idempotent: same object keys, and
                // the annotation guard makes a completed harvest once-only) and
                // the terminal verdict — Succeeded (98ea804) or the step's own
                // Failed (a28a173) — stays withheld meanwhile (see `poll`).
                // Swallowing the error instead released the barrier and reported
                // a verdict with the blobs uploaded and NOTHING indexed.
                // Retries are bounded by the engine's step-timeout backstop.
                if let Some(store) = &self.artifact_store {
                    if artifact_harvest_owed(pod, true) {
                        let harvested = self
                            .harvest_artifacts(pods, pod, &name, store.as_ref())
                            .await;
                        if let Err(DriveErr::LargeCaptureBusy) = harvested {
                            return Err(DriveErr::LargeCaptureBusy);
                        }
                        if let Err(e) = harvested {
                            // A harvest error is EVIDENCE, never a verdict
                            // (a28a173). It is only ever `Transient` — never
                            // `OutputContract`/`InputMissing` — so it can never
                            // be reported as `Failed { class: Config | Infra }`
                            // and displace the step's own failure. The class is
                            // re-derived from the Pod's exit code on every poll,
                            // so a broken harvest can delay the report; it can
                            // never change what the step is reported to have done.
                            eprintln!(
                                "scarab-executor: artifact harvest failed for pod {name} \
                                 (step exit {exit}) — the step's own verdict is unchanged: {e}"
                            );
                            return Err(DriveErr::Transient(format!("artifact harvest: {e}")));
                        }
                    }
                } else if declared_artifact_globs(pod).is_some() {
                    // No artifact store: nothing the step wrote to
                    // /scarab/artifacts is published (git-bug 869e9e3, A1).
                    // A server always wires one; only a hand-built executor
                    // reaches this.
                    let (run, step, _) = pod_fence(pod).unwrap_or_default();
                    tracing::warn!(
                        run = %run,
                        step = %step,
                        pod = %name,
                        "the step declares `artifacts:`, and this executor has no artifact \
                         store, so none of them is published"
                    );
                }
                // Release the sidecar (idempotent): failed steps snapshot
                // nothing — their workspace is not an output (their artifacts,
                // harvested above, are).
                //
                // A refusal is not a failed poll: the poll before this one may
                // have released it already, with the Pod's status not yet
                // showing that it stopped. All that was owed is recorded on
                // the Pod by now. A failed poll waits out its launch claim
                // (30 s), and enough of them dead-letter the Run.
                if let Err(e) = self.release_egress_sidecar(pods, &name).await {
                    tracing::debug!(pod = %name, cause = %e, "the workspace sidecar was not released");
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    /// Whether [`drive_workspace`](Self::drive_workspace) has something of
    /// `pod` to save: its step exited, the egress sidecar still holds the
    /// workspace, and its snapshot or its artifacts are not recorded. Telling
    /// the sidecar to stop afterwards is no save.
    pub(crate) fn save_owed(&self, pod: &Pod) -> bool {
        init_container_running(pod, WORKSPACE_EGRESS_CONTAINER)
            && (snapshot_owed(pod) || artifact_harvest_owed(pod, self.artifact_store.is_some()))
    }

    /// Release the workspace egress sidecar: touch the marker its wait-loop —
    /// which deliberately ignores SIGTERM — is blocked on, so the container
    /// (and with it the Pod) can terminate. This is the ONE spelling of the
    /// release (ticket e10cf7e): every path that is done with a workspace Pod
    /// routes through here — `drive_workspace` after a settle, and `poll`'s
    /// terminal `OutputContract`/`EvidenceLost` arms, which bail out of
    /// `drive_workspace` BEFORE its release and used to strand the sidecar in
    /// its loop forever (Pod phase-Running, holding node resources and its
    /// emptyDir, matched by no reaper). Idempotent: touching an existing
    /// marker is a no-op, and a release that never lands leaves the sidecar
    /// running for the next poll to re-issue.
    pub(crate) async fn release_egress_sidecar(
        &self,
        pods: &Api<Pod>,
        name: &str,
    ) -> Result<(), String> {
        self.exec_with_stdin(
            pods,
            name,
            WORKSPACE_EGRESS_CONTAINER,
            EGRESS_RELEASE_CMD,
            Vec::new(),
        )
        .await
    }

    /// Classify a failed Depot drain leg (ingest / prune / record) and keep the
    /// escalation clock (ADR-0064 / ticket 4cf03d7). The decision itself is
    /// the pure [`drain_failure_verdict`]; this wrapper supplies its inputs —
    /// reading, and on the FIRST failure recording, the
    /// [`ANNOTATION_WS_DRAIN_FIRST_FAILURE`] anchor on the Pod (durable across
    /// control-plane restarts, so the outage clock neither resets nor is
    /// lost).
    ///
    /// ONLY these drain legs route here. Artifact-harvest failures keep their
    /// plain-`Transient` loop: an artifact-store blip must never escalate a
    /// step whose evidence IS durable into `EvidenceLost`.
    ///
    /// On a drain that eventually succeeds, the annotation is simply left
    /// behind: the root annotation gates re-entry to the drain leg, so no
    /// later poll ever consults the anchor again — stale-but-inert, and no
    /// cleanup patch is owed. (The IN-MEMORY fallback anchor, by contrast, IS
    /// cleaned up on success — see the end of the drain leg — because nothing
    /// garbage-collects process memory with the Pod.)
    async fn drain_failure(
        &self,
        pods: &Api<Pod>,
        fence: &(String, String, String),
        annotations: &std::collections::BTreeMap<String, String>,
        cause: String,
        depot_full: Option<bool>,
    ) -> DriveErr {
        let (run, step, attempt) = fence;
        // `pod_fence` gave the fence only for a Pod of this name.
        let name = pod_name_for(run, step, attempt);
        let name = name.as_str();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        // The annotation anchor comes FIRST (durable with the Pod across
        // control-plane restarts — authoritative whenever it is readable /
        // writable). Idempotent write, only if absent: a later failed drive
        // must observe the ORIGINAL clock, never restart it.
        //
        // The depot-full mark rides the same patch: set by a failure that is
        // a full Depot, removed by one that is not, so the lost-snapshot
        // verdict reads the LATEST failure's cause ([`depot_full_mark`]).
        let mark = depot_full_mark(annotations, depot_full);
        let annotation_anchor: Result<i64, String> = match annotations
            .get(ANNOTATION_WS_DRAIN_FIRST_FAILURE)
            .and_then(|v| v.parse::<i64>().ok())
        {
            Some(first) => {
                if let Some(mark) = mark {
                    let patch = serde_json::json!({
                        "metadata": { "annotations": {
                            ANNOTATION_WS_DRAIN_DEPOT_FULL: mark,
                        } }
                    });
                    // Best effort: a failed patch costs only the wording of
                    // a later lost-snapshot verdict; the next failure retries.
                    if let Err(e) = pods
                        .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
                        .await
                    {
                        tracing::warn!(pod = %name, error = %e, "could not update the depot-full mark");
                    }
                }
                Ok(first)
            }
            None => {
                let mut patched = serde_json::Map::new();
                patched.insert(
                    ANNOTATION_WS_DRAIN_FIRST_FAILURE.to_string(),
                    serde_json::Value::String(now_ms.to_string()),
                );
                if let Some(mark) = mark {
                    patched.insert(ANNOTATION_WS_DRAIN_DEPOT_FULL.to_string(), mark);
                }
                let patch = serde_json::json!({ "metadata": { "annotations": patched } });
                match pods
                    .patch(name, &PatchParams::default(), &Patch::Merge(&patch))
                    .await
                {
                    Ok(_) => Ok(now_ms),
                    // The anchor could be neither read (absent) nor written.
                    // One blip here is the same API-server weather as the
                    // drain failure itself and must not panic or force a
                    // premature verdict — but if this write fails on EVERY
                    // poll (revoked patch RBAC, broken admission webhook),
                    // "retry the write next poll" means the anchor NEVER
                    // exists and the verdict stays Transient until the
                    // step-budget timeout — the 4cf03d7 disguise. So the
                    // clock falls back to the in-process anchor below.
                    Err(e) => Err(e.to_string()),
                }
            }
        };
        let (first, anchor_err) = {
            let mut anchors = self
                .ws_drain_fallback_anchors
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            select_drain_anchor(annotation_anchor, &mut anchors, name, now_ms)
        };
        if let Some(e) = &anchor_err {
            eprintln!(
                "scarab-executor: could not record drain first-failure on pod \
                 {name} (using in-process fallback clock): {e}"
            );
        }
        match drain_failure_verdict(Some(first), now_ms) {
            DrainVerdict::Transient => DriveErr::Transient(cause),
            DrainVerdict::EvidenceLost => {
                self.forget_drain_anchor(name);
                // The attempt's cause is shown to everyone who can view the
                // Run, so the errors themselves are said here. An anchor that
                // could not be recorded points at RBAC or admission, not at
                // the Depot alone.
                tracing::error!(
                    pod = %name, %run, %step, %attempt, error = %cause,
                    anchor_error = ?anchor_err,
                    "workspace drain: gave up; the attempt fails and its workspace is lost"
                );
                DriveErr::EvidenceLost {
                    cause: evidence_lost_cause(depot_full).to_string(),
                }
            }
        }
    }

    /// Drop the in-process fallback anchor for a fence (keyed by its Pod
    /// name): called when its drain succeeds or its Attempt escalates to
    /// [`DriveErr::EvidenceLost`] — the two ways a fence's escalation clock
    /// ends. (An `OutputContract` exit can strand an entry; the 2×-window
    /// prune in [`select_drain_anchor`] mops those up — it runs on EVERY
    /// `drain_failure`, the annotation path included, so strays are collected
    /// even after RBAC heals and fallback inserts stop.)
    fn forget_drain_anchor(&self, name: &str) {
        self.ws_drain_fallback_anchors
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(name);
    }

    /// Tar `/scarab/artifacts` out of the egress container, filter by the
    /// step's authored globs, upload each file under its [`artifact_key`],
    /// and record the metadata on the Pod (ADR-0052).
    async fn harvest_artifacts(
        &self,
        pods: &Api<Pod>,
        pod: &Pod,
        name: &str,
        store: &dyn scarab_storage::ObjectStore,
    ) -> Result<(), DriveErr> {
        let run = pod
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get("scarab.io/run"))
            .cloned()
            .unwrap_or_default();
        let globs: Vec<String> = declared_artifact_globs(pod).unwrap_or_default();
        // ADR-0061 s3-drain: this is the LAST `exec` tar tunnel, kept on
        // purpose. The workspace drain rides the Depot now, but artifacts are
        // an independent store with an independent lifecycle, so their tunnel
        // (and the sentinel framing that keeps it honest) survives for THIS
        // caller only — it runs against the wsfetch-image egress container,
        // whose Dockerfile guarantees `sh`/`tar` for exactly this exec.
        // Follow-up ticket: "artifacts ride the Depot", at which point this
        // exec, `unpack_dir` and the framing machinery go together.
        let t_leg = std::time::Instant::now();
        // `|| true` used to swallow tar's exit status here — it existed for the
        // "no artifacts directory" case, and paid for it by making a tar that died
        // mid-stream indistinguishable from one that had nothing to say. The
        // absent-directory case is now asked explicitly, so the failure of a tar
        // that DID run propagates (git-bug `a3e7845`); an `if` with no `else` exits
        // 0, so the sentinel still lands when there is nothing to harvest.
        // The archive is in memory until its files are stored, and `_large`
        // is held as long for a large one.
        let Some((out, _large)) = self
            .exec_capture_stdout(
                pods,
                name,
                WORKSPACE_EGRESS_CONTAINER,
                HARVEST_ARTIFACTS_CMD,
            )
            .await?
        else {
            return Err(DriveErr::LargeCaptureBusy);
        };
        let exec_drain_ms = t_leg.elapsed().as_millis();
        let drain_tar_bytes = out.len() as u64;
        let tmp = tempfile::tempdir().map_err(|e| e.to_string())?;
        if !out.is_empty() {
            // …and the unpack error propagates too. It was `let _ =`, whose comment
            // ("an empty dir tars to nothing") describes a case the `is_empty`
            // guard above already handles — so the discard only ever hid a real
            // corrupt/truncated archive, and hid it in the leg that indexes a
            // failed step's ONLY evidence. A harvest error is transient by
            // construction (see the call site), so propagating it delays the
            // verdict; discarding it published an empty index as the truth.
            unpack_dir(&out, tmp.path())?;
        }

        let t_upload = std::time::Instant::now();
        let mut uploaded_bytes: u64 = 0;
        let mut metas: Vec<scarab_engine::ArtifactMeta> = Vec::new();
        let mut stack = vec![tmp.path().to_path_buf()];
        while let Some(dir) = stack.pop() {
            let entries = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
            for entry in entries {
                let entry = entry.map_err(|e| e.to_string())?;
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                    continue;
                }
                let rel = path
                    .strip_prefix(tmp.path())
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .into_owned();
                if !globs.is_empty()
                    && !globs
                        .iter()
                        .any(|g| scarab_engine::artifact_glob_matches(g, &rel))
                {
                    continue;
                }
                // An unreadable entry (a broken symlink the step left behind) is
                // PERMANENT and this file's problem alone: skip it loudly rather
                // than fail the whole harvest, which — now that a harvest error
                // holds the settle barrier — would wedge the step until its
                // timeout over one junk file. Nothing was uploaded for it, so
                // the uploaded-implies-indexed invariant is untouched.
                // Logged with the Run and the Step (git-bug 869e9e3, A3); the
                // file's name is the step's to choose, so the warning keeps it
                // out of the message and in its own field.
                let bytes = match std::fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(e) => {
                        let (run, step, _) = pod_fence(pod).unwrap_or_default();
                        tracing::warn!(
                            run = %run,
                            step = %step,
                            pod = %name,
                            file = %rel,
                            error = %e,
                            "an artifact the step wrote could not be read (a broken symlink?), \
                             so it is not published"
                        );
                        continue;
                    }
                };
                let key = artifact_key(&run, name, &rel);
                store
                    .put(&key, bytes.clone())
                    .await
                    .map_err(|e| e.to_string())?;
                uploaded_bytes += bytes.len() as u64;
                metas.push(scarab_engine::ArtifactMeta {
                    name: rel.clone(),
                    size: bytes.len() as u64,
                    content_type: content_type_of(&rel).to_string(),
                    object_key: key,
                });
            }
        }
        let store_upload_ms = t_upload.elapsed().as_millis();
        metas.sort_by(|a, b| a.name.cmp(&b.name));

        // Record BEFORE the sidecar releases — artifacts() reads it durably.
        let patch = serde_json::json!({
            "metadata": { "annotations": {
                ANNOTATION_ARTIFACTS: serde_json::to_string(&metas).unwrap_or_default()
            } }
        });
        pods.patch(name, &PatchParams::default(), &Patch::Merge(&patch))
            .await
            .map_err(|e| format!("annotate artifacts: {e}"))?;
        tracing::info!(
            pod = %name,
            leg = "artifacts",
            files = metas.len(),
            tar_bytes = drain_tar_bytes,
            uploaded_bytes,
            exec_drain_ms,
            store_upload_ms,
            total_ms = t_leg.elapsed().as_millis(),
            "ws-timing"
        );
        Ok(())
    }
}

/// The `artifacts:` globs the step declares, off the Pod
/// (`scarab.io/artifact-globs`, set by `build_pod`), or `None` when it
/// declares none.
fn declared_artifact_globs(pod: &Pod) -> Option<Vec<String>> {
    pod.metadata
        .annotations
        .as_ref()
        .and_then(|a| a.get(ANNOTATION_ARTIFACT_GLOBS))
        .and_then(|v| serde_json::from_str::<Vec<String>>(v).ok())
        .filter(|globs| !globs.is_empty())
}

/// Where the file `rel` that Pod `pod` of `run` published is stored. The hash that
/// ends the Pod's name is the Attempt's own ([`pod_name_for`]). Without it an Attempt
/// would write over the file of the one before, and the retention sweep could delete
/// what a Rerun has just stored. Not the whole name: the keys of all files go into
/// one annotation of the Pod, and Kubernetes allows 256 KiB for all of them.
fn artifact_key(run: &str, pod: &str, rel: &str) -> String {
    let attempt = pod.rsplit('-').next().unwrap_or(pod);
    format!("artifacts/{run}/{attempt}/{rel}")
}

/// Where every file is stored that `attempt` of `step` published, and no other
/// Attempt's.
pub fn artifact_prefix(run: &str, step: &str, attempt: &str) -> String {
    artifact_key(run, &pod_name_for(run, step, attempt), "")
}

/// A pragmatic content type from the artifact's extension.
fn content_type_of(name: &str) -> &'static str {
    match name.rsplit('.').next().unwrap_or_default() {
        "html" | "htm" => "text/html",
        "txt" | "log" => "text/plain",
        "json" => "application/json",
        "xml" => "application/xml",
        "pdf" => "application/pdf",
        "gz" | "tgz" => "application/gzip",
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        _ => "application/octet-stream",
    }
}

// `pack_dir` lived here: it tarred a control-plane tempdir for the feed leg's
// `exec` tunnel and for the debug Pod's copy of it. Both are deleted (ADR-0061
// s3-feed). `dir_stats` lived here too — the s0 measurement walk over the
// drain's CP tempdir — and died with the drain tunnel (s3-drain): the
// DrainRecord now carries `files`/`tree_bytes` measured where the tree
// actually is. Only the artifact harvest still *unpacks* a tar
// (`unpack_dir`), produced inside the Pod by `tar -cf -`.

/// Unpack a tar stream into `dir`.
pub(crate) fn unpack_dir(bytes: &[u8], dir: &std::path::Path) -> Result<(), String> {
    let mut archive = tar::Archive::new(bytes);
    archive.unpack(dir).map_err(|e| format!("tar unpack: {e}"))
}

/// The drain's `--inherited-path` values (ADR 0096 §4): the paths of the
/// Run's file inputs, read from the Pod's [`ANNOTATION_FILE_INPUTS`], so an
/// adopted Pod drains the same way. No annotation: none. A value that does
/// not parse is control-plane/Pod skew and an error: draining without the
/// flags would publish the file into the Step's snapshot.
pub(crate) fn inherited_paths(
    annotations: &std::collections::BTreeMap<String, String>,
) -> Result<Vec<String>, String> {
    let Some(json) = annotations.get(ANNOTATION_FILE_INPUTS) else {
        return Ok(Vec::new());
    };
    serde_json::from_str::<Vec<FileInputRoot>>(json)
        .map(|roots| roots.into_iter().map(|f| f.path).collect())
        .map_err(|e| {
            format!(
                "the Pod's {ANNOTATION_FILE_INPUTS} annotation does not parse ({e}) — probable \
                 control-plane/pod skew; draining without it would publish the Run's file input"
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: an artifact key that two Attempts of a Step, or two Steps, share; and
    /// one that grows with the Step's name.
    #[test]
    fn each_attempt_stores_its_artifacts_under_keys_of_its_own() {
        let key = |step: &str, attempt: &str| {
            artifact_key("r", &pod_name_for("r", step, attempt), "report.html")
        };
        assert_ne!(key("build", "a1"), key("build", "a2"));
        assert_ne!(key("build", "a1"), key("test", "a1"));
        let long = key("a-step-whose-name-is-much-longer-than-most", "a1");
        assert_eq!(long.len(), "artifacts/r/01234567/report.html".len());
    }
}
