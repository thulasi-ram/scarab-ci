//! What governs a Run at admission: the ports admission reads through, the
//! Environment rules a Deploy Run is held to, the facts an admitted Run
//! carries into persistence, and the checks on a Step's capability grants,
//! privileges, placement and Kubernetes overlay.

use scarab_engine::{DbError, RunId};
use std::sync::Arc;

use crate::base::oauth;
use crate::exec::cloud_identity::IdentityLookup;
use crate::exec::forge_token;
use crate::govern::policy_checkpoints;
use crate::govern::refusal::Refusal;
use crate::launch::given::files::FileStorage;
use crate::launch::origin::TriggerError;

/// The stores Run admission reads, beside the run store itself. Each `None`
/// is a hand-built state (a test, or the inline dev stack); `main.rs` wires
/// both.
#[derive(Clone, Copy, Default)]
pub struct AdmissionPorts<'a> {
    /// Org-level Environment governance (ADR-0071). `None`: a deploy is
    /// admitted as an undefined environment was before ADR-0071
    /// ([`GovernedRules::Unwired`]).
    pub governance: Option<&'a dyn scarab_project::EnvironmentGovernanceStore>,
    /// Stored Policies (ADR-0075), consulted at `run.create`. `None`: no
    /// Policy is consulted and no decision recorded.
    pub policies: Option<&'a dyn scarab_policy::store::PolicyStore>,
    /// The org's installed libraries (ADR-0076): compiling resolves `lib:`
    /// against them, and admission refuses a yanked version. `None`: no
    /// `lib:` target resolves, and nothing is checked for yanks.
    pub libraries: Option<&'a dyn scarab_policy::library::LibraryStore>,
    /// The org's plugin installations (ADR-0076 §7): compiling resolves
    /// `plugin:<installation>/<gate>` against the gates of those that may
    /// resolve gates. `None`: no `plugin:` target resolves.
    pub plugins: Option<&'a dyn scarab_plugin::PluginStore>,
    /// What links a webhook actor to a Principal (ADR-0069) for the
    /// `run.create` input. Unset: a webhook Run has no `principal`.
    pub links: ActorLinks<'a>,
    /// The forge connection registry, which `event.repo.clone_url` is
    /// computed from at Run creation (ADR-0076 §9). Unset: a repo is read
    /// from public github.com.
    pub connections: Option<&'a dyn scarab_forge::ForgeConnectionStore>,
    /// The keys a step author's `k8s_overlay` may set (the placement
    /// config's `author_overlay`). `None`: the shipped default.
    pub author_overlay: Option<&'a scarab_executor_k8s::AuthorOverlayConfig>,
    /// The placement config the k8s executor applies; Run admission checks
    /// each Step's `placement_profiles` against its registry. `None`: not
    /// checked (another executor).
    pub placement: Option<&'a scarab_executor_k8s::PlacementConfig>,
    /// Each org's Fork Run approval setting (ADR-0086 §9). `None`: every
    /// org has the default, `agent_started`.
    pub fork_run_approval: Option<&'a dyn scarab_identity::ForkRunApprovalStore>,
    /// Cloud identities (ADR-0090), resolved for each Step that asks for
    /// one. `None`: a Run whose Steps ask for any is refused.
    pub cloud_identities: Option<&'a dyn scarab_cloud_identity::CloudIdentityStore>,
    /// The cloud identity signer. `None` (no signing keys on this server):
    /// a Run whose Steps ask for an identity is refused.
    pub cloud_identity_signer: Option<&'a scarab_cloud_identity::signing::CloudIdentitySigner>,
    /// Where the names of the secrets that are set are read, for those an
    /// installed library lists; never a value. `None`: not checked, and the
    /// launch finds one that is not set.
    pub secrets: Option<&'a dyn scarab_secrets::SecretProvider>,
    /// Where a dispatch's file inputs are read from and stored (ADR 0096
    /// §3). `None` (no object storage or no Data Depot): a dispatch that
    /// names an Upload is refused with 503 before any row.
    pub file_storage: Option<FileStorage<'a>>,
    /// Seals a secret input's value (ADR 0108). `None`: a dispatch with one is
    /// refused.
    pub sealer: Option<&'a dyn scarab_secrets::Sealer>,
}

/// The stores that resolve a webhook actor to a Principal (ADR-0069): the
/// forge connection serving the repo, the login provider whose accounts are
/// that forge's, and the identity pinned by the actor's immutable id.
#[derive(Clone, Copy, Default)]
pub struct ActorLinks<'a> {
    pub connections: Option<&'a dyn scarab_forge::ForgeConnectionStore>,
    pub identities: Option<&'a dyn scarab_identity::IdentityStore>,
    pub providers: &'a [Arc<oauth::OAuthAuthenticator>],
}

impl ActorLinks<'_> {
    /// The Principal linked to `event`'s actor, as its id and handle. For a
    /// dispatch, the actor IS a Principal's handle (ADR-0075 §2, ADR-0080
    /// §4): it is looked up for its id (no identity store: the handle is the
    /// id). For a webhook: `None` for an actor with no immutable id, and
    /// when the repo has no forge connection, the forge no login provider,
    /// or the account no Principal. A store failure is an error, so a Policy
    /// that names Principals is never evaluated as if the actor had none.
    pub(crate) async fn principal_of(
        &self,
        event: &scarab_forge::Event,
        repo: &scarab_forge::RepoRef,
    ) -> Result<Option<policy_checkpoints::Named>, TriggerError> {
        let store_err = |what: &str, e: String| {
            TriggerError::Db(DbError::Other(format!(
                "{what}: {e}; the Run was not created because its actor could not be resolved"
            )))
        };
        if let scarab_forge::Event::Manual { actor, .. } | scarab_forge::Event::Api { actor, .. } =
            event
        {
            if actor.is_empty() {
                return Ok(None);
            }
            let found = match self.identities {
                Some(identities) => scarab_identity::lookup_principal(identities, actor)
                    .await
                    .map_err(|e| store_err("identities", e.to_string()))?,
                None => None,
            };
            return Ok(Some(match found {
                Some(p) => policy_checkpoints::Named {
                    id: p.id,
                    handle: p.handle,
                },
                None => policy_checkpoints::Named {
                    id: actor.clone(),
                    handle: actor.clone(),
                },
            }));
        }
        let (Some(actor_id), Some(connections), Some(identities)) =
            (event.actor_id(), self.connections, self.identities)
        else {
            return Ok(None);
        };
        let Some(resolved) = connections
            .resolve(repo)
            .await
            .map_err(|e| store_err("forge connections", e.to_string()))?
        else {
            return Ok(None);
        };
        let base_url = resolved.connection.base_url.trim_end_matches('/');
        let Some(provider) = self
            .providers
            .iter()
            .find(|p| p.forge_url() == Some(base_url))
        else {
            return Ok(None);
        };
        let Some(pinned) = identities
            .pinned(provider.provider_id(), actor_id)
            .await
            .map_err(|e| store_err("identities", e.to_string()))?
        else {
            return Ok(None);
        };
        Ok(
            scarab_identity::resolve_principal_record(identities, &pinned)
                .await
                .map_err(|e| store_err("identities", e.to_string()))?
                .map(|p| policy_checkpoints::Named {
                    id: p.id,
                    handle: p.handle,
                }),
        )
    }
}

/// What the admission of one Run reads through: the stores, and what each
/// cloud identity's name was found to mean for the Run. Its checks share one,
/// so they agree on it.
pub(crate) struct RunPorts<'a> {
    pub(crate) ports: AdmissionPorts<'a>,
    pub(crate) identities: IdentityLookup<'a>,
}

impl<'a> AdmissionPorts<'a> {
    /// These ports for the checks of one Run, of `repo` under `gov`.
    pub(crate) fn for_run(
        self,
        repo: &'a scarab_forge::RepoRef,
        gov: &'a RunGovernance,
    ) -> RunPorts<'a> {
        RunPorts {
            identities: IdentityLookup::new(
                self.cloud_identities,
                self.cloud_identity_signer,
                self.plugins,
                (&repo.owner, &repo.name),
                gov.environment(),
            ),
            ports: self,
        }
    }

    /// Environment governance only; no Policies.
    pub fn governance(
        governance: Option<&'a dyn scarab_project::EnvironmentGovernanceStore>,
    ) -> Self {
        AdmissionPorts {
            governance,
            policies: None,
            libraries: None,
            plugins: None,
            links: ActorLinks::default(),
            connections: None,
            author_overlay: None,
            placement: None,
            fork_run_approval: None,
            cloud_identities: None,
            cloud_identity_signer: None,
            secrets: None,
            file_storage: None,
            sealer: None,
        }
    }

    /// The same ports, resolving `lib:` against `libraries` (ADR-0076).
    pub fn with_libraries(
        mut self,
        libraries: &'a dyn scarab_policy::library::LibraryStore,
    ) -> Self {
        self.libraries = Some(libraries);
        self
    }

    /// The same ports, consulting `policies` at `run.create`.
    pub fn with_policies(mut self, policies: &'a dyn scarab_policy::store::PolicyStore) -> Self {
        self.policies = Some(policies);
        self
    }
}

/// Why admission refused to create a Deploy Run. Every refusal is decided
/// **before** the Run is persisted, so a refused Run never launches a Pod or
/// resolves a secret (ADR-0071 §2: eligibility is checked at Run creation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AdmissionRefusal {
    /// The event's symbolic ref is not allowed by the effective allowed refs
    /// (ADR-0037), or it has none and some layer restricts refs.
    RefNotAllowed,
    /// The pipeline names an Environment its Org does not have. Before
    /// ADR-0071 such a name deployed with no rules at all; §10 ends that
    /// coexistence — the migration created an Environment for every name it
    /// could see, so this is a name no Run had used before.
    UnknownEnvironment { environment: String },
    /// The Environment exists but its EnvironmentProjectEligibility does not
    /// admit this Project (ADR-0071 §2).
    NotEligible { environment: String },
    /// A `run.create` Policy denied the Run (ADR-0075). `decision_id` is the
    /// recorded PolicyDecision; `messages` name the Policy each came from.
    PolicyDenied {
        decision_id: String,
        messages: Vec<String>,
    },
    /// The Run uses a library version yanked in its org (ADR-0076 §6), a
    /// PolicyInvariant: checked whether or not any Policy exists, and no
    /// Policy can allow it. Each message names the version and the reason.
    LibraryYanked { messages: Vec<String> },
    /// The Pipeline reads an `event` field the trigger does not have, or
    /// one whose value fails its check (ADR-0076 §9).
    EventField { messages: Vec<String> },
    /// A Step asks for a forge credential it may not have (ADR-0076 §9), a
    /// PolicyInvariant like a yank.
    ForgeToken { messages: Vec<String> },
    /// A Step asks for a sandbox its library is not trusted for (ADR-0018,
    /// amendment of 2026-11-12), a PolicyInvariant like a yank.
    Sandbox { messages: Vec<String> },
    /// The repository's own Step (the Pipeline file, a `file:` library)
    /// asks for the registry credential, which it never receives (flow
    /// audit R2), a PolicyInvariant like the sandbox.
    RegistryCredential { messages: Vec<String> },
    /// A Step asks for a cloud identity the Run can never have (ADR-0090):
    /// one that resolves to nothing for its org, Project and Environment,
    /// one whose plugin is not installed, or any on a server that has no
    /// cloud identity signer. Or its cloud identities set a variable that
    /// another of them, its `env:` or one of its secrets sets too. Each
    /// message names the Step.
    CloudIdentity { messages: Vec<String> },
    /// A Step's library requires a permission the org has not given it, or a
    /// cloud identity the Run cannot have, or cloud identities that set a
    /// variable twice (ADR 0099 §6). Each message names the Step, the library
    /// and who can fix it.
    LibraryPermission { messages: Vec<String> },
    /// The Environment's approval-gate rule refuses the Run: Steps use the
    /// Environment's authority with no `manual` gate upstream, and the
    /// Environment, which has approvers, refuses such a Run instead of adding
    /// a gate (missing-gate mode `refuse`, ADR-0078 §3); or an Environment
    /// approval gate has a `gate.approve_when` (ADR-0091 §2).
    ApprovalGate { messages: Vec<String> },
    /// The Pipeline declares a file input and the Run was started with no
    /// file for it (ADR 0096 §3): a cron tick, a webhook or an upstream Run
    /// has none to give. Only a dispatch that names an Upload may start it.
    FileInput { messages: Vec<String> },
    /// The Pipeline declares a secret input and the Run was started with no
    /// value for it, or builds fork code (ADR 0108 §3).
    SecretInput { messages: Vec<String> },
    /// A plugin gate's chosen connection that Run creation cannot use
    /// (ADR 0097 §3, §5, §9): a name its slot does not hold, a slot that
    /// holds no `default` when the Step names none, or a name not decided
    /// when the Run is created. Each message names the Step.
    PluginConnection { messages: Vec<String> },
    /// A Step asks for a privilege, a `k8s_overlay` or a placement profile
    /// the Run may not have ([`admit_steps`]). Each message names the Step.
    StepPrivileges { messages: Vec<String> },
}

/// What admission fixed for a Run besides its governance (ADR-0076 §9),
/// which [`persist_run_from_ir`] stores.
pub(crate) struct AdmittedFacts<'a> {
    /// The checked `event` values every launch renders.
    pub(crate) event: &'a serde_json::Map<String, serde_json::Value>,
    /// Steps that hold a long-lived forge credential only because their
    /// library is trusted, each with that library's content hash: they
    /// consume no workspace.
    pub(crate) trusted_only: &'a std::collections::BTreeMap<String, String>,
    /// Steps admitted to their sandbox, each with the content hash of the
    /// library version the org trusts for it.
    pub(crate) sandbox: &'a std::collections::BTreeMap<String, String>,
    /// `registry_auth` Steps that may receive the registry credential, and
    /// those that may receive the forge-derived one, each with the content
    /// hash of the library version the org trusts for it.
    pub(crate) registry: &'a forge_token::RegistryAdmission,
    /// What each library Step got of the permissions its library lists, by
    /// Step id ([`library_permissions::decide`](super::library_permissions::decide)).
    pub(crate) library: &'a std::collections::BTreeMap<String, scarab_engine::LibraryStep>,
    /// The Run's cache scope ([`run_cache_scope`]); `None` turns its Cache
    /// off.
    pub(crate) cache_scope: Option<scarab_engine::CacheScope>,
    /// The keys a step author's `k8s_overlay` may set
    /// ([`AdmissionPorts::author_overlay`]).
    pub(crate) author_overlay: &'a scarab_executor_k8s::AuthorOverlayConfig,
    /// The placement config whose profile registry each Step's
    /// `placement_profiles` are checked against ([`AdmissionPorts::placement`]).
    pub(crate) placement: Option<&'a scarab_executor_k8s::PlacementConfig>,
    /// The library Steps whose `registry_auth` Run creation decided `false`
    /// from an input ([`registry_auth_ir`](super::admission::registry_auth_ir)).
    pub(crate) registry_auth_off: &'a [String],
    /// The Principal who starts the Run ([`ActorLinks::principal_of`]):
    /// recorded with its trigger context, where the `gate.resolve`
    /// Policies read it.
    pub(crate) started_by: Option<&'a policy_checkpoints::Named>,
    /// Who asked for the Run, recorded beside it: an Environment may not count
    /// their approval (ADR 0112).
    pub(crate) asked_by: &'a crate::base::approvers::asked_by::RecordedAsk,
    /// Each plugin gate's chosen connections, which the Run stores on the
    /// gate ([`gate_connections`](super::connections::gate_connections)).
    pub(crate) connections: &'a super::connections::GateConnections,
}

/// The cache scope a new Run gets (git-bug efcec77, 31a2533): its symbolic
/// ref with the default branch's scope as the fallback read, and
/// `env:<name>` beside it when an Environment governs it and it is not a
/// pull request. A Step uses `env:<name>` only once an approved Environment
/// approval gate admits it. A pull request (the event is one, or the Run is
/// locked out as a fork) that names an Environment gets no Environment
/// scope, so it never writes what that Environment's Runs restore. The
/// forge is asked for the default branch only when that fallback can
/// matter: a Run with a ref whose Pipeline declares a `cache:`. Asking is
/// best-effort: a forge that cannot answer leaves the Run with no fallback
/// (its first build on a new ref is cold), never a failed creation.
pub(crate) async fn run_cache_scope(
    forge: &dyn scarab_forge::ForgePort,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    gov: &RunGovernance,
) -> Option<scarab_engine::CacheScope> {
    let (environment, locked_out) = match gov {
        RunGovernance::Governed {
            environment,
            locked_out,
            ..
        } => (Some(environment.as_str()), *locked_out),
        RunGovernance::Ungoverned => (None, false),
    };
    let pull_request = locked_out || event.trigger_kind() == scarab_forge::TriggerKind::PullRequest;
    let git_ref = event.protection_ref();
    let environment =
        scarab_engine::CacheScope::environment_scope(environment, git_ref.as_deref(), pull_request);
    let mut default_branch = None;
    if git_ref.is_some() && ir.steps.iter().any(|s| s.cache.is_some()) {
        if let Some(repo) = event.repo() {
            match forge.default_branch(repo).await {
                Ok(branch) => default_branch = Some(branch),
                Err(e) => tracing::warn!(
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    error = %e,
                    "could not read the default branch: this Run's Cache has no fallback"
                ),
            }
        }
    }
    scarab_engine::CacheScope::for_run(
        environment,
        git_ref.as_deref(),
        default_branch.as_deref(),
        pull_request,
    )
}

/// The outcome of admitting one compiled pipeline (ADR-0037, ADR-0071 §2):
/// the Run created, or why not. A missing `require_reason` reason is an
/// error rather than a refusal — an answerable request, surfaced like a
/// missing approval (ADR-0057 §3).
#[derive(Debug)]
pub(crate) enum Admission {
    Created(RunId),
    Refused(AdmissionRefusal),
    /// Another Run holds what this one claims, and nothing of this Run
    /// exists: another try of the webhook delivery recorded this Pipeline
    /// first (ADR-0083 §2), or another request with the same Idempotency key
    /// wrote its Run first.
    Claimed,
    /// The webhook path only (ADR-0083 §4): this try wrote the Run's first
    /// row, and the Run was ended (the creation sweep) or replaced before
    /// its creation finished.
    Ended(RunId),
}

/// Governance resolved once for a run from its `environment:` reference
/// (ADR-0037/0039, ADR-0071), so `ir.environment` is unpacked a single time and
/// every downstream admission/persistence site reads intent instead of
/// re-deriving it.
///
/// The variant is the **deploy vs ordinary-CI** discriminator: targeting an
/// Environment makes a run a deploy (opts out of newest-wins auto-cancel,
/// ADR-0032, and records a deploy context). What governs the deploy is the
/// nested [`GovernedRules`].
pub(crate) enum RunGovernance {
    /// No `environment:` referenced: an ordinary CI run. Permissive on refs,
    /// fail-closed on governed grants, eligible for auto-cancel.
    Ungoverned,
    /// The pipeline targets an Environment — a deploy — that admitted this
    /// Project.
    Governed {
        environment: String,
        /// A fork PR locked out of this environment's secrets is also locked out
        /// of its governed privilege grants (ADR-0039).
        locked_out: bool,
        rules: GovernedRules,
    },
}

/// What a Deploy Run is governed by.
pub(crate) enum GovernedRules {
    /// No governance store is wired. Only a hand-built `AppState` (a test,
    /// or the inline dev stack) can be in this state — `main.rs` always wires
    /// the Postgres store. It decides exactly as an environment that was
    /// referenced but undefined did before ADR-0071: any ref, no reason
    /// check, no governed grants and no raw overlay.
    Unwired,
    /// The Environment's baseline merged with this Project's overlay
    /// (ADR-0071 §3), and the Project's own privilege grant there (§8 —
    /// never merged with anything).
    Resolved(Box<ResolvedRules>),
}

/// The rules of [`GovernedRules::Resolved`].
pub(crate) struct ResolvedRules {
    /// The Environment's id, which never changes (ADR-0090).
    environment_id: scarab_project::EnvironmentId,
    protection: scarab_project::EffectiveProtection,
    privilege_grant: Option<scarab_project::EnvironmentProjectPrivilegeGrant>,
}

/// The privilege grant a step's request is decided against (ADR-0039,
/// ADR-0071 §8): `None` when the run targets no Environment that can grant
/// anything (ordinary CI, an inline API run, the unwired legacy path) —
/// governed grants then "require a target Environment" — and `Some(grant)`
/// when it does, `grant` being the Project's grant there, if it holds one.
type PrivilegeGrantScope<'a> = Option<Option<&'a scarab_project::EnvironmentProjectPrivilegeGrant>>;

impl RunGovernance {
    /// The effective protection rules, when an Environment resolved them.
    /// `None` for an ordinary run and for the unwired legacy path — both
    /// permissive on refs.
    pub(crate) fn protection(&self) -> Option<&scarab_project::EffectiveProtection> {
        match self {
            RunGovernance::Governed {
                rules: GovernedRules::Resolved(rules),
                ..
            } => Some(&rules.protection),
            _ => None,
        }
    }

    /// Where this run's step privileges are decided ([`PrivilegeGrantScope`]).
    fn privilege_grant_scope(&self) -> PrivilegeGrantScope<'_> {
        match self {
            RunGovernance::Governed {
                rules: GovernedRules::Resolved(rules),
                ..
            } => Some(rules.privilege_grant.as_ref()),
            _ => None,
        }
    }

    /// The id of the Environment that governs the run, when a governance
    /// store resolved it.
    pub(crate) fn environment_id(&self) -> Option<&scarab_project::EnvironmentId> {
        match self {
            RunGovernance::Governed {
                rules: GovernedRules::Resolved(rules),
                ..
            } => Some(&rules.environment_id),
            _ => None,
        }
    }

    /// The name of the Environment that governs the run, if one does.
    pub(crate) fn environment(&self) -> Option<&str> {
        match self {
            RunGovernance::Governed { environment, .. } => Some(environment),
            RunGovernance::Ungoverned => None,
        }
    }

    /// Whether a fork PR is locked out of the target environment's secrets and,
    /// by extension, its governed privilege grants (ADR-0039).
    pub(crate) fn locked_out(&self) -> bool {
        matches!(
            self,
            RunGovernance::Governed {
                locked_out: true,
                ..
            }
        )
    }
}

/// A governance store failure: the store is down or holds a row this binary
/// cannot read. A 500, never a silent "no rules" — that would be fail-open.
fn governance_store_err(e: scarab_project::OrgEnvironmentError) -> TriggerError {
    TriggerError::Db(DbError::Other(format!("environment governance store: {e}")))
}

/// Resolve a run's [`RunGovernance`] from the pipeline's `environment:`
/// reference — or the reason it may not deploy at all — reading the
/// Environment, the Project's eligibility, overlay and privilege grant in one
/// consistent read ([`EnvironmentGovernanceStore::deploy_governance`]).
///
/// **Fail-closed** (ADR-0071 §2, §10): a name the Org has no Environment for
/// is [`AdmissionRefusal::UnknownEnvironment`], and an Environment that does
/// not admit this Project is [`AdmissionRefusal::NotEligible`] — both before
/// anything is persisted. Only an unwired store ([`GovernedRules::Unwired`])
/// keeps the pre-ADR-0071 permissive reading.
///
/// [`EnvironmentGovernanceStore::deploy_governance`]: scarab_project::EnvironmentGovernanceStore::deploy_governance
pub(crate) async fn resolve_governance(
    store: Option<&dyn scarab_project::EnvironmentGovernanceStore>,
    event: &scarab_forge::Event,
    ir: &scarab_pipeline::PipelineIr,
    repo: &scarab_forge::RepoRef,
) -> Result<Result<RunGovernance, AdmissionRefusal>, TriggerError> {
    let Some(env_name) = &ir.environment else {
        return Ok(Ok(RunGovernance::Ungoverned));
    };
    let rules = match store {
        None => GovernedRules::Unwired,
        Some(store) => {
            let Some(governance) = store
                .deploy_governance(&repo.owner, &repo.name, env_name)
                .await
                .map_err(governance_store_err)?
            else {
                return Ok(Err(AdmissionRefusal::UnknownEnvironment {
                    environment: env_name.clone(),
                }));
            };
            if !governance.eligible {
                return Ok(Err(AdmissionRefusal::NotEligible {
                    environment: env_name.clone(),
                }));
            }
            GovernedRules::Resolved(Box::new(ResolvedRules {
                environment_id: governance.environment.id.clone(),
                protection: governance.effective_protection(),
                privilege_grant: governance.privilege_grant,
            }))
        }
    };
    Ok(Ok(RunGovernance::Governed {
        environment: env_name.clone(),
        locked_out: fork_policy(event).secrets_locked_out,
        rules,
    }))
}

/// The actionable text for an eligibility refusal (ADR-0071 §2, §10): what
/// is missing and who can fix it — an org admin, since only an
/// Environment's admin may change who deploys into it (§7).
pub(crate) fn admission_refusal_message(
    refusal: &AdmissionRefusal,
    org: &str,
    project: &str,
) -> String {
    match refusal {
        AdmissionRefusal::UnknownEnvironment { environment } => Refusal::UnknownEnvironment {
            org,
            project,
            environment,
        }
        .to_string(),
        AdmissionRefusal::NotEligible { environment } => Refusal::NotEligible {
            org,
            project,
            environment,
        }
        .to_string(),
        AdmissionRefusal::RefNotAllowed => {
            "the ref is not allowed to deploy to this environment".to_string()
        }
        AdmissionRefusal::PolicyDenied {
            decision_id,
            messages,
        } => Refusal::PolicyDenied {
            decision_id,
            messages,
        }
        .to_string(),
        AdmissionRefusal::LibraryYanked { messages } => {
            Refusal::LibraryYanked(messages).to_string()
        }
        AdmissionRefusal::EventField { messages } => Refusal::EventField(messages).to_string(),
        AdmissionRefusal::ForgeToken { messages } => Refusal::ForgeToken(messages).to_string(),
        AdmissionRefusal::Sandbox { messages } => Refusal::Sandbox(messages).to_string(),
        AdmissionRefusal::RegistryCredential { messages } => {
            Refusal::RegistryCredential(messages).to_string()
        }
        AdmissionRefusal::CloudIdentity { messages } => {
            Refusal::CloudIdentity(messages).to_string()
        }
        AdmissionRefusal::LibraryPermission { messages } => {
            Refusal::LibraryPermission(messages).to_string()
        }
        AdmissionRefusal::ApprovalGate { messages }
        | AdmissionRefusal::FileInput { messages }
        | AdmissionRefusal::SecretInput { messages }
        | AdmissionRefusal::PluginConnection { messages }
        | AdmissionRefusal::StepPrivileges { messages } => messages.join("; "),
    }
}

/// Admit a step's privilege request (ADR-0039) against the run's target
/// Environment, **fail-closed**. Returns the escalations the executor may apply,
/// or the violations (which must reject the run — never downgrade).
///
/// - No request (or a baseline one) → the restricted baseline (no grants).
/// - With an Environment → the Project's privilege grant there decides
///   ([`EnvironmentProjectPrivilegeGrant::admit_grants`]: digest whitelist,
///   fork-lockout, capability bounds); no grant decides as an empty whitelist.
/// - Without an Environment → governed grants (`add-capabilities`/`privileged`)
///   are impossible ("privileged requires an Environment"); self-service
///   `run-as-root` is still allowed (it cannot escape the sandbox).
///
/// [`EnvironmentProjectPrivilegeGrant::admit_grants`]: scarab_project::EnvironmentProjectPrivilegeGrant::admit_grants
pub(crate) fn admit_step_grants(
    grant_scope: PrivilegeGrantScope<'_>,
    security: Option<&scarab_pipeline::StepSecurity>,
    image: &str,
    locked_out: bool,
) -> Result<scarab_project::AdmittedGrants, Vec<String>> {
    let Some(sec) = security.filter(|s| !s.is_baseline()) else {
        return Ok(scarab_project::AdmittedGrants::default());
    };
    let req = scarab_project::GrantRequest {
        // `run_as_user: 0` is the same request as `run_as_root: true`.
        run_as_root: sec.runs_as_root(),
        add_capabilities: sec.add_capabilities.clone(),
        privileged: sec.privileged,
    };
    match grant_scope {
        Some(grant) => scarab_project::EnvironmentProjectPrivilegeGrant::admit_grants(
            grant, &req, image, locked_out,
        ),
        None if req.privileged || !req.add_capabilities.is_empty() => Err(vec![
            "governed grants (add-capabilities/privileged) require a target Environment"
                .to_string(),
        ]),
        None => Ok(scarab_project::AdmittedGrants {
            run_as_root: req.run_as_root,
            ..Default::default()
        }),
    }
}

/// Translate an authored `cache:` (ADR-0065 s1) into the launch spec's
/// [`scarab_engine::CacheConfig`]. Only the authored halves cross here —
/// `key`/`restore` are launch-time enrichment the scheduler owns.
pub(crate) fn cache_config(step: &scarab_pipeline::StepSpec) -> Option<scarab_engine::CacheConfig> {
    step.cache.as_ref().map(|c| scarab_engine::CacheConfig {
        dirs: c.dirs.clone(),
        key_files: c.key.clone(),
        key: None,
        restore: Vec::new(),
        fallback_key: None,
        approved: None,
    })
}

/// Admit a step's raw `k8s_overlay` (ADR-0055) against the target Environment.
/// A raw overlay carries no authority — mirroring a governed grant
/// ([`admit_step_grants`]), it is honored only where the Project's privilege
/// grant in the target Environment sets `permit_k8s_overlay` (ADR-0071 §8),
/// else the run is rejected **fail-closed**. An inline API run (no
/// Environment) therefore never gets one. A permitted overlay may still set
/// only the fields in `scarab_executor_k8s::AUTHOR_OVERLAY_FIELDS` and the
/// label, annotation and toleration keys `allowed` lists. Returns the overlay
/// to persist (or `None`).
///
/// `locked_out` is the same value the privilege grants are admitted with: a
/// fork pull request's Run, or a Run locked out of its Environment, is
/// refused any overlay before the grant is read. Its author controls the
/// Pipeline, so a permitting grant does not extend to it.
pub(crate) fn admit_k8s_overlay(
    grant_scope: PrivilegeGrantScope<'_>,
    overlay: Option<&serde_json::Value>,
    locked_out: bool,
    allowed: &scarab_executor_k8s::AuthorOverlayConfig,
) -> Result<Option<serde_json::Value>, Vec<String>> {
    match overlay {
        None => Ok(None),
        Some(_) if locked_out => Err(vec![
            "a fork pull request's Run (or a Run locked out of its Environment) may not use \
             `k8s_overlay`"
                .to_string(),
        ]),
        Some(o)
            if scarab_project::EnvironmentProjectPrivilegeGrant::permits_k8s_overlay(
                grant_scope.flatten(),
            ) =>
        {
            // The same allowlist the executor applies before it creates the
            // Pod (git-bug 24a3126): the author learns of a refusal here.
            let refused = scarab_executor_k8s::author_overlay_refusals(o, allowed);
            if refused.is_empty() {
                Ok(Some(o.clone()))
            } else {
                Err(refused)
            }
        }
        Some(_) => Err(vec![
            "raw `k8s_overlay` requires a target Environment that permits raw overlays for \
             this project (an org admin sets `permit_k8s_overlay` in the project's privilege \
             grant there)"
                .to_string(),
        ]),
    }
}

/// What the operator's placement config lets a Run's Steps ask for.
#[derive(Clone, Copy)]
pub(crate) struct PlacementAdmission<'a> {
    /// The keys a step author's `k8s_overlay` may set.
    pub(crate) author_overlay: &'a scarab_executor_k8s::AuthorOverlayConfig,
    /// The profile registry; `None` when this server runs no k8s executor.
    pub(crate) config: Option<&'a scarab_executor_k8s::PlacementConfig>,
    /// Whether the Run builds fork code, whose Steps may not name every
    /// profile (git-bug 952b9d8).
    pub(crate) fork_code: bool,
    /// The Run's repository: the operator may open a profile to some Orgs
    /// and Projects only (git-bug 9045415).
    pub(crate) repo: Option<&'a scarab_forge::RepoRef>,
}

/// Admit one Step's privilege request ([`admit_step_grants`]), its
/// `k8s_overlay` ([`admit_k8s_overlay`]) and its `placement_profiles`
/// ([`placement_profile_refusals`]) under the Run's governance, against
/// `image` as Run creation renders it. `Err` is the refusal, naming the Step.
/// Admission and the policy test decide through it before any row of the Run
/// exists ([`admit_steps`]), and Run creation once more for the grants it
/// stores ([`write_run_from_ir`]).
pub(crate) fn admit_step_privileges(
    step: &scarab_pipeline::StepSpec,
    gov: &RunGovernance,
    image: &str,
    placement: PlacementAdmission<'_>,
) -> Result<(scarab_project::AdmittedGrants, Option<serde_json::Value>), String> {
    let locked_out = gov.locked_out();
    let grants = admit_step_grants(
        gov.privilege_grant_scope(),
        step.security.as_ref(),
        image,
        locked_out,
    )
    .map_err(|v| {
        format!(
            "step `{}`: privilege request rejected: {}",
            step.id,
            v.join("; ")
        )
    })?;
    let overlay = admit_k8s_overlay(
        gov.privilege_grant_scope(),
        step.k8s_overlay.as_ref(),
        locked_out,
        placement.author_overlay,
    )
    .map_err(|v| format!("step `{}`: {}", step.id, v.join("; ")))?;
    // A map left by a Step that was not inlined is refused when the Run is
    // written; there are no names to check here.
    if let Ok(names) = step.placement_profiles.compiled() {
        let asks = scarab_executor_k8s::StepAsks {
            registry_auth: step.registry_auth.asks(),
            identities: !step.identities.is_empty(),
            privileged: grants.privileged,
            add_capabilities: &grants.add_capabilities,
            fork_code: placement.fork_code || locked_out,
            project: placement.repo.map(|r| scarab_executor_k8s::RunProject {
                org: &r.owner,
                project: &r.name,
            }),
        };
        let refused = placement_profile_refusals(placement.config, &step.id, names, asks);
        if !refused.is_empty() {
            return Err(refused.join("; "));
        }
    }
    Ok((grants, overlay))
}

/// What the operator's placement config refuses in a Step's
/// `placement_profiles` (RT-R2-2): a name its registry does not hold, a
/// profile not open to the Run's Project (git-bug 9045415), a
/// `registry_auth_only` profile on a Step without `registry_auth`, a profile
/// that sets a ServiceAccount on a Step with `identities:`, a profile the
/// operator does not give to fork code (git-bug 952b9d8), a
/// `privileged_only` profile on a Step with no privileged grant, and a Step
/// with one that has no such profile to run on (git-bug 625c337). Each
/// message names the Step. They come from the Pipeline file or, for a
/// privileged grant, from an operator config that has no profile for it, so
/// the Run is refused when it is created instead of failing at every launch.
/// `None`: this server runs no k8s executor, and nothing is checked.
pub(crate) fn placement_profile_refusals(
    placement: Option<&scarab_executor_k8s::PlacementConfig>,
    step: &str,
    names: &[String],
    asks: scarab_executor_k8s::StepAsks<'_>,
) -> Vec<String> {
    placement
        .map(|p| p.profile_refusals(step, names, asks))
        .unwrap_or_default()
}

/// Refuse a Run for what [`admit_step_privileges`] refuses across `ir`'s
/// Steps (gates launch nothing and are skipped, and so are the Steps in
/// `guarded_off`, which never run, ADR 0093), each message naming its Step.
/// Admission asks before the Run's first row is written, so every way to
/// start a Run records the same refusal and none leaves a Failed Run behind;
/// the policy test reports it (git-bug C5).
pub(crate) fn admit_steps(
    ir: &scarab_pipeline::PipelineIr,
    guarded_off: &scarab_pipeline::GuardedOff,
    gov: &RunGovernance,
    params: &std::collections::BTreeMap<String, serde_json::Value>,
    event: &serde_json::Map<String, serde_json::Value>,
    placement: PlacementAdmission<'_>,
) -> Result<(), AdmissionRefusal> {
    let messages: Vec<String> = ir
        .steps
        .iter()
        .filter(|step| step.gate.is_none() && !guarded_off.contains(&step.id))
        .filter_map(|step| {
            let image = scarab_pipeline::preview_image(
                &step.image,
                step.scope.as_ref(),
                &step.matrix_values,
                params,
                event,
            );
            admit_step_privileges(step, gov, &image, placement).err()
        })
        .collect();
    if messages.is_empty() {
        Ok(())
    } else {
        Err(AdmissionRefusal::StepPrivileges { messages })
    }
}

/// What a run triggered by `event` may use of its Environment (ADR-0015,
/// 0005). Fork code is locked out of its secrets and its cloud identities
/// (ADR-0090), so it can never assume a real Environment's cloud role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkPolicy {
    pub secrets_locked_out: bool,
}

pub fn fork_policy(event: &scarab_forge::Event) -> ForkPolicy {
    ForkPolicy {
        secrets_locked_out: event.is_fork_code(),
    }
}

#[cfg(test)]
mod grant_admission_tests {
    use super::{admit_k8s_overlay, admit_step_grants};
    use scarab_pipeline::StepSecurity;
    use scarab_project::{EnvironmentProjectPrivilegeGrant, ImageGrant};

    /// `web`'s privilege grant in `prod`.
    fn grant(
        privileged_images: Vec<ImageGrant>,
        permit_k8s_overlay: bool,
    ) -> EnvironmentProjectPrivilegeGrant {
        EnvironmentProjectPrivilegeGrant {
            org: "acme".into(),
            environment: "prod".into(),
            project: "web".into(),
            privileged_images,
            permit_k8s_overlay,
        }
    }

    const IMG: &str = "ghcr.io/acme/deployer@sha256:aaaa";

    /// The shipped `author_overlay` lists.
    fn shipped() -> scarab_executor_k8s::AuthorOverlayConfig {
        scarab_executor_k8s::AuthorOverlayConfig::default()
    }

    #[test]
    fn k8s_overlay_none_is_always_admitted_as_none() {
        assert_eq!(
            admit_k8s_overlay(None, None, false, &shipped()).unwrap(),
            None
        );
    }

    #[test]
    fn k8s_overlay_rejected_without_environment() {
        let overlay = serde_json::json!({"spec": {"schedulerName": "x"}});
        let err = admit_k8s_overlay(None, Some(&overlay), false, &shipped()).unwrap_err();
        assert!(err
            .join("; ")
            .contains("requires a target Environment that permits"));
    }

    #[test]
    fn k8s_overlay_rejected_when_environment_does_not_permit() {
        let overlay = serde_json::json!({"spec": {"schedulerName": "x"}});
        // The Project holds no grant in the Environment.
        let g: Option<EnvironmentProjectPrivilegeGrant> = None;
        let err =
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).unwrap_err();
        assert!(err.join("; ").contains("permit_k8s_overlay"));
    }

    #[test]
    fn k8s_overlay_admitted_when_environment_permits() {
        let overlay = serde_json::json!({"spec": {"nodeSelector": {"pool": "ci"}}});
        let g = Some(grant(vec![], true));
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).unwrap(),
            Some(overlay)
        );
    }

    /// A fork pull request's Run (or one locked out of its Environment) is
    /// refused an overlay even where the grant permits overlays: its author
    /// controls the Pipeline.
    #[test]
    fn k8s_overlay_refused_when_locked_out_even_when_environment_permits() {
        let overlay = serde_json::json!({"spec": {"serviceAccountName": "pusher"}});
        let g = Some(grant(vec![], true));
        let err = admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), true, &shipped())
            .unwrap_err()
            .join("; ");
        assert!(err.contains("fork pull request"), "{err}");
        // No overlay asked: nothing to refuse.
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), None, true, &shipped()).unwrap(),
            None
        );
    }

    /// A permitting grant, for the reserved-key cases below.
    fn permitting() -> Option<EnvironmentProjectPrivilegeGrant> {
        Some(grant(vec![], true))
    }

    /// git-bug da0af59 item 2: the Helm Services select on
    /// `app.kubernetes.io/name` + `/instance`, so a step Pod carrying them
    /// joins the server's Service, and `scarab.io/*` keys drive harvest. A
    /// permitting grant does not reach them: each reserved prefix is refused
    /// as a label and as an annotation, a `null` that would delete one too.
    #[test]
    fn k8s_overlay_refuses_reserved_label_and_annotation_keys_even_when_permitted() {
        let g = permitting();
        for field in ["labels", "annotations"] {
            for key in [
                "app.kubernetes.io/name",
                "scarab.io/run",
                "scarab.dev/ws-drain-first-failure-ms",
            ] {
                for value in [serde_json::json!("x"), serde_json::Value::Null] {
                    let overlay = serde_json::json!({"metadata": {field: {key: value}}});
                    let err =
                        admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped())
                            .expect_err(&format!("{field} `{key}` = {value} must be refused"))
                            .join("; ");
                    assert!(
                        err.contains("reserved") && err.contains(key),
                        "{field} `{key}`: {err}"
                    );
                }
            }
        }
    }

    /// A `null` `metadata`, `labels` or `annotations` deletes every key under
    /// it, the reserved ones included.
    #[test]
    fn k8s_overlay_refuses_wholesale_deletion_of_labels_or_annotations() {
        let g = permitting();
        for overlay in [
            serde_json::json!({"metadata": null}),
            serde_json::json!({"metadata": {"labels": null}}),
            serde_json::json!({"metadata": {"annotations": null}}),
        ] {
            assert!(
                admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).is_err(),
                "{overlay} must be refused"
            );
        }
    }

    /// The executor names each Pod and finds it again by that name; owner
    /// references and finalizers decide when it is deleted. A permitting
    /// grant reaches none of them (review of da0af59: a renamed Pod runs on
    /// out of reach, a finalizer keeps a torn-down Pod alive).
    #[test]
    fn k8s_overlay_refuses_the_pods_identity_and_lifecycle_fields_even_when_permitted() {
        let g = permitting();
        for field in [
            "name",
            "generateName",
            "namespace",
            "ownerReferences",
            "finalizers",
        ] {
            for value in [
                serde_json::json!("x"),
                serde_json::json!(["x"]),
                serde_json::Value::Null,
            ] {
                let overlay = serde_json::json!({"metadata": {field: value}});
                let err = admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped())
                    .expect_err(&format!("metadata.{field} = {value} must be refused"))
                    .join("; ");
                assert!(err.contains(&format!("metadata.{field}")), "{field}: {err}");
            }
        }
    }

    /// Unreserved metadata the operator lists and the rest of the Pod still
    /// pass under the grant.
    #[test]
    fn k8s_overlay_admits_listed_labels_and_placement_when_permitted() {
        let g = permitting();
        let overlay = serde_json::json!({
            "metadata": {
                "labels": {"team": "x", "example.com/app.kubernetes.io": "y"},
                "annotations": {"note": "z"}
            },
            "spec": {"nodeSelector": {"pool": "ci"}}
        });
        let allowed = scarab_executor_k8s::AuthorOverlayConfig {
            label_keys: vec!["team".into(), "example.com/*".into()],
            annotation_keys: vec!["note".into()],
            toleration_keys: vec![],
        };
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &allowed).unwrap(),
            Some(overlay)
        );
    }

    /// RT-3: labels and annotations are operator-listed keys. Under the
    /// shipped default a cloud-role annotation and a label a NetworkPolicy
    /// may select on are refused at Run creation, naming the config key; once
    /// listed they are admitted; a reserved key stays refused when its prefix
    /// is listed.
    #[test]
    fn k8s_overlay_metadata_keys_need_the_operators_list() {
        let g = permitting();
        let annotation = serde_json::json!({"metadata":{"annotations":{
            "iam.amazonaws.com/role":"arn:aws:iam::1:role/admin"}}});
        let label = serde_json::json!({"metadata":{"labels":{"role":"db-client"}}});
        for (overlay, config_key) in [
            (&annotation, "author_overlay.annotation_keys"),
            (&label, "author_overlay.label_keys"),
        ] {
            let err = admit_k8s_overlay(Some(g.as_ref()), Some(overlay), false, &shipped())
                .expect_err(&format!("{overlay} must be refused"))
                .join("; ");
            assert!(err.contains(config_key), "{overlay}: {err}");
        }
        let allowed = scarab_executor_k8s::AuthorOverlayConfig {
            label_keys: vec!["role".into(), "scarab.io/*".into()],
            annotation_keys: vec!["iam.amazonaws.com/role".into()],
            toleration_keys: vec![],
        };
        for overlay in [&annotation, &label] {
            assert!(
                admit_k8s_overlay(Some(g.as_ref()), Some(overlay), false, &allowed).is_ok(),
                "{overlay} is listed"
            );
        }
        let reserved = serde_json::json!({"metadata":{"labels":{"scarab.io/x":"1"}}});
        let err = admit_k8s_overlay(Some(g.as_ref()), Some(&reserved), false, &allowed)
            .unwrap_err()
            .join("; ");
        assert!(err.contains("reserved"), "{err}");
    }

    /// git-bug 24a3126 / 743545c: a permitting grant covers only the author
    /// allowlist. A Secret reference, the server's ServiceAccount, its token,
    /// the host's PID namespace, a hostPath volume and a privileged step are
    /// each refused at Run creation, naming the field.
    #[test]
    fn k8s_overlay_refuses_fields_outside_the_allowlist_even_when_permitted() {
        let g = permitting();
        for (overlay, field) in [
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","secret":{"secretName":"scarab-build-a1-0000-token"}}]}}),
                "spec.volumes[].secret",
            ),
            (
                serde_json::json!({"spec":{"volumes":[
                    {"name":"x","projected":{"sources":[{"secret":{"name":"scarab"}}]}}]}}),
                "spec.volumes[].projected",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","env":[
                    {"name":"T","valueFrom":{"secretKeyRef":{"name":"scarab","key":"k"}}}]}]}}),
                "spec.containers[step].env[].valueFrom",
            ),
            (
                serde_json::json!({"spec":{"containers":[{"name":"step","envFrom":[
                    {"secretRef":{"name":"scarab"}}]}]}}),
                "spec.containers[step].envFrom",
            ),
            (
                serde_json::json!({"spec":{"serviceAccountName":"scarab"}}),
                "spec.serviceAccountName",
            ),
            (
                serde_json::json!({"spec":{"automountServiceAccountToken":true}}),
                "spec.automountServiceAccountToken",
            ),
            (serde_json::json!({"spec":{"hostPID":true}}), "spec.hostPID"),
            (
                serde_json::json!({"spec":{"volumes":[{"name":"r","hostPath":{"path":"/"}}]}}),
                "spec.volumes[].hostPath",
            ),
            (
                serde_json::json!({"spec":{"containers":[
                    {"name":"step","securityContext":{"privileged":true}}]}}),
                "spec.containers[step].securityContext",
            ),
        ] {
            let err = admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped())
                .expect_err(&format!("{overlay} must be refused"))
                .join("; ");
            assert!(err.contains(&format!("`{field}`")), "{overlay}: {err}");
        }
    }

    /// An overlay inside the allowlist is admitted as written.
    #[test]
    fn k8s_overlay_admits_an_allowed_step_container_change_when_permitted() {
        let g = permitting();
        let overlay = serde_json::json!({"spec":{
            "volumes":[{"name":"scratch","emptyDir":{}}],
            "containers":[{"name":"step",
                "resources":{"limits":{"nvidia.com/gpu":"1"}},
                "env":[{"name":"EXTRA","value":"1"}],
                "volumeMounts":[{"name":"scratch","mountPath":"/scratch"}]}]
        }});
        assert_eq!(
            admit_k8s_overlay(Some(g.as_ref()), Some(&overlay), false, &shipped()).unwrap(),
            Some(overlay)
        );
    }

    #[test]
    fn no_request_is_baseline() {
        let g = admit_step_grants(None, None, IMG, false).unwrap();
        assert!(!g.run_as_root && !g.privileged && g.add_capabilities.is_empty());
    }

    #[test]
    fn run_as_root_is_self_service_without_environment() {
        let sec = StepSecurity {
            run_as_root: true,
            ..Default::default()
        };
        let g = admit_step_grants(None, Some(&sec), IMG, false).unwrap();
        assert!(g.run_as_root);
    }

    /// git-bug 1a20384: `run_as_user: 0` is admitted exactly as
    /// `run_as_root: true` is (the executor then pins uid 0); a non-zero uid
    /// is no grant at all.
    #[test]
    fn run_as_user_zero_is_admitted_as_run_as_root() {
        let zero = StepSecurity {
            run_as_user: Some(0),
            ..Default::default()
        };
        let g = admit_step_grants(None, Some(&zero), IMG, false).unwrap();
        assert!(g.run_as_root);
        let user = StepSecurity {
            run_as_user: Some(1000),
            ..Default::default()
        };
        let g = admit_step_grants(None, Some(&user), IMG, false).unwrap();
        assert!(!g.run_as_root && !g.privileged && g.add_capabilities.is_empty());
    }

    #[test]
    fn governed_grant_without_environment_is_rejected() {
        let sec = StepSecurity {
            privileged: true,
            ..Default::default()
        };
        let err = admit_step_grants(None, Some(&sec), IMG, false).unwrap_err();
        assert!(err
            .iter()
            .any(|v| v.contains("require a target Environment")));
    }

    #[test]
    fn governed_grant_admitted_for_whitelisted_digest() {
        let sec = StepSecurity {
            privileged: true,
            ..Default::default()
        };
        let p = Some(grant(
            vec![ImageGrant {
                image_digest: "sha256:aaaa".into(),
                privileged: true,
                capabilities: vec![],
            }],
            false,
        ));
        let g = admit_step_grants(Some(p.as_ref()), Some(&sec), IMG, false).unwrap();
        assert!(g.privileged);
    }
}
