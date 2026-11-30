//! [`K8sPluginRuntime`]: the plugin namespace's baseline, the isolation probe,
//! and one workload per PluginInstallation (ADR-0072 §9).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use k8s_openapi::api::apps::v1::Deployment;
use k8s_openapi::api::core::v1::{
    ContainerStatus, Namespace, PersistentVolumeClaim, Pod, Service, ServiceAccount,
};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::api::{DeleteParams, ListParams, LogParams, Patch, PatchParams, PostParams};
use kube::{Api, Client};

use scarab_plugin::{installation_id_of_service_account, PluginInstallation};

use crate::objects::{self, LABEL_PROBE};
use crate::probe;
use crate::probe_protocol::{self, ProbeReport};
use crate::{
    BrokerPeer, BrokerUrl, FIELD_MANAGER, LABEL_INSTALLATION, LABEL_OWNER, PSA_ENFORCE_LABEL,
    PSA_RESTRICTED,
};

/// How long the canary may take to accept connections (an image pull on a
/// cold node included), and how long the two checking Pods may take to
/// finish their scripts. Both inside [`probe_protocol::PROBE_POD_DEADLINE_SECONDS`].
const CANARY_READY_TIMEOUT: Duration = Duration::from_secs(120);
const PROBE_PODS_TIMEOUT: Duration = Duration::from_secs(180);
const POLL_INTERVAL: Duration = Duration::from_secs(1);

// The plugin-labelled probe Pod repeats its checks up to its enforcement
// deadline, then runs one last pass (~35 s at most: a 5 s healthz, a 15 s DNS
// timeout, four 3 s connects), after its own start; waiting less than that
// would turn every slow-to-enforce cluster into "the probe could not run".
const _: () = assert!(
    (probe_protocol::PROBE_ENFORCEMENT_DEADLINE_SECONDS as u64) + 60 < PROBE_PODS_TIMEOUT.as_secs()
);

/// What the runtime needs to know, from `SCARAB_PLUGIN_*`.
#[derive(Debug, Clone)]
pub struct PluginRuntimeConfig {
    /// The one shared plugin namespace (`SCARAB_PLUGIN_NAMESPACE`).
    pub namespace: String,
    /// The broker URL (`SCARAB_PLUGIN_BROKER_URL`). A Plugin Pod dials it
    /// by IP: see [`K8sPluginRuntime::pod_broker_url`].
    pub broker_url: String,
    /// How `plugin-egress` names the broker (`SCARAB_PLUGIN_BROKER_PEER`).
    /// `None` = not configured: the baseline refuses, and nothing starts.
    pub broker_peer: Option<BrokerPeer>,
    /// The broker listener's port (`SCARAB_BROKER_ADDR`'s): the port a
    /// Plugin's packets arrive on at the broker, after any Service
    /// translation — what a NetworkPolicy port means.
    pub broker_port: u16,
    /// The isolation probe's image (`SCARAB_PLUGIN_PROBE_IMAGE`).
    pub probe_image: String,
    /// Tolerations and a nodeSelector for every plugin Pod and every probe
    /// Pod (`SCARAB_PLUGIN_PLACEMENT`). Empty = none.
    pub placement: crate::PluginPlacement,
    /// The release this runtime is (`SCARAB_PLUGIN_OWNER`), as stamped on
    /// the namespace under [`LABEL_OWNER`]. `None` = not configured: the
    /// baseline refuses, and nothing starts.
    pub owner: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RuntimeError {
    /// The namespace is not one Plugins may run in. Fail closed: nothing
    /// starts until an operator fixes it.
    #[error("the plugin namespace is refused: {0}")]
    BaselineRefused(String),
    /// The installation cannot be turned into a workload.
    #[error("{0}")]
    Invalid(String),
    #[error("kubernetes: {0}")]
    Kube(String),
    /// The broker URL's host did not resolve (this pass).
    #[error("resolving the broker: {0}")]
    BrokerUnresolved(String),
    /// The installation's storage claim cannot be mounted: it is missing, or
    /// not annotated for this installation (ADR-0074 §7). The workload is
    /// held at zero replicas until an operator fixes the claim.
    #[error("{0}")]
    Storage(String),
}

fn kube_err(e: kube::Error) -> RuntimeError {
    RuntimeError::Kube(e.to_string())
}

/// A 404 is the outcome a delete or a scale-down wanted.
fn gone_is_fine<T>(r: Result<T, kube::Error>) -> Result<(), RuntimeError> {
    match r {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(status)) if status.code == 404 => Ok(()),
        Err(e) => Err(kube_err(e)),
    }
}

/// An installation's workload as the cluster has it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkloadState {
    /// No Deployment.
    Absent,
    /// Scaled to zero.
    Stopped,
    /// Rolling out; not available yet. The text says what it is waiting on.
    Starting(String),
    Available,
    /// It cannot come up as it is: an image that cannot be pulled, a
    /// crash loop, a Pod the namespace's admission refused, a rollout past
    /// its deadline.
    Failing(String),
}

/// Container waiting reasons that will not clear on their own.
const STUCK_REASONS: [&str; 6] = [
    "ImagePullBackOff",
    "ErrImagePull",
    "InvalidImageName",
    "CrashLoopBackOff",
    "CreateContainerConfigError",
    "CreateContainerError",
];

/// Runs Plugins in one namespace. Every method is idempotent: the reconcile
/// loop calls them every pass and a repeat changes nothing.
pub struct K8sPluginRuntime {
    client: Client,
    config: PluginRuntimeConfig,
}

impl K8sPluginRuntime {
    pub fn new(client: Client, config: PluginRuntimeConfig) -> Self {
        Self { client, config }
    }

    pub fn config(&self) -> &PluginRuntimeConfig {
        &self.config
    }

    /// `object` with this release's owner stamp ([`LABEL_OWNER`]) added to
    /// its labels, as everything the runtime applies carries it.
    fn stamped<K: kube::Resource>(&self, mut object: K) -> K {
        if let Some(owner) = &self.config.owner {
            object
                .meta_mut()
                .labels
                .get_or_insert_with(BTreeMap::new)
                .insert(LABEL_OWNER.to_string(), owner.clone());
        }
        object
    }

    fn namespaced<K>(&self) -> Api<K>
    where
        K: kube::Resource<Scope = k8s_openapi::NamespaceResourceScope>,
        <K as kube::Resource>::DynamicType: Default,
    {
        Api::namespaced(self.client.clone(), &self.config.namespace)
    }

    fn apply_params() -> PatchParams {
        PatchParams::apply(FIELD_MANAGER).force()
    }

    /// Make the namespace fit to run Plugins in, or refuse (ADR-0072 §9):
    ///
    /// - it must exist and **enforce** the `restricted` Pod Security level.
    ///   The runtime never labels it itself — it has no right to (the chart
    ///   grants `get` on that one namespace and nothing more), and a runtime
    ///   that could lower a namespace's level could be talked into it;
    /// - the broker peer must be configured;
    /// - it must hold no NetworkPolicy but the baseline's: policies are
    ///   additive, so a stray allow-all would silently undo the deny;
    /// - then the baseline policies are server-side-applied, deny first;
    /// - and each is read back as stored: a spec that still differs from the
    ///   one applied (a mutating webhook, another controller) refuses the
    ///   baseline, since what the namespace enforces is then not what the
    ///   probe and the runtime reason about (git-bug da0af59).
    pub async fn ensure_baseline(&self) -> Result<(), RuntimeError> {
        let ns = &self.config.namespace;
        let namespace = Api::<Namespace>::all(self.client.clone())
            .get_opt(ns)
            .await
            .map_err(kube_err)?
            .ok_or_else(|| {
                RuntimeError::BaselineRefused(format!(
                    "namespace `{ns}` does not exist; create it with the label \
                     {PSA_ENFORCE_LABEL}={PSA_RESTRICTED} (the chart's plugins.enabled does)"
                ))
            })?;
        let level = namespace
            .metadata
            .labels
            .as_ref()
            .and_then(|l| l.get(PSA_ENFORCE_LABEL));
        check_namespace_owner(
            ns,
            namespace
                .metadata
                .labels
                .as_ref()
                .and_then(|l| l.get(LABEL_OWNER)),
            self.config.owner.as_deref(),
        )?;
        if level.map(String::as_str) != Some(PSA_RESTRICTED) {
            return Err(RuntimeError::BaselineRefused(format!(
                "namespace `{ns}` must enforce Pod Security level `{PSA_RESTRICTED}` \
                 ({PSA_ENFORCE_LABEL}={PSA_RESTRICTED}); it has {}",
                level.map_or("no enforce label".to_string(), |l| format!("`{l}`"))
            )));
        }
        let Some(peer) = &self.config.broker_peer else {
            return Err(RuntimeError::BaselineRefused(
                "SCARAB_PLUGIN_BROKER_PEER is not set, so no egress policy can name the broker"
                    .into(),
            ));
        };
        let wanted =
            objects::baseline_policies(&self.config.namespace, peer, self.config.broker_port);
        let policies: Api<NetworkPolicy> = self.namespaced();
        let wanted_names: BTreeSet<String> = wanted
            .iter()
            .filter_map(|np| np.metadata.name.clone())
            .collect();
        let strays: Vec<String> = policies
            .list(&ListParams::default())
            .await
            .map_err(kube_err)?
            .items
            .into_iter()
            .filter_map(|np| np.metadata.name)
            .filter(|name| !wanted_names.contains(name))
            .collect();
        if !strays.is_empty() {
            return Err(RuntimeError::BaselineRefused(format!(
                "namespace `{ns}` holds NetworkPolicies the runtime did not write ({}); \
                 policies are additive, so any of them could widen what a Plugin reaches",
                strays.join(", ")
            )));
        }
        for np in &wanted {
            let name = np.metadata.name.as_deref().unwrap_or_default();
            let np = &self.stamped(np.clone());
            let stored = policies
                .patch(name, &Self::apply_params(), &Patch::Apply(np))
                .await
                .map_err(kube_err)?;
            if policy_spec_drifted(np, &stored) {
                return Err(RuntimeError::BaselineRefused(format!(
                    "NetworkPolicy `{name}` in namespace `{ns}` is stored with a spec other than \
                     the one the runtime applied (a mutating webhook or another controller \
                     changed it); what the namespace enforces is then not what was checked"
                )));
            }
        }
        Ok(())
    }

    /// The broker URL as a Plugin Pod dials it: by IP, because a Plugin has
    /// no DNS (see `plugin-egress`). A URL that names an IP is used as is
    /// (a broker outside the cluster, at the host address a Pod uses). A name — the
    /// chart's broker Service — is resolved HERE, by the control plane, on
    /// every call, so a re-created Service's new ClusterIP is picked up
    /// within a pass; the NetworkPolicy peer is unaffected, since it is
    /// evaluated on the Pod behind the Service, after translation.
    pub async fn pod_broker_url(&self) -> Result<String, RuntimeError> {
        let url = BrokerUrl::parse(&self.config.broker_url).map_err(RuntimeError::Invalid)?;
        if let Some(ip) = url.ip() {
            return Ok(url.with_ip(ip));
        }
        let addrs: Vec<std::net::SocketAddr> = tokio::net::lookup_host((url.host(), url.port()))
            .await
            .map_err(|e| RuntimeError::BrokerUnresolved(format!("`{}`: {e}", url.host())))?
            .collect();
        // IPv4 first: a single-stack cluster's Service is IPv4, and a
        // dual-stack one serves both.
        let ip = addrs
            .iter()
            .find(|a| a.is_ipv4())
            .or_else(|| addrs.first())
            .map(|a| a.ip())
            .ok_or_else(|| {
                RuntimeError::BrokerUnresolved(format!("`{}` has no address", url.host()))
            })?;
        Ok(url.with_ip(ip))
    }

    /// Run the isolation probe (see [`crate::probe`]). Never an `Err`: a
    /// probe that cannot finish is an INCONCLUSIVE probe, and no new Plugin
    /// starts on it. Its Pods are deleted afterwards, pass or fail, and so are any a
    /// crashed earlier probe left behind — but only ones past their deadline,
    /// never another manager's probe still in flight.
    ///
    /// `pod_broker_url` is [`Self::pod_broker_url`]'s answer this pass.
    pub async fn probe_isolation(&self, pod_broker_url: &str) -> ProbeReport {
        let pods: Api<Pod> = self.namespaced();
        self.clear_stale_probe_pods(&pods).await;
        let nonce = uuid::Uuid::new_v4().simple().to_string()[..10].to_string();
        let report = match self.run_probe(&pods, &nonce, pod_broker_url).await {
            Ok(report) => report,
            Err(why) => ProbeReport::could_not_run(why),
        };
        let mine = ListParams::default().labels(&format!("{LABEL_PROBE}={nonce}"));
        if let Err(e) = pods
            .delete_collection(&DeleteParams::background().grace_period(0), &mine)
            .await
        {
            tracing::warn!(error = %e, %nonce, "isolation probe: could not delete its Pods");
        }
        report
    }

    /// Delete probe Pods older than [`probe_protocol::PROBE_POD_DEADLINE_SECONDS`]:
    /// by then their `activeDeadlineSeconds` has ended them, so they belong
    /// to no live probe. A younger one may be another replica's, mid-probe
    /// after a lease handover — deleting it would fail that probe, and a
    /// failed probe stops every Plugin.
    async fn clear_stale_probe_pods(&self, pods: &Api<Pod>) {
        let listed = match pods.list(&ListParams::default().labels(LABEL_PROBE)).await {
            Ok(listed) => listed.items,
            Err(e) => {
                tracing::warn!(error = %e, "isolation probe: could not list leftover probe Pods");
                return;
            }
        };
        let now = k8s_openapi::jiff::Timestamp::now().as_second();
        for name in stale_probe_pods(&listed, now) {
            if let Err(e) = gone_is_fine(
                pods.delete(&name, &DeleteParams::background().grace_period(0))
                    .await,
            ) {
                tracing::warn!(error = %e, pod = %name, "isolation probe: could not delete a leftover probe Pod");
            }
        }
    }

    async fn run_probe(
        &self,
        pods: &Api<Pod>,
        nonce: &str,
        pod_broker_url: &str,
    ) -> Result<ProbeReport, String> {
        let ns = &self.config.namespace;
        let image = &self.config.probe_image;
        let placement = &self.config.placement;
        // On the nodes Plugins run on, so the probe tests their network.
        let create = |mut pod: Pod| async move {
            if let Some(spec) = pod.spec.as_mut() {
                placement.apply(spec);
            }
            pods.create(&PostParams::default(), &pod)
                .await
                .map_err(|e| format!("creating a probe Pod: {e}"))
        };
        let canary = create(probe::canary_pod(ns, nonce, image)).await?;
        let canary_name = canary.metadata.name.unwrap_or_default();
        let canary_ip = wait_for_ready_ip(pods, &canary_name).await?;
        let control = create(probe::control_pod(ns, nonce, image, &canary_ip)).await?;
        let plugin = create(probe::plugin_probe_pod(
            ns,
            nonce,
            image,
            &canary_ip,
            pod_broker_url,
        ))
        .await?;
        let control_name = control.metadata.name.unwrap_or_default();
        let plugin_name = plugin.metadata.name.unwrap_or_default();
        let (control_log, plugin_log) = tokio::try_join!(
            finished_log(pods, &control_name),
            finished_log(pods, &plugin_name)
        )?;
        let report = probe_protocol::assess(&control_log, &plugin_log);
        if !report.passed() {
            tracing::warn!(
                control = %control_log.trim(),
                plugin = %plugin_log.trim(),
                "isolation probe failed"
            );
        }
        Ok(report)
    }

    /// Apply installation's ServiceAccount and Deployment (one replica).
    /// `pod_broker_url` is [`Self::pod_broker_url`]'s answer this pass.
    ///
    /// With storage (ADR-0074 §7), the claim is checked first, every pass:
    /// one that is missing or not annotated for this installation is never
    /// mounted — the workload is scaled to zero and the error says why — so
    /// a claim created or re-annotated later is checked before any Pod
    /// mounts it.
    pub async fn ensure(
        &self,
        installation: &PluginInstallation,
        pod_broker_url: &str,
    ) -> Result<(), RuntimeError> {
        installation
            .validate()
            .map_err(|e| RuntimeError::Invalid(e.to_string()))?;
        let sa_name = objects::service_account_name(&installation.id);
        let name = objects::deployment_name(installation);
        if let Some(storage) = &installation.storage {
            let claim = self
                .namespaced::<PersistentVolumeClaim>()
                .get_opt(&storage.claim)
                .await
                .map_err(kube_err)?;
            if let Some(why) = objects::storage_claim_refusal(
                &self.config.namespace,
                installation,
                storage,
                claim.as_ref(),
            ) {
                self.scale_all_to_zero(&installation.id).await?;
                return Err(RuntimeError::Storage(why));
            }
        }
        let sa = self.stamped(objects::service_account(
            &self.config.namespace,
            installation,
        ));
        self.namespaced::<ServiceAccount>()
            .patch(&sa_name, &Self::apply_params(), &Patch::Apply(&sa))
            .await
            .map_err(kube_err)?;
        // A Deployment of this installation under another name — the
        // `plugin-<id>` of earlier releases, or a name from before a rename
        // of the installation — is deleted first, and the new one is applied
        // only once it is gone (foreground deletion keeps it listed until its
        // Pods are), so two instances never run at once. The next pass
        // applies the new one.
        let existing = self.deployments_of(&installation.id).await?;
        // Whether the workload served an endpoint before this pass: only
        // then can an endpoint Service of it exist.
        let served_endpoint = existing.iter().any(objects::deployment_serves_endpoint);
        let stale: Vec<String> = existing
            .into_iter()
            .filter_map(|d| d.metadata.name)
            .filter(|n| *n != name)
            .collect();
        if !stale.is_empty() {
            // An installation that stopped serving an endpoint in the same
            // upgrade as a rename: its Service goes now, while the stale
            // Deployment's label still says it may exist; after this pass no
            // Deployment would.
            if served_endpoint && !objects::serves_endpoint(installation) {
                gone_is_fine(
                    self.namespaced::<Service>()
                        .delete(
                            &objects::endpoint_service_name(&installation.id),
                            &DeleteParams::default(),
                        )
                        .await,
                )?;
            }
            for old in &stale {
                gone_is_fine(
                    self.namespaced::<Deployment>()
                        .delete(old, &DeleteParams::foreground())
                        .await,
                )?;
            }
            tracing::info!(
                installation = %installation.id,
                old = ?stale,
                new = %name,
                "plugin workload renamed: the old Deployment is deleted first"
            );
            return Ok(());
        }
        // The endpoint Service (ADR-0086 §1) is touched only for an
        // installation that serves an endpoint, or whose workload served one
        // until this upgrade: an installation that never served one makes
        // no Service call. The Service of one that stopped serving goes
        // BEFORE its Deployment loses the endpoint label, so a failed delete
        // is retried next pass (the label still says it may exist).
        let service_name = objects::endpoint_service_name(&installation.id);
        let serves = objects::serves_endpoint(installation);
        if !serves && served_endpoint {
            gone_is_fine(
                self.namespaced::<Service>()
                    .delete(&service_name, &DeleteParams::default())
                    .await,
            )?;
        }
        let mut deployment = self.stamped(objects::deployment(
            &self.config.namespace,
            installation,
            pod_broker_url,
            &self.config.probe_image,
        ));
        if let Some(spec) = deployment
            .spec
            .as_mut()
            .and_then(|d| d.template.spec.as_mut())
        {
            self.config.placement.apply(spec);
        }
        self.namespaced::<Deployment>()
            .patch(&name, &Self::apply_params(), &Patch::Apply(&deployment))
            .await
            .map_err(kube_err)?;
        // After the Deployment, so a Service never exists without a
        // Deployment labelled as an endpoint (what `uninstall` reads).
        if serves {
            let service = self.stamped(objects::endpoint_service(
                &self.config.namespace,
                installation,
            ));
            self.namespaced::<Service>()
                .patch(
                    &service_name,
                    &Self::apply_params(),
                    &Patch::Apply(&service),
                )
                .await
                .map_err(kube_err)?;
        }
        Ok(())
    }

    /// The kill switch's runtime half: delete the ServiceAccount — which
    /// invalidates every token bound to it at the API server, so even a
    /// token still in a terminating Pod verifies as nothing — and scale to
    /// zero. (The broker refuses a killed installation on its own, before
    /// any of this lands.) The Deployment stays, so an enable is a
    /// scale-up, not a re-creation.
    ///
    /// Revocation first, and both always attempted: the token is the
    /// security-relevant half, so a failed scale-down (or the reverse) must
    /// never leave it valid. Errors are combined, and the next pass retries.
    pub async fn stop(&self, installation_id: &str) -> Result<(), RuntimeError> {
        let revoked = gone_is_fine(
            self.namespaced::<ServiceAccount>()
                .delete(
                    &objects::service_account_name(installation_id),
                    &DeleteParams::default(),
                )
                .await,
        );
        let scaled_down = self.scale_all_to_zero(installation_id).await;
        // `gone_is_fine` already says "kubernetes: …"; keep it said once.
        let detail = |e: RuntimeError| match e {
            RuntimeError::Kube(m) => m,
            other => other.to_string(),
        };
        match (revoked.map_err(detail), scaled_down.map_err(detail)) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(e), Ok(())) => Err(RuntimeError::Kube(format!(
                "deleting the ServiceAccount (its tokens stay valid until it is): {e}"
            ))),
            (Ok(()), Err(e)) => Err(RuntimeError::Kube(format!(
                "scaling to zero (the ServiceAccount is deleted): {e}"
            ))),
            (Err(revoke), Err(scale)) => Err(RuntimeError::Kube(format!(
                "deleting the ServiceAccount: {revoke}; scaling to zero: {scale}"
            ))),
        }
    }

    /// Is the installation's workload already stopped: no ServiceAccount,
    /// and no Deployment or one at zero replicas? Two reads, so a pass over
    /// a killed or held installation that is already down writes nothing,
    /// while one someone scaled back up or re-created is stopped again
    /// (git-bug da0af59).
    pub async fn is_stopped(&self, installation_id: &str) -> Result<bool, RuntimeError> {
        let service_account = self
            .namespaced::<ServiceAccount>()
            .get_opt(&objects::service_account_name(installation_id))
            .await
            .map_err(kube_err)?;
        let replicas: Vec<Option<i32>> = self
            .deployments_of(installation_id)
            .await?
            .into_iter()
            .map(|d| d.spec.and_then(|s| s.replicas))
            .collect();
        Ok(already_stopped(service_account.is_some(), &replicas))
    }

    /// Every Deployment of one installation, by its label (whatever its
    /// name), of this release.
    async fn deployments_of(&self, installation_id: &str) -> Result<Vec<Deployment>, RuntimeError> {
        let owner = self.config.owner.as_deref();
        Ok(self
            .namespaced::<Deployment>()
            .list(&ListParams::default().labels(&format!("{LABEL_INSTALLATION}={installation_id}")))
            .await
            .map_err(kube_err)?
            .items
            .into_iter()
            .filter(|d| owned_by(d.metadata.labels.as_ref(), owner))
            .collect())
    }

    /// Scale every Deployment of one installation to zero; none is fine.
    async fn scale_all_to_zero(&self, installation_id: &str) -> Result<(), RuntimeError> {
        for d in self.deployments_of(installation_id).await? {
            if let Some(name) = d.metadata.name {
                self.scale_to_zero(&name).await?;
            }
        }
        Ok(())
    }

    /// Scale the Deployment `name` to zero; a missing one is fine.
    async fn scale_to_zero(&self, name: &str) -> Result<(), RuntimeError> {
        // A merge patch, not an apply: an apply of `{replicas: 0}` alone
        // would remove every other field this manager owns.
        let scale = serde_json::json!({ "spec": { "replicas": 0 } });
        gone_is_fine(
            self.namespaced::<Deployment>()
                .patch(
                    name,
                    &PatchParams {
                        field_manager: Some(FIELD_MANAGER.to_string()),
                        ..Default::default()
                    },
                    &Patch::Merge(&scale),
                )
                .await,
        )
    }

    /// Uninstall: delete the endpoint Service, when the workload served an
    /// endpoint, then the Deployment (its Pods with it) and the
    /// ServiceAccount. The installation is gone from the database by now, so
    /// whether it served an endpoint is read from its Deployment's label;
    /// one that never did makes no Service call.
    pub async fn uninstall(&self, installation_id: &str) -> Result<(), RuntimeError> {
        let deployments = self.deployments_of(installation_id).await?;
        // The ServiceAccount's label covers an installation whose Deployment
        // a rename deleted before it was uninstalled. Neither read is a
        // Service call.
        let service_account = self
            .namespaced::<ServiceAccount>()
            .get_opt(&objects::service_account_name(installation_id))
            .await
            .map_err(kube_err)?;
        let served = deployments.iter().any(objects::deployment_serves_endpoint)
            || service_account
                .as_ref()
                .is_some_and(objects::service_account_serves_endpoint);
        if served {
            gone_is_fine(
                self.namespaced::<Service>()
                    .delete(
                        &objects::endpoint_service_name(installation_id),
                        &DeleteParams::default(),
                    )
                    .await,
            )?;
        }
        for d in deployments {
            if let Some(name) = d.metadata.name {
                gone_is_fine(
                    self.namespaced::<Deployment>()
                        .delete(&name, &DeleteParams::background())
                        .await,
                )?;
            }
        }
        gone_is_fine(
            self.namespaced::<ServiceAccount>()
                .delete(
                    &objects::service_account_name(installation_id),
                    &DeleteParams::default(),
                )
                .await,
        )
    }

    /// Every installation id something of ours still exists for — a
    /// Deployment or a ServiceAccount carrying the installation label and
    /// this release's owner stamp (or none, from before the stamp). Another
    /// release's objects are never ours to sweep.
    pub async fn workload_ids(&self) -> Result<BTreeSet<String>, RuntimeError> {
        let lp = ListParams::default().labels(LABEL_INSTALLATION);
        let owner = self.config.owner.as_deref();
        let mut ids = BTreeSet::new();
        for d in self
            .namespaced::<Deployment>()
            .list(&lp)
            .await
            .map_err(kube_err)?
            .items
        {
            // By label: a Deployment's name is for people, not keyed.
            if owned_by(d.metadata.labels.as_ref(), owner) {
                ids.extend(
                    d.metadata
                        .labels
                        .as_ref()
                        .and_then(|l| l.get(LABEL_INSTALLATION))
                        .filter(|id| scarab_plugin::is_installation_id(id))
                        .cloned(),
                );
            }
        }
        for sa in self
            .namespaced::<ServiceAccount>()
            .list(&lp)
            .await
            .map_err(kube_err)?
            .items
        {
            if owned_by(sa.metadata.labels.as_ref(), owner) {
                ids.extend(id_of(sa.metadata.name.as_deref()));
            }
        }
        Ok(ids)
    }

    /// What the cluster has of one installation's workload.
    pub async fn workload_state(
        &self,
        installation: &PluginInstallation,
    ) -> Result<WorkloadState, RuntimeError> {
        let installation_id = installation.id.as_str();
        let name = objects::deployment_name(installation);
        let Some(deployment) = self
            .namespaced::<Deployment>()
            .get_opt(&name)
            .await
            .map_err(kube_err)?
        else {
            return Ok(WorkloadState::Absent);
        };
        if deployment.spec.as_ref().and_then(|s| s.replicas) == Some(0) {
            return Ok(WorkloadState::Stopped);
        }
        let status = deployment.status.unwrap_or_default();
        if status.available_replicas.unwrap_or(0) >= 1 {
            return Ok(WorkloadState::Available);
        }
        for condition in status.conditions.unwrap_or_default() {
            let failed = (condition.type_ == "ReplicaFailure" && condition.status == "True")
                || (condition.type_ == "Progressing" && condition.status == "False");
            if failed {
                return Ok(WorkloadState::Failing(
                    condition
                        .message
                        .unwrap_or_else(|| condition.reason.unwrap_or(condition.type_)),
                ));
            }
        }
        let pods = self
            .namespaced::<Pod>()
            .list(&ListParams::default().labels(&format!("{LABEL_INSTALLATION}={installation_id}")))
            .await
            .map_err(kube_err)?;
        for pod in pods.items {
            let status = pod.status.unwrap_or_default();
            // The isolation self-check first: while it fails, the Plugin's
            // own container never starts, so only here is the reason.
            if let Some(why) = status
                .init_container_statuses
                .iter()
                .flatten()
                .find_map(self_check_failure)
            {
                return Ok(WorkloadState::Failing(why));
            }
            for cs in status.container_statuses.unwrap_or_default() {
                if let Some(waiting) = cs.state.and_then(|s| s.waiting) {
                    let reason = waiting.reason.unwrap_or_default();
                    if STUCK_REASONS.contains(&reason.as_str()) {
                        return Ok(WorkloadState::Failing(match waiting.message {
                            Some(m) if !m.is_empty() => format!("{reason}: {m}"),
                            _ => reason,
                        }));
                    }
                }
            }
        }
        // Not up and nothing stuck: an unbound storage claim keeps the Pod
        // Pending (unschedulable) — say so, naming the claim.
        if let Some(storage) = &installation.storage {
            match self
                .namespaced::<PersistentVolumeClaim>()
                .get_opt(&storage.claim)
                .await
                .map_err(kube_err)?
            {
                None => {
                    return Ok(WorkloadState::Failing(format!(
                        "storage: PersistentVolumeClaim `{}` does not exist in namespace `{}`; \
                         Scarab does not create it",
                        storage.claim, self.config.namespace
                    )))
                }
                Some(claim) => {
                    if let Some(waiting) = objects::storage_claim_waiting(storage, &claim) {
                        return Ok(WorkloadState::Starting(waiting));
                    }
                }
            }
        }
        Ok(WorkloadState::Starting(format!(
            "{}/1 replicas available",
            status.available_replicas.unwrap_or(0)
        )))
    }
}

/// Why the Pod's isolation self-check has failed, if it has: from its FIRST
/// failed run, not only once the kubelet backs off. The kubelet restarts a
/// failed init container at once the first time, so for the whole of that
/// second run (another full deadline) the state is `running` and only
/// `lastState` says it failed — waiting for `CrashLoopBackOff` reported a
/// Pod whose network was open for two minutes as merely "starting".
///
/// A run that has since passed (`terminated`, exit 0) clears it: the
/// Plugin then starts, and the replica count speaks for it. The verdict is
/// the check's last pass, which the kubelet keeps as the termination
/// message (`FallbackToLogsOnError`).
fn self_check_failure(init: &ContainerStatus) -> Option<String> {
    if init.name != objects::SELF_CHECK_CONTAINER {
        return None;
    }
    let state = init.state.as_ref();
    let current = state.and_then(|s| s.terminated.as_ref());
    if current.is_some_and(|t| t.exit_code == 0) {
        return None;
    }
    let failed_run = current
        .or_else(|| init.last_state.as_ref().and_then(|s| s.terminated.as_ref()))
        .filter(|t| t.exit_code != 0);
    let crash_looping = state
        .and_then(|s| s.waiting.as_ref())
        .and_then(|w| w.reason.as_deref())
        == Some("CrashLoopBackOff");
    if failed_run.is_none() && !crash_looping {
        return None;
    }
    let verdict = failed_run
        .and_then(|t| t.message.as_deref())
        .map(|m| m.trim().replace('\n', "; "))
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| "no verdict recorded".to_string());
    Some(format!(
        "the isolation self-check failed — this Pod's network on its node is not isolated \
         as plugin-egress requires, so the Plugin does not start: {verdict}"
    ))
}

/// The probe Pods created more than [`probe_protocol::PROBE_POD_DEADLINE_SECONDS`]
/// before `now` (Unix seconds). One with no creation time is left alone: it
/// cannot be shown to be dead.
fn stale_probe_pods(pods: &[Pod], now: i64) -> Vec<String> {
    pods.iter()
        .filter(|pod| {
            pod.metadata
                .creation_timestamp
                .as_ref()
                .is_some_and(|created| {
                    now - created.0.as_second() > probe_protocol::PROBE_POD_DEADLINE_SECONDS
                })
        })
        .filter_map(|pod| pod.metadata.name.clone())
        .collect()
}

fn id_of(name: Option<&str>) -> Option<String> {
    name.and_then(installation_id_of_service_account)
        .map(str::to_string)
}

/// Wait until `name` is Ready (the canary's readiness probe accepted a TCP
/// connection) and return its Pod IP.
async fn wait_for_ready_ip(pods: &Api<Pod>, name: &str) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + CANARY_READY_TIMEOUT;
    loop {
        let pod = pods
            .get(name)
            .await
            .map_err(|e| format!("reading the canary: {e}"))?;
        let status = pod.status.unwrap_or_default();
        if matches!(status.phase.as_deref(), Some("Failed") | Some("Succeeded")) {
            return Err(format!(
                "the canary exited ({})",
                status.message.unwrap_or_default()
            ));
        }
        let ready = status
            .conditions
            .unwrap_or_default()
            .iter()
            .any(|c| c.type_ == "Ready" && c.status == "True");
        if let (true, Some(ip)) = (ready, status.pod_ip.filter(|ip| !ip.is_empty())) {
            return Ok(ip);
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "the canary was not Ready within {}s",
                CANARY_READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// Wait for a checking Pod to finish and return its log.
async fn finished_log(pods: &Api<Pod>, name: &str) -> Result<String, String> {
    let deadline = tokio::time::Instant::now() + PROBE_PODS_TIMEOUT;
    loop {
        let pod = pods
            .get(name)
            .await
            .map_err(|e| format!("reading probe Pod {name}: {e}"))?;
        let phase = pod.status.and_then(|s| s.phase).unwrap_or_default();
        if phase == "Succeeded" || phase == "Failed" {
            return pods
                .logs(name, &LogParams::default())
                .await
                .map_err(|e| format!("reading probe Pod {name}'s log: {e}"));
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(format!(
                "probe Pod {name} did not finish within {}s (phase {phase:?})",
                PROBE_PODS_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

/// May this runtime use namespace `ns`, stamped `stamp`? Only when it knows
/// which release it is and the namespace is stamped for that release: two
/// releases sharing one plugin namespace would sweep each other's
/// workloads, so a namespace stamped for another release, or not stamped,
/// is refused (git-bug da0af59).
fn check_namespace_owner(
    ns: &str,
    stamp: Option<&String>,
    owner: Option<&str>,
) -> Result<(), RuntimeError> {
    let Some(owner) = owner else {
        return Err(RuntimeError::BaselineRefused(
            "SCARAB_PLUGIN_OWNER is not set, so the runtime cannot tell its plugin namespace \
             from another release's"
                .into(),
        ));
    };
    match stamp.map(String::as_str) {
        Some(s) if s == owner => Ok(()),
        Some(other) => Err(RuntimeError::BaselineRefused(format!(
            "namespace `{ns}` belongs to Scarab release `{other}` ({LABEL_OWNER}); this release \
             is `{owner}`, and two releases cannot share a plugin namespace"
        ))),
        None => Err(RuntimeError::BaselineRefused(format!(
            "namespace `{ns}` has no {LABEL_OWNER} label; label it {LABEL_OWNER}={owner} (the \
             chart's plugins.createNamespace does)"
        ))),
    }
}

/// Is an object with `labels` this release's to sweep: stamped for `owner`,
/// or not stamped at all (written before the stamp existed, and the
/// namespace check guarantees the namespace is this release's)?
fn owned_by(labels: Option<&BTreeMap<String, String>>, owner: Option<&str>) -> bool {
    match labels.and_then(|l| l.get(LABEL_OWNER)) {
        None => true,
        Some(stamp) => Some(stamp.as_str()) == owner,
    }
}

/// Does the policy the API server stored differ from the one applied? Both
/// specs are compared as JSON after removing what the server fills in on
/// its own (a null or an empty list, a missing port protocol it defaults to
/// TCP), so only a real change counts. An empty object is kept: an empty
/// `namespaceSelector` in a peer means every namespace, not this one.
fn policy_spec_drifted(applied: &NetworkPolicy, stored: &NetworkPolicy) -> bool {
    fn normal(np: &NetworkPolicy) -> serde_json::Value {
        let mut v = serde_json::to_value(&np.spec).unwrap_or(serde_json::Value::Null);
        tidy(&mut v);
        v
    }
    fn tidy(v: &mut serde_json::Value) {
        match v {
            serde_json::Value::Object(map) => {
                if map.contains_key("port") && !map.contains_key("protocol") {
                    map.insert("protocol".into(), "TCP".into());
                }
                for child in map.values_mut() {
                    tidy(child);
                }
                map.retain(|_, child| !is_empty(child));
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(tidy),
            _ => {}
        }
    }
    fn is_empty(v: &serde_json::Value) -> bool {
        match v {
            serde_json::Value::Null => true,
            serde_json::Value::Array(a) => a.is_empty(),
            _ => false,
        }
    }
    normal(applied) != normal(stored)
}

/// Stopped means the token is revoked (no ServiceAccount) and nothing is
/// scheduled: every Deployment of the installation (whatever its name; none
/// at all is fine) has zero replicas. A Deployment with no replicas field
/// runs one.
fn already_stopped(service_account: bool, deployment_replicas: &[Option<i32>]) -> bool {
    !service_account && deployment_replicas.iter().all(|r| *r == Some(0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::core::v1::{
        ContainerState, ContainerStateRunning, ContainerStateTerminated, ContainerStateWaiting,
    };
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};

    fn terminated(exit_code: i32, message: &str) -> ContainerState {
        ContainerState {
            terminated: Some(ContainerStateTerminated {
                exit_code,
                message: Some(message.to_string()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn self_check(state: ContainerState, last: Option<ContainerState>) -> ContainerStatus {
        ContainerStatus {
            name: objects::SELF_CHECK_CONTAINER.to_string(),
            state: Some(state),
            last_state: last,
            ..Default::default()
        }
    }

    const OPEN: &str = "SCARAB_PROBE broker reached\nSCARAB_PROBE internet reached\n\
                        isolation self-check FAILED\n";

    /// The kind tier's bug: the first failed run is followed AT ONCE by a
    /// second one (no backoff yet), so `CrashLoopBackOff` came only after
    /// two deadlines and the workload read as "starting" all along. Every
    /// state after a failed run is failing, with the verdict.
    #[test]
    fn a_self_check_is_failing_from_its_first_failed_run() {
        let running = ContainerState {
            running: Some(ContainerStateRunning::default()),
            ..Default::default()
        };
        let backing_off = ContainerState {
            waiting: Some(ContainerStateWaiting {
                reason: Some("CrashLoopBackOff".to_string()),
                ..Default::default()
            }),
            ..Default::default()
        };
        for status in [
            self_check(terminated(1, OPEN), None),
            self_check(running, Some(terminated(1, OPEN))),
            self_check(backing_off, Some(terminated(1, OPEN))),
        ] {
            let why = self_check_failure(&status).expect("failing");
            assert!(why.contains("isolation self-check failed"), "{why}");
            assert!(why.contains("SCARAB_PROBE internet reached"), "{why}");
        }
    }

    #[test]
    fn a_self_check_still_running_or_passed_is_not_failing() {
        let running = ContainerState {
            running: Some(ContainerStateRunning::default()),
            ..Default::default()
        };
        assert_eq!(self_check_failure(&self_check(running, None)), None);
        // Passed on a retry: the earlier failure no longer holds the Plugin.
        assert_eq!(
            self_check_failure(&self_check(terminated(0, ""), Some(terminated(1, OPEN)))),
            None
        );
        // Another init container's failure is not the self-check's verdict.
        let mut other = self_check(terminated(1, OPEN), None);
        other.name = "something-else".to_string();
        assert_eq!(self_check_failure(&other), None);
    }

    fn probe_pod_created_at(name: &str, created: Option<i64>) -> Pod {
        Pod {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                creation_timestamp: created
                    .map(|secs| Time(k8s_openapi::jiff::Timestamp::from_second(secs).unwrap())),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    /// The leftover sweep must not kill another replica's probe in flight
    /// (a lease handover mid-probe): only Pods past the probe deadline go.
    #[test]
    fn only_probe_pods_past_their_deadline_are_swept() {
        let now = 1_000_000;
        let pods = [
            probe_pod_created_at("in-flight", Some(now - 30)),
            probe_pod_created_at(
                "at-the-deadline",
                Some(now - probe_protocol::PROBE_POD_DEADLINE_SECONDS),
            ),
            probe_pod_created_at(
                "abandoned",
                Some(now - probe_protocol::PROBE_POD_DEADLINE_SECONDS - 1),
            ),
            probe_pod_created_at("no-creation-time", None),
        ];
        assert_eq!(stale_probe_pods(&pods, now), vec!["abandoned".to_string()]);
    }

    /// git-bug da0af59 (4): a namespace is usable only when stamped for this
    /// release; objects are swept only when stamped for it, or not at all.
    #[test]
    fn a_namespace_and_its_objects_belong_to_one_release() {
        let mine = "scarab.prod".to_string();
        let theirs = "scarab-staging.scarab".to_string();
        assert!(check_namespace_owner("p", Some(&mine), Some("scarab.prod")).is_ok());
        for (stamp, owner, says) in [
            (
                Some(&theirs),
                Some("scarab.prod"),
                "belongs to Scarab release",
            ),
            (
                None,
                Some("scarab.prod"),
                "has no scarab.io/plugin-runtime-owner",
            ),
            (Some(&mine), None, "SCARAB_PLUGIN_OWNER is not set"),
        ] {
            let err = check_namespace_owner("p", stamp, owner)
                .unwrap_err()
                .to_string();
            assert!(err.contains(says), "{err}");
        }

        let labels = |stamp: Option<&str>| {
            let mut l = BTreeMap::from([(LABEL_INSTALLATION.to_string(), "1".to_string())]);
            if let Some(s) = stamp {
                l.insert(LABEL_OWNER.to_string(), s.to_string());
            }
            l
        };
        assert!(owned_by(
            Some(&labels(Some("scarab.prod"))),
            Some("scarab.prod")
        ));
        assert!(
            owned_by(Some(&labels(None)), Some("scarab.prod")),
            "from before the stamp"
        );
        assert!(!owned_by(
            Some(&labels(Some("scarab-staging.scarab"))),
            Some("scarab.prod")
        ));
    }

    /// git-bug da0af59 (3): a stored policy that differs from the applied
    /// one is drift; what the API server fills in on its own is not.
    #[test]
    fn a_stored_policy_that_differs_from_the_applied_one_is_drift() {
        let applied = objects::probe_control_egress_policy("scarab-plugins");
        assert!(!policy_spec_drifted(&applied, &applied.clone()));

        // The server's own filling-in: an empty ingress list, a protocol
        // left out where it defaults to TCP.
        let mut filled = applied.clone();
        let spec = filled.spec.as_mut().unwrap();
        spec.ingress = Some(vec![]);
        let mut tcp_defaulted = applied.clone();
        for rule in tcp_defaulted
            .spec
            .as_mut()
            .unwrap()
            .egress
            .iter_mut()
            .flatten()
        {
            for port in rule.ports.iter_mut().flatten() {
                if port.protocol.as_deref() == Some("TCP") {
                    port.protocol = None;
                }
            }
        }
        assert!(!policy_spec_drifted(&applied, &filled));
        assert!(!policy_spec_drifted(&applied, &tcp_defaulted));

        // A webhook that widens it: an extra allow-all egress rule.
        let mut widened = applied.clone();
        widened
            .spec
            .as_mut()
            .unwrap()
            .egress
            .get_or_insert_with(Vec::new)
            .push(Default::default());
        assert!(policy_spec_drifted(&applied, &widened));

        // A webhook that widens an existing peer to every namespace: an
        // empty namespaceSelector beside its pod selector, which the
        // comparison must not drop as "empty".
        let mut same_namespace = applied.clone();
        same_namespace
            .spec
            .as_mut()
            .unwrap()
            .egress
            .as_mut()
            .unwrap()[0]
            .to
            .as_mut()
            .unwrap()[0]
            .namespace_selector = None;
        let mut every_namespace = same_namespace.clone();
        every_namespace
            .spec
            .as_mut()
            .unwrap()
            .egress
            .as_mut()
            .unwrap()[0]
            .to
            .as_mut()
            .unwrap()[0]
            .namespace_selector = Some(Default::default());
        assert!(policy_spec_drifted(&same_namespace, &every_namespace));

        // A webhook that drops Egress from the policy types.
        let mut narrowed = applied.clone();
        narrowed.spec.as_mut().unwrap().policy_types = Some(vec!["Ingress".into()]);
        assert!(policy_spec_drifted(&applied, &narrowed));
    }

    /// git-bug da0af59 (11): only a revoked token with nothing scheduled
    /// counts as stopped; anything else is stopped again.
    #[test]
    fn stopped_means_no_service_account_and_nothing_scheduled() {
        assert!(already_stopped(false, &[]));
        assert!(already_stopped(false, &[Some(0)]));
        assert!(
            !already_stopped(true, &[Some(0)]),
            "the token still verifies"
        );
        assert!(!already_stopped(false, &[Some(1)]), "scaled back up");
        assert!(
            !already_stopped(false, &[None]),
            "no replicas field runs one"
        );
        assert!(!already_stopped(true, &[]));
        // An old-named Deployment still running is not stopped.
        assert!(!already_stopped(false, &[Some(0), Some(1)]));
        assert!(already_stopped(false, &[Some(0), Some(0)]));
    }
}
