//! Creating a step Pod and the Secrets it mounts, and adopting a Pod that
//! already exists for the same fence.

use super::K8sExecutor;
use crate::admission::{dry_run_create, DryRun};
use crate::executor::logs::has_value_ledger_label;
use crate::names::{
    forge_token_secret_name, identity_secret_name, pod_name, registry_secret_name,
    step_secrets_secret_name, workspace_secret_name,
};
use crate::overlay::apply_placement;
use crate::overlay::cluster_role::{cluster_token_refusal, made_with_service_account};
use crate::pod::process_sandbox::{
    credentials_need_process_sandbox, made_without_process_sandbox, process_sandbox_refusal,
    SandboxCheck,
};
use crate::pod::secrets::{
    forge_token_secret, identity_secret, registry_secret, step_secrets_secret,
};
use crate::pod::workspace::step_token_claims;
use crate::pod::{pod_deadline_secs, WorkspaceFetch};
use crate::status::{any_container_started, with_unschedulable_grace};
use crate::workspace_token;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, PostParams};
use scarab_engine::ports::ExecHandle;
use scarab_engine::{ExecError, StepRun, StepSpec};

impl K8sExecutor {
    /// Upsert every per-Pod Secret a step may need before it can run: the forge
    /// credential (ADR-0076 §9), the cloud identity tokens (ADR-0090), and a build step's registry
    /// dockerconfig (ADR-0018). Each helper is a no-op when the
    /// step doesn't use that credential. Idempotent (create-or-replace), so it
    /// is safe on the fresh-create path, on re-drive re-attach, and after a
    /// create-409 race — every path that ends with an existing Pod must call
    /// this, or the Pod can mount a Secret that never gets created (FailedMount).
    pub(crate) async fn ensure_step_secrets(
        &self,
        pod_name: &str,
        pod: &Pod,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        self.ensure_forge_token_secret(pod_name, pod, spec).await?;
        self.ensure_step_secrets_secret(pod_name, pod, spec).await?;
        self.ensure_registry_secret(pod_name, pod, spec).await?;
        self.ensure_identity_secret(pod_name, pod, spec).await?;
        self.ensure_workspace_secret(pod_name, pod, step, spec)
            .await?;
        Ok(())
    }

    /// Upsert the per-Pod Secret carrying the **workspace token** (ADR-0061):
    /// mounted read-only on tmpfs at [`workspace_token::WORKSPACE_SECRETS_MOUNT_PATH`],
    /// pointed at by `SCARAB_WORKSPACE_TOKEN_FILE`, and held only by the fetcher
    /// init container — never by the untrusted step container.
    ///
    /// Re-minted on every call, exactly like the forge credential, because the
    /// token carries an **expiry**: a Pod adopted by a re-drive twenty minutes
    /// later must not present a token that expired while it was Pending.
    /// [`workspace_token::mint`] is deterministic in its claims, so a re-mint at
    /// the same instant is byte-identical and the replace is a no-op.
    ///
    /// Minted for **every** workspace step since ADR-0061 s3-drain — there used
    /// to be an inputs-empty early return ("no inputs ⇒ no fetch ⇒ no
    /// credential"), and it was correct while the token's only reader was the
    /// fetcher. The egress helper now presents this token to POST/authorise the
    /// drain against the Depot, and every workspace step drains, inputs or not.
    /// A step with no inputs gets a token whose readable-roots set is empty:
    /// it can prove its fence, and read nothing.
    async fn ensure_workspace_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        if self.workspace_cas.is_none() {
            return Ok(());
        }
        let Some(fetch) = &self.workspace_fetch else {
            return Ok(());
        };
        let token = self.mint_workspace_token(fetch, step, spec);
        self.put_workspace_token_secret(pod_name, Some(pod), token)
            .await
    }

    /// Create-or-replace the per-Pod workspace-token Secret. Shared by the step
    /// path and the debug Pod so there is exactly one place that decides the
    /// Secret's name, key and owner reference.
    pub(crate) async fn put_workspace_token_secret(
        &self,
        pod_name: &str,
        pod: Option<&Pod>,
        token: String,
    ) -> Result<(), ExecError> {
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        let secret = k8s_openapi::api::core::v1::Secret {
            metadata: ObjectMeta {
                name: Some(workspace_secret_name(pod_name)),
                namespace: Some(self.namespace.clone()),
                owner_references: pod.and_then(|p| p.metadata.uid.clone()).map(|uid| {
                    vec![
                        k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference {
                            api_version: "v1".into(),
                            kind: "Pod".into(),
                            name: pod_name.to_string(),
                            uid,
                            ..Default::default()
                        },
                    ]
                }),
                ..Default::default()
            },
            string_data: Some(std::collections::BTreeMap::from([(
                workspace_token::WORKSPACE_TOKEN_KEY.to_string(),
                token,
            )])),
            ..Default::default()
        };
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &workspace_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("workspace secret: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("workspace secret: {e}"))),
        }
    }

    /// The debug Pod's workspace token: the same codec, fenced to the step being
    /// reproduced with attempt `debug`, and scoped to the ONE snapshot root it
    /// re-materialises. Not [`Scope::Browse`](workspace_token::Scope::Browse) —
    /// browse tokens are minted by the control plane for itself and are not root
    /// limited, and a debug Pod is a Pod.
    pub(crate) fn mint_debug_workspace_token(
        &self,
        fetch: &WorkspaceFetch,
        step: &StepRun,
        root: &str,
        ttl_secs: u64,
    ) -> String {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let exp = workspace_token::expiry_for(now, u32::try_from(ttl_secs).unwrap_or(u32::MAX));
        let claims = workspace_token::step_claims(
            workspace_token::Fence {
                run: step.run.0.clone(),
                step: step.step.0.clone(),
                attempt: "debug".to_string(),
            },
            exp,
            vec![root.to_string()],
        );
        workspace_token::mint(&fetch.token_secret, &claims)
    }

    /// Mint the fence-scoped, expiring, root-limited workspace token for a Step
    /// (claims built by [`step_token_claims`]).
    fn mint_workspace_token(
        &self,
        fetch: &WorkspaceFetch,
        step: &StepRun,
        spec: &StepSpec,
    ) -> String {
        let attempt = step
            .current_attempt()
            .map(|a| a.id.0.clone())
            .unwrap_or_else(|| "0".to_string());
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        // The Pod's own deadline (provisioning + timeout, see `build_pod`):
        // the fetch runs during provisioning and the drain after the step,
        // so the token must outlive both (git-bug cfb5edb).
        let exp = workspace_token::expiry_for(
            now,
            pod_deadline_secs(
                spec.timeout_seconds
                    .unwrap_or(self.default_step_timeout_secs),
            ),
        );
        workspace_token::mint(
            &fetch.token_secret,
            &step_token_claims(step, spec, attempt, exp),
        )
    }

    /// Adopt the step Pod a launch found already there (a re-drive, or a
    /// lost create race). A Pod this server version made carries the
    /// [`VALUE_LEDGER_LABEL`]: its Secrets are replaced with this launch's
    /// (the value ledger holds them already), and the expiring workspace
    /// token is re-minted. A Pod without the label was made by an earlier
    /// version and mounts Secrets under the old names: no Secret is written
    /// for it, so nothing this server mints reaches a Pod whose log it does
    /// not store. If none of its containers ever started (an earlier
    /// leader stopped between the Pod create and its Secret writes, so it
    /// waits on Secrets that never come), it is deleted and the launch fails
    /// to be retried, and the retry creates a labelled Pod. One that started
    /// is left as it is; its log gets a `not_stored` marker.
    ///
    /// First of all, a Pod made for BuildKit's process sandbox that Kubernetes
    /// stored without its fields ([`process_sandbox_refusal`]) is deleted and
    /// the step is refused (git-bug dfa1b5f): a launcher that stopped between
    /// the create and its own check left it, or a concurrent launcher won the
    /// create ([`Self::refuse_stored_pod`]).
    ///
    /// Then, with the sandbox on, a build step's Pod made without it (made
    /// while the setting was off, or by an earlier version during an
    /// upgrade, [`made_without_process_sandbox`]) that never started is
    /// deleted and the launch fails, so the retry creates a Pod made for
    /// the sandbox.
    ///
    /// Then, when this launch holds secrets, a forge token or cloud identity
    /// credentials for the step, a build step's Pod made without the sandbox
    /// is deleted, started or not, and the step refused
    /// ([`credentials_need_process_sandbox`]). The launch that made the Pod
    /// held none, or an earlier version made it. A started one for which
    /// this launch holds none is left running and logged: it was made under
    /// the operator's earlier setting, and killing a running build on an
    /// upgrade does more harm.
    ///
    /// Last, the Pod of a step with `identities:` that runs with a cloud role
    /// of the cluster's instead (git-bug 5eeceea, below).
    pub(crate) async fn adopt(
        &self,
        pods: &Api<Pod>,
        pod: Pod,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<ExecHandle, ExecError> {
        let name = pod.metadata.name.clone().unwrap_or_else(|| pod_name(step));
        if let Some(why) = process_sandbox_refusal(&pod, SandboxCheck::Stored) {
            return self.refuse_stored_pod(pods, pod, why, step, spec).await;
        }
        let without_sandbox =
            self.buildkit_process_sandbox && made_without_process_sandbox(&pod, spec);
        if without_sandbox && !any_container_started(&pod) {
            delete_unstarted(pods, &name, &pod).await?;
            return Err(ExecError::Launch(format!(
                "pod {name} was made without BuildKit's process sandbox and never started; it is \
                 being replaced with one made for the sandbox"
            )));
        }
        // No credential is written for a build step's Pod made without the
        // sandbox, whoever made it.
        if let Some(why) = self.sandbox_credential_refusal(&pod, spec, SandboxCheck::Stored) {
            return self.refuse_stored_pod(pods, pod, why, step, spec).await;
        }
        if without_sandbox {
            tracing::warn!(
                pod = %name,
                run = %step.run.0,
                step = %step.step.0,
                "build sandbox: adopted a build step's Pod that was made without BuildKit's \
                 process sandbox (under an earlier scarab.build.processSandbox, or by an \
                 earlier version) and has started; it keeps running as it was made"
            );
        }
        // A step with `identities:` does not run with a ServiceAccount of the
        // operator's placement (git-bug 5eeceea). An earlier version gave its
        // Pod one: replaced when it never started, and else left running and
        // logged, as a deploy killed half way does more harm. Any other Pod
        // is held to the rule its create is.
        if let Some(account) = made_with_service_account(&pod, spec) {
            if !any_container_started(&pod) {
                let why = format!(
                    "pod {name} was made with the ServiceAccount `{account}`, which a step with \
                     cloud identities does not get, and never started; it is being replaced"
                );
                delete_unstarted(pods, &name, &pod).await?;
                return Err(ExecError::Launch(why));
            }
            tracing::warn!(
                pod = %name,
                run = %step.run.0,
                step = %step.step.0,
                service_account = %account,
                "adopted the Pod of a step with cloud identities that an earlier version made \
                 with the ServiceAccount of the operator's placement, and that has started; it \
                 keeps running as it was made"
            );
        } else if let Some(why) =
            cluster_token_refusal(&pod, spec, &self.placement, SandboxCheck::Stored)
        {
            return self.refuse_stored_pod(pods, pod, why, step, spec).await;
        }
        if has_value_ledger_label(&pod) {
            self.ensure_step_secrets(&name, &pod, step, spec).await?;
            return Ok(ExecHandle(name));
        }
        if !any_container_started(&pod) {
            delete_unstarted(pods, &name, &pod).await?;
            return Err(ExecError::Launch(format!(
                "pod {name} was made by an earlier Scarab version and never started; it is \
                 being replaced"
            )));
        }
        Ok(ExecHandle(name))
    }

    /// Whether the step Pod built without the step's `k8s_overlay` (the
    /// baseline and profiles still merged) passes a dry-run create: the
    /// API server validates it and stores nothing. `false` when it does not
    /// build or the dry run fails for any reason.
    pub(crate) async fn passes_without_overlay(
        &self,
        pods: &Api<Pod>,
        unplaced: Pod,
        step: &str,
        spec: &StepSpec,
    ) -> bool {
        let mut without = spec.clone();
        without.k8s_overlay = None;
        let Ok(pod) = apply_placement(unplaced, step, &without, &self.placement) else {
            return false;
        };
        let pod = crate::pod::credential_server::with_credential_server(
            pod,
            spec,
            &self.credential_server_image,
        );
        let pod = with_unschedulable_grace(pod, self.unschedulable_grace_secs);
        match dry_run_create(pods, &pod).await {
            DryRun::Passes => true,
            answer => {
                tracing::info!(
                    %step,
                    ?answer,
                    "the step Pod without its k8s_overlay fails a dry-run create too"
                );
                false
            }
        }
    }

    /// Upsert the per-Pod Secret carrying a Step's forge credential (ADR-0076
    /// §9): two keys, `forge-token` and `forge-username`, mounted read-only as
    /// files on tmpfs by the kubelet. The token is never in env, a URL or
    /// argv. Owner-referenced to the Pod so it is garbage-collected with it,
    /// and deleted when the Attempt ends ([`Executor::take_forge_credential`]).
    /// A re-drive replaces it with the credential minted for that launch.
    async fn ensure_forge_token_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = forge_token_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            // Exists: replace the token in place (a re-drive mints a new one).
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &forge_token_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("forge token secret: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("forge token secret: {e}"))),
        }
    }

    /// Upsert the per-Pod Secret carrying a Step's own secret values
    /// (ADR-0014), mounted read-only on tmpfs at `/scarab/secrets/<name>`.
    /// Deleted when the Attempt ends, beside the forge credential
    /// ([`Executor::take_forge_credential`]), and owner-referenced to the Pod
    /// so it is garbage-collected with it if that delete is missed. A
    /// re-drive replaces it with the values resolved for that launch.
    async fn ensure_step_secrets_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = step_secrets_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &step_secrets_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("step secrets: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("step secrets: {e}"))),
        }
    }

    /// Upsert the per-Pod Secret carrying a `registry_auth` Step's registry
    /// dockerconfigjson (ADR-0018, amendment of 2026-11-12): mounted
    /// read-only as `DOCKER_CONFIG` (tmpfs) — the credential is never in
    /// env, argv, or the stored spec. Owner-referenced to the Pod; re-drives
    /// refresh it.
    async fn ensure_registry_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = registry_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => secrets
                .replace(
                    &registry_secret_name(pod_name),
                    &PostParams::default(),
                    &secret,
                )
                .await
                .map(|_| ())
                .map_err(|e| ExecError::Launch(format!("registry secret: {e}"))),
            Err(e) => Err(ExecError::Launch(format!("registry secret: {e}"))),
        }
    }
}

impl K8sExecutor {
    /// Upsert the per-Pod Secret carrying the cloud identity tokens this
    /// launch signed (ADR-0090): mounted read-only as a whole volume at
    /// `/scarab/identity`. Owner-referenced to the Pod; a re-drive writes the
    /// tokens it signed, over the Secret it finds, keeping every key it
    /// holds ([`relaunched_identity_data`](crate::pod::secrets::relaunched_identity_data)):
    /// the existing Pod's volume names them, and the re-drive may admit
    /// another set. A refresh replaces its data and never creates it
    /// ([`Self::replace_identity_tokens`]).
    async fn ensure_identity_secret(
        &self,
        pod_name: &str,
        pod: &Pod,
        spec: &StepSpec,
    ) -> Result<(), ExecError> {
        let Some(secret) = identity_secret(pod_name, &self.namespace, pod, spec) else {
            return Ok(());
        };
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        let failed = |e: kube::Error| ExecError::Launch(format!("identity secret: {e}"));
        match secrets.create(&PostParams::default(), &secret).await {
            Ok(_) => Ok(()),
            Err(kube::Error::Api(ae)) if ae.code == 409 => {
                let name = identity_secret_name(pod_name);
                let mut existing = secrets.get(&name).await.map_err(failed)?;
                existing.data = Some(crate::pod::secrets::relaunched_identity_data(
                    existing.data.take().unwrap_or_default(),
                    spec,
                ));
                secrets
                    .replace(&name, &PostParams::default(), &existing)
                    .await
                    .map(|_| ())
                    .map_err(failed)
            }
            Err(e) => Err(failed(e)),
        }
    }

    /// Replace the data of `pod_name`'s identity Secret with `spec`'s
    /// credentials, the key of each identity no longer refreshed emptied:
    /// get it, change its data
    /// ([`refreshed_identity_data`](crate::pod::secrets::refreshed_identity_data)),
    /// and replace it at the `resourceVersion` it was read at (the chart
    /// grants `update`, not `patch`). A Secret that is not there (404: the
    /// Pod ended and took it) is [`IdentityRefresh::Gone`]: a refresh never
    /// creates one. A Secret changed between the read and the replace (409)
    /// is a failed refresh, tried again at the refresher's next try.
    pub(crate) async fn replace_identity_tokens(
        &self,
        pod_name: &str,
        spec: &StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, ExecError> {
        use scarab_engine::IdentityRefresh;
        // None admitted: every identity's key is emptied, and nothing more
        // is refreshed.
        let expires_at = spec.admitted_identities.iter().map(|a| a.expires_at).min();
        let client = self.client.clone().ok_or(ExecError::Unavailable)?;
        let secrets: Api<k8s_openapi::api::core::v1::Secret> =
            Api::namespaced(client, &self.namespace);
        let name = identity_secret_name(pod_name);
        let mut secret = match secrets.get(&name).await {
            Ok(secret) => secret,
            Err(kube::Error::Api(ae)) if ae.code == 404 => return Ok(IdentityRefresh::Gone),
            Err(e) => return Err(ExecError::Other(format!("identity secret: {e}"))),
        };
        secret.data = Some(crate::pod::secrets::refreshed_identity_data(
            secret.data.take().unwrap_or_default(),
            spec,
        ));
        match secrets
            .replace(&name, &PostParams::default(), &secret)
            .await
        {
            Ok(_) => Ok(match expires_at {
                Some(expires_at) => IdentityRefresh::Replaced { expires_at },
                None => IdentityRefresh::Stopped,
            }),
            Err(kube::Error::Api(ae)) if ae.code == 404 => Ok(IdentityRefresh::Gone),
            Err(kube::Error::Api(ae)) if ae.code == 409 => Ok(IdentityRefresh::Failed {
                error: "the identity Secret changed while it was replaced".to_string(),
                reason: None,
                expires_at: None,
            }),
            Err(e) => Err(ExecError::Other(format!("identity secret: {e}"))),
        }
    }
}

/// What deleting a refused Pod found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefusedPodDeleted {
    /// The Pod is deleted, or was gone already.
    Gone,
    /// Another Pod holds the name: the uid precondition failed (409).
    Replaced,
}

/// Delete a step Pod that [`K8sExecutor::stored_pod_refusal`] refused, at once
/// (grace 0: its build container may already run in the node's user
/// namespace, or its step hold the wrong cloud role) and only this Pod (its
/// uid as a precondition, so a Pod created since under the same name is
/// kept).
async fn delete_refused_pod(
    pods: &Api<Pod>,
    name: &str,
    pod: &Pod,
) -> Result<RefusedPodDeleted, ExecError> {
    let dp = DeleteParams {
        grace_period_seconds: Some(0),
        preconditions: pod
            .metadata
            .uid
            .clone()
            .map(|uid| kube::api::Preconditions {
                uid: Some(uid),
                resource_version: None,
            }),
        ..DeleteParams::default()
    };
    match pods.delete(name, &dp).await {
        Ok(_) => Ok(RefusedPodDeleted::Gone),
        Err(kube::Error::Api(ae)) if ae.code == 404 => Ok(RefusedPodDeleted::Gone),
        Err(kube::Error::Api(ae)) if ae.code == 409 => Ok(RefusedPodDeleted::Replaced),
        Err(e) => Err(ExecError::Launch(format!(
            "deleting pod {name}, which the launch refused: {e}"
        ))),
    }
}

impl K8sExecutor {
    /// [`credentials_need_process_sandbox`] under this server's setting.
    pub(crate) fn sandbox_credential_refusal(
        &self,
        pod: &Pod,
        spec: &StepSpec,
        at: SandboxCheck,
    ) -> Option<String> {
        credentials_need_process_sandbox(pod, spec, self.buildkit_process_sandbox, at)
    }

    /// Why the step with `spec` may not run in `pod`, a Pod the API server
    /// stored for a launch by this version. An admission webhook can change a
    /// Pod after the launch built it, so every rule the launch kept is asked
    /// again of what was stored: the fields of BuildKit's process sandbox,
    /// the sandbox a build step with credentials needs, and no cloud role
    /// from the cluster beside `identities:`.
    pub(crate) fn stored_pod_refusal(&self, pod: &Pod, spec: &StepSpec) -> Option<String> {
        let at = SandboxCheck::Stored;
        process_sandbox_refusal(pod, at)
            .or_else(|| self.sandbox_credential_refusal(pod, spec, at))
            .or_else(|| cluster_token_refusal(pod, spec, &self.placement, at))
    }

    /// Delete `pod`, a stored Pod [`Self::stored_pod_refusal`] refused with
    /// `why`, and refuse the step (git-bug dfa1b5f). When another Pod took its name since (a
    /// concurrent launcher deleted this one and created its own), that Pod is
    /// read again and adopted ([`Self::adopt`]) like any Pod found under the
    /// name, instead of refusing the step for a Pod that is gone. Should that
    /// Pod be refused too, the launch fails to be retried, and the retry finds
    /// whatever then holds the name.
    pub(crate) async fn refuse_stored_pod(
        &self,
        pods: &Api<Pod>,
        pod: Pod,
        why: String,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<ExecHandle, ExecError> {
        let name = pod.metadata.name.clone().unwrap_or_else(|| pod_name(step));
        if delete_refused_pod(pods, &name, &pod).await? == RefusedPodDeleted::Gone {
            return Err(ExecError::Refused(why));
        }
        match pods
            .get_opt(&name)
            .await
            .map_err(|e| ExecError::Launch(e.to_string()))?
        {
            None => Err(ExecError::Refused(why)),
            Some(now)
                if now.metadata.uid == pod.metadata.uid
                    || self.stored_pod_refusal(&now, spec).is_some() =>
            {
                Err(ExecError::Launch(format!(
                    "another Pod took the name of pod {name} while it was deleted, and may not \
                     run the step either: {why}"
                )))
            }
            Some(now) => Box::pin(self.adopt(pods, now, step, spec)).await,
        }
    }
}

/// Delete `pod`, a step Pod none of whose containers started, at once and
/// only if it is still the Pod of that uid, so that a retry creates its
/// replacement. A Pod already being deleted, gone, or replaced under its
/// name is left alone.
async fn delete_unstarted(pods: &Api<Pod>, name: &str, pod: &Pod) -> Result<(), ExecError> {
    if pod.metadata.deletion_timestamp.is_some() {
        return Ok(());
    }
    let dp = DeleteParams {
        grace_period_seconds: Some(0),
        preconditions: pod
            .metadata
            .uid
            .clone()
            .map(|uid| kube::api::Preconditions {
                uid: Some(uid),
                resource_version: None,
            }),
        ..DeleteParams::default()
    };
    match pods.delete(name, &dp).await {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(ae)) if ae.code == 404 || ae.code == 409 => Ok(()),
        Err(e) => Err(ExecError::Launch(format!("replacing pod {name}: {e}"))),
    }
}
