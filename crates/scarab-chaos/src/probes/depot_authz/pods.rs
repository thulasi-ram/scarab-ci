//! The Depot's Pods, read one by one through the API server's Pod proxy: the
//! Service answers from any one replica, and a port-forward does not survive
//! a kubelet restart. What is read goes into a [`Record`].

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures::{AsyncBufReadExt as _, StreamExt as _};
use k8s_openapi::api::core::v1::Pod;
use kube::api::{Api, GetParams, ListParams, LogParams};
use kube::client::Body;
use tokio::task::JoinSet;

use crate::pods::PodView;
use crate::probes::depot_authz::{Counters, Reading, Record};
use crate::time::now_ms;

/// The header a Step presents its workspace token in.
const TOKEN_HEADER: &str = "x-scarab-workspace-token";
/// How long one request may take. A paused node never answers.
const TIMEOUT: Duration = Duration::from_secs(20);
/// How often [`Depots::watch`] reads the counters: the most a killed Pod's
/// last reading is behind.
const SAMPLE_EVERY: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct Depots {
    kube: kube::Client,
    namespace: String,
    release: String,
}

/// Reads the Depot's counters and logs until it is dropped.
pub struct Watch {
    record: Arc<Mutex<Record>>,
    _tasks: JoinSet<()>,
}

impl Depots {
    pub fn new(kube: kube::Client, namespace: &str, release: &str) -> Depots {
        Depots {
            kube,
            namespace: namespace.into(),
            release: release.into(),
        }
    }

    /// [`Depots::new`] over the kind cluster's own kubeconfig file.
    pub async fn connect(
        kubeconfig: &Path,
        namespace: &str,
        release: &str,
    ) -> Result<Depots, String> {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let kube = crate::env::kube_client(kubeconfig).await?;
        Ok(Depots::new(kube, namespace, release))
    }

    fn api(&self) -> Api<Pod> {
        Api::namespaced(self.kube.clone(), &self.namespace)
    }

    async fn pods(&self) -> Result<Vec<PodView>, String> {
        let labels = format!(
            "app.kubernetes.io/component=workspace,app.kubernetes.io/instance={}",
            self.release
        );
        let list = in_time(
            "list the Depot's Pods",
            self.api().list(&ListParams::default().labels(&labels)),
        )
        .await?;
        list.items
            .iter()
            .map(|p| {
                serde_json::to_value(p)
                    .map(|v| PodView::from_json(&v))
                    .map_err(|e| e.to_string())
            })
            .collect()
    }

    /// `GET <path>` on one Depot Pod, with `token` when given: its status and
    /// its body.
    async fn get(
        &self,
        pod: &str,
        path: &str,
        token: Option<&str>,
    ) -> Result<(u16, Vec<u8>), String> {
        let what = format!("GET {path} on {pod}");
        let url = format!(
            "/api/v1/namespaces/{}/pods/{pod}:8080/proxy{path}",
            self.namespace
        );
        // kube builds the request, so this crate needs no `http` of its own.
        let mut req = kube::core::Request::new("/api/v1/pods")
            .get(pod, &GetParams::default())
            .map_err(|e| format!("{what}: {e}"))?;
        *req.uri_mut() = url.parse().map_err(|e| format!("{what}: {e}"))?;
        if let Some(token) = token {
            let value = token.parse().map_err(|e| format!("{what}: {e}"))?;
            req.headers_mut().insert(TOKEN_HEADER, value);
        }
        in_time(&what, async {
            let resp = self.kube.send(req.map(Body::from)).await?;
            let status = resp.status().as_u16();
            let body = resp.into_body().collect_bytes().await?;
            Ok::<_, kube::Error>((status, body.to_vec()))
        })
        .await
    }

    async fn reading(&self, p: &PodView) -> Result<Reading, String> {
        let (status, body) = self.get(&p.name, "/metrics", None).await?;
        if status != 200 {
            return Err(format!("GET /metrics on {}: {status}", p.name));
        }
        Ok(Reading {
            pod: p.name.clone(),
            uid: p.uid.clone(),
            restarts: restarts(p),
            counters: Counters::parse(&String::from_utf8_lossy(&body))?,
        })
    }

    /// Every Depot Pod's counters. One that cannot be read is an error, not
    /// left out: it may be the one that counted a read.
    pub async fn read(&self) -> Result<Vec<Reading>, String> {
        let pods = self.pods().await?;
        if pods.is_empty() {
            return Err(format!("no Depot Pod in namespace {}", self.namespace));
        }
        let mut out = Vec::new();
        for p in &pods {
            out.push(self.reading(p).await?);
        }
        Ok(out)
    }

    /// The status of `GET /v1/cas/blobs/<hash>` on one Pod, as a Step's
    /// fetcher asks for it.
    pub async fn blob_status(&self, pod: &str, token: &str, hash: &str) -> Result<u16, String> {
        let path = format!("/v1/cas/blobs/{hash}");
        Ok(self.get(pod, &path, Some(token)).await?.0)
    }

    pub async fn log(&self, pod: &str) -> Result<String, String> {
        self.log_of(pod, false).await
    }

    async fn log_of(&self, pod: &str, previous: bool) -> Result<String, String> {
        let lp = LogParams {
            previous,
            ..Default::default()
        };
        in_time(
            &format!("the log of {pod} (previous: {previous})"),
            self.api().logs(pod, &lp),
        )
        .await
    }

    /// Start a record at the counters as they are now.
    pub async fn start(&self) -> Result<Record, String> {
        Ok(Record::start(now_ms(), self.read().await?))
    }

    /// The last readings and logs of the Pods that still run. Run it before
    /// anything restarts the Depot.
    pub async fn close(&self, record: &mut Record) -> Result<(), String> {
        for p in self.pods().await? {
            let n = restarts(&p);
            if n > 0 {
                // The kubelet may have dropped it. The restart itself is
                // reported either way.
                if let Ok(text) = self.log_of(&p.name, true).await {
                    text.lines().for_each(|l| record.line(&p.name, l));
                }
            }
            let text = self.log(&p.name).await?;
            text.lines().for_each(|l| record.line(&p.name, l));
        }
        record.close(self.read().await?);
        Ok(())
    }

    /// Keep `record` up to date while Pods come and go: a killed Pod takes
    /// its counters and its log with it.
    pub fn watch(&self, record: Record) -> Watch {
        let record = Arc::new(Mutex::new(record));
        let mut tasks = JoinSet::new();
        tasks.spawn(watch(self.clone(), record.clone()));
        Watch {
            record,
            _tasks: tasks,
        }
    }
}

impl Watch {
    /// Stop, and hand the record back.
    pub fn stop(self) -> Record {
        locked(&self.record).clone()
    }
}

async fn watch(depots: Depots, record: Arc<Mutex<Record>>) {
    let mut followed = HashSet::new();
    // Dropped, and so stopped, with this task.
    let mut followers = JoinSet::new();
    loop {
        // A list or a read that fails here is tried again; the last one,
        // `close`, must not fail.
        for p in depots.pods().await.unwrap_or_default() {
            if followed.insert(p.uid.clone()) {
                followers.spawn(follow(depots.clone(), p.clone(), record.clone()));
            }
            if let Ok(r) = depots.reading(&p).await {
                locked(&record).sample(r);
            }
        }
        tokio::time::sleep(SAMPLE_EVERY).await;
    }
}

/// Read one Pod's log as it is written, each container of it from the start,
/// until the Pod is gone.
async fn follow(depots: Depots, pod: PodView, record: Arc<Mutex<Record>>) {
    let api = depots.api();
    let lp = LogParams {
        follow: true,
        ..Default::default()
    };
    loop {
        let now = match in_time("get a Depot Pod", api.get_opt(&pod.name)).await {
            Ok(Some(p)) => serde_json::to_value(&p)
                .map(|v| PodView::from_json(&v))
                .ok(),
            Ok(None) => return,
            Err(_) => None,
        };
        if now.as_ref().is_some_and(|p| p.uid != pod.uid) {
            return;
        }
        if let (Some(now), Ok(stream)) = (now, api.log_stream(&pod.name, &lp).await) {
            let mut lines = stream.lines();
            let ended = loop {
                match lines.next().await {
                    Some(Ok(line)) => locked(&record).line(&pod.name, &line),
                    Some(Err(_)) => break false,
                    None => break true,
                }
            };
            if ended {
                locked(&record).log_ended(&pod.uid, restarts(&now));
            }
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

fn restarts(p: &PodView) -> i64 {
    p.containers
        .iter()
        .filter(|c| !c.init)
        .map(|c| c.restarts)
        .sum()
}

fn locked(record: &Mutex<Record>) -> std::sync::MutexGuard<'_, Record> {
    record.lock().unwrap_or_else(PoisonError::into_inner)
}

async fn in_time<T>(
    what: &str,
    f: impl std::future::Future<Output = Result<T, kube::Error>>,
) -> Result<T, String> {
    match tokio::time::timeout(TIMEOUT, f).await {
        Ok(r) => r.map_err(|e| format!("{what}: {e}")),
        Err(_) => Err(format!("{what}: no answer in {} s", TIMEOUT.as_secs())),
    }
}
