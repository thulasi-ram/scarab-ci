//! The positive control of B1 (`crate::probes::depot_authz`). A gate that wants a
//! counter at zero also passes when nothing counts, so once per session a
//! Step's token reads a blob it does not cover. The Depot must count that
//! read and log it, and must serve the read of the Step's own input beside
//! it without counting it.

use std::time::Duration;

use k8s_openapi::api::core::v1::{Pod, Secret};
use kube::api::{Api as KubeApi, ListParams};

use crate::env::{Api, TERMINAL_RUN_STATUSES};
use crate::pods::{step_running, PodView};
use crate::probes::depot_authz::pods::Depots;
use crate::probes::depot_authz::{Counters, Record};
use crate::time::now_ms;

/// How long the control's Run may take to get to its reading Step.
const READY_TIMEOUT: Duration = Duration::from_secs(300);
/// How long the cancelled Run may take to end.
const STOP_TIMEOUT: Duration = Duration::from_secs(120);
/// How long the reading Step stays up for the control: a Step's token is
/// deleted when it ends.
const HOLD_SECS: u32 = 300;

/// A running Step that has fetched its input, and a blob it has no input for.
pub struct ReadingStep {
    pub run: String,
    /// The workspace token the server gave the Step.
    pub token: String,
    /// In the Step's input.
    own: String,
    /// Written by another Step of the Run.
    foreign: String,
}

/// Three Steps: `own` and `foreign` write one file each, and `reads` takes
/// `own`'s workspace, checks it, and waits.
fn pipeline(image: &str, own: &str, foreign: &str) -> serde_json::Value {
    let write = |id: &str, text: &str| {
        serde_json::json!({
            "id": id, "image": image,
            "command": ["sh", "-c", format!("printf %s {text} > /workspace/{id}.txt")]
        })
    };
    let reads = format!(
        "[ \"$(cat /workspace/own.txt)\" = {own} ] || exit 3; trap 'exit 0' TERM; \
         i=0; while [ $i -lt {HOLD_SECS} ]; do sleep 1; i=$((i+1)); done"
    );
    serde_json::json!({ "pipeline": { "ir_version": 1, "steps": [
        write("own", own),
        write("foreign", foreign),
        { "id": "reads", "image": image, "needs": ["own"], "command": ["sh", "-c", reads] }
    ]}})
}

/// Start the control's Run and wait until its Step `reads` runs and what
/// `foreign` wrote is stored. `image` must have a shell and not run as root.
pub async fn start(
    api: &Api,
    kube: kube::Client,
    step_namespace: &str,
    image: &str,
) -> Result<ReadingStep, String> {
    let nonce = now_ms();
    let (own, foreign) = (format!("own-{nonce}"), format!("foreign-{nonce}"));
    let run = api.create_run(&pipeline(image, &own, &foreign)).await?;
    match token_of_reads(api, kube, step_namespace, &run).await {
        Ok(token) => {
            let address = |text: &str| scarab_storage::sha256_hex(text.as_bytes());
            Ok(ReadingStep {
                run,
                token,
                own: address(&own),
                foreign: address(&foreign),
            })
        }
        Err(e) => {
            // A step Pod left running blocks the next mode switch.
            let _ = api.cancel_run(&run).await;
            Err(format!("depot authz control, Run {run}: {e}"))
        }
    }
}

/// The workspace token of the Run's Step `reads`, once it runs and
/// `foreign`'s workspace is stored.
async fn token_of_reads(
    api: &Api,
    kube: kube::Client,
    step_namespace: &str,
    run: &str,
) -> Result<String, String> {
    let pods: KubeApi<Pod> = KubeApi::namespaced(kube.clone(), step_namespace);
    let of_run = ListParams::default().labels(&format!("scarab.io/run={run}"));
    let deadline = std::time::Instant::now() + READY_TIMEOUT;
    let reader = loop {
        let status = api.run_status(run).await?;
        if TERMINAL_RUN_STATUSES.contains(&status.as_str()) {
            return Err(format!(
                "ended {status} before its Step `reads` ran; in enforce mode, a wrongly refused \
                 read of its input does that"
            ));
        }
        let views: Vec<PodView> = pods
            .list(&of_run)
            .await
            .map_err(|e| format!("list its Pods: {e}"))?
            .items
            .iter()
            .filter_map(|p| serde_json::to_value(p).ok())
            .map(|v| PodView::from_json(&v))
            .collect();
        let step = |id: &str| views.iter().find(move |p| p.step.as_deref() == Some(id));
        if let Some(reads) = step("reads").filter(|p| step_running(p)) {
            if step("foreign").is_some_and(|p| p.has_root) {
                break reads.name.clone();
            }
        }
        if std::time::Instant::now() > deadline {
            return Err(format!(
                "still {status}, and its Step `reads` did not run in {} s",
                READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    };
    let secrets: KubeApi<Secret> = KubeApi::namespaced(kube, step_namespace);
    let secret = format!("{reader}-workspace");
    secrets
        .get(&secret)
        .await
        .map_err(|e| format!("Secret {secret}: {e}"))?
        .data
        .and_then(|d| String::from_utf8(d.get("workspace-token")?.0.clone()).ok())
        .ok_or_else(|| format!("Secret {secret} has no workspace-token"))
}

impl ReadingStep {
    /// Read the Step's own input on `pod` with `token`; the Depot must serve
    /// it and count nothing. Returns what it did count.
    pub async fn read_own(
        &self,
        depots: &Depots,
        pod: &str,
        token: &str,
    ) -> Result<Counters, String> {
        let before = counters(depots, pod).await?;
        let status = depots.blob_status(pod, token, &self.own).await?;
        let counted = counters(depots, pod).await?.since(&before);
        if status != 200 || counted.denied() != 0 {
            return Err(format!(
                "{pod} answered {status} to a read of a Step's own input and counted it {} \
                 time(s) as outside its token; want 200 and 0 (Run {} Step reads, blob {})",
                counted.denied(),
                self.run,
                self.own
            ));
        }
        Ok(counted)
    }

    /// Read a blob the Step has no input for on `pod` with `token`; the Depot
    /// must count it once, answer as its mode says, and log it.
    pub async fn read_foreign(
        &self,
        depots: &Depots,
        pod: &str,
        token: &str,
    ) -> Result<String, String> {
        self.read_own(depots, pod, token).await?;
        let before = counters(depots, pod).await?;
        let status = depots.blob_status(pod, token, &self.foreign).await?;
        let counted = counters(depots, pod).await?.since(&before);
        let (mode, want) = if counted.refused() {
            ("enforce", 403)
        } else {
            ("log", 200)
        };
        if counted.denied() != 1 || status != want {
            return Err(format!(
                "{pod} answered {status} to a read outside the token's roots and counted it {} \
                 time(s); want one count, with 200 in log mode or 403 in enforce mode. The gate \
                 sees nothing here, so its zero proves nothing (is `workspace.blobAuthz` off?) \
                 (Run {} Step reads, blob {})",
                counted.denied(),
                self.run,
                self.foreign
            ));
        }
        // The Depot logs the first such read of a process and then samples.
        if before.denied() == 0 {
            self.is_named(depots, pod).await?;
        }
        Ok(format!(
            "{pod} is in {mode} mode; it counted a read outside the token's roots once and \
             answered {status}, and served the Step's own input"
        ))
    }

    /// Whether the log of `pod` says whose read of the foreign blob it was.
    async fn is_named(&self, depots: &Depots, pod: &str) -> Result<(), String> {
        // The kubelet may be a moment behind the answer.
        for _ in 0..5 {
            let mut named = Record::default();
            for line in depots.log(pod).await?.lines() {
                named.line(pod, line);
            }
            let ours = format!("Run {} Step reads ", self.run);
            if named
                .findings()
                .iter()
                .any(|f| f.starts_with(&ours) && f.contains(&self.foreign))
            {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(format!(
            "{pod} counted the read of blob {} but its log does not name Run {} and Step reads, \
             so the gate could not say whose read it was",
            self.foreign, self.run
        ))
    }

    /// Cancel the Run and wait until it has ended.
    pub async fn stop(&self, api: &Api) -> Result<(), String> {
        api.cancel_run(&self.run).await?;
        let deadline = std::time::Instant::now() + STOP_TIMEOUT;
        loop {
            let status = api.run_status(&self.run).await?;
            if TERMINAL_RUN_STATUSES.contains(&status.as_str()) {
                return Ok(());
            }
            if std::time::Instant::now() > deadline {
                return Err(format!(
                    "Run {} is still {status} {} s after its cancel",
                    self.run,
                    STOP_TIMEOUT.as_secs()
                ));
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    }
}

async fn counters(depots: &Depots, pod: &str) -> Result<Counters, String> {
    depots
        .read()
        .await?
        .into_iter()
        .find(|r| r.pod == pod)
        .map(|r| r.counters)
        .ok_or_else(|| format!("Depot {pod} is gone"))
}
