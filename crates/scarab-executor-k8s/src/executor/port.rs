//! The engine's `Executor` port for [`K8sExecutor`].

use super::{ignore_missing, K8sExecutor, CANCEL_GRACE_SECS};
use crate::admission::{
    admission_policy_refusal, dry_run_create, dry_run_stored, overlay_may_be_refused,
    overlay_refusal, DryRun,
};
use crate::drain::DriveErr;
use crate::executor::logs::container_log_state;
use crate::names::{
    made_for_process_sandbox, pod_name, unit_secret_names, ANNOTATION_ARTIFACTS,
    ANNOTATION_CACHE_KEY, ANNOTATION_CACHE_ROOTS, ANNOTATION_WS_IDENTITY, ANNOTATION_WS_ROOT,
    SERVICE_POD_CONTAINER, STEP_CONTAINER, WORKSPACE_EGRESS_CONTAINER,
};
use crate::overlay::cluster_role::cluster_token_refusal;
use crate::overlay::{
    apply_placement, apply_service_placement, host_network_refusal, PlacementError,
};
use crate::pod::build_pod;
use crate::pod::credential_server::{
    credential_server_restarted, identity_placement_refusal, with_credential_server,
};
use crate::pod::process_sandbox::{
    api_refusal, made_without_process_sandbox, process_sandbox_refusal,
    with_buildkit_process_sandbox, SandboxCheck,
};
use crate::pod::services::{
    build_network_policy, build_service, build_service_pod, consumers_of_service_selector,
    service_deleted_by_teardown, service_held, service_object_names, service_resource_name,
    service_unit_adoptable, services_of_pod_selector, step_host_alias, teardown_labels,
    StepAliasRefusal,
};
use crate::pod::workspace::{
    egress_done_marker, sandbox_is_launchable, workspace_feed_is_satisfiable,
};
use crate::status::settle::{
    init_container_running, pod_results_delivery_failure, results_settled_state, settled_state,
    settling_hint, waiting_for_a_turn, workspace_leg, WorkspaceLeg,
};
use crate::status::{
    latest_warning_message, may_have_user_namespace_sandbox_failure, pod_infra_condition,
    pod_scheduled_at, unix_now_secs, user_namespace_sandbox_failure, with_unschedulable_grace,
    workspace_fetch_terminated, FAILED_CREATE_POD_SANDBOX,
};
use async_trait::async_trait;
use k8s_openapi::api::core::v1::{HostAlias, Pod, Service};
use k8s_openapi::api::networking::v1::NetworkPolicy;
use kube::api::{Api, DeleteParams, ListParams, PostParams, Preconditions};
use scarab_engine::ports::{
    ExecHandle, ExecState, FailureClass, LogChunks, LogFrom, LogSourceRef, LogSourceState,
};
use scarab_engine::{ExecError, Executor, InfraCondition, RunId, StepRun, StepSpec};

impl K8sExecutor {
    /// The most recent `Warning` Event about `pod`, as a bounded message — the
    /// text `kubectl describe pod` prints under Events, and the only place
    /// `FailedScheduling` / `FailedMount` / `FailedCreatePodSandBox` detail
    /// exists. The Pod object itself does not carry it.
    ///
    /// Read on the observer's cadence and only when the Pod's own status left
    /// the message blank, so this is not a per-tick cost on healthy steps. The
    /// caller treats every error here as "no message" — a missing RBAC grant
    /// must degrade the diagnosis, never the run.
    ///
    /// `scheduled_at` is when the Pod was bound to a node, if it has been:
    /// see [`latest_warning_message`] for why events before it are dropped.
    async fn pod_warning_event(
        &self,
        pod: &str,
        scheduled_at: Option<k8s_openapi::jiff::Timestamp>,
    ) -> Result<Option<String>, ExecError> {
        use k8s_openapi::api::core::v1::Event;
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let events: Api<Event> = Api::namespaced(client, &self.namespace);
        // Events are namespaced and keyed to the object they describe; the field
        // selector keeps this to the one Pod rather than listing the namespace.
        let params = kube::api::ListParams::default()
            .fields(&format!("involvedObject.name={pod}"))
            .limit(64);
        let list = events
            .list(&params)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(latest_warning_message(list.items, scheduled_at))
    }

    /// A build step's Pod the node cannot start in a user namespace of its
    /// own, from the Pod's Events ([`user_namespace_sandbox_failure`],
    /// git-bug dfa1b5f), as the failed state `poll` reports. Asked only while
    /// [`may_have_user_namespace_sandbox_failure`] holds, so a Pod Scarab did
    /// not make for BuildKit's process sandbox costs no Event read. Only the
    /// `FailedCreatePodSandBox` Events about this Pod, by its uid, are
    /// listed, so other Events cannot push the newest one out of the page.
    /// Best-effort: an Event read that fails (no RBAC grant, an API error)
    /// leaves the Pod's own state, and the engine's provisioning deadline
    /// still bounds it.
    async fn read_user_namespace_sandbox_failure(&self, pod: &Pod) -> Option<ExecState> {
        use k8s_openapi::api::core::v1::Event;
        let name = pod.metadata.name.as_deref()?;
        let uid = pod.metadata.uid.as_deref()?;
        let client = self.client.clone()?;
        let events: Api<Event> = Api::namespaced(client, &self.namespace);
        let params = ListParams::default()
            .fields(&format!(
                "involvedObject.name={name},involvedObject.uid={uid},\
                 reason={FAILED_CREATE_POD_SANDBOX}"
            ))
            .limit(64);
        match events.list(&params).await {
            Ok(list) => user_namespace_sandbox_failure(pod, &list.items, unix_now_secs()),
            Err(e) => {
                tracing::debug!(
                    pod = %name, error = %e,
                    "could not read Pod events for a user-namespace sandbox failure"
                );
                None
            }
        }
    }

    /// The `/etc/hosts` entries of a Step of Take `take` of `run` that opts
    /// into the shared services `uses`: each declared name mapped to the
    /// ClusterIP of its own Run's and Take's Service ([`service_host_alias`]),
    /// so two Runs that both declare `db` reach their own (git-bug 4f065ab),
    /// and a Step of an earlier Take never reaches a later Take's instance
    /// (git-bug 4f40f09). A service whose Run has no
    /// Service of its own is a launch error, which the scheduler retries:
    /// the Step's services are ready before it launches, so the Service is
    /// there unless something removed it, and a Step without the entry would
    /// resolve the bare name through cluster DNS.
    ///
    /// With each entry, the unit (the Take's own Service and service Pod,
    /// one name) when the entry names the Take's own Service; `None` when it
    /// names a Service an older binary made.
    async fn service_host_aliases(
        &self,
        run: &RunId,
        uses: &[String],
        take: Option<i64>,
    ) -> Result<Vec<(HostAlias, Option<String>)>, ExecError> {
        if uses.is_empty() {
            return Ok(Vec::new());
        }
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let services: Api<Service> = Api::namespaced(client, &self.namespace);
        let mut aliases = Vec::with_capacity(uses.len());
        for name in uses {
            let mut found: Vec<Option<Service>> = Vec::new();
            let objects = take.map(|t| service_object_names(&run.0, name, t));
            for object in objects.into_iter().flatten() {
                found.push(
                    services
                        .get_opt(&object)
                        .await
                        .map_err(|e| ExecError::Launch(e.to_string()))?,
                );
            }
            let found: Vec<Option<&Service>> = found.iter().map(Option::as_ref).collect();
            // The Take's own Service comes first; when it is there, the
            // entry names it.
            let unit = take
                .filter(|_| found.first().copied().flatten().is_some())
                .map(|t| service_resource_name(&run.0, name, t));
            let own = self.own_container_urls();
            let alias = match step_host_alias(&run.0, &self.namespace, name, take, &found, &own) {
                Ok(alias) => alias,
                Err(StepAliasRefusal::NoTake) => {
                    return Err(ExecError::Launch(format!(
                        "the Step uses shared service `{name}` but names no service Take, so \
                         which Take's Service it may reach is not known"
                    )))
                }
                Err(StepAliasRefusal::NoService) => {
                    return Err(ExecError::Launch(format!(
                        "shared service `{name}` has no Service of this Run in namespace `{}`",
                        self.namespace
                    )))
                }
                Err(StepAliasRefusal::Shadows(host)) => {
                    return Err(ExecError::Refused(format!(
                        "shared service `{name}` would take the name `{host}`, which Scarab's own \
                         containers in the step Pod reach; give the service another name"
                    )))
                }
            };
            aliases.push((alias, unit));
        }
        Ok(aliases)
    }

    /// The first of `units` (a used service's name and its unit) that no
    /// longer serves (`unit_serves`): its Take's Service or its service Pod
    /// is gone, or the Pod is being deleted. A teardown deletes the Pod
    /// before it asks for the Run's Steps and the Service after, so a Step
    /// created after that question finds the unit not serving here, read
    /// before its hosts entries are (git-bug 4f40f09).
    async fn unit_not_serving<'u>(
        &self,
        units: &'u [(String, String)],
    ) -> Result<Option<&'u str>, ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let services: Api<Service> = Api::namespaced(client.clone(), &self.namespace);
        let pods: Api<Pod> = Api::namespaced(client, &self.namespace);
        let err = |e: kube::Error| ExecError::Launch(e.to_string());
        for (name, unit) in units {
            let pod = pods.get_opt(unit).await.map_err(err)?;
            let service = services.get_opt(unit).await.map_err(err)?;
            if !unit_serves(service.as_ref(), pod.as_ref()) {
                return Ok(Some(name.as_str()));
            }
        }
        Ok(None)
    }

    /// The addresses Scarab's own containers in a step Pod reach: the
    /// results sidecar's server, and the workspace fetcher's Depot with
    /// each Cache home replica (`step_host_alias`).
    fn own_container_urls(&self) -> Vec<String> {
        let mut urls: Vec<String> = self
            .results_egress
            .iter()
            .map(|e| e.base_url.clone())
            .collect();
        if let Some(fetch) = &self.workspace_fetch {
            urls.push(fetch.url.clone());
            if let Some(home) = &fetch.cache_home {
                urls.extend((0..home.replicas).map(|ordinal| {
                    home.url_template
                        .replace(crate::cache_home::ORDINAL_PLACEHOLDER, &ordinal.to_string())
                }));
            }
        }
        urls
    }
}

#[async_trait]
impl Executor for K8sExecutor {
    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        let pods = self.pods()?;
        let name = pod_name(step);

        // ADR-0061 s3-feed, fail-closed and BEFORE any Pod exists: a Step with
        // input snapshots is provisioned by the fetcher talking to the workspace
        // service, and there is no control-plane feed to fall back on. Refusing
        // here (rather than creating a Pod whose `/workspace` would silently be
        // empty) is the whole point — an empty workspace does not fail, it
        // produces a wrong answer, and a wrong answer in the durable record is
        // the one thing this product may not do (CONTEXT.md §2).
        workspace_feed_is_satisfiable(
            spec,
            self.workspace_cas.is_some(),
            self.workspace_fetch.as_ref(),
        )
        .map_err(ExecError::Launch)?;
        sandbox_is_launchable(spec).map_err(ExecError::Launch)?;

        // Re-attach: if the Pod already exists (a prior launch we may not have
        // observed completing), adopt it instead of creating a duplicate.
        let existing = pods
            .get_opt(&name)
            .await
            .map_err(|e| ExecError::Launch(e.to_string()))?;
        if let Some(pod) = existing {
            return self.adopt(&pods, pod, step, spec).await;
        }

        let mut pod = build_pod(
            &name,
            &self.namespace,
            step,
            spec,
            self.results_egress.as_ref(),
            self.default_step_timeout_secs,
            self.workspace_cas.is_some(),
            self.workspace_fetch.as_ref(),
        );
        // A `rootless-buildkit` Step: BuildKit's process sandbox unless the
        // operator turned it off, then the Pod of 0.11.1 (git-bug dfa1b5f).
        // Before the placement overlay, and before the copy kept for the
        // overlay's dry run below.
        pod = with_buildkit_process_sandbox(pod, spec, self.buildkit_process_sandbox);
        // A build step that holds credentials needs it (git-bug 3cd6b6d). The
        // placement below may not change what was added here, and
        // `process_sandbox_refusal` checks the rest.
        if let Some(why) = self.sandbox_credential_refusal(&pod, spec, SandboxCheck::Placed) {
            return Err(ExecError::Refused(why));
        }
        // The Run's shared services by their declared names (git-bug 4f065ab),
        // set before the overlay so the Pod tried without it keeps them.
        let entries = self
            .service_host_aliases(&step.run, &spec.uses, spec.service_take)
            .await?;
        let units: Vec<(String, String)> = spec
            .uses
            .iter()
            .zip(&entries)
            .filter_map(|(name, (_, unit))| Some((name.clone(), unit.clone()?)))
            .collect();
        // A service whose Pod is gone (evicted, its node lost) is not
        // running, and no retry brings it back: the Step fails with that
        // reason rather than a launch error retried until the Run
        // dead-letters (git-bug 4f40f09).
        if let Some(name) = self.unit_not_serving(&units).await? {
            return Err(not_running(name));
        }
        let aliases: Vec<HostAlias> = entries.into_iter().map(|(alias, _)| alias).collect();
        pod.spec.get_or_insert_with(Default::default).host_aliases =
            (!aliases.is_empty()).then(|| aliases.clone());
        // ADR-0055: stamp the baseline, merge the named PlacementProfiles + the
        // governed k8s_overlay, and apply requested resources — fallible because a
        // named profile might not exist in the registry (fail-closed).
        // A refusal of the step author's overlay is the step's to fail with
        // (`Refused` → a `Config` failure naming the field), not a launch
        // error the scheduler retries until it dead-letters the Run.
        // Kept to ask the API server, if it refuses the Pod, whether the
        // step's overlay is the cause (below).
        let unplaced = spec.k8s_overlay.is_some().then(|| pod.clone());
        let pod = apply_placement(pod, &step.step.0, spec, &self.placement)
            .map_err(PlacementError::into_exec_error)?;
        // A step with one upstream prefers the node the upstream ran on
        // (GH 287), added to the affinity the placement left.
        let pod = self
            .upstream_nodes
            .prefer(pod, &self.placement, &pods, step)
            .await;
        // The credential server (ADR-0090), when the Step reads a cloud
        // identity through it: after every placement layer, so it is the
        // Pod's first init container whatever a layer adds.
        let pod = with_credential_server(pod, spec, &self.credential_server_image);
        // An operator layer that sets the step container's resources
        // replaces the ones the Step declares (git-bug 869e9e3, P3).
        let taken = self.placement.taken_from(spec);
        let first_attempt = step
            .current_attempt()
            .and_then(|a| a.id.number())
            .is_none_or(|n| n == 1);
        if !taken.resources_replaced_by.is_empty() && first_attempt {
            tracing::warn!(
                run = %step.run.0,
                step = %step.step.0,
                layers = %taken.resources_replaced_by.join(", "),
                "the step's declared `resources:` are replaced by the operator's placement config"
            );
        }
        // A Step with cloud identities runs without the ServiceAccount the
        // placement gives every Step (git-bug 5eeceea). The Run page says so
        // from the Run's creation on.
        if let Some(account) = taken.service_account {
            if first_attempt {
                tracing::info!(
                    run = %step.run.0,
                    step = %step.step.0,
                    service_account = %account.name,
                    layer = %account.layer,
                    "a step with cloud identities does not get the ServiceAccount of the \
                     operator's placement"
                );
            }
        }
        // The Run page says what the config says now; this line is the record
        // of where each Attempt went (git-bug 625c337): a Retry can go
        // elsewhere. A capability is any text an org admin granted, so it is
        // written escaped.
        if let Some(placed) = self.placement.privileged_placement(spec) {
            tracing::info!(
                run = %step.run.0,
                step = %step.step.0,
                attempt = step.current_attempt().map(|a| a.id.0.as_str()),
                profile = %placed.profile,
                added = placed.added,
                because = ?placed.because,
                "a step with a privileged grant runs on a privileged-only placement profile"
            );
        }
        // A profile that carries a registry credential, named by a Step the
        // launch found not eligible for one, was left out: the Step runs
        // without it (git-bug 869e9e3). Said here, where the Run is known.
        if spec
            .registry_auth
            .as_ref()
            .is_some_and(|a| !a.credential_eligible)
        {
            for name in spec
                .placement_profiles
                .iter()
                .filter(|name| self.placement.carries_registry_credential(name))
            {
                tracing::warn!(
                    run = %step.run.0,
                    step = %step.step.0,
                    profile = %name,
                    "placement profile left out: it carries a registry credential, and this \
                     launch did not find the step eligible for one (a fork pull request, a \
                     locked-out Run, or a step its library's trust does not cover)"
                );
            }
        }
        // On the host network the kubelet ignores the hosts entries set
        // above (git-bug 4f065ab): the Step would resolve its services
        // through the node's DNS. The operator's placement is the cause, and
        // no retry changes it.
        if let Some(why) = host_network_refusal(&pod, &spec.uses) {
            return Err(ExecError::Refused(why));
        }
        // On the host network the credential server's 127.0.0.1 is the
        // node's, where any Pod on the host network can call it or take its
        // port; with a shared or host process namespace other processes read
        // the identity files through /proc. The operator's placement is the
        // cause.
        if let Some(why) = identity_placement_refusal(&pod, spec) {
            return Err(ExecError::Refused(why));
        }
        // A Pod made for BuildKit's process sandbox (git-bug dfa1b5f) that
        // the placement left without `hostUsers: false` or `procMount:
        // Unmasked`, or put in a host namespace, is refused before anything
        // is sent: Kubernetes would refuse a host namespace with a launch
        // error retried until the Run dead-letters.
        if let Some(why) = process_sandbox_refusal(&pod, SandboxCheck::Placed) {
            return Err(ExecError::Refused(why));
        }
        let pod = with_unschedulable_grace(pod, self.unschedulable_grace_secs);
        // The API server stores a Pod whose fields it does not support
        // without them: a Pod made for the sandbox may be stored without
        // `hostUsers: false` or `procMount: Unmasked`, and would run from
        // the create until the check after it deletes it. A dry run first
        // shows what it would store, and such a Pod is refused with none
        // stored. The same dry run shows a cloud role an admission webhook
        // would give the Pod of a Step with cloud identities (git-bug
        // 5eeceea). A dry run that fails or is denied leaves the answer to
        // the create below, whose errors are read as for any Pod.
        if made_for_process_sandbox(&pod) || !spec.identities.is_empty() {
            match dry_run_stored(&pods, &pod).await {
                Ok(would) => {
                    let at = SandboxCheck::DryRun;
                    if let Some(why) = process_sandbox_refusal(&would, at)
                        .or_else(|| cluster_token_refusal(&would, spec, &self.placement, at))
                    {
                        return Err(ExecError::Refused(why));
                    }
                }
                Err(e) => tracing::info!(pod = %name, error = %e,
                    "a dry-run create of a step Pod failed"),
            }
        }
        match pods.create(&PostParams::default(), &pod).await {
            Ok(created) => {
                // The backstop for the dry run: an API server (or a webhook)
                // that answered it with the fields and stored the Pod
                // without them, or changed the Pod in another way a launch
                // refuses. Checked first, so no Secret is written for it.
                if let Some(why) = self.stored_pod_refusal(&created, spec) {
                    return self
                        .refuse_stored_pod(&pods, created, why, step, spec)
                        .await;
                }
                // The Services were read before the Pod existed: a teardown
                // that checked for this Run's Steps in between found none and
                // may have deleted one, its address free for another Service
                // (git-bug 4f065ab). Read them again; a Pod whose entries no
                // longer hold is deleted, and the launch fails.
                if !aliases.is_empty() {
                    // The units first, then the entries: a teardown deletes
                    // the service Pod before it asks for the Run's Steps,
                    // so a unit still serving here was asked about after
                    // this Pod existed, and its teardown keeps the Service.
                    let serving = self.unit_not_serving(&units).await;
                    let now = self
                        .service_host_aliases(&step.run, &spec.uses, spec.service_take)
                        .await
                        .map(|entries| {
                            entries
                                .into_iter()
                                .map(|(alias, _)| alias)
                                .collect::<Vec<_>>()
                        });
                    let unread = serving.as_ref().err().or(now.as_ref().err());
                    if let Some(e) = unread {
                        tracing::warn!(pod = %name, error = %e,
                            "the shared services of a step Pod could not be read again");
                    }
                    let refusal = match serving {
                        Ok(None) if host_aliases_hold(&aliases, now.as_deref().ok()) => None,
                        Ok(Some(name)) => Some(not_running(name)),
                        _ => Some(ExecError::Launch(format!(
                            "a shared service this Step uses ({}) lost its Service, or its \
                             address changed, while the Step's Pod was created; the Pod was \
                             deleted",
                            spec.uses.join(", ")
                        ))),
                    };
                    if let Some(refusal) = refusal {
                        ignore_missing(pods.delete(&name, &DeleteParams::default()).await)?;
                        return Err(refusal);
                    }
                }
                self.ensure_step_secrets(&name, &created, step, spec)
                    .await?;
                Ok(ExecHandle(name))
            }
            // A concurrent launcher (or a re-drive) won the create race — the
            // Pod now exists. Adopt it, but still upsert its Secrets: the create
            // winner may have created the Pod and not (yet) provisioned them,
            // and a Pod that mounts a Secret which never appears stays in
            // FailedMount forever. Fetch the live Pod so the Secrets are
            // owner-referenced to it, mirroring the re-attach path above.
            Err(kube::Error::Api(ae)) if ae.code == 409 => {
                match pods
                    .get_opt(&name)
                    .await
                    .map_err(|e| ExecError::Launch(e.to_string()))?
                {
                    Some(pod) => self.adopt(&pods, pod, step, spec).await,
                    None => Ok(ExecHandle(name)),
                }
            }
            // An overlay that keeps to the author's fields can still make a
            // Pod the API server refuses (a label value it does not accept, a
            // memory request above the limit, a field Pod Security or a
            // LimitRange denies with a 403). Ask it twice with dry runs: the
            // same Pod is denied again (the denial was not of the moment) and
            // the Pod without the overlay passes (the overlay is the cause).
            // Then the step fails with the API's reason instead of a launch
            // error the scheduler retries until the Run dead-letters. A
            // denial gone by the dry run (a ServiceAccount not there yet, a
            // webhook that answers per call) and an invalid operator
            // baseline or profile (its dry run fails too) stay launch errors.
            // A Pod the chart's step Pod admission policy refuses (git-bug
            // 07f0de3) fails the step the same way: the refusal is permanent,
            // so a retry would only dead-letter the Run.
            Err(e) => {
                // A Pod made for BuildKit's process sandbox that the API
                // server refuses for its user namespace fields (git-bug
                // dfa1b5f) is refused again on every retry: the step fails
                // with the setting that builds without it.
                if let Some(why) = api_refusal(&pod, &e) {
                    return Err(ExecError::Refused(why));
                }
                if let Some(refused) = admission_policy_refusal(&e) {
                    return Err(refused);
                }
                let refusal = match (&e, unplaced) {
                    (kube::Error::Api(ae), Some(unplaced))
                        if overlay_may_be_refused(ae.code, &ae.message) =>
                    {
                        let again = dry_run_create(&pods, &pod).await;
                        // Only a Pod denied again is worth the second request.
                        let passes_without = match again {
                            DryRun::Denied { .. } => Some(
                                self.passes_without_overlay(&pods, unplaced, &step.step.0, spec)
                                    .await,
                            ),
                            _ => None,
                        };
                        overlay_refusal(ae.code, &ae.message, Some(&again), passes_without)
                    }
                    _ => None,
                };
                Err(refusal.unwrap_or_else(|| ExecError::Launch(e.to_string())))
            }
        }
    }

    async fn poll(&self, handle: &ExecHandle) -> Result<ExecState, ExecError> {
        let pods = self.pods()?;
        match pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
        {
            Some(pod) => {
                // The credential server restarted (ADR-0090): another process
                // may have held its port meanwhile. The Pod is stopped, so
                // the Step makes no more requests to whatever holds the port
                // now, and the Attempt fails as infrastructure. Before the
                // workspace leg: nothing the Step wrote after the restart is
                // to be trusted as output.
                if let Some(cause) = credential_server_restarted(&pod) {
                    if crate::status::pod_may_still_run(&pod, unix_now_secs()) {
                        self.cancel(handle).await?;
                    }
                    return Ok(ExecState::Failed {
                        exit_code: None,
                        class: FailureClass::Infra {
                            never_started: !crate::status::step_container_started(&pod),
                        },
                        cause: Some(cause),
                    });
                }
                // A build step's Pod the node cannot run in a user namespace
                // of its own sits in ContainerCreating, its cause only in an
                // Event (git-bug dfa1b5f). Before the workspace leg, which
                // has nothing to do for a Pod whose containers never start.
                if may_have_user_namespace_sandbox_failure(&pod) {
                    if let Some(failed) = self.read_user_namespace_sandbox_failure(&pod).await {
                        return Ok(failed);
                    }
                }
                // Workspace orchestration (ADR-0029/0045): feed the init
                // container / snapshot the finished workspace. Both legs are
                // idempotent and derive ALL state from the Pod itself, so an
                // adopted Pod after a control-plane restart resumes cleanly.
                if self.workspace_cas.is_some() {
                    // Decided BEFORE any exec into the egress (git-bug
                    // 0440e6a): past the sidecar reporting ceiling an egress
                    // still showing `running` is a lost node, so every exec
                    // into it fails, and `drive_workspace`'s Transient return
                    // kept `settled_state`'s ceiling verdict unreachable — the
                    // Pod errored on every poll until its Run dead-lettered.
                    // Skip straight to that verdict, which owns what a lost
                    // node forfeits: no root, or declared artifacts never
                    // harvested, is the retried Infra failure — never green.
                    let now = unix_now_secs();
                    if workspace_leg(&pod, now) == WorkspaceLeg::PastCeiling {
                        return Ok(settling_hint(
                            settled_state(&pod, self.artifact_store.is_some(), now),
                            &pod,
                            now,
                        ));
                    }
                    // Without a turn, do not wait for one here: the caller
                    // drives other Steps meanwhile and polls this one again.
                    let _turn = match self.save_owed(&pod).then(|| self.saves.try_acquire()) {
                        Some(Err(_)) => return Ok(waiting_for_a_turn(&pod, now)),
                        Some(Ok(turn)) => Some(turn),
                        None => None,
                    };
                    let released = match self.drive_workspace(&pods, &pod).await {
                        Ok(released) => released,
                        // Permanent and author-fixable (ADR-0007): the step ran and
                        // exited 0, but did not honor its declared `outputs:`
                        // contract. Retrying the identical spec cannot fix it, so
                        // fail fast with a developer verdict (`Config`) rather than
                        // burn the infra retry budget and dead-letter as an
                        // operator problem it is not. The Pod is left for its logs.
                        Err(DriveErr::OutputContract(msg)) => {
                            eprintln!("scarab-executor: {msg} (pod {})", handle.0);
                            // Terminal verdict: nothing more is owed from the
                            // workspace, so release the egress sidecar before
                            // reporting it (e10cf7e). This bail happens BEFORE
                            // drive_workspace's own release, and the sidecar
                            // ignores SIGTERM by design — without the touch it
                            // loops forever and the Pod stays phase-Running,
                            // holding node resources and its emptyDir, matched
                            // by no reaper. Releasing forfeits nothing: the Pod
                            // terminates and is kept for its logs exactly like
                            // the normal failed path — deliberately NOT an
                            // executor.cancel from the scheduler, which would
                            // delete the Pod and destroy the logs. Best-effort,
                            // and best-effort is ALL there is: this return is a
                            // terminal verdict, the scheduler settles the
                            // Attempt and marks it dispatched, and NO later
                            // poll re-enters this arm — so this exec is the one
                            // and only release attempt. If it fails, the
                            // SIGTERM-proof sidecar strands the Pod
                            // phase-Running until an operator acts (the error
                            // log below names the remedy). The failure must
                            // never mask or alter the classification. Artifact
                            // harvest is skipped on this arm because drive
                            // bailed before it — pre-existing, out of scope
                            // here.
                            if let Err(e) = self.release_egress_sidecar(&pods, &handle.0).await {
                                tracing::error!(
                                    pod = %handle.0,
                                    container = WORKSPACE_EGRESS_CONTAINER,
                                    marker = %egress_done_marker(),
                                    error = %e,
                                    "egress release failed on a terminal verdict — this was \
                                     the ONLY attempt (the verdict settles and no poll \
                                     re-enters this arm), so the SIGTERM-proof sidecar now \
                                     strands the Pod phase-Running until an operator acts: \
                                     `kubectl exec` a `touch` of the marker in the egress \
                                     container, or delete the Pod (forfeiting its logs)"
                                );
                            }
                            return Ok(ExecState::Failed {
                                exit_code: None,
                                class: FailureClass::Config,
                                cause: Some(msg),
                            });
                        }
                        // The step's evidence could not be made durable and
                        // never will be / took too long (ADR-0064, 4cf03d7).
                        // Through the NORMAL Failed path — like OutputContract
                        // above, NOT `ExecError::Other` — so it presents as a
                        // prompt, legible infra failure carrying its cause,
                        // never as a step-budget timeout. Post-start: the step
                        // DID run, so the author-gated `retry:` budget is the
                        // at-least-once bound (ADR-0047).
                        Err(DriveErr::EvidenceLost { cause }) => {
                            eprintln!(
                                "scarab-executor: evidence lost for pod {}: {cause}",
                                handle.0
                            );
                            // Same terminal-verdict release as the
                            // OutputContract arm above (e10cf7e): the
                            // escalation clock has ended, nothing more is owed
                            // from the workspace, and leaving the SIGTERM-proof
                            // sidecar waiting strands the Pod phase-Running
                            // forever. Best-effort, and — as above — this is
                            // the ONE attempt: the verdict settles, no poll
                            // re-enters this arm, so a failed exec here leaves
                            // the Pod stranded until an operator touches the
                            // marker or deletes it (the error log names the
                            // remedy). The release never masks or alters the
                            // classification.
                            if let Err(e) = self.release_egress_sidecar(&pods, &handle.0).await {
                                tracing::error!(
                                    pod = %handle.0,
                                    container = WORKSPACE_EGRESS_CONTAINER,
                                    marker = %egress_done_marker(),
                                    error = %e,
                                    "egress release failed on a terminal verdict — this was \
                                     the ONLY attempt (the verdict settles and no poll \
                                     re-enters this arm), so the SIGTERM-proof sidecar now \
                                     strands the Pod phase-Running until an operator acts: \
                                     `kubectl exec` a `touch` of the marker in the egress \
                                     container, or delete the Pod (forfeiting its logs)"
                                );
                            }
                            return Ok(ExecState::Failed {
                                exit_code: None,
                                class: FailureClass::Infra {
                                    never_started: false,
                                },
                                cause: Some(cause),
                            });
                        }
                        Err(DriveErr::LargeCaptureBusy) => {
                            return Ok(waiting_for_a_turn(&pod, unix_now_secs()));
                        }
                        Err(DriveErr::Transient(e)) => {
                            // Logged here because the scheduler re-drives a
                            // transient silently: a drain that can never be
                            // read back otherwise wedges the step to its
                            // backstop with no trace of why (git-bug 021b6bc).
                            tracing::warn!(
                                pod = %handle.0,
                                cause = %e,
                                "workspace settle is transient; re-driving next poll"
                            );
                            return Err(ExecError::Other(format!("workspace: {e}")));
                        }
                    };
                    // The settle (workspace snapshot + artifact harvest) runs in
                    // the egress NATIVE sidecar and patches the durable Pod
                    // annotations that output()/artifacts() read. A native
                    // sidecar does NOT gate the Pod phase, so a workspace Pod
                    // reports its terminal phase the instant the step exits —
                    // BEFORE the settle has patched them, which would let the
                    // scheduler read an empty artifact set exactly once and index
                    // nothing (98ea804 for Succeeded, a28a173 for the step's own
                    // Failed). drive_workspace touches egress-done only AFTER
                    // patching, so the sidecar terminating is the settle-complete
                    // signal: re-read and withhold those two verdicts while their
                    // settle products are outstanding (see `settled_state`).
                    // Every other verdict passes through verbatim so infra
                    // failures are never masked; the scheduler re-polls next tick
                    // and drives settle to done (deterministic, no sleeps).
                    let pod = match pods
                        .get_opt(&handle.0)
                        .await
                        .map_err(|e| ExecError::Other(e.to_string()))?
                    {
                        Some(pod) => pod,
                        None => return Ok(ExecState::Lost),
                    };
                    // Still running and not told to stop: no verdict yet, not
                    // even a phase that ended, or no later poll tells it.
                    if !released && init_container_running(&pod, WORKSPACE_EGRESS_CONTAINER) {
                        let now = unix_now_secs();
                        let state = settling_hint(ExecState::Running, &pod, now);
                        if state != (ExecState::Settling { soon: true }) {
                            tracing::warn!(
                                pod = %handle.0,
                                "the workspace sidecar still runs and cannot be told to stop; \
                                 the step's result waits for it until the Pod's grace period ends"
                            );
                        }
                        return Ok(state);
                    }
                    // A verdict withheld right after the step exited is
                    // seconds away: `Settling` gets it polled again soon
                    // (GH 287) instead of after the claim window.
                    let now = unix_now_secs();
                    return Ok(settling_hint(
                        settled_state(&pod, self.artifact_store.is_some(), now),
                        &pod,
                        now,
                    ));
                }
                // No workspace settle, but the results-egress drain may
                // still be owed (ADR-0042): withhold `Succeeded` until it
                // finished (see `results_draining`), bounded by
                // `results_drain_overdue` (git-bug f02588d).
                let now = unix_now_secs();
                Ok(settling_hint(results_settled_state(&pod, now), &pod, now))
            }
            // The Pod is gone (evicted, GC'd, node lost) — the backend lost it.
            None => Ok(ExecState::Lost),
        }
    }

    /// The step's output workspace: the CAS root ingested at egress — pruned to
    /// the step's declared `outputs:` paths when it has any (ADR-0007) — recorded
    /// as a Pod annotation (durable with the Pod across restarts).
    async fn output(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod.and_then(|p| {
            p.metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(ANNOTATION_WS_ROOT))
                .filter(|v| !v.is_empty())
                .cloned()
        }))
    }

    /// The published snapshot's content identity (ADR-0061 s8), from the sibling
    /// Pod annotation the drain leg wrote in the same patch as the root.
    async fn output_identity(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod.and_then(|p| {
            p.metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get(ANNOTATION_WS_IDENTITY))
                .filter(|v| !v.is_empty())
                .cloned()
        }))
    }

    /// The step's cache saves (ADR-0065 s1): the launch-stamped key plus the
    /// drain-reported dir → subtree-root map, both off Pod annotations
    /// (durable with the Pod across restarts, so an adopted Pod's settle
    /// upserts under the same key). `None` when either half is absent — a
    /// step with no cache, a disabled key, or a drain that saved nothing.
    async fn cache_saves(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::CacheSaves>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod.and_then(|p| {
            let annotations = p.metadata.annotations.as_ref()?;
            let key = annotations
                .get(ANNOTATION_CACHE_KEY)
                .filter(|v| !v.is_empty())?
                .clone();
            let roots: std::collections::BTreeMap<String, String> =
                serde_json::from_str(annotations.get(ANNOTATION_CACHE_ROOTS)?).ok()?;
            if roots.is_empty() {
                return None;
            }
            Some(scarab_engine::CacheSaves { key, roots })
        }))
    }

    /// The fan-in collision summary the fetch init container left in its
    /// termination message (ticket 2e1a458), parsed back into the engine's
    /// [`scarab_engine::ProvisioningReport`]. Best-effort BY CONTRACT: Pod
    /// gone ⇒ `None`; message absent (a single-root fetch writes none, and so
    /// do old wsfetch images) ⇒ `None`; malformed where a summary was
    /// expected (kubelet truncation, garbage) ⇒ `None` + a warn — collision
    /// evidence must never fail a settle that would otherwise succeed.
    async fn gate_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    async fn plugin_wait_refusal(
        &self,
        _gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        Ok(None)
    }

    /// The Policies an approval by condition passes are the server's, which
    /// wraps this backend; the backend itself refuses none.
    async fn check_condition(
        &self,
        _gate: &scarab_engine::StepRun,
        _condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        Ok(Default::default())
    }

    /// Delete the per-Pod Secrets of `handle`'s unit by name, never reading
    /// them: the names this version writes and the names an earlier version
    /// wrote. The forge tokens to revoke come from the value ledger. A
    /// failed delete is logged; the owner reference still removes the Secret
    /// with its Pod.
    async fn delete_unit_secrets(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        for name in unit_secret_names(&handle.0) {
            match secrets.delete(&name, &DeleteParams::default()).await {
                Ok(_) => {}
                Err(kube::Error::Api(ae)) if ae.code == 404 => {}
                Err(e) => tracing::warn!(
                    unit = %handle.0,
                    secret = %name,
                    error = %e,
                    "deleting a unit Secret failed; it is removed with its Pod"
                ),
            }
        }
        Ok(())
    }

    /// Replace the data of the step Pod's identity Secret with the tokens
    /// in `spec`; a Secret that is gone stays gone. A build step's Pod made
    /// without BuildKit's process sandbox (an earlier version made it, and
    /// gave it its credentials) gets no further one: its identity files are
    /// emptied, as for an identity the step is no longer admitted to. Only a
    /// build step's refresh reads the Pod for that.
    async fn refresh_identity_tokens(
        &self,
        step: &scarab_engine::StepRun,
        spec: &scarab_engine::StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, ExecError> {
        let name = pod_name(step);
        if spec.sandbox.is_some() && !spec.admitted_identities.is_empty() {
            let pod = self
                .pods()?
                .get_opt(&name)
                .await
                .map_err(|e| ExecError::Other(e.to_string()))?;
            if pod.is_some_and(|pod| made_without_process_sandbox(&pod, spec)) {
                tracing::warn!(
                    pod = %name,
                    run = %step.run.0,
                    step = %step.step.0,
                    "cloud identities not renewed: the build step's Pod was made without \
                     BuildKit's process sandbox"
                );
                let mut none = spec.clone();
                none.admitted_identities.clear();
                return self.replace_identity_tokens(&name, &none).await;
            }
        }
        self.replace_identity_tokens(&name, spec).await
    }

    async fn log_source_state(&self, src: &LogSourceRef) -> Result<LogSourceState, ExecError> {
        let (pod, container, restartable) = match src {
            LogSourceRef::Step(step) => (pod_name(step), STEP_CONTAINER.to_string(), false),
            LogSourceRef::Sidecar { step, container } => (pod_name(step), container.clone(), true),
            LogSourceRef::Service(handle) => {
                (handle.0.clone(), SERVICE_POD_CONTAINER.to_string(), true)
            }
        };
        let found = self
            .pods()?
            .get_opt(&pod)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(match found {
            None => LogSourceState::Gone,
            Some(p) => container_log_state(&p, &container, restartable),
        })
    }

    async fn infra_condition(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<InfraCondition>, ExecError> {
        let pods = self.pods()?;
        let Some(pod) = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
        else {
            // A Pod that is gone is not a condition — the step either finished
            // or was torn down, and `poll` owns that verdict.
            return Ok(None);
        };
        let Some(condition) = pod_infra_condition(&pod) else {
            return Ok(None);
        };
        // The Pod's own status often carries the reason but no message —
        // `Unschedulable` with nothing after the colon, `ContainerCreating`
        // forever. The sentence an operator needs is then only in the Event
        // stream (`FailedScheduling` enumerating the nodes, `FailedMount`
        // naming the volume), which is what `kubectl describe` reads and the
        // Pod object does not carry.
        //
        // Strictly best-effort, and deliberately not fatal: the Role may not
        // grant `list` on events, events are TTL'd out after an hour, and a
        // condition with no message still beats no condition at all.
        if condition.message.is_some() {
            return Ok(Some(condition));
        }
        let scheduled_at = pod_scheduled_at(&pod);
        Ok(Some(
            match self.pod_warning_event(&handle.0, scheduled_at).await {
                Ok(Some(message)) => InfraCondition {
                    message: Some(message),
                    ..condition
                },
                Ok(None) => condition,
                Err(e) => {
                    tracing::debug!(
                        pod = %handle.0, error = %e,
                        "could not read Pod events for the infra condition; \
                         reporting the Pod-derived reason alone"
                    );
                    condition
                }
            },
        ))
    }

    /// The results-egress sidecar's failed delivery ([`pod_results_delivery_failure`],
    /// git-bug `0cb5895`), read from the Pod at settle. Pod gone ⇒ `None`:
    /// nothing proves the delivery failed, so the author-facing reason stands.
    async fn results_delivery_failure(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        // A Pod already gone cannot say whether its sidecar delivered:
        // "could not check", never "delivered" (which would blame the author).
        let pod = pod.ok_or_else(|| {
            ExecError::Other(format!("the step's Pod `{}` is already gone", handle.0))
        })?;
        Ok(pod_results_delivery_failure(&pod, unix_now_secs()))
    }

    async fn workspace_provisioning(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(None);
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        let Some(pod) = pod else { return Ok(None) };
        let Some(t) = workspace_fetch_terminated(&pod) else {
            return Ok(None);
        };
        let Some(message) = t.message.as_deref().filter(|m| !m.trim().is_empty()) else {
            return Ok(None);
        };
        match scarab_workspace_client::parse_termination_summary(message) {
            Some(summary) => Ok(Some(scarab_engine::ProvisioningReport {
                collisions: summary.collisions,
                sample: summary
                    .sample
                    .into_iter()
                    .map(|s| scarab_engine::ProvisioningCollision {
                        path: s.p,
                        winner: s.w,
                        loser: s.l,
                    })
                    .collect(),
            })),
            None => {
                // An exit-5 cause is deliberately plain text (not a summary),
                // and an old image writes nothing — only a SUCCEEDED fetch
                // whose message does not parse is worth a warn.
                if t.exit_code == 0 {
                    tracing::warn!(
                        pod = %handle.0,
                        "unparseable workspace fetch termination summary — \
                         fan-in collision evidence dropped for this attempt"
                    );
                }
                Ok(None)
            }
        }
    }

    /// Whether the Pod was made for BuildKit's process sandbox: its
    /// annotation, set by the server that made it (git-bug dfa1b5f). A Pod
    /// that is gone cannot say.
    async fn made_for_process_sandbox(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        match self
            .pods()?
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Launch(e.to_string()))?
        {
            Some(pod) => Ok(crate::names::made_for_process_sandbox(&pod)),
            None => Err(ExecError::Launch(format!("pod {} is gone", handle.0))),
        }
    }

    /// The artifacts the step published (ADR-0052), from the Pod annotation
    /// the harvest recorded (durable with the Pod across restarts).
    /// Only with an artifact store: without one nothing the step writes to
    /// /scarab/artifacts is published.
    fn collects_artifacts(&self) -> bool {
        self.artifact_store.is_some()
    }

    async fn artifacts(
        &self,
        handle: &ExecHandle,
    ) -> Result<Vec<scarab_engine::ArtifactMeta>, ExecError> {
        if self.artifact_store.is_none() {
            return Ok(Vec::new());
        }
        let pods = self.pods()?;
        let pod = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?;
        Ok(pod
            .and_then(|p| {
                p.metadata
                    .annotations
                    .as_ref()
                    .and_then(|a| a.get(ANNOTATION_ARTIFACTS))
                    .and_then(|v| serde_json::from_str(v).ok())
            })
            .unwrap_or_default())
    }

    /// Read off the Pod: a [`poll`](Executor::poll) of an ended one saves its
    /// workspace.
    async fn has_started(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.pods()?
            .get_opt(&handle.0)
            .await
            .map(|pod| pod.is_some_and(|pod| crate::status::step_container_started(&pod)))
            .map_err(|e| ExecError::Other(e.to_string()))
    }

    async fn cancel(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let pods = self.pods()?;
        // Graceful: SIGTERM, then SIGKILL after the grace period (ADR-0020).
        let params = DeleteParams {
            grace_period_seconds: Some(CANCEL_GRACE_SECS as u32),
            ..DeleteParams::default()
        };
        match pods.delete(&handle.0, &params).await {
            Ok(_) => Ok(()),
            // Already gone is success for cancel.
            Err(kube::Error::Api(ae)) if ae.code == 404 => Ok(()),
            Err(e) => Err(ExecError::Other(e.to_string())),
        }
    }

    /// The deterministic fence-named Pod (`pod_name`) — the Pod a launch
    /// creates or adopts, whether or not that launch returned `Ok`.
    fn unit_handle(&self, step: &StepRun) -> Option<ExecHandle> {
        Some(ExecHandle(pod_name(step)))
    }

    /// Gone = the Pod object no longer exists. A deleted Pod keeps running
    /// through its termination grace (up to `CANCEL_GRACE_SECS`) with a
    /// `deletionTimestamp` set — still acting on whatever it deploys to — so
    /// "delete accepted" is not "torn down" (git-bug f22056d).
    async fn torn_down(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        let pods = self.pods()?;
        pods.get_opt(&handle.0)
            .await
            .map(|pod| pod.is_none())
            .map_err(|e| ExecError::Other(e.to_string()))
    }

    // `results` intentionally uses the port default (empty): on k8s the egress
    // **sidecar** (see `build_pod`/`egress_sidecar`, ADR-0042) writes results
    // straight to Postgres via the fence-scoped results API, so the orchestrator
    // reads them from the store — not back through this method. (A
    // `restartPolicy: Never` Pod is gone after completion and the log stream is
    // best-effort, so post-hoc scraping is not an option; hence the sidecar.)
    // `poll` withholds `Succeeded` until that sidecar has terminated
    // (`results_draining`), so the store holds the results before the
    // orchestrator reads them on the terminal verdict.

    /// Open a live tail of the step Pod's stdout/stderr via the k8s log endpoint
    /// (ADR-0013): `follow: true` on the deterministic `{run, step, attempt}` Pod,
    /// pinned to the `step` container so the egress sidecar's output never mixes
    /// in. The control plane drains the returned [`LogChunks`] into the log
    /// pipeline. Best-effort: if the Pod's log is not yet available (still Pending,
    /// container not started) this errors and the caller retries on a later tick.
    async fn log_stream(
        &self,
        step: &StepRun,
        from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let LogFrom::Start = from;
        self.open_ledger_log(&pod_name(step), STEP_CONTAINER).await
    }

    /// Open a live tail of ONE of the step Pod's sidecar containers (ADR-0058
    /// evidence) — identical to [`log_stream`](Self::log_stream) but pinned to
    /// `container` (a `service-{i}` sidecar) instead of the main `step` container,
    /// so a step's sidecar output is captured as its own stream. Same
    /// deterministic `{run, step, attempt}` Pod (`pod_name`); best-effort like the
    /// step tail (a Pod/container not yet started errors and is retried later).
    async fn sidecar_log_stream(
        &self,
        step: &StepRun,
        container: &str,
        from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let LogFrom::Start = from;
        self.open_ledger_log(&pod_name(step), container).await
    }

    /// Provision a shared service (ADR-0058): create the service Pod, the cluster
    /// DNS Service, and the opt-in-scoped NetworkPolicy. Idempotent — a 409 on
    /// any of them adopts the object there when its labels say it is this unit
    /// (`service_unit_adoptable`), and fails the launch when they do not
    /// (git-bug ac663bd). The handle is the service Pod name (what
    /// readiness/teardown address).
    ///
    /// NOTE: this executor uses ONE fixed namespace for every Take (there is no
    /// namespace-per-Take substrate here). Per-Take isolation is therefore carried
    /// by the resource NAME: `service_resource_name` hashes `{run, name, take}`, so
    /// a Rerun's fresh instance is a distinct Pod/NetworkPolicy that never collides
    /// with the prior Take's still-terminating one. The durable per-Take instancing
    /// is mirrored at the engine layer (`RunService` keyed `{run, take}`).
    async fn launch_service(
        &self,
        run: &RunId,
        take: i64,
        name: &str,
        spec: &scarab_pipeline::ServiceSpec,
        org: Option<&str>,
    ) -> Result<ExecHandle, ExecError> {
        // Take-scope the Pod, Service and NetworkPolicy so a Rerun's fresh Take
        // never collides with the prior (still-terminating) Take in this
        // single-namespace executor (see `service_resource_name`), and a Step
        // of the prior Take never reaches the fresh Take's instance (git-bug
        // 4f40f09). All three have one name, the handle.
        // The operator's placement baseline, default profile and default
        // resources, as a step Pod gets them (git-bug a61acc9). A layer the
        // service Pod may not take is the operator's config, which no retry
        // changes: the service's `Refused`, which fails it at once with the
        // reason.
        let pod = apply_service_placement(
            build_service_pod(&run.0, name, take, &self.namespace, spec),
            &self.placement,
            org,
        )
        .map_err(|e| ExecError::Refused(e.to_string()))?;
        let handle = pod.metadata.name.clone().unwrap_or_default();
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client.clone(), &self.namespace);
        let services: Api<Service> = Api::namespaced(client.clone(), &self.namespace);
        let netpols: Api<NetworkPolicy> = Api::namespaced(client, &self.namespace);
        // A denial by the step Pod admission policy is the service's
        // `Refused`, with the policy's reason (git-bug 07f0de3).
        let created = pods.create(&PostParams::default(), &pod).await;
        if let Some(refused) = created.as_ref().err().and_then(admission_policy_refusal) {
            return Err(refused);
        }
        adopt_own_unit(&pods, &pod, created).await?;
        let service = build_service(&run.0, name, take, &self.namespace, &spec.ports);
        let created = services.create(&PostParams::default(), &service).await;
        adopt_own_unit(&services, &service, created).await?;
        let policy = build_network_policy(&run.0, name, take, &self.namespace, &spec.ports);
        let created = netpols.create(&PostParams::default(), &policy).await;
        adopt_own_unit(&netpols, &policy, created).await?;
        Ok(ExecHandle(handle))
    }

    /// The service Pod's name, which the handle is
    /// (`service_resource_name`).
    fn service_unit_handle(&self, run: &RunId, take: i64, name: &str) -> Option<ExecHandle> {
        Some(ExecHandle(service_resource_name(&run.0, name, take)))
    }

    /// A shared service is ready when its Pod reports the `Ready` condition
    /// `True` (its readiness probe has passed) — the readiness-gate signal.
    async fn service_ready(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        let pods = self.pods()?;
        let Some(pod) = pods
            .get_opt(&handle.0)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))?
        else {
            return Ok(false);
        };
        let ready = pod
            .status
            .and_then(|s| s.conditions)
            .map(|cs| cs.iter().any(|c| c.type_ == "Ready" && c.status == "True"))
            .unwrap_or(false);
        Ok(ready)
    }

    /// Tear down a shared service's Pod, Service, and NetworkPolicy (ADR-0058).
    /// Idempotent: a 404 (already gone) is success. All three of a Take
    /// share the handle's name. The Services an older binary made (one per
    /// Run, or one named for the declared service) are found by the
    /// `{run, service}` labels of the Pod, or of the NetworkPolicy or the
    /// Take's Service once the Pod is gone (`teardown_labels`, git-bug
    /// 4f40f09); one goes only when it names no Take or this one
    /// (`service_deleted_by_teardown`), never another Run's.
    ///
    /// A Service is kept while a step Pod of the Run that `uses:` the
    /// service and resolved it may still run (`service_held`): that Pod's
    /// hosts entry holds the Service's ClusterIP, and a deleted Service's
    /// address can be given to another Run's Service while the Pod,
    /// cancelled and in its termination grace, can still connect (git-bug
    /// 4f40f09). The service Pod goes anyway, and the NetworkPolicy stays
    /// with a kept Service, since its labels are how the next call finds an
    /// older binary's Service. That call is the caller's: `Ok(false)` says a
    /// Service was kept.
    async fn teardown_service(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let pods: Api<Pod> = Api::namespaced(client.clone(), &self.namespace);
        let netpols: Api<NetworkPolicy> = Api::namespaced(client.clone(), &self.namespace);
        let services: Api<Service> = Api::namespaced(client, &self.namespace);
        let dp = DeleteParams::default();
        let other = |e: kube::Error| ExecError::Other(e.to_string());
        let pod = pods.get_opt(&handle.0).await.map_err(other)?;
        let policy = match pod {
            Some(_) => None,
            None => netpols.get_opt(&handle.0).await.map_err(other)?,
        };
        let own = services.get_opt(&handle.0).await.map_err(other)?;
        let labels = teardown_labels(pod.as_ref(), policy.as_ref(), own.as_ref());
        // The service Pod goes first, before the Steps are asked: a Step
        // created after that question finds the Pod deleting when its
        // launch reads its services again, and does not start (git-bug
        // 4f40f09). The labels were read above; a retried call reads them
        // off the NetworkPolicy or the Take's Service.
        ignore_missing(pods.delete(&handle.0, &dp).await)?;
        let mut candidates: Vec<Service> = own.into_iter().collect();
        if let Some(selector) = services_of_pod_selector(labels.as_ref()) {
            let listed = services
                .list(&ListParams::default().labels(&selector))
                .await
                .map_err(other)?;
            candidates.extend(
                listed
                    .items
                    .into_iter()
                    .filter(|svc| svc.metadata.name.as_deref() != Some(handle.0.as_str())),
            );
        }
        let deletable: Vec<Service> = candidates
            .into_iter()
            .filter(|svc| service_deleted_by_teardown(svc, labels.as_ref(), &handle.0))
            .collect();
        let mut kept = false;
        if !deletable.is_empty() {
            let consumers: Vec<Pod> = match consumers_of_service_selector(labels.as_ref()) {
                Some(selector) => {
                    pods.list(&ListParams::default().labels(&selector))
                        .await
                        .map_err(other)?
                        .items
                }
                None => Vec::new(),
            };
            let now = unix_now_secs();
            for svc in &deletable {
                if service_held(svc, &handle.0, &consumers, now) {
                    kept = true;
                    continue;
                }
                let name = svc.metadata.name.clone().unwrap_or_default();
                delete_service_of_take(&services, &name, labels.as_ref(), &handle.0).await?;
            }
        }
        if !kept {
            ignore_missing(netpols.delete(&handle.0, &dp).await)?;
        }
        Ok(!kept)
    }

    /// Best-effort live tail of a shared service's Pod logs (ADR-0058 evidence):
    /// the service Pod's `service` container, `follow: true` — the same k8s log
    /// machinery step logs use ([`log_stream`](Self::log_stream)), addressed by
    /// the launch `handle` (the service Pod name). Errors (Pod still Pending / no
    /// log yet) are the caller's to retry; the tail is never load-bearing.
    async fn service_log_stream(
        &self,
        handle: &ExecHandle,
        from: LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        let LogFrom::Start = from;
        self.open_ledger_log(&handle.0, SERVICE_POD_CONTAINER).await
    }
}

/// Whether a Take's service unit still serves, given its Service and its
/// service Pod (`None`: gone): both are there and no deletion of the Pod
/// was requested.
fn unit_serves(service: Option<&Service>, pod: Option<&Pod>) -> bool {
    service.is_some() && pod.is_some_and(|p| p.metadata.deletion_timestamp.is_none())
}

/// The Step's refusal when shared service `name` is not running: its
/// Pod is gone, or being deleted. The Step fails with it, as a
/// configuration error, rather than a launch error retried until the Run
/// dead-letters.
fn not_running(name: &str) -> ExecError {
    ExecError::Refused(format!(
        "shared service `{name}` is not running: its Pod is gone or being deleted"
    ))
}

/// Whether the hosts entries a step Pod was created with (`launched`)
/// still hold: the Step's Services, read again after the Pod exists, give
/// the same entries (`now`, `None` when they could not be resolved). A
/// teardown that checked for the Run's Steps before the Pod existed may
/// have deleted a Service in between, its address free for another Service
/// (git-bug 4f065ab).
fn host_aliases_hold(launched: &[HostAlias], now: Option<&[HostAlias]>) -> bool {
    now == Some(launched)
}

/// What a shared service's launch does with `created`, its create of
/// `object` (the service Pod or its NetworkPolicy): an object already at
/// the name is adopted only when it is this launch's own unit
/// ([`service_unit_adoptable`]: the same Run, service and Take labels). One
/// that is not fails the launch and is left as it is, so this Run never
/// shares, or later deletes, another Run's Pod (git-bug ac663bd). One gone
/// by the time it is read fails this launch too; the next pass creates it.
async fn adopt_own_unit<K>(
    api: &Api<K>,
    object: &K,
    created: Result<K, kube::Error>,
) -> Result<(), ExecError>
where
    K: kube::Resource + Clone + serde::de::DeserializeOwned + std::fmt::Debug,
{
    let name = kube::Resource::meta(object)
        .name
        .clone()
        .unwrap_or_default();
    match created {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(ae)) if ae.code == 409 => {
            let found = api
                .get_opt(&name)
                .await
                .map_err(|e| ExecError::Launch(e.to_string()))?;
            match found {
                Some(found)
                    if service_unit_adoptable(
                        kube::Resource::meta(&found).labels.as_ref(),
                        kube::Resource::meta(object).labels.as_ref(),
                    ) =>
                {
                    Ok(())
                }
                Some(_) => Err(ExecError::Launch(format!(
                    "`{name}` already exists and is not this unit of the shared service: its \
                     Run, service or Take labels differ, so the launch does not adopt it"
                ))),
                None => Err(ExecError::Launch(format!(
                    "`{name}` was deleted while the shared service launched; the next pass \
                     creates it again"
                ))),
            }
        }
        Err(e) => Err(ExecError::Launch(e.to_string())),
    }
}

/// How many times a teardown reads a k8s Service again after another
/// writer changed it between the read and the delete.
const SERVICE_OWNER_TRIES: usize = 5;

/// Delete the k8s Service `name` for the teardown of the service unit
/// `pod_name` (labels `pod_labels`: its Pod's, NetworkPolicy's or Service's),
/// unless it is not the unit's to delete ([`service_deleted_by_teardown`]).
/// The delete is conditional on the object read (its uid and
/// `resourceVersion`), so a Service written in between is read again.
async fn delete_service_of_take(
    services: &Api<Service>,
    name: &str,
    pod_labels: Option<&std::collections::BTreeMap<String, String>>,
    pod_name: &str,
) -> Result<(), ExecError> {
    let other = |e: kube::Error| ExecError::Other(e.to_string());
    for _ in 0..SERVICE_OWNER_TRIES {
        let Some(svc) = services.get_opt(name).await.map_err(other)? else {
            return Ok(());
        };
        if !service_deleted_by_teardown(&svc, pod_labels, pod_name) {
            return Ok(());
        }
        let dp = DeleteParams {
            preconditions: Some(Preconditions {
                resource_version: svc.metadata.resource_version.clone(),
                uid: svc.metadata.uid.clone(),
            }),
            ..DeleteParams::default()
        };
        match services.delete(name, &dp).await {
            Ok(_) => return Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 404 => return Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => continue,
            Err(e) => return Err(other(e)),
        }
    }
    Err(ExecError::Other(format!(
        "the Service `{name}` kept changing while it was torn down"
    )))
}

#[cfg(test)]
mod tests {
    use super::{host_aliases_hold, not_running, unit_serves, K8sExecutor};
    use crate::cache_home::CacheHome;
    use crate::pod::services::{build_service, step_host_alias, StepAliasRefusal};
    use crate::pod::{ResultsEgress, WorkspaceFetch};

    /// The names a shared service's hosts entry may not take are the hosts
    /// Scarab's own containers in a step Pod reach: the results API, the
    /// Depot and each Cache home replica, whatever port, case, trailing dot
    /// or userinfo the configured URL carries.
    /// Kills: a refused set that left out the Depot or a Cache home replica,
    /// or compared the URL as written, so a service named for the host of
    /// `http://user@Host.:9000` got the entry and the tokens sent to it.
    #[test]
    fn own_container_urls_name_every_host_scarabs_containers_reach() {
        let executor = K8sExecutor::new("scarab")
            .with_results_egress(ResultsEgress {
                base_url: "http://Scarab.scarab.svc:8080/".into(),
                token_secret: Vec::new(),
                sidecar_image: String::new(),
            })
            .with_workspace_service(WorkspaceFetch {
                url: "http://ws:t@scarab-workspace.scarab.svc.cluster.local.:9000".into(),
                token_secret: Vec::new(),
                fetcher_image: String::new(),
                helper_resources: Default::default(),
                cache_home: CacheHome::new(
                    3,
                    "http://scarab-workspace-{ordinal}.Scarab-Workspace.scarab.svc.:9000/",
                ),
            });
        let urls = executor.own_container_urls();
        // A Step's entry for service `name` in step namespace `ns` names
        // `<name>.<ns>.svc` among others.
        let entry = |name: &str, ns: &str| {
            let mut svc = build_service("run-1", name, 1, ns, &[80]);
            svc.spec.as_mut().unwrap().cluster_ip = Some("10.0.0.9".into());
            step_host_alias("run-1", ns, name, Some(1), &[Some(&svc)], &urls)
        };
        for (name, ns, host) in [
            ("scarab", "scarab", "scarab.scarab.svc"),
            ("Scarab", "Scarab", "Scarab.Scarab.svc"),
            (
                "scarab-workspace",
                "scarab",
                "scarab-workspace.scarab.svc.cluster.local",
            ),
            (
                "scarab-workspace-0",
                "scarab-workspace.scarab",
                "scarab-workspace-0.scarab-workspace.scarab.svc",
            ),
            (
                "scarab-workspace-2",
                "scarab-workspace.scarab",
                "scarab-workspace-2.scarab-workspace.scarab.svc",
            ),
        ] {
            assert_eq!(
                entry(name, ns),
                Err(StepAliasRefusal::Shadows(host.to_string())),
                "{host}"
            );
        }
        // A replica past the count, and a name the URLs only start with.
        assert!(entry("scarab-workspace-3", "scarab-workspace.scarab").is_ok());
        assert!(entry("scarab", "x").is_ok());
    }

    /// A Take's unit serves only while both its Service and its service
    /// Pod are there and the Pod is not being deleted. The interleaving
    /// this closes: a teardown deletes the Pod, finds no Step, deletes the
    /// Service; a Step created in between reads its unit first and finds it
    /// not serving, whether the Service is still there or not.
    /// Kills: a re-check that skipped the Pod when the Take's Service was
    /// already gone, so the Step ran with a hosts entry for a freed
    /// ClusterIP (git-bug 4f40f09).
    #[test]
    fn a_unit_serves_only_with_its_service_and_a_live_pod() {
        use k8s_openapi::api::core::v1::{Pod, Service};
        use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;
        let (svc, pod) = (Service::default(), Pod::default());
        let mut deleting = pod.clone();
        deleting.metadata.deletion_timestamp = Some(Time(
            k8s_openapi::jiff::Timestamp::from_second(1_000).unwrap(),
        ));
        assert!(unit_serves(Some(&svc), Some(&pod)));
        assert!(!unit_serves(Some(&svc), Some(&deleting)));
        assert!(!unit_serves(Some(&svc), None));
        assert!(!unit_serves(None, Some(&deleting)));
        assert!(!unit_serves(None, Some(&pod)));
        assert!(!unit_serves(None, None));
        assert!(
            matches!(not_running("db"), scarab_engine::ExecError::Refused(m) if m.contains("`db` is not running"))
        );
    }

    /// A step Pod keeps its hosts entries only when its Services, read
    /// again after the Pod was created, give the same ones: a Service gone
    /// or made again with another address in between fails the launch.
    /// Kills: a Step created after a teardown, which had found no Step of
    /// the Run, deleted its Service, so the Step's entry named an address
    /// the cluster could give to another Run's Service (git-bug 4f065ab).
    #[test]
    fn a_step_keeps_its_hosts_entries_only_while_its_services_hold() {
        let alias = |ip: &str| {
            let mut svc = build_service("run-1", "db", 1, "ns", &[5432]);
            svc.spec.as_mut().unwrap().cluster_ip = Some(ip.to_string());
            step_host_alias("run-1", "ns", "db", Some(1), &[Some(&svc)], &[]).unwrap()
        };
        let launched = vec![alias("10.0.0.1")];
        assert!(host_aliases_hold(&launched, Some(&[alias("10.0.0.1")])));
        assert!(!host_aliases_hold(&launched, Some(&[alias("10.0.0.2")])));
        assert!(!host_aliases_hold(&launched, None));
    }

    /// A shared service's launch places its Pod before it reaches the
    /// cluster, and a baseline the service Pod may not take refuses the
    /// launch with the reason, which fails the service at once. This
    /// executor has no client, so a launch that skipped the placement
    /// would answer `Unavailable`.
    /// Kills: a service Pod created without the operator's placement
    /// (git-bug a61acc9).
    #[tokio::test]
    async fn a_service_launch_applies_the_placement_baseline() {
        use scarab_engine::{ExecError, Executor, RunId};
        let placement: crate::PlacementConfig = serde_json::from_value(serde_json::json!({
            "baseline": {"metadata": {"labels": {"scarab.io/run": "another-run"}}}
        }))
        .expect("placement");
        let executor = K8sExecutor::new("ns").with_placement(placement);
        let service = scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ports: vec![5432],
            ..Default::default()
        };
        match executor
            .launch_service(&RunId("run-1".into()), 1, "db", &service, None)
            .await
        {
            Err(ExecError::Refused(m)) => assert!(m.contains("`scarab.io/run`"), "{m}"),
            other => panic!("expected the placement's refusal: {other:?}"),
        }
    }
}
