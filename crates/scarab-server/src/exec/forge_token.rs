//! Forge credentials for Steps (ADR-0076 §9).
//!
//! A Step that asks for `forge_token: read | write` gets a credential minted
//! by the forge port when each Attempt launches — a re-drive included — and
//! mounted into its container as the files `/scarab/secrets/forge-token` and
//! `/scarab/secrets/forge-username`, never as an environment variable. The
//! credential lives **in memory only** in the control plane: the stored spec
//! carries the access and the repository, never a token. The executor holds
//! it for the unit (on k8s, a per-Pod Secret) and hands it back when the
//! Attempt ends, deleting it there; a minted token is then revoked by
//! whichever control plane saw the end. A re-drive that replaces a token
//! revokes the one it replaced. A token is never sent to an `http://`
//! clone URL.
//!
//! Which Steps may have one is decided when the Run is created
//! ([`forge_token_refusals`]), as fixed checks every Run passes whatever its
//! Policies say, and checked again when each Attempt launches (a rerun, a
//! retry and a re-drive included), because the repository's connection and
//! the org's trust may have changed since:
//!
//! - A Step receives a forge credential only when the forge mints a
//!   short-lived token scoped to the Run's repository (GitHub App mode), or
//!   when the Step comes from a library the org trusts with long-lived
//!   credentials: one installed from a source an org admin trusted. No
//!   library is trusted by default, Scarab's clone library included. On a
//!   Forgejo or GitHub PAT connection a repository's own code
//!   never reads the token.
//! - A fork pull request always gets `read`.
//! - `write` needs a forge that mints a write token, and by default a Run
//!   governed by an Environment that restricts refs. Where that Environment
//!   has approvers, `write` uses its authority: the Environment adds its
//!   approval gate in front of the Step, and every launch checks the
//!   approval again (`scarab_policy::environment_rules::launch_recheck`).
//!
//! The Run's `event` values are fixed here too ([`event_facts`]), including
//! `event.repo.clone_url`, computed from the connection registry.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use scarab_engine::ports::{ExecHandle, ExecState, LogChunks};
use scarab_engine::{
    Db, ExecError, Executor, ForgeCredential, StepRun, StepSpec, Withheld, WithheldCause,
};
use scarab_forge::{ForgeConnectionStore, ForgeKind, ForgePort, RepoRef};
use scarab_pipeline::{ForgeToken, PipelineIr};
use scarab_policy::library::{LibraryStore, TrustGrant};

use crate::exec::withheld::{self, NoRegistryCredential};

/// Derive the credential-free clone URL for a repo from its connection
/// (ADR-0045 §Token delivery: the URL NEVER carries a credential).
///
/// - GitHub: `https://api.github.com` → `https://github.com`; a GHES API base
///   (`…/api/v3`) maps to the host root.
/// - Forgejo: the base URL is the instance root already.
pub fn clone_url(kind: ForgeKind, base_url: &str, repo: &RepoRef) -> String {
    let host = match kind {
        ForgeKind::GitHub => {
            if base_url.trim_end_matches('/') == "https://api.github.com" {
                "https://github.com".to_string()
            } else {
                base_url
                    .trim_end_matches('/')
                    .trim_end_matches("/api/v3")
                    .to_string()
            }
        }
        ForgeKind::Forgejo => base_url.trim_end_matches('/').to_string(),
    };
    format!("{host}/{}/{}.git", repo.owner, repo.name)
}

/// The clone URL of the trigger's repository, computed from the connection
/// registry (an unregistered repo is read from public github.com,
/// anonymously). `None` for a trigger with no repository.
pub async fn repo_clone_url(
    event: &scarab_forge::Event,
    connections: Option<&dyn ForgeConnectionStore>,
) -> Result<Option<String>, String> {
    let Some(repo) = event.repo() else {
        return Ok(None);
    };
    let resolved = match connections {
        Some(c) => c
            .resolve(repo)
            .await
            .map_err(|e| format!("forge connections: {e}"))?,
        None => None,
    };
    Ok(Some(match &resolved {
        Some(hit) => clone_url(hit.connection.kind, &hit.connection.base_url, repo),
        None => clone_url(ForgeKind::GitHub, "https://api.github.com", repo),
    }))
}

/// The `event` values to store with a Run (ADR-0076 §9): the trigger's
/// allowlisted fields that pass their check, with `repo.clone_url` set to
/// `clone_url` ([`repo_clone_url`]). A tag's or release's `sha` is the
/// commit the server resolved its tag to, which the event carries (GH 285).
/// `Err(reasons)` refuses the Run: a Step that is not in `guarded_off`, or
/// the concurrency group, reads a field the trigger lacks, or one whose
/// value fails its check ([`event_reads::reads`]). The values stored are the
/// same whatever `guarded_off` holds: a value that fails its check is never
/// stored.
///
/// [`event_reads::reads`]: scarab_pipeline::event_reads::reads
pub fn event_facts(
    event: &scarab_forge::Event,
    clone_url: Option<&str>,
    ir: &PipelineIr,
    guarded_off: &scarab_pipeline::GuardedOff,
) -> Result<serde_json::Map<String, serde_json::Value>, Vec<String>> {
    let mut fields = event.template_fields();
    if let Some(url) = clone_url {
        if let Some(serde_json::Value::Object(r)) = fields.get_mut("repo") {
            r.insert(
                "clone_url".into(),
                serde_json::Value::String(url.to_string()),
            );
        }
    }
    let reads = scarab_pipeline::event_reads::reads(ir, guarded_off);
    scarab_pipeline::event::facts(&fields, event.trigger_kind().as_str(), &reads)
}

/// Whether a forge token may be sent to `url`: only over HTTPS.
fn https(url: &str) -> bool {
    url.starts_with("https://")
}

/// What a Run's Environment says about `forge_token: write` (ADR-0076 §9).
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteGovernance {
    /// The Run is governed by an Environment whose effective allowed refs
    /// are not empty.
    pub restricts_refs: bool,
}

/// What Run creation decided about a Run's forge credentials.
#[derive(Debug, Default)]
pub struct ForgeTokenAdmission {
    /// Each Step that may not have the credential it asks for, and why.
    pub refusals: Vec<String>,
    /// Steps whose credential is long-lived and allowed only because their
    /// library is trusted, each with that library version's content hash.
    /// They consume no workspace, so no file another Step wrote (a
    /// `.git/config`, a hook) runs while the token is mounted.
    pub trusted_only: BTreeMap<String, String>,
}

/// Decide each `forge_token` Step of `ir` that is not in `guarded_off`
/// (ADR 0093: it never runs in the Run, so it is given nothing) (see the
/// module docs). `fork` is a fork pull request, or a Run locked out of its
/// Environment's secrets:
/// its Steps get `read`. `clone_url` is the repository's
/// ([`repo_clone_url`]): a token is never sent over plain HTTP. `forge`
/// `None` cannot say whether it mints tokens. A store failure is an `Err`:
/// no Run.
#[allow(clippy::too_many_arguments)]
pub async fn forge_token_refusals(
    forge: Option<&dyn ForgePort>,
    libraries: Option<&dyn LibraryStore>,
    org: &str,
    repo: &RepoRef,
    clone_url: Option<&str>,
    ir: &PipelineIr,
    guarded_off: &scarab_pipeline::GuardedOff,
    fork: bool,
    write: WriteGovernance,
) -> Result<ForgeTokenAdmission, String> {
    let mut out = ForgeTokenAdmission::default();
    let asking: Vec<&scarab_pipeline::StepSpec> = ir
        .steps
        .iter()
        .filter(|s| s.forge_token.is_some() && !guarded_off.contains(&s.id))
        .collect();
    if asking.is_empty() {
        return Ok(out);
    }
    if let Some(url) = clone_url.filter(|u| !https(u)) {
        for step in &asking {
            out.refusals.push(format!(
                "step `{}` asks for `forge_token`, and this repository's clone URL `{url}` is \
                 not `https://`; a forge token is never sent over plain HTTP, so set the forge \
                 connection's base URL to `https://`",
                step.id
            ));
        }
        return Ok(out);
    }
    // A forge that cannot say is treated as handing out a long-lived token:
    // that only ever refuses more.
    let mints = match forge {
        Some(f) => f.mints_repo_tokens(repo).await.unwrap_or(false),
        None => false,
    };
    let trusted_sources = match libraries {
        Some(l) => trusted_sources(l, org, TrustGrant::ForgeCredentials).await?,
        None => BTreeSet::new(),
    };
    for step in asking {
        let asked = step.forge_token.unwrap_or(ForgeToken::Read);
        let access = if fork { ForgeToken::Read } else { asked };
        if access == ForgeToken::Write && !mints {
            out.refusals.push(format!(
                "step `{}` asks for `forge_token: write`, and this repository's forge connection \
                 hands out one long-lived token, which cannot be narrowed to a write token for \
                 one Run; only a forge that mints tokens (GitHub App mode) can give one",
                step.id
            ));
            continue;
        }
        if !mints {
            let Some(hash) = trusted_library_step(step, libraries, org, &trusted_sources).await?
            else {
                out.refusals.push(format!(
                    "step `{}` asks for `forge_token`, and this repository's forge connection hands \
                     out one long-lived token, which only a Step from a library installed from a \
                     source an org admin trusted may receive (Org settings > Libraries); a \
                     repository's own Steps never receive it",
                    step.id
                ));
                continue;
            };
            out.trusted_only.insert(step.id.clone(), hash);
        }
        if access == ForgeToken::Write {
            // Where the Environment has approvers, `write` uses its
            // authority like a secret does: the Environment adds its
            // approval gate in front of the Step (or refuses the Run), and
            // each launch checks the approval again. No check here.
            if !write.restricts_refs {
                out.refusals.push(format!(
                    "step `{}` asks for `forge_token: write`, which is allowed only in a Run \
                     governed by an Environment that restricts the refs it deploys from \
                     (non-empty allowed refs)",
                    step.id
                ));
            }
        }
    }
    Ok(out)
}

/// The content hash of the library version `step` was written in, when the
/// org trusts that library with what `trusted_sources` were read for: the
/// library that defines it (the last link of its `origin`) is stored in the
/// org, and was fetched from a source in `trusted_sources`. A library that
/// invokes another passes on none of its trust. A Step written in the
/// Pipeline file, or in a `file:` library, is the repository's own code:
/// `None`.
async fn trusted_library_step(
    step: &scarab_pipeline::StepSpec,
    libraries: Option<&dyn LibraryStore>,
    org: &str,
    trusted_sources: &BTreeSet<String>,
) -> Result<Option<String>, String> {
    let Some(link) = step.origin.last() else {
        return Ok(None);
    };
    if link.kind != scarab_pipeline::OriginKind::Library {
        return Ok(None);
    }
    let Some(libraries) = libraries else {
        return Ok(None);
    };
    Ok(
        library_trusted(libraries, org, &link.content_hash, trusted_sources)
            .await?
            .then(|| link.content_hash.clone()),
    )
}

/// Whether the org trusts the library version `hash` with what
/// `trusted_sources` were read for: it is stored in the org, and was fetched
/// from a source in `trusted_sources`.
async fn library_trusted(
    libraries: &dyn LibraryStore,
    org: &str,
    hash: &str,
    trusted_sources: &BTreeSet<String>,
) -> Result<bool, String> {
    let Some(version) = libraries
        .version(org, hash)
        .await
        .map_err(|e| format!("library store: {e}"))?
    else {
        return Ok(false);
    };
    Ok(trusted_sources.contains(&scarab_policy::library::trust_match_key(&version.source)))
}

/// The sources the org trusts with `grant`, as [`library_trusted`] reads
/// them: each by its match key, so a trust names its source's owner and
/// repository ignoring ASCII case (flow audit 0.14.0 L40).
async fn trusted_sources(
    libraries: &dyn LibraryStore,
    org: &str,
    grant: TrustGrant,
) -> Result<BTreeSet<String>, String> {
    Ok(libraries
        .trusted_sources(org)
        .await
        .map_err(|e| format!("library store: {e}"))?
        .into_iter()
        .filter(|t| t.grant == grant)
        .map(|t| scarab_policy::library::trust_match_key(&t.source))
        .collect())
}

/// What Run creation decided about a Run's sandboxed Steps (ADR-0018,
/// amendment of 2026-11-12).
#[derive(Debug, Default)]
pub struct SandboxAdmission {
    /// Each Step that may not run in the sandbox it asks for, and why.
    pub refusals: Vec<String>,
    /// Each sandboxed Step that may, with the content hash of the library
    /// version whose source the org trusts for the sandbox.
    pub trusted: BTreeMap<String, String>,
}

/// Decide each Step of `ir` that asks for a `security.sandbox` and is not
/// in `guarded_off` (ADR 0093), a PolicyInvariant like the forge
/// credential's: the Step gets the sandbox
/// only when the library that defines it (the last link of its `origin`) is
/// an installation whose source the org trusts for the sandbox. Trust for
/// forge credentials does not count. A Step from the Pipeline file or a
/// `file:` library never gets it (the compiler refuses it as well). A store
/// failure is an `Err`: no Run.
pub async fn sandbox_refusals(
    libraries: Option<&dyn LibraryStore>,
    org: &str,
    ir: &PipelineIr,
    guarded_off: &scarab_pipeline::GuardedOff,
) -> Result<SandboxAdmission, String> {
    let mut out = SandboxAdmission::default();
    let asking: Vec<&scarab_pipeline::StepSpec> = ir
        .steps
        .iter()
        .filter(|s| s.sandbox().is_some() && !guarded_off.contains(&s.id))
        .collect();
    if asking.is_empty() {
        return Ok(out);
    }
    let trusted = match libraries {
        Some(l) => trusted_sources(l, org, TrustGrant::BuildSandbox).await?,
        None => BTreeSet::new(),
    };
    for step in asking {
        let sandbox = step.sandbox().map(|s| s.as_str()).unwrap_or_default();
        match trusted_library_step(step, libraries, org, &trusted).await? {
            Some(hash) => {
                out.trusted.insert(step.id.clone(), hash);
            }
            None => {
                let from = match step.origin.last() {
                    Some(link) if link.kind == scarab_pipeline::OriginKind::Library => {
                        format!(
                            "its library `lib:{}` comes from {}, a source the org `{org}` does not trust for the build sandbox; an org admin trusts it under Org settings > Libraries",
                            link.name,
                            link.source
                                .as_deref()
                                .map(|s| format!("`{}`", scarab_policy::library::trust_key(s)))
                                .unwrap_or_else(|| "an unknown source".to_string())
                        )
                    }
                    _ => "it is the repository's own Step, which never runs in the sandbox"
                        .to_string(),
                };
                out.refusals.push(format!(
                    "step `{}` asks for `security.sandbox: {sandbox}`, and {from}",
                    step.id
                ));
            }
        }
    }
    Ok(out)
}

/// What Run creation decided about a Run's `registry_auth` Steps (ADR-0018,
/// amendment of 2026-11-12).
#[derive(Debug, Default)]
pub struct RegistryAdmission {
    /// Each Step the Run is refused for, and why: one written in the
    /// Pipeline file or in a `file:` library is the repository's own Step,
    /// which never receives the registry credential, so asking for it is an
    /// error in the file (flow audit R2).
    pub refusals: Vec<String>,
    /// Each Step that may receive the Run's registry credential, with the
    /// content hash of the library version that defines it: the org trusts
    /// that library's source with the registry credential. A Step from an
    /// installed library the org does not trust with it is in neither list:
    /// it runs without the credential, and the Run page says so (a build
    /// with `push: false` needs none).
    pub library: BTreeMap<String, String>,
    /// Those of them that may receive the forge-derived credential too: the
    /// org also trusts the source with forge credentials. The credential can
    /// write packages.
    pub forge: BTreeMap<String, String>,
}

/// Decide each Step of `ir` with `registry_auth` ([`RegistryAdmission`])
/// that is not in `guarded_off` (ADR 0093). A store failure is an `Err`:
/// no Run.
pub async fn registry_libraries(
    libraries: Option<&dyn LibraryStore>,
    org: &str,
    ir: &PipelineIr,
    guarded_off: &scarab_pipeline::GuardedOff,
) -> Result<RegistryAdmission, String> {
    let mut out = RegistryAdmission::default();
    let asking: Vec<&scarab_pipeline::StepSpec> = ir
        .steps
        .iter()
        .filter(|s| s.registry_auth.asks() && !guarded_off.contains(&s.id))
        .collect();
    if asking.is_empty() {
        return Ok(out);
    }
    let (registry, forge) = match libraries {
        Some(l) => (
            trusted_sources(l, org, TrustGrant::RegistryCredential).await?,
            trusted_sources(l, org, TrustGrant::ForgeCredentials).await?,
        ),
        None => (BTreeSet::new(), BTreeSet::new()),
    };
    for step in asking {
        let from_library = step
            .origin
            .last()
            .is_some_and(|link| link.kind == scarab_pipeline::OriginKind::Library);
        if !from_library {
            out.refusals.push(format!(
                "step `{}` asks for `registry_auth`, and it is the repository's own Step, which \
                 never receives the registry credential; only a step from an installed library \
                 whose source an org admin trusts with it (Org settings > Libraries) receives it",
                step.id
            ));
            continue;
        }
        let Some(hash) = trusted_library_step(step, libraries, org, &registry).await? else {
            continue;
        };
        if trusted_library_step(step, libraries, org, &forge)
            .await?
            .is_some()
        {
            out.forge.insert(step.id.clone(), hash.clone());
        }
        out.library.insert(step.id.clone(), hash);
    }
    Ok(out)
}

/// An [`Executor`] decorator that mints a Step's forge credential when it
/// launches and revokes it when its Attempt ends (see the module docs), and
/// resolves a `registry_auth` Step's registry credential (ADR-0018: the scoped
/// `REGISTRY_AUTH` secret, else the forge-derived credential for the forge's
/// own registry). Other steps pass through untouched.
pub struct ForgeCredentialExecutor {
    inner: Arc<dyn Executor>,
    forge: Arc<dyn ForgePort>,
    secrets: Option<Arc<dyn scarab_secrets::SecretProvider>>,
    /// The Run store and the library store: for the yank check (ADR-0076
    /// §6), so a yanked Step is refused before a credential is asked for,
    /// and to check at launch that the org still trusts a Step's library.
    libraries: Option<(Arc<dyn Db>, Arc<dyn LibraryStore>)>,
    /// The Run store and the org Environment governance store: to re-admit a
    /// deploy Run's Step (ADR-0071 §2) before its credential is asked for.
    governance: Option<(
        Arc<dyn Db>,
        Arc<dyn scarab_project::EnvironmentGovernanceStore>,
    )>,
    /// What an approval's age is measured to at launch (ADR-0078 §5).
    clock: Arc<dyn scarab_engine::Clock>,
    /// Principals: a recorded approver set compares as ids (ADR-0080 §3).
    identities: Option<Arc<dyn scarab_identity::IdentityStore>>,
    /// The groups an Environment's approvers may name, and the org security
    /// log ([`with_member_groups`](Self::with_member_groups)).
    member_groups: Option<(
        Arc<dyn scarab_identity::MemberGroupStore>,
        Arc<dyn scarab_identity::OrgSecurityEventLog>,
    )>,
    /// The forge teams approvers may name
    /// ([`with_forge_teams`](Self::with_forge_teams)).
    forge_teams: Option<Arc<crate::base::approvers::forge_teams::ForgeTeams>>,
    /// Where whether an approval still counts is read from
    /// ([`with_approver_standing`](Self::with_approver_standing)).
    approver_standing: Option<crate::base::approvers::approval_standing::ApproverStandingStores>,
    /// The log pipeline: its value ledger holds every forge token a unit
    /// was given, by whichever replica minted it; the tokens revoked come
    /// from there (git-bug 2d78464). A launch whose token the ledger does
    /// not hold fails (see `launch`).
    logs: Arc<crate::logs::LogService>,
    /// The operator's placement config: which profiles carry a registry
    /// credential (`registry_auth_only`), so a Step that names one is not
    /// told it runs without one.
    placement: Option<Arc<scarab_executor_k8s::PlacementConfig>>,
}

impl ForgeCredentialExecutor {
    /// The forge layer over `inner`, revoking from the value ledgers in
    /// `logs`. [`crate::exec::log_ledger::build_executor_stack`] builds it over
    /// the ledger layer; over a backend without one, every launch that
    /// mounts a token fails, and a minted token is revoked at once.
    pub fn new(
        inner: Arc<dyn Executor>,
        forge: Arc<dyn ForgePort>,
        logs: Arc<crate::logs::LogService>,
    ) -> Self {
        Self {
            inner,
            forge,
            secrets: None,
            libraries: None,
            governance: None,
            clock: Arc::new(crate::base::clock::SystemClock),
            identities: None,
            member_groups: None,
            forge_teams: None,
            approver_standing: None,
            logs,
            placement: None,
        }
    }

    /// Read which placement profiles carry a registry credential from the
    /// operator's `placement` config, the one the k8s executor applies.
    pub fn with_placement(mut self, placement: Arc<scarab_executor_k8s::PlacementConfig>) -> Self {
        self.placement = Some(placement);
        self
    }

    /// Compare recorded approver sets as Principal ids (ADR-0080 §3).
    pub fn with_identities(mut self, identities: Arc<dyn scarab_identity::IdentityStore>) -> Self {
        self.identities = Some(identities);
        self
    }

    /// Read the members of the groups an Environment's approvers name from
    /// `groups`, and from `log` that one has left the org since they were
    /// added. Without it nobody's approval counts through a group.
    pub fn with_member_groups(
        mut self,
        groups: Arc<dyn scarab_identity::MemberGroupStore>,
        log: Arc<dyn scarab_identity::OrgSecurityEventLog>,
    ) -> Self {
        self.member_groups = Some((groups, log));
        self
    }

    /// Count approvals given through a forge team by `teams`' copies of who
    /// is in it. No launch and no release asks the forge. Without it nobody's
    /// approval counts through a team.
    pub fn with_forge_teams(
        mut self,
        teams: Arc<crate::base::approvers::forge_teams::ForgeTeams>,
    ) -> Self {
        self.forge_teams = Some(teams);
        self
    }

    /// Count an approval given through a group only while its approver holds
    /// Write on the Project (a binding in `rbac`, or one of the `owners`
    /// entries by id or handle) and has not left the org since. Wire it with
    /// authentication on.
    pub fn with_approver_standing(
        mut self,
        rbac: Arc<dyn scarab_identity::RbacStore>,
        owners: Vec<String>,
        security_events: Arc<dyn scarab_identity::OrgSecurityEventLog>,
    ) -> Self {
        self.approver_standing = Some(
            crate::base::approvers::approval_standing::ApproverStandingStores {
                rbac,
                owners,
                security_events,
            },
        );
        self
    }

    /// Who an Environment's approvers are.
    fn approvers(&self) -> crate::base::approvers::Approvers<'_> {
        let groups = self.member_groups.as_ref();
        crate::base::approvers::Approvers {
            identities: self.identities.as_deref(),
            groups: groups.map(|(groups, _)| groups.as_ref()),
            log: groups.map(|(_, log)| log.as_ref()),
            teams: self.forge_teams.as_deref(),
        }
    }

    /// Why a Step whose credential would be the connection's long-lived
    /// token may not launch, or `None` when it may: it does not ask for
    /// `write`, and it is from a library the org trusts now. Run creation
    /// decided the same, but the connection and the org's trust may have
    /// changed since, and a rerun, retry or re-drive launches the stored
    /// spec without Run creation running again.
    async fn long_lived_refusal(
        &self,
        config: &scarab_engine::ForgeTokenConfig,
        access: ForgeToken,
    ) -> Result<Option<String>, ExecError> {
        if access == ForgeToken::Write {
            return Ok(Some(
                "the step asks for `forge_token: write`, and this repository's forge connection \
                 now hands out one long-lived token, which cannot be narrowed to a write token \
                 for one Run; nothing was minted"
                    .to_string(),
            ));
        }
        let Some(hash) = &config.trusted_library else {
            return Ok(Some(
                "the step asks for `forge_token`, and this repository's forge connection now \
                 hands out one long-lived token, which only a Step from a library the org \
                 trusts may receive; this Step was admitted when the connection minted \
                 short-lived tokens, or is the repository's own; nothing was minted"
                    .to_string(),
            ));
        };
        let Some((_, libraries)) = &self.libraries else {
            return Ok(Some(
                "the step's forge token would be the connection's long-lived token, and this \
                 server has no library store to check that the org still trusts its library; \
                 nothing was minted"
                    .to_string(),
            ));
        };
        let org = &config.owner;
        let trusted = async {
            let sources =
                trusted_sources(libraries.as_ref(), org, TrustGrant::ForgeCredentials).await?;
            library_trusted(libraries.as_ref(), org, hash, &sources).await
        }
        .await
        .map_err(ExecError::Other)?;
        Ok((!trusted).then(|| {
            format!(
                "the step's forge token would be the connection's long-lived token, and the \
                 org `{org}` no longer trusts the library version it is from ({hash}); \
                 nothing was minted"
            )
        }))
    }

    /// Refuse to mint when the Run's stored `event.repo.clone_url` is not
    /// `https://`. Run creation refuses such a Run; this covers a Run
    /// stored before that check. A Run whose Pipeline does not read the URL
    /// has none stored, and Run creation's check stands.
    async fn ensure_https_clone_url(&self, step: &StepRun) -> Result<(), ExecError> {
        let Some((db, _)) = &self.libraries else {
            return Ok(());
        };
        let facts = db
            .run_event_facts(&step.run)
            .await
            .map_err(|e| ExecError::Other(format!("reading the Run's event values: {e}")))?;
        match facts
            .get("repo")
            .and_then(|r| r.get("clone_url"))
            .and_then(|u| u.as_str())
        {
            Some(url) if !https(url) => Err(ExecError::Refused(format!(
                "the Run's clone URL `{url}` is not `https://`, and a forge token is never sent \
                 over plain HTTP; nothing was minted"
            ))),
            _ => Ok(()),
        }
    }

    /// The Attempt behind `handle` ended: revoke the minted tokens of every
    /// generation of its ledger not revoked yet, record the unit revoked
    /// when none is left, and delete the unit's Secrets by name (never
    /// reading them).
    async fn revoke(&self, handle: &ExecHandle) {
        // A unit recorded revoked already, by this replica or another (a
        // later poll), is not revoked again.
        if let Some(unit) = self.logs.unit_to_revoke(&handle.0).await {
            let now = self.clock.now().await;
            if revoke_ledger_generations(
                &self.logs,
                self.forge.as_ref(),
                &unit,
                RevokeScope::All,
                now,
            )
            .await
            {
                if let Err(e) = self.logs.mark_unit_revoked(&unit, now).await {
                    tracing::debug!(error = %e, "recording a unit's revocation failed; the sweep retries");
                }
            }
        }
        if let Err(e) = self.inner.delete_unit_secrets(handle).await {
            tracing::warn!(unit = %handle.0, error = %e, "deleting a unit's Secrets failed; they are removed with its Pod");
        }
    }

    /// The generation of `unit`'s ledger, read now, that holds `token`;
    /// `None` when the ledger cannot be read or does not hold it.
    async fn ledger_generation_holding(
        &self,
        unit: &scarab_engine::LogStreamId,
        token: &str,
    ) -> Option<i64> {
        match self.logs.reload_values(unit).await {
            Ok(values) => values.generation_holding(token.as_bytes()),
            Err(e) => {
                tracing::warn!(error = %e, "reading the unit's value ledger after launch failed");
                None
            }
        }
    }

    /// Refuse a forge-token, sandboxed or `registry_auth` Step from a yanked
    /// library version (ADR-0076 §6) before its checkout token or registry
    /// auth is asked for. This decorator runs before
    /// `SecretInjectingExecutor`, whose own yank check would come after the
    /// credential was minted.
    pub fn with_libraries(mut self, db: Arc<dyn Db>, libraries: Arc<dyn LibraryStore>) -> Self {
        self.libraries = Some((db, libraries));
        self
    }

    /// Whether the Run's stored Pipeline says `step` is the repository's own
    /// ([`withheld::written_by_repository`]). `false` when there is no store
    /// or no stored Pipeline to read: the notice then names a library.
    async fn stored_step_written_by_repository(&self, step: &StepRun) -> bool {
        let Some((db, _)) = &self.libraries else {
            return false;
        };
        let Ok(Some(ir)) = db.run_ir(&step.run).await else {
            return false;
        };
        serde_json::from_value::<scarab_pipeline::PipelineIr>(ir)
            .ok()
            .and_then(|ir| ir.steps.into_iter().find(|s| s.id == step.step.0))
            .is_some_and(|s| withheld::written_by_repository(&s))
    }

    async fn ensure_not_yanked(&self, step: &StepRun) -> Result<(), ExecError> {
        let Some((db, libraries)) = &self.libraries else {
            return Ok(());
        };
        match crate::govern::libraries::stored_step_yank_refusal(
            db.as_ref(),
            Some(libraries.as_ref()),
            &step.run,
            &step.step.0,
        )
        .await
        {
            Ok(None) => Ok(()),
            Ok(Some(refusal)) => Err(ExecError::Refused(refusal)),
            Err(e) => Err(ExecError::Other(e)),
        }
    }

    /// Re-admit a forge-token, sandboxed or `registry_auth` Step of a deploy
    /// Run (ADR-0071 §2)
    /// before its checkout token or registry auth is asked for. This decorator
    /// runs before `SecretInjectingExecutor`, whose own re-admission would
    /// come after the credential was minted (git-bug 66c0368).
    pub fn with_environment_governance(
        mut self,
        db: Arc<dyn Db>,
        governance: Arc<dyn scarab_project::EnvironmentGovernanceStore>,
    ) -> Self {
        self.governance = Some((db, governance));
        self
    }

    /// Measure an approval's age at launch on `clock` (a system clock by
    /// default).
    pub fn with_clock(mut self, clock: Arc<dyn scarab_engine::Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Enable scoped `REGISTRY_AUTH` resolution for `registry_auth` Steps
    /// (ADR-0018).
    pub fn with_secrets(mut self, secrets: Arc<dyn scarab_secrets::SecretProvider>) -> Self {
        self.secrets = Some(secrets);
        self
    }

    /// Whether the Run builds fork code (a fork pull request, or a dispatch of
    /// a commit no branch or tag names, ADR-0086 §9), as its recorded trigger
    /// says ([`crate::base::run_facts::trigger_is_fork_code`]: a pull request or dispatch whose
    /// `fork` is not `false`, or a follow-up whose chain started from one).
    /// With no Run store wired (inline dev runs), or no recorded trigger, it is
    /// `false`, and the Step's stored `locked_out` flag decides alone. A failed
    /// read fails the launch.
    /// The Run store this layer was given (with the governance store, or
    /// with the library store), where what a launch withholds is recorded.
    fn run_db(&self) -> Option<&dyn Db> {
        self.governance
            .as_ref()
            .map(|(db, _)| db.as_ref())
            .or_else(|| self.libraries.as_ref().map(|(db, _)| db.as_ref()))
    }

    /// Tell `step`, just launched, of the registry credential it did not get.
    async fn tell_no_registry(
        &self,
        step: &StepRun,
        spec: &StepSpec,
        no_registry: Option<NoRegistryCredential>,
    ) {
        if let Some(none) = no_registry {
            let now = self.clock.now().await;
            none.tell_launched(self.run_db(), step, &spec.identities, now)
                .await;
        }
    }

    /// Warn, at the first Attempt, that a `forge_token: write` Step of fork
    /// code launches with `read` (the Run page derives the same from the
    /// stored Run). What the Step asked for is in the stored Pipeline: its
    /// stored config says `read`.
    async fn warn_write_downgraded(&self, step: &StepRun, spec: &StepSpec) {
        if withheld::attempt_number(step) != 1
            || !spec.forge_token.as_ref().is_some_and(|f| f.read_only)
        {
            return;
        }
        let Some(db) = self.run_db() else {
            return;
        };
        let asked = match db.run_ir(&step.run).await {
            Ok(Some(ir)) => serde_json::from_value::<PipelineIr>(ir)
                .ok()
                .and_then(|ir| ir.steps.into_iter().find(|s| s.id == step.step.0))
                .and_then(|s| s.forge_token),
            _ => None,
        };
        if let Some(w) = withheld::stored_forge_token(spec, asked) {
            withheld::warn(step, &w);
        }
    }

    async fn run_is_fork_code(&self, step: &StepRun) -> Result<bool, ExecError> {
        let Some((db, _)) = &self.governance else {
            return Ok(false);
        };
        let trigger = crate::base::run_facts::run_trigger(db.as_ref(), &step.run)
            .await
            .map_err(|e| ExecError::Other(format!("reading the Run's trigger: {e}")))?;
        match trigger {
            Some((event, _)) => crate::base::run_facts::trigger_is_fork_code(db.as_ref(), &event)
                .await
                .map_err(|e| ExecError::Other(format!("reading the Run's trigger chain: {e}"))),
            None => Ok(false),
        }
    }

    /// A Run's registry credential (ADR-0018 amendments of 2026-07-17 and
    /// 2026-11-12), in precedence order: the scoped `REGISTRY_AUTH` secret (a
    /// dockerconfigjson), else, when `forge_derived` allows it, the
    /// credential the forge derives for its own registry, which names only
    /// that registry. A Run with no repository (`owner` empty) gets none.
    /// Missing auth degrades to an anonymous build: public pulls keep
    /// working, and a push fails at the registry with its auth error.
    ///
    /// With `ctx`, the deploy context of a Step its Environment admits now,
    /// the secret resolves through the chain of the EnvironmentProject scope
    /// that context names, as stored (the repository's value for the
    /// Environment, the org's value for it, the repository's, then the
    /// org's). Without it, through the repository's, then the org's. A store
    /// error fails the launch rather than falling through to a less specific
    /// scope or to the forge-derived credential.
    async fn resolve_registry_auth(
        &self,
        step: &StepRun,
        owner: &str,
        name: &str,
        ctx: Option<&scarab_engine::DeployContext>,
        forge_derived: bool,
    ) -> Result<(Option<String>, Option<scarab_engine::RegistryCredential>), ExecError> {
        if owner.is_empty() {
            return Ok((None, None)); // inline dev run: no scope, no forge context
        }
        if let Some(secrets) = &self.secrets {
            let scope = match ctx {
                Some(ctx) => scarab_secrets::SecretScope::EnvironmentProject {
                    org: ctx.org.clone(),
                    project: ctx.project.clone(),
                    environment: ctx.environment.clone(),
                },
                None => scarab_secrets::SecretScope::Repo {
                    org: owner.to_string(),
                    repo: name.to_string(),
                },
            };
            match secrets.resolve(&scope, "REGISTRY_AUTH").await {
                Ok(secret) => {
                    let json = String::from_utf8(secret.value).map_err(|_| {
                        ExecError::Refused(
                            "the `REGISTRY_AUTH` secret is not UTF-8 text, so it cannot be a \
                             dockerconfigjson; nothing was launched"
                                .to_string(),
                        )
                    })?;
                    return Ok((Some(json), None));
                }
                Err(scarab_secrets::SecretError::NotFound) => {}
                Err(e) => {
                    return Err(ExecError::Other(format!(
                        "reading the `REGISTRY_AUTH` secret: {e}"
                    )))
                }
            }
        }
        if !forge_derived {
            return Ok((None, None));
        }
        let repo = RepoRef {
            owner: owner.to_string(),
            name: name.to_string(),
        };
        Ok(match self.forge.registry_credential(&repo).await {
            Ok(Some(cred)) => (
                None,
                Some(scarab_engine::RegistryCredential {
                    registry: cred.registry,
                    username: cred.username,
                    token: cred.token,
                }),
            ),
            Ok(None) => (None, None),
            // An anonymous build, as with no credential; the cause is the
            // operator's to read.
            Err(e) => {
                tracing::warn!(
                    run = %step.run.0,
                    step = %step.step.0,
                    error = %e,
                    "reading the forge's registry credential failed; the step runs without one"
                );
                (None, None)
            }
        })
    }

    /// Whether the org `org` still trusts the library version `hash` with
    /// `grant`. `None` when this server has no library store to ask.
    async fn library_still_trusted(
        &self,
        org: &str,
        hash: &str,
        grant: TrustGrant,
    ) -> Result<Option<bool>, ExecError> {
        let Some((_, libraries)) = &self.libraries else {
            return Ok(None);
        };
        async {
            let sources = trusted_sources(libraries.as_ref(), org, grant).await?;
            library_trusted(libraries.as_ref(), org, hash, &sources).await
        }
        .await
        .map(Some)
        .map_err(ExecError::Other)
    }

    /// Why a Step may not launch in its sandbox (ADR-0018, amendment of
    /// 2026-11-12), or `None` when it may: the org still trusts the source
    /// of the library version Run creation admitted it from for the build
    /// sandbox. Revoking the trust stops retries, reruns and re-drives.
    async fn sandbox_refusal(
        &self,
        config: &scarab_engine::SandboxConfig,
    ) -> Result<Option<String>, ExecError> {
        let sandbox = config.sandbox.as_str();
        Ok(
            match self
                .library_still_trusted(&config.org, &config.library, TrustGrant::BuildSandbox)
                .await?
            {
                Some(true) => None,
                Some(false) => Some(format!(
                    "the step asks for `security.sandbox: {sandbox}`, and the org `{}` no \
                     longer trusts the source of the library version it is from ({}) for the \
                     build sandbox; nothing was launched",
                    config.org, config.library
                )),
                None => Some(format!(
                    "the step asks for `security.sandbox: {sandbox}`, and this server has no \
                     library store to check that the org still trusts its library for the \
                     build sandbox; nothing was launched"
                )),
            },
        )
    }

    /// A `registry_auth` Step's credential for this launch (ADR-0018,
    /// amendment of 2026-11-12): none for a fork pull request (the stored
    /// lock, or the Run's recorded trigger), a Run locked out of its
    /// Environment's secrets, a Step stored with no library (one from a
    /// library the org did not trust with the registry credential when the
    /// Run was created, or, in a Run created before flow audit R2, the
    /// repository's own Step), or a Step whose library the org no longer
    /// trusts with it (flow audit R3: revoking the trust takes the
    /// credential from retries, reruns and re-drives); else the
    /// `REGISTRY_AUTH` secret, or the forge-derived credential when the org
    /// still trusts the Step's library with forge credentials too. Each
    /// Step without a credential still launches, and the Run page says why:
    /// a build library's push Step with `push: false` needs none. The value
    /// ledger records each value from the final spec.
    ///
    /// `admission` is the Environment re-admission this launch made (`None`
    /// when no governance store is wired). The Environment's `REGISTRY_AUTH`
    /// values reach only a Step the Environment admits now: approved, or in
    /// an Environment with no approvers. A Step before approval, or with no
    /// admission, resolves the repository's value, then the org's.
    ///
    /// A credential the Step gets none of, or the Environment's it does not
    /// get, is pushed onto `withheld`. When it gets none at all, why goes in
    /// `no_registry`: what the Step is told depends on the cloud identities
    /// it holds, which the layer below decides.
    async fn step_registry_auth(
        &self,
        step: &StepRun,
        config: &scarab_engine::RegistryAuthConfig,
        admission: Option<crate::exec::secret_executor::StepAdmission>,
        profiles: &[String],
        withheld: &mut Vec<Withheld>,
        no_registry: &mut Option<NoRegistryCredential>,
    ) -> Result<scarab_engine::RegistryAuthConfig, ExecError> {
        let mut out = config.clone();
        out.registry_auth_json = None;
        out.derived_auth = None;
        out.credential_eligible = false;
        if config.locked_out || self.run_is_fork_code(step).await? {
            out.locked_out = true;
            if config.locked_out {
                withheld::warn(step, &withheld::registry_fork_code());
            } else {
                // A fork Run stored by a release that did not lock its
                // config: the stored Run does not say it.
                withheld.push(withheld::registry_fork_code());
            }
            return Ok(out);
        }
        let Some(library) = &config.library else {
            let written_by_repository = self.stored_step_written_by_repository(step).await;
            *no_registry = Some(NoRegistryCredential::stored(written_by_repository));
            return Ok(out);
        };
        let trusted = self
            .library_still_trusted(&config.owner, library, TrustGrant::RegistryCredential)
            .await?;
        if trusted != Some(true) {
            *no_registry = Some(NoRegistryCredential::at_launch(
                WithheldCause::NotTrusted,
                match trusted {
                    Some(_) => {
                        "the org no longer trusts this step's library with the registry \
                         credential, so it gets none"
                    }
                    None => {
                        "this server cannot check that the org trusts this step's library with \
                         the registry credential, so it gets none"
                    }
                },
            ));
            return Ok(out);
        }
        // The Run's deploy context, read now and used as stored, when this
        // launch made an Environment re-admission.
        // An admission is made only with a governance store wired, so its
        // Run store is the one the admission read.
        let (ctx, before_approval) = match (admission, &self.governance) {
            (Some(admission), Some((db, _))) => (
                db.run_deploy_context(&step.run).await.map_err(|e| {
                    ExecError::Other(format!("reading the Run's deploy context: {e}"))
                })?,
                admission.before_approval,
            ),
            _ => (None, true),
        };
        // A guard for stored state written by another release: a deploy
        // context locked out of its Environment's secrets (a fork Run) gets
        // no credential, before approval or after, as the locked-out config
        // above gets none and `resolve_step_secrets` resolves no secret for
        // it. This release also stores such a Run's config locked out, which
        // returns first.
        if ctx.as_ref().is_some_and(|ctx| ctx.locked_out) {
            out.locked_out = true;
            withheld.push(withheld::registry_fork_code());
            return Ok(out);
        }
        // The Environment's chain only for a Step its Environment admits now
        // (approved, or no approvers); any other resolves the repository's.
        if let Some(ctx) = ctx.as_ref().filter(|_| before_approval) {
            withheld.push(withheld::registry(
                WithheldCause::BeforeApproval,
                format!(
                    "Environment `{}` does not admit this step now (no approval admits it, or \
                     the Run's ref is no longer allowed), so it does not get \
                     the Environment's `REGISTRY_AUTH`; it gets the repository's or the org's, \
                     when one is set",
                    ctx.environment
                ),
            ));
        }
        let ctx = ctx.filter(|_| !before_approval);
        // Not a fork, not locked out, and the library is still trusted with
        // the registry credential: a placement profile that carries one may
        // apply (`registry_auth_only`), whether or not a secret resolves.
        out.credential_eligible = true;
        let forge_derived = match &config.forge_library {
            Some(hash) => self
                .library_still_trusted(&config.owner, hash, TrustGrant::ForgeCredentials)
                .await?
                .unwrap_or(false),
            None => false,
        };
        let (json, derived) = self
            .resolve_registry_auth(
                step,
                &config.owner,
                &config.name,
                ctx.as_ref(),
                forge_derived,
            )
            .await?;
        // A profile that carries a registry credential gives this Step its
        // login when no secret resolves (`registry_auth_only_applies`).
        let profile_credential = self.placement.as_ref().is_some_and(|placement| {
            profiles
                .iter()
                .any(|name| placement.carries_registry_credential(name))
        });
        if json.is_none() && derived.is_none() && !config.owner.is_empty() && !profile_credential {
            let set_for = match &ctx {
                Some(ctx) => format!(
                    "Environment `{}`, this repository or its org",
                    ctx.environment
                ),
                None => "this repository or its org".to_string(),
            };
            let forge = if forge_derived {
                ", and the forge gave no registry credential"
            } else {
                ""
            };
            *no_registry = Some(NoRegistryCredential::at_launch(
                WithheldCause::NotSet,
                format!(
                    "no `REGISTRY_AUTH` is set for {set_for}{forge}, so the step runs without a \
                     registry credential"
                ),
            ));
        }
        out.registry_auth_json = json;
        out.derived_auth = derived;
        Ok(out)
    }
}

/// Which generations of a unit's ledger a revocation covers. A generation
/// holds the values one launch mounted, its minted token among them.
#[derive(Debug, Clone, Copy)]
pub enum RevokeScope<'a> {
    /// Every generation: the Attempt ended.
    All,
    /// The generations older than `gen`, which holds `keep`, the token a
    /// launch mounted: the launches it replaced. A launch that returns
    /// late never ends a newer launch's token.
    OlderThan { gen: i64, keep: &'a str },
}

/// The repository a ledger entry names (empty when it names none).
fn entry_repo(t: &scarab_engine::MountedValue) -> RepoRef {
    t.repo.as_ref().map_or(
        RepoRef {
            owner: String::new(),
            name: String::new(),
        },
        |r| RepoRef {
            owner: r.owner.clone(),
            name: r.name.clone(),
        },
    )
}

/// Revoke `token` of `repo`; whether the forge said it ended. A failure is
/// logged with the repository, never the token.
async fn revoke_one(forge: &dyn ForgePort, repo: &RepoRef, token: &str) -> bool {
    match forge.revoke_credential(repo, token).await {
        Ok(()) => true,
        Err(e) => {
            tracing::warn!(
                repo = %format!("{}/{}", repo.owner, repo.name),
                error = %e,
                "revoking a forge token failed; retried until the ledger is purged"
            );
            false
        }
    }
}

/// Revoke the minted forge tokens of the generations of `unit`'s ledger in
/// `scope` that are not marked revoked, each token once, and mark each
/// generation whose tokens all ended (or that holds none), so it is never
/// revoked again. Whether no generation in `scope` is left unmarked. A
/// unit with no ledger, or a purged one, has nothing this version minted
/// left to revoke. A token not revoked here is retried by the ledger
/// sweep; it expires on its own.
pub async fn revoke_ledger_generations(
    logs: &crate::logs::LogService,
    forge: &dyn ForgePort,
    unit: &scarab_engine::LogStreamId,
    scope: RevokeScope<'_>,
    now: scarab_engine::Timestamp,
) -> bool {
    let values = match logs.reload_values(unit).await {
        Ok(v) => v,
        Err(crate::logs::LedgerError::NotLedgerComplete(_)) => return true,
        Err(e) => {
            tracing::warn!(error = %e, "reading a unit's ledger to revoke its forge tokens failed; retried later");
            return false;
        }
    };
    // A token of a generation already marked ended: never again.
    let mut ended: BTreeSet<Vec<u8>> = values
        .generations()
        .iter()
        .filter(|g| g.revoked_at.is_some())
        .flat_map(|g| g.minted_forge_tokens())
        .map(|t| t.value.clone())
        .collect();
    let mut all = true;
    for g in values.generations() {
        if g.revoked_at.is_some() {
            continue;
        }
        let keep = match scope {
            RevokeScope::OlderThan { gen, .. } if g.gen >= gen => continue,
            RevokeScope::OlderThan { keep, .. } => Some(keep),
            RevokeScope::All => None,
        };
        let mut generation_ended = true;
        for t in g.minted_forge_tokens() {
            if ended.contains(&t.value) {
                continue;
            }
            if keep.is_some_and(|k| k.as_bytes() == t.value.as_slice()) {
                // Mounted by the launch asking: not its to end.
                generation_ended = false;
                continue;
            }
            let token = String::from_utf8_lossy(&t.value).into_owned();
            if revoke_one(forge, &entry_repo(t), &token).await {
                ended.insert(t.value.clone());
            } else {
                generation_ended = false;
            }
        }
        if !generation_ended {
            all = false;
            continue;
        }
        if let Err(e) = logs.mark_generation_revoked(unit, g.gen, now).await {
            tracing::debug!(error = %e, "recording a ledger generation revoked failed; revoked again later");
            all = false;
        }
    }
    all
}

#[async_trait]
impl Executor for ForgeCredentialExecutor {
    async fn gate_refusal(
        &self,
        gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        self.inner.gate_refusal(gate).await
    }

    async fn plugin_wait_refusal(
        &self,
        gate: &scarab_engine::StepRun,
    ) -> Result<Option<String>, scarab_engine::ExecError> {
        self.inner.plugin_wait_refusal(gate).await
    }

    async fn check_condition(
        &self,
        gate: &scarab_engine::StepRun,
        condition: &scarab_engine::GateCondition,
    ) -> Result<scarab_engine::ConditionCheck, scarab_engine::ExecError> {
        self.inner.check_condition(gate, condition).await
    }

    async fn infra_condition(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::InfraCondition>, ExecError> {
        // Forward — a decorator that answered `None` here would silently blind
        // the observer to every condition of the executor it wraps, which is the
        // evidence-drop shape of `artifacts` (98ea804) and `output_identity`
        // (56220d7). REQUIRED on the trait so this line cannot be forgotten.
        self.inner.infra_condition(handle).await
    }

    async fn delete_unit_secrets(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        // Forward. This decorator deletes them itself when the Attempt ends
        // (`revoke`).
        self.inner.delete_unit_secrets(handle).await
    }

    async fn refresh_identity_tokens(
        &self,
        step: &StepRun,
        spec: &StepSpec,
    ) -> Result<scarab_engine::IdentityRefresh, ExecError> {
        // Forward: this layer gives no cloud identity; the one below renews
        // them.
        self.inner.refresh_identity_tokens(step, spec).await
    }

    async fn log_source_state(
        &self,
        src: &scarab_engine::LogSourceRef,
    ) -> Result<scarab_engine::LogSourceState, ExecError> {
        self.inner.log_source_state(src).await
    }

    async fn workspace_provisioning(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::ProvisioningReport>, ExecError> {
        // Forward — same forward-or-drop hazard as `artifacts` (98ea804) and
        // `output_identity` (56220d7). This method is REQUIRED on the trait
        // precisely so this line cannot be forgotten by a future decorator.
        self.inner.workspace_provisioning(handle).await
    }

    async fn launch(&self, step: &StepRun, spec: &StepSpec) -> Result<ExecHandle, ExecError> {
        // Every value this launch mounts is recorded in the unit's value
        // ledger by the innermost layer, from the final spec, before the
        // backend writes it anywhere (`log_ledger`).
        let result: Result<ExecHandle, ExecError> = async {
            // Only a forge-token, sandboxed or `registry_auth` Step asks for a
            // credential or a trust here; the yank check for every other Step is
            // SecretInjecting's.
            // Environment re-admission (ADR-0071 §2) likewise comes before the
            // credential here, not only in SecretInjecting.
            // The admission is kept: it decides whether a `registry_auth` Step
            // resolves the Environment's `REGISTRY_AUTH` (`step_registry_auth`).
            let mut admission = None;
            if spec.forge_token.is_some() || spec.sandbox.is_some() || spec.registry_auth.is_some()
            {
                self.ensure_not_yanked(step).await?;
                if let Some((db, governance)) = &self.governance {
                    // The `step.admit` decision is recorded by SecretInjecting;
                    // the Environment's re-check is made here as well.
                    admission = Some(crate::exec::secret_executor::ensure_deploy_still_admitted(
                        db.as_ref(),
                        governance.as_ref(),
                        None,
                        crate::base::approvers::approval_standing::RecordedApprovals {
                            approvers: self.approvers(),
                            standing: self.approver_standing.as_ref(),
                        },
                        step,
                        // The grants are re-checked by SecretInjecting, which
                        // every launch passes through after this one.
                        None,
                        self.clock.now().await.0,
                        crate::exec::secret_executor::AdmitDecision::Attempt,
                    )
                    .await?);
                }
            }
            // A sandboxed Step (ADR-0018, amendment of 2026-11-12): the org must
            // still trust its library for the sandbox, checked before any
            // credential is asked for.
            if let Some(sandbox) = &spec.sandbox {
                if let Some(reason) = self.sandbox_refusal(sandbox).await? {
                    return Err(ExecError::Refused(reason));
                }
            }
            // A `registry_auth` Step: its registry credential, in memory only.
            // A sandboxed or `registry_auth` Step: whether it runs for a fork
            // pull request (or a Run locked out of its Environment's secrets), as
            // `SCARAB_FORK_PR`, so a build library neither exports its cache from
            // the build Step nor pushes from the push Step for one.
            // What this launch gives the Step less of than its Pipeline
            // declares, recorded before the Step launches.
            let mut withheld = Vec::new();
            let mut no_registry = None;
            let with_registry;
            let spec = if spec.registry_auth.is_some() || spec.sandbox.is_some() {
                let mut enriched = spec.clone();
                if let Some(config) = &spec.registry_auth {
                    enriched.registry_auth = Some(
                        self.step_registry_auth(
                            step,
                            config,
                            admission,
                            &spec.placement_profiles,
                            &mut withheld,
                            &mut no_registry,
                        )
                        .await?,
                    );
                }
                let fork = enriched
                    .registry_auth
                    .as_ref()
                    .is_some_and(|r| r.locked_out)
                    || self.run_is_fork_code(step).await?;
                enriched
                    .env
                    .retain(|(name, _)| name != scarab_pipeline::FORK_PR_ENV);
                enriched
                    .env
                    .push((scarab_pipeline::FORK_PR_ENV.to_string(), fork.to_string()));
                with_registry = enriched;
                &with_registry
            } else {
                spec
            };
            // Which of its cloud identities a Step holds is decided by the
            // layer below, so a Step that has some is told of its registry
            // credential once it has launched, and any other one now.
            if spec.identities.is_empty() {
                if let Some(none) = no_registry.take() {
                    none.tell(step, &mut withheld);
                }
            }
            let Some(config) = &spec.forge_token else {
                withheld::record(self.run_db(), step, withheld, self.clock.now().await).await;
                let launched = self.inner.launch(step, spec).await?;
                self.tell_no_registry(step, spec, no_registry).await;
                return Ok(launched);
            };
            self.warn_write_downgraded(step, spec).await;
            let repo = RepoRef {
                owner: config.owner.clone(),
                name: config.name.clone(),
            };
            // The access was fixed at Run creation; a fork pull request's, or a
            // Run locked out of its Environment's secrets, is `read` at every
            // launch.
            let access = if config.read_only {
                ForgeToken::Read
            } else {
                config.access
            };
            // The token goes to the URL the Run's clone library fetches from:
            // never over plain HTTP.
            self.ensure_https_clone_url(step).await?;
            // Whether this Step may hold the token is checked again here, from
            // what the connection is now (see `long_lived_refusal`). A Step that
            // may hold only a minted token asks first whether the connection
            // mints, so a long-lived token is not fetched for it at all. A forge
            // that cannot say is treated as handing out a long-lived token.
            let refusal = self.long_lived_refusal(config, access).await?;
            if let Some(reason) = &refusal {
                if !self.forge.mints_repo_tokens(&repo).await.unwrap_or(false) {
                    return Err(ExecError::Refused(reason.clone()));
                }
            }
            // Minted fresh for each launch (short TTL by contract).
            let credential = match access {
                // A read credential that cannot be minted (no connection, no
                // credential material) degrades to none: a public repository
                // still clones, a private one fails at git with an auth error.
                ForgeToken::Read => match self.forge.mint_checkout_credential(&repo, true).await {
                    Ok(c) => Some(c),
                    Err(e) => {
                        tracing::warn!(
                            run = %step.run.0,
                            step = %step.step.0,
                            repo = %format!("{}/{}", repo.owner, repo.name),
                            error = %e,
                            "forge credential unavailable — launching without one"
                        );
                        withheld.push(withheld::forge_read_unavailable());
                        None
                    }
                },
                // A write credential Run creation admitted and the forge will
                // not mint now is the Step's failure, never a silent downgrade.
                ForgeToken::Write => {
                    Some(self.forge.mint_write_credential(&repo).await.map_err(|e| {
                        ExecError::Launch(format!("minting a write forge token: {e}"))
                    })?)
                }
            };
            // The decision rests on the credential the forge handed over, not on
            // the answer `mints_repo_tokens` gave: the connection may have been
            // swapped between the two calls. A long-lived token for a Step that
            // may hold only a minted one is dropped, and the Step fails.
            if let (Some(reason), Some(c)) = (&refusal, &credential) {
                if !c.minted {
                    return Err(ExecError::Refused(format!(
                        "{reason} (the connection handed over a long-lived token although it said \
                     it mints short-lived ones; it changed during the launch)"
                    )));
                }
            }
            withheld::record(self.run_db(), step, withheld, self.clock.now().await).await;
            let mut enriched = spec.clone();
            if let Some(f) = enriched.forge_token.as_mut() {
                f.access = access;
            }
            if let (Some(f), Some(c)) = (enriched.forge_token.as_mut(), &credential) {
                f.credential = Some(ForgeCredential {
                    username: c.username.clone(),
                    token: c.token.clone(),
                    minted: c.minted,
                });
            }
            let launched = match self.inner.launch(step, &enriched).await {
                Ok(launched) => launched,
                Err(e) => {
                    // A minted token the unit's ledger does not hold was
                    // refused before the ledger layer recorded it (by the
                    // secrets layer, say): nothing mounted it, and no
                    // Attempt end or sweep would find it, so it ends now (as
                    // does one in a ledger this replica cannot read: the
                    // launch failed). A token the ledger holds may be
                    // mounted; the Attempt's end and the ledger sweep end it.
                    if let Some(c) = credential.as_ref().filter(|c| c.minted) {
                        let held = match crate::logs::step_unit(step) {
                            Some(unit) => self
                                .ledger_generation_holding(&unit, &c.token)
                                .await
                                .is_some(),
                            None => false,
                        };
                        if !held {
                            revoke_one(self.forge.as_ref(), &repo, &c.token).await;
                        }
                    }
                    return Err(e);
                }
            };
            self.tell_no_registry(step, spec, no_registry).await;
            let (Some(c), Some(unit)) = (&credential, crate::logs::step_unit(step)) else {
                return Ok(launched);
            };
            // The ledger layer under this one recorded the token before the
            // backend mounted it. A ledger that does not hold it (the stack
            // built without that layer) means the unit's log is not redacted
            // for it: the token ends now and the launch fails.
            let Some(gen) = self.ledger_generation_holding(&unit, &c.token).await else {
                tracing::error!(
                    repo = %format!("{}/{}", repo.owner, repo.name),
                    "the unit's value ledger does not hold the forge token this launch mounted; \
                     revoking it and failing the launch"
                );
                if c.minted {
                    revoke_one(self.forge.as_ref(), &repo, &c.token).await;
                }
                if let Err(e) = self.inner.cancel(&launched).await {
                    tracing::debug!(error = %e, "cancelling a unit whose token was not in its ledger failed");
                }
                return Err(ExecError::Launch(
                    "the unit's value ledger does not hold the forge token mounted for it, so its \
                     log could not be redacted; the token was revoked"
                        .to_string(),
                ));
            };
            // A re-drive of the same Attempt replaced the token the unit holds:
            // the minted tokens of every older generation of its ledger,
            // minted by this replica or another, end now; a newer launch's
            // token is left alone. A launch that failed revokes nothing (its
            // token may be mounted); the Attempt's end and the ledger sweep
            // cover it.
            let now = self.clock.now().await;
            revoke_ledger_generations(
                &self.logs,
                self.forge.as_ref(),
                &unit,
                RevokeScope::OlderThan {
                    gen,
                    keep: &c.token,
                },
                now,
            )
            .await;
            Ok(launched)
        }
        .await;
        result
    }

    async fn poll(&self, handle: &ExecHandle) -> Result<ExecState, ExecError> {
        let state = self.inner.poll(handle).await?;
        // The Attempt ended: its forge tokens end with it.
        if matches!(
            state,
            ExecState::Succeeded | ExecState::Failed { .. } | ExecState::Lost
        ) {
            self.revoke(handle).await;
        }
        Ok(state)
    }

    async fn cancel(&self, handle: &ExecHandle) -> Result<(), ExecError> {
        let cancelled = self.inner.cancel(handle).await;
        self.revoke(handle).await;
        cancelled
    }

    fn unit_handle(
        &self,
        step: &scarab_engine::StepRun,
    ) -> Option<scarab_engine::ports::ExecHandle> {
        self.inner.unit_handle(step)
    }

    async fn torn_down(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.torn_down(handle).await
    }

    async fn output(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        self.inner.output(handle).await
    }

    async fn output_identity(&self, handle: &ExecHandle) -> Result<Option<String>, ExecError> {
        // Forward the content identity (ADR-0061 s8) — missing until ADR-0064
        // s2: the trait default returned `None`, so this wrapper dropped the
        // identity and restart fell back to comparing roots (the 945b1f4
        // failure shape). Same forward-or-drop hazard as `artifacts` below.
        self.inner.output_identity(handle).await
    }

    async fn results(
        &self,
        handle: &ExecHandle,
    ) -> Result<std::collections::BTreeMap<String, serde_json::Value>, ExecError> {
        self.inner.results(handle).await
    }

    async fn results_skipped(
        &self,
        handle: &ExecHandle,
    ) -> Result<scarab_engine::SkippedResults, ExecError> {
        // Forward: the default would hide the wrapped executor's list.
        self.inner.results_skipped(handle).await
    }

    fn collects_artifacts(&self) -> bool {
        self.inner.collects_artifacts()
    }

    async fn made_for_process_sandbox(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.made_for_process_sandbox(handle).await
    }

    async fn results_delivery_failure(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<String>, ExecError> {
        // REQUIRED evidence method: forward, or a k8s results-sidecar failure
        // behind this decorator reads as the author's missing result (0cb5895).
        self.inner.results_delivery_failure(handle).await
    }

    async fn artifacts(
        &self,
        handle: &ExecHandle,
    ) -> Result<Vec<scarab_engine::ArtifactMeta>, ExecError> {
        // The harvested artifact index (ADR-0052) must pass straight through:
        // the trait default returns EMPTY, which silently unindexed every
        // uploaded artifact in the real (decorated) executor stack (98ea804).
        self.inner.artifacts(handle).await
    }

    async fn cache_saves(
        &self,
        handle: &ExecHandle,
    ) -> Result<Option<scarab_engine::CacheSaves>, ExecError> {
        // Same forward-or-drop hazard as `artifacts` (ADR-0065 s1): the trait
        // default answers `None`, which would silently drop every cache save
        // of the wrapped executor.
        self.inner.cache_saves(handle).await
    }

    async fn log_stream(
        &self,
        step: &StepRun,
        from: scarab_engine::LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.inner.log_stream(step, from).await
    }

    async fn sidecar_log_stream(
        &self,
        step: &StepRun,
        container: &str,
        from: scarab_engine::LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.inner.sidecar_log_stream(step, container, from).await
    }

    // ADR-0058 shared-service methods forward to the wrapped executor. Without
    // these, the trait's DEFAULT `launch_service` (which REJECTS) shadows the k8s
    // executor's real impl, so a clone-wired deployment would refuse every shared
    // service even on the k8s backend. Same forward-or-drop hazard as `results`.
    async fn launch_service(
        &self,
        run: &scarab_engine::RunId,
        take: i64,
        name: &str,
        spec: &scarab_pipeline::ServiceSpec,
        org: Option<&str>,
    ) -> Result<ExecHandle, ExecError> {
        self.inner.launch_service(run, take, name, spec, org).await
    }

    async fn service_ready(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.service_ready(handle).await
    }

    fn service_unit_handle(
        &self,
        run: &scarab_engine::RunId,
        take: i64,
        name: &str,
    ) -> Option<ExecHandle> {
        self.inner.service_unit_handle(run, take, name)
    }

    async fn teardown_service(&self, handle: &ExecHandle) -> Result<bool, ExecError> {
        self.inner.teardown_service(handle).await
    }

    async fn service_log_stream(
        &self,
        handle: &ExecHandle,
        from: scarab_engine::LogFrom,
    ) -> Result<Option<Box<dyn LogChunks>>, ExecError> {
        self.inner.service_log_stream(handle, from).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_engine::RunId;
    use scarab_testkit::{FakeExecutor, FakeForge};

    /// `event.kind` reaches a command only as one of the pipeline crate's
    /// trigger kinds (ADR-0076, 2026-10-30): every kind the forge crate can
    /// store is one of them. A new `TriggerKind` fails to compile here until
    /// it is listed.
    #[test]
    fn every_trigger_kind_is_a_command_kind() {
        use scarab_forge::TriggerKind as K;
        let all = |k: K| match k {
            K::Push
            | K::PullRequest
            | K::Tag
            | K::Release
            | K::Comment
            | K::Cron
            | K::Manual
            | K::Api
            | K::Upstream => k,
        };
        for k in [
            K::Push,
            K::PullRequest,
            K::Tag,
            K::Release,
            K::Comment,
            K::Cron,
            K::Manual,
            K::Api,
            K::Upstream,
        ] {
            let kind = all(k).as_str();
            assert!(
                scarab_pipeline::event::TRIGGER_KINDS.contains(&kind),
                "`{kind}` is not in TRIGGER_KINDS"
            );
        }
        assert_eq!(scarab_pipeline::event::TRIGGER_KINDS.len(), 9);
    }

    // Regression: this decorator must FORWARD `launch_service` to its inner
    // executor. Without the explicit forward it inherits the trait's DEFAULT
    // impl, which REJECTS shared services — refusing every service on the k8s
    // backend for a clone-wired deployment (fixed in 82f5840).
    #[tokio::test]
    async fn forwards_launch_service_to_inner() {
        let inner = Arc::new(FakeExecutor::new());
        let forge: Arc<dyn ForgePort> = Arc::new(FakeForge::new());
        let logs = Arc::new(crate::logs::LogService::new(
            Arc::new(scarab_testkit::InMemoryObjectStore::new()),
            Arc::new(scarab_testkit::InMemoryDb::new()),
        ));
        let decorator = ForgeCredentialExecutor::new(inner.clone(), forge, logs);

        let run = RunId("run-1".into());
        let spec = scarab_pipeline::ServiceSpec {
            image: "postgres:16".into(),
            ..Default::default()
        };

        let handle = decorator
            .launch_service(&run, 0, "db", &spec, None)
            .await
            .expect("launch_service must forward to inner, not hit the reject default");

        assert_eq!(inner.launched_services(), vec![handle.0]);
    }
}
