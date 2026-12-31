//! A Step's cloud identities (ADR-0090), decided twice: at Run creation,
//! which refuses a Run whose Steps ask for identities it can never have, or
//! for two that set one variable ([`cloud_identity_refusals`]), and at each
//! launch and each refresh,
//! which resolves each identity again and admits or withholds it
//! ([`decide_cloud_identities`]). Each admitted identity gets a credential
//! for that one Step ([`admit_credentials`]), which rides the launch spec as
//! an [`AdmittedCloudIdentity`]; the ledger layer records it and the backend
//! writes it. A `token` identity's credential is a token core signs. A
//! `certificate` identity's is the credential document the plugin that
//! serves it returns from an exchange
//! ([`crate::exec::step_credential`]), with the environment variables its
//! manifest binds; it is withheld (`form_not_served`) while that plugin is
//! not installed, is killed or held, was not approved to provide step
//! credentials, or has no passthrough binding for its exchange connection.
//! A plugin this server cannot read withholds nothing: the launch or the
//! refresh fails and is tried again.

use std::collections::BTreeMap;
use std::sync::Arc;

use scarab_cloud_identity::signing::{CloudIdentitySigner, CredentialEnvironment, CredentialStep};
use scarab_cloud_identity::{
    CloudIdentity, CloudIdentityForm, CloudIdentityName, CloudIdentityStore, LibraryLimit,
    TargetRefusal,
};
use scarab_engine::{
    AdmittedCloudIdentity, AdmittedCredential, Db, DeployContext, ExecError, InfraCondition,
    LaunchHold, LibraryStep, RunId, StepRun, Withheld, WithheldCause as Cause,
};
use scarab_forge::{ForgeConnectionStore, RepoRef};
use scarab_plugin::PluginInstallation;
use scarab_policy::library::{LibraryStore, VersionHolds};
use scarab_project::EnvironmentId;

use crate::base::run_facts::{may_skip_approval, own_code_run, run_trigger, NotOwnCode};
use crate::exec::step_credential::{
    serving, ExchangedCredential, NotServing, ServingPlugin, StepCredentialExchanger,
};
use crate::exec::withheld;
use crate::logs::HeldIdentity;

/// Why every identity of a Run cannot be given, when the server cannot give
/// any.
const NOT_SET_UP: &str = "cloud identities are not set up on this server";

/// The one check of an identity's library limit (git-bug 488444c), at Run
/// creation, launch and refresh: whether `limit` lets a Step have the
/// identity. `written_by` is the installed library version that wrote the
/// Step, which must be that library in that repository. `None` is a Step of
/// the Pipeline or of a file of the repository, whose author would choose
/// what runs with the identity.
fn within(limit: &LibraryLimit, written_by: Option<&VersionHolds>) -> bool {
    written_by.is_some_and(|v| v.is_from(&limit.source, limit.repository_id))
}

/// Why a Step outside the limit does not get the identity `name`.
fn outside_limit(name: &str, limit: &LibraryLimit) -> String {
    format!(
        "cloud identity `{name}` is only for steps of the installed library `{}` (repository \
         id {}), and this step is not one of them",
        limit.source, limit.repository_id
    )
}

/// Why a library's Step whose Run a server before 0.27.0 created does not get
/// the identity `name`: that server did not store which version wrote it.
fn from_before_limits(name: &str, limit: &LibraryLimit) -> String {
    format!(
        "cloud identity `{name}` is only for steps of the installed library `{}` now, and this \
         Run was created before 0.27.0, which does not say which library version wrote the \
         step; start a new Run",
        limit.source
    )
}

/// What Run creation refuses in `ir`'s cloud identities, each message naming
/// its Step, for the Steps that will run: those in `guarded_off` (the Steps
/// a `when:` leaves out of this Run, ADR 0093) are not checked. A Step that asks for one
/// on a server with no cloud identity
/// signer or store, a name that resolves to nothing for the Run's org,
/// Project and Environment (`lookup`'s), and a `certificate`
/// identity whose plugin does not serve it now ([`serving`]). So is a target the identity does not
/// have, one named for an identity with no targets, and none named for one
/// with targets, unless the Run builds fork code (`fork`): it gets no
/// identity, and the refusal would name the org's targets. An identity defined at an
/// Environment scope resolves to nothing in a Run with no Environment. One
/// limited to a library is refused: a Step checked here is the Pipeline's own.
/// So is a Step whose identities set a variable twice
/// ([`IdentityLookup::clashes`]), unless the Run builds fork code (`fork`):
/// its launch gives no identity, so the variables never meet, and the refusal
/// would tell the fork's author what the org's identities are set up with.
/// The identities a library's list gives a Step are not checked here:
/// [`library_permissions::decide`](crate::launch::library_permissions::decide)
/// did, with the same `lookup`. A store failure is an `Err`.
pub(crate) async fn cloud_identity_refusals(
    lookup: &mut IdentityLookup<'_>,
    ir: &scarab_pipeline::PipelineIr,
    guarded_off: &scarab_pipeline::GuardedOff,
    fork: bool,
) -> Result<Vec<String>, String> {
    let mut refusals = Vec::new();
    for step in ir.steps.iter().filter(|s| {
        !s.identities.is_empty() && !s.asks_library_identity() && !guarded_off.contains(&s.id)
    }) {
        let refused = refusals.len();
        for (name, target) in step.identities.iter().map(|i| (&i.name, &i.target)) {
            match lookup.missing(name, target.as_deref(), None).await? {
                None => {}
                Some(IdentityMissing::Target(_)) if fork => {}
                Some(IdentityMissing::NotSetUp) => {
                    refusals.push(format!(
                        "step `{}`: asks for cloud identities, and {NOT_SET_UP}",
                        step.id
                    ));
                    break;
                }
                Some(missing) => {
                    refusals.push(format!(
                        "step `{}`: {}",
                        step.id,
                        lookup.why(name, &missing)
                    ));
                }
            }
        }
        if refusals.len() == refused && !fork {
            refusals.extend(lookup.clashes(step).iter().map(|c| pipeline_clash(step, c)));
        }
    }
    Ok(refusals)
}

/// What sets a variable that a cloud identity of the same Step sets too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SetBy {
    /// Another cloud identity of the Step, by name.
    Identity(String),
    /// The Step's `env:`.
    Env,
    /// The secret of the variable's name, which the Step reads as a variable.
    Secret,
}

/// A variable a Step would get twice ([`IdentityLookup::clashes`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct VariableClash {
    /// The cloud identity whose plugin binds `variable`.
    pub(crate) identity: String,
    pub(crate) variable: String,
    pub(crate) with: SetBy,
}

/// `clash` as the refusal of the Pipeline's own `step`, whose author can
/// change every side of it.
fn pipeline_clash(step: &scarab_pipeline::StepSpec, clash: &VariableClash) -> String {
    let VariableClash {
        identity,
        variable,
        with,
    } = clash;
    let what = match with {
        SetBy::Identity(other) => format!(
            "cloud identities `{identity}` and `{other}` both set `{variable}`. A step can use \
             one of them: split the step, or put both permissions in one role"
        ),
        SetBy::Env => format!(
            "cloud identity `{identity}` sets `{variable}`, and the step's `env:` sets it too. \
             Remove it from `env:`"
        ),
        SetBy::Secret => format!(
            "cloud identity `{identity}` sets `{variable}`, and the step reads secret \
             `{variable}` as a variable of that name. Read it as a file, or remove it"
        ),
    };
    format!("step `{}`: {what}", step.id)
}

/// Why a Run can never have a cloud identity of a name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IdentityMissing {
    /// The server has no cloud identity signer or store.
    NotSetUp,
    /// Not a name an identity can have.
    NotAName(String),
    /// It resolves to nothing for the Run's org, Project and Environment.
    NotDefined,
    /// A `certificate` identity whose plugin does not serve it now.
    NotServed { plugin: String, why: String },
    /// It is limited to a library the Step is not from.
    OtherLibrary(LibraryLimit),
    /// It does not have the target the Step names, or the Step names none and
    /// it has targets.
    Target(TargetRefusal),
}

impl IdentityMissing {
    /// What the Run page's withheld list says of it.
    pub(crate) fn cause(&self) -> Cause {
        match self {
            IdentityMissing::NotSetUp => Cause::NotSetUp,
            IdentityMissing::NotAName(_)
            | IdentityMissing::NotDefined
            | IdentityMissing::Target(_) => Cause::NotSet,
            IdentityMissing::NotServed { .. } => Cause::FormNotServed,
            IdentityMissing::OtherLibrary(_) => Cause::OtherLibrary,
        }
    }
}

/// What a Run's lookup of one name found, whichever Step asks and whichever
/// target it names.
enum LookedUp {
    Found {
        identity: Box<CloudIdentity>,
        /// The installation that serves a `certificate` identity, or why none
        /// does now. `None` for a `token` identity.
        plugin: Option<Result<Box<PluginInstallation>, IdentityMissing>>,
    },
    Missing(IdentityMissing),
}

/// The cloud identities one Run can have when it is created, each name looked
/// up once.
pub(crate) struct IdentityLookup<'a> {
    store: Option<&'a dyn CloudIdentityStore>,
    plugins: Option<&'a dyn scarab_plugin::PluginStore>,
    org: &'a str,
    project: &'a str,
    environment: Option<&'a str>,
    seen: BTreeMap<String, LookedUp>,
}

impl<'a> IdentityLookup<'a> {
    pub(crate) fn new(
        store: Option<&'a dyn CloudIdentityStore>,
        signer: Option<&CloudIdentitySigner>,
        plugins: Option<&'a dyn scarab_plugin::PluginStore>,
        (org, project): (&'a str, &'a str),
        environment: Option<&'a str>,
    ) -> Self {
        Self {
            // Without a signer no identity is given, so none is looked up.
            store: store.filter(|_| signer.is_some()),
            plugins,
            org,
            project,
            environment,
            seen: BTreeMap::new(),
        }
    }

    async fn looked_up(&mut self, name: &str) -> Result<&LookedUp, String> {
        if !self.seen.contains_key(name) {
            let found = self.look_up(name).await?;
            self.seen.insert(name.to_string(), found);
        }
        Ok(&self.seen[name])
    }

    /// Whether `name` means an identity an org admin marked usable before
    /// approval (ADR 0107), for the Run's org, Project and Environment.
    pub(crate) async fn usable_before_approval(&mut self, name: &str) -> Result<bool, String> {
        let found = self.looked_up(name).await?;
        Ok(matches!(found, LookedUp::Found { identity, .. } if identity.usable_before_approval))
    }

    /// Why a Step of the Run cannot have the identity `name` with the target
    /// it names (`None`: it names none); `None` when it can. `written_by` is
    /// the installed library version that wrote the Step ([`within`]).
    pub(crate) async fn missing(
        &mut self,
        name: &str,
        target: Option<&str>,
        written_by: Option<&VersionHolds>,
    ) -> Result<Option<IdentityMissing>, String> {
        let (identity, plugin) = match self.looked_up(name).await? {
            LookedUp::Found { identity, plugin } => (identity, plugin),
            LookedUp::Missing(missing) => return Ok(Some(missing.clone())),
        };
        if let Some(limit) = &identity.only_library {
            if !within(limit, written_by) {
                return Ok(Some(IdentityMissing::OtherLibrary(limit.clone())));
            }
        }
        if let Err(why) = identity.service.for_target(target) {
            return Ok(Some(IdentityMissing::Target(why)));
        }
        Ok(match plugin {
            Some(Err(missing)) => Some(missing.clone()),
            _ => None,
        })
    }

    /// The variables `step`'s identities set that something else in the Step
    /// sets too. It reads what [`missing`](Self::missing) found: a name never
    /// asked for there sets nothing. Two identities that share several
    /// variables are one clash, on the first of them: the way out is the same
    /// for all. Core's own variables of a `token` identity differ by name and
    /// never clash.
    ///
    /// A launch makes the same comparison again ([`admit_credentials`]): an
    /// identity or a plugin can change after the Run is created, and a Rerun
    /// or a Retry of a stored Run does not pass Run creation.
    pub(crate) fn clashes(&self, step: &scarab_pipeline::StepSpec) -> Vec<VariableClash> {
        let mut clashes = Vec::new();
        for (i, asked) in step.identities.iter().enumerate() {
            let name = &asked.name;
            let ours = self.sets(asked);
            let mut clash = |variable: &str, with: SetBy| {
                clashes.push(VariableClash {
                    identity: name.clone(),
                    variable: variable.to_string(),
                    with,
                })
            };
            for variable in &ours {
                if step.env.iter().any(|(n, _)| n == variable) {
                    clash(variable, SetBy::Env);
                }
                if step.secrets.iter().any(|s| s.env && s.name == *variable) {
                    clash(variable, SetBy::Secret);
                }
                if step
                    .secret_inputs
                    .iter()
                    .any(|s| s.env && s.name == *variable)
                {
                    clash(variable, SetBy::Secret);
                }
            }
            for other in &step.identities[i + 1..] {
                let theirs = self.sets(other);
                if let Some(variable) = ours.iter().find(|v| theirs.contains(v)) {
                    clash(variable, SetBy::Identity(other.name.clone()));
                }
            }
        }
        clashes
    }

    /// The variables the plugin that serves the identity `asked` names binds
    /// for it. None for a `token` identity, for one [`missing`](Self::missing)
    /// was not asked for, and for one a launch would withhold: a target it
    /// does not have, or settings the plugin no longer accepts.
    fn sets(&self, asked: &scarab_pipeline::IdentityRef) -> Vec<String> {
        let Some(LookedUp::Found {
            identity,
            plugin: Some(Ok(installation)),
        }) = self.seen.get(&asked.name)
        else {
            return Vec::new();
        };
        let Ok(service) = identity.service.for_target(asked.target.as_deref()) else {
            return Vec::new();
        };
        let identity = CloudIdentity {
            service,
            ..(**identity).clone()
        };
        bound_env(&identity, installation)
            .map(|(env, _)| env.into_iter().map(|(name, _)| name).collect())
            .unwrap_or_default()
    }

    async fn look_up(&self, name: &str) -> Result<LookedUp, String> {
        let Some(store) = self.store else {
            return Ok(LookedUp::Missing(IdentityMissing::NotSetUp));
        };
        let parsed = match CloudIdentityName::parse(name) {
            Ok(parsed) => parsed,
            Err(e) => return Ok(LookedUp::Missing(IdentityMissing::NotAName(e.to_string()))),
        };
        let Some(identity) = store
            .resolve_cloud_identity(self.org, self.project, self.environment, &parsed)
            .await
            .map_err(|e| e.to_string())?
        else {
            return Ok(LookedUp::Missing(IdentityMissing::NotDefined));
        };
        let identity = Box::new(identity);
        if identity.form() != CloudIdentityForm::Certificate {
            return Ok(LookedUp::Found {
                identity,
                plugin: None,
            });
        }
        let plugin = identity.service.plugin().unwrap_or_default().to_string();
        let served = match self.plugins {
            Some(p) => serving(p, self.org, &plugin)
                .await?
                .map_err(|why| why.to_string()),
            None => Err(format!("plugin `{plugin}` is not installed in the org")),
        };
        Ok(LookedUp::Found {
            identity,
            plugin: Some(match served {
                Ok(serving) => Ok(Box::new(serving.installation)),
                Err(why) => Err(IdentityMissing::NotServed { plugin, why }),
            }),
        })
    }

    /// `missing` as a sentence naming the identity `name`.
    pub(crate) fn why(&self, name: &str, missing: &IdentityMissing) -> String {
        let (org, project) = (self.org, self.project);
        match missing {
            IdentityMissing::NotSetUp => NOT_SET_UP.to_string(),
            IdentityMissing::NotAName(why) => why.clone(),
            IdentityMissing::NotDefined => match self.environment {
                Some(environment) => format!(
                    "cloud identity `{name}` is not defined for Environment `{environment}`, \
                     Project `{project}` or org `{org}`"
                ),
                None => format!(
                    "cloud identity `{name}` is not defined for Project `{project}` or org \
                     `{org}`; an identity defined at an Environment scope needs the Pipeline to \
                     name that Environment (`environment:`)"
                ),
            },
            IdentityMissing::NotServed { plugin, why } => format!(
                "cloud identity `{name}` is served by plugin `{plugin}`, and it cannot serve it \
                 in org `{org}`: {why}"
            ),
            IdentityMissing::OtherLibrary(limit) => outside_limit(name, limit),
            IdentityMissing::Target(why) => format!("cloud identity `{name}` {why}"),
        }
    }
}

/// How a server that gives Steps cloud identities does it: which identity a
/// name means for a Run, whether it can be given now, and its credential: a
/// token core signs, or what a plugin returns from an exchange. It always
/// has a signer: a server without one gives no identity, and holds no
/// `CloudIdentityLaunch`.
///
/// `decide_cloud_identities` and `admit_credentials` hold the rules of who
/// gets what. Where identities are kept, what signs, and that a server
/// may run no plugins are known here only.
pub struct CloudIdentityLaunch {
    store: Arc<dyn CloudIdentityStore>,
    repositories: Arc<dyn ForgeConnectionStore>,
    signer: Arc<CloudIdentitySigner>,
    /// `None` on a server that runs no plugins, which gives no `certificate`
    /// identity.
    step_credentials: Option<Arc<StepCredentialExchanger>>,
}

impl CloudIdentityLaunch {
    pub fn new(
        store: Arc<dyn CloudIdentityStore>,
        repositories: Arc<dyn ForgeConnectionStore>,
        signer: Arc<CloudIdentitySigner>,
    ) -> Self {
        Self {
            store,
            repositories,
            signer,
            step_credentials: None,
        }
    }

    /// Serve `certificate` identities through `exchanger`.
    pub fn with_step_credentials(mut self, exchanger: Arc<StepCredentialExchanger>) -> Self {
        self.step_credentials = Some(exchanger);
        self
    }

    /// The forge's id of the repository `run` was created from, for a
    /// credential signed now. `org` and `project` are that repository's owner
    /// and name on the forge, as a Run's tenant and its deploy context have
    /// them, and so the key of its binding.
    ///
    /// `None` when the binding does not record the id the Run was created
    /// with: the repository was deleted and created again under the name, and
    /// is another one; or either recorded no id. `None` too while the
    /// connection does not reach the repository
    /// ([`unreachable_since`](scarab_forge::ResolvedRepo::unreachable_since),
    /// which only the GitHub App's own notice sets, never a failed request),
    /// and when the repository is bound to a Project of another org or name.
    /// A failed read is an error, so that a credential never leaves out an id
    /// for that.
    async fn repository_id(
        &self,
        db: &dyn Db,
        run: &RunId,
        org: &str,
        project: &str,
    ) -> Result<Option<u64>, ExecError> {
        let created_from = db
            .run_repository_id(run)
            .await
            .map_err(|e| ExecError::Other(format!("reading the Run's repository id: {e}")))?;
        if created_from.is_none() {
            return Ok(None);
        }
        let repo = RepoRef {
            owner: org.to_string(),
            name: project.to_string(),
        };
        let bound = self.repositories.resolve(&repo).await.map_err(|e| {
            ExecError::Other(format!(
                "reading the forge's id of repository `{org}/{project}`: {e}"
            ))
        })?;
        Ok(bound
            .filter(|b| b.org == org && b.project == project && b.unreachable_since.is_none())
            .and_then(|b| b.forge_repo_id)
            .filter(|now| created_from == Some(*now)))
    }

    /// The identity `name` means now for a Run of `project` in `org`, in
    /// `environment` when it has one. `None` when none is defined, or when
    /// `name` is not a cloud identity's name.
    async fn resolve(
        &self,
        org: &str,
        project: &str,
        environment: Option<&str>,
        name: &str,
    ) -> Result<Option<CloudIdentity>, ExecError> {
        let Ok(name) = CloudIdentityName::parse(name) else {
            return Ok(None);
        };
        self.store
            .resolve_cloud_identity(org, project, environment, &name)
            .await
            .map_err(|e| ExecError::Other(e.to_string()))
    }

    /// Whether `identity` can be given now, and the installation of `org`
    /// that serves it: `None` for a `token` identity, which core signs for
    /// itself.
    async fn serving_plugin(
        &self,
        org: &str,
        identity: &CloudIdentity,
    ) -> Result<Result<Option<ServingPlugin>, NotServing>, ExecError> {
        if identity.form() != CloudIdentityForm::Certificate {
            return Ok(Ok(None));
        }
        let Some(exchanger) = &self.step_credentials else {
            return Ok(Err(NotServing::Withheld(
                "this server runs no plugins".to_string(),
            )));
        };
        let serving = exchanger
            .serving(org, identity.service.plugin().unwrap_or_default())
            .await
            .map_err(ExecError::Other)?;
        Ok(serving.map(Some))
    }

    /// A token for `identity`, signed for `step` at `now` (unix seconds), and
    /// when it expires.
    fn sign_token(
        &self,
        identity: &CloudIdentity,
        step: &CredentialStep,
        now: i64,
    ) -> Result<(String, i64), ExecError> {
        let jti: [u8; 16] = rand::random();
        let signed = self
            .signer
            .sign_token(identity, step, now, jti)
            .map_err(|e| {
                ExecError::Launch(format!(
                    "signing the token of cloud identity `{}`: {e}",
                    identity.name
                ))
            })?;
        Ok((signed.jwt, signed.expires_at))
    }

    /// The credential `plugin` returns for `identity` and `step`, waiting for
    /// its answer at most `answer_within` when that is given. What the plugin
    /// said of a failure goes to the log only: the Run page says what core
    /// saw.
    async fn exchange(
        &self,
        plugin: &ServingPlugin,
        identity: &CloudIdentity,
        step: &CredentialStep,
        answer_within: Option<std::time::Duration>,
    ) -> Result<ExchangedCredential, NotAdmitted> {
        // `serving_plugin` names no plugin without an exchanger.
        let exchanger = self
            .step_credentials
            .as_ref()
            .ok_or_else(|| ExecError::Launch(NOT_SET_UP.to_string()))?;
        exchanger
            .exchange(plugin, identity, step, answer_within)
            .await
            .map_err(|e| {
                let installation = &plugin.installation;
                let seen = e.seen(&installation.name);
                let target = identity.service.target().map(|t| t.as_str());
                tracing::warn!(identity = %identity.id, target, plugin = %installation.name,
                    error = %e.detail, seen = %seen, plugin_said = %e.said(),
                    "cloud identity: the step credential exchange failed");
                NotAdmitted::Exchange(ExchangeGaveNone {
                    identity: identity.name.to_string(),
                    seen,
                    refused: e.refused(),
                })
            })
    }
}

/// What the identities are decided for.
pub(crate) enum Occasion<'a> {
    /// A launch of a Step that asks for `names`, each with its target in
    /// `targets` when it names one, whose own `env:` is `step_env` and whose
    /// secrets are `secrets` (each with `env: true` sets the variable of its
    /// name).
    Launch {
        names: &'a [String],
        targets: &'a BTreeMap<String, String>,
        step_env: &'a [(String, String)],
        secrets: &'a [scarab_pipeline::SecretRef],
    },
    /// A refresh of `held`, the identities the unit holds a credential
    /// for, each with the id it was made for and its target in `targets`, as
    /// the Step was stored. It writes no environment: the Pod's was set at
    /// its launch.
    Refresh {
        held: &'a [HeldIdentity],
        targets: &'a BTreeMap<String, String>,
    },
}

impl Occasion<'_> {
    fn names(&self) -> Vec<&str> {
        match self {
            Occasion::Launch { names, .. } => names.iter().map(String::as_str).collect(),
            Occasion::Refresh { held, .. } => {
                held.iter().map(|h| h.identity.name.as_str()).collect()
            }
        }
    }

    /// The target the Step names for its identity `name`, as Run creation
    /// stored it.
    fn target(&self, name: &str) -> Option<&str> {
        let (Occasion::Launch { targets, .. } | Occasion::Refresh { targets, .. }) = self;
        targets.get(name).map(String::as_str)
    }

    /// The environment variables the Step sets itself at a launch: its
    /// `env:` and each secret it reads as a variable. `None` at a refresh,
    /// which sets no variable.
    fn step_env_names(&self) -> Option<Vec<&str>> {
        match self {
            Occasion::Launch {
                step_env, secrets, ..
            } => Some(
                step_env
                    .iter()
                    .map(|(n, _)| n.as_str())
                    .chain(secrets.iter().filter(|s| s.env).map(|s| s.name.as_str()))
                    .collect(),
            ),
            Occasion::Refresh { .. } => None,
        }
    }

    /// How long to wait for a plugin's credential: as long as the plugin
    /// client allows at a launch, [`REFRESH_EXCHANGE_TIMEOUT`] at a refresh.
    ///
    /// [`REFRESH_EXCHANGE_TIMEOUT`]: crate::exec::step_credential::REFRESH_EXCHANGE_TIMEOUT
    fn exchange_timeout(&self) -> Option<std::time::Duration> {
        match self {
            Occasion::Launch { .. } => None,
            Occasion::Refresh { .. } => {
                Some(crate::exec::step_credential::REFRESH_EXCHANGE_TIMEOUT)
            }
        }
    }

    /// What a decision to withhold an identity means for the Step: at a
    /// refresh it was given the credential, which now runs out.
    fn without_it(&self) -> &'static str {
        match self {
            Occasion::Launch { .. } => "this step gets no credential for it",
            Occasion::Refresh { .. } => "its credential is not renewed",
        }
    }

    /// The id `name` was launched with, at a refresh.
    fn launched_id(&self, name: &str) -> Option<&str> {
        match self {
            Occasion::Launch { .. } => None,
            Occasion::Refresh { held, .. } => held
                .iter()
                .find(|h| h.identity.name == name)
                .map(|h| h.identity.id.as_str()),
        }
    }
}

/// The credential of [`CloudIdentityDecision::Admitted`], not made yet.
#[derive(Clone)]
pub(crate) struct CredentialToMake {
    identity: CloudIdentity,
    step: CredentialStep,
    plugin: Option<ServingPlugin>,
}

/// One launch's decision for one identity a Step asks for.
#[derive(Clone)]
pub(crate) enum CloudIdentityDecision {
    /// The Step gets a credential for `identity`, made for `step` (which
    /// names no Environment in a Run with none): a token, or for a
    /// `certificate` identity what `plugin`, the installation that serves
    /// it, returns.
    Admitted(Box<CredentialToMake>),
    /// The Step gets none, and its withheld list says why.
    Withheld(Withheld),
    /// This server cannot read the plugin that serves it, so it cannot tell:
    /// the launch, or the refresh, fails with why and is tried again.
    /// Withholding it would start the Step without its credential, or stop
    /// one it holds, for a plugin nobody turned off.
    Undecided(ExchangeGaveNone),
}

/// The decision for each cloud identity `occasion` names (the ones `step`
/// asks for at a launch, the ones its unit holds at a refresh), in order.
/// With `launch` `None` (cloud identities are not set up on this server),
/// each is withheld.
///
/// - In an Environment-governed Run (deploy context `ctx`) an identity is the
///   Environment's authority. The launch passed the Environment's launch
///   admission before this is asked (a Step that needs an approval and has
///   none that holds was refused there, and so was one on a ref no longer
///   allowed), so each is admitted, naming `admitted_in`, the id of the
///   Environment that admitted the Step, unless the Run is fork code (locked
///   out) or `admitted_in` is not the Environment the Run was created under
///   (`environment_replaced`: deleted and created again under the name since).
/// - When no approval admits the Step now (`before_approval`), it got here by
///   the names Run creation listed as usable before approval (ADR 0107). What
///   each name means now has to be marked too, and the Run has to be one that
///   may skip approval ([`may_skip_approval`]): otherwise the launch is
///   refused, as for any Step that needs an approval, and a refresh withholds
///   the identity.
/// - What the credential says of the Environment follows the identity
///   ([`CloudIdentity::credential_environment`]), so two identities of one
///   Step can differ.
/// - In a Run with no Environment, each is admitted only when the Run builds
///   the repository's own code ([`own_code_run`]), naming no Environment.
///
/// An identity limited to a library ([`within`]) is withheld from a Step of
/// anything else, before its plugin is asked for anything. What wrote the
/// Step is the version Run creation stored in `library` for the entry the
/// name stands for: the Pipeline's own Step has none, nor has one from
/// before 0.27.0, whose Run has to be created again.
///
/// Each name is resolved again, for the Run's org, Project and Environment:
/// one deleted since Run creation is withheld, and so is a `certificate`
/// identity whose plugin does not serve it now ([`serving`]). An identity
/// that no longer has the Step's stored target, or that got targets when the
/// Step names none, is withheld: it never gives way to another target, nor to
/// an identity of the name at a wider scope.
/// At a refresh, a name that resolves to another id than the one the unit
/// holds a credential for (deleted and created again, perhaps in another
/// form, or a more specific identity of the name defined since) is
/// withheld as `changed`: renewing it would sign for another subject, or
/// write a key the Pod does not mount. A failed read is an error, which
/// fails the launch.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn decide_cloud_identities(
    launch: Option<&CloudIdentityLaunch>,
    db: &dyn Db,
    libraries: Option<&dyn LibraryStore>,
    step: &StepRun,
    library: &LibraryStep,
    occasion: &Occasion<'_>,
    ctx: Option<&DeployContext>,
    before_approval: bool,
    admitted_in: Option<&EnvironmentId>,
) -> Result<Vec<CloudIdentityDecision>, ExecError> {
    let names = occasion.names();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let withhold_all = |cause: Cause, why: &dyn Fn(&str) -> String| {
        Ok(names
            .iter()
            .map(|n| CloudIdentityDecision::Withheld(withheld::cloud_identity(cause, why(n))))
            .collect())
    };
    let Some(launch) = launch else {
        return withhold_all(Cause::NotSetUp, &|n| {
            format!("{NOT_SET_UP}, so this step gets no credential for cloud identity `{n}`")
        });
    };
    let (org, project, environment) = match ctx {
        Some(ctx) => {
            if ctx.locked_out {
                return withhold_all(Cause::ForkCode, &|n| {
                    format!(
                        "the run is treated as code from a fork, so this step gets no \
                         credential for cloud identity `{n}`"
                    )
                });
            }
            let Some(id) = admitted_in.cloned() else {
                return withhold_all(Cause::NotSetUp, &|n| {
                    format!(
                        "this server does not check Environment `{}` at launch, so this step \
                         gets no credential for cloud identity `{n}`",
                        ctx.environment
                    )
                });
            };
            // A Run created before its Environment's id was recorded
            // keeps the Environment it finds by name.
            if ctx
                .environment_id
                .as_deref()
                .is_some_and(|created| created != id.as_str())
            {
                return withhold_all(Cause::EnvironmentReplaced, &|n| {
                    format!(
                        "Environment `{}` was deleted and created again since this Run was \
                         created, so this step gets no credential for cloud identity `{n}` \
                         (the new Environment never admitted the Run)",
                        ctx.environment
                    )
                });
            }
            (
                ctx.org.clone(),
                ctx.project.clone(),
                Some((id, ctx.environment.clone())),
            )
        }
        None => {
            let trigger = recorded_trigger(db, &step.run).await?;
            match own_code_run(db, &step.run, trigger.as_ref())
                .await
                .map_err(ExecError::Other)?
            {
                Ok(run) => (run.org, run.project, None),
                Err(NotOwnCode::NoRef) => {
                    return withhold_all(Cause::NoRef, &|n| {
                        format!(
                            "the run names no branch or tag, so this step gets no credential \
                             for cloud identity `{n}`"
                        )
                    })
                }
                Err(NotOwnCode::ForkCode) => {
                    return withhold_all(Cause::ForkCode, &|n| {
                        format!(
                            "the run is treated as code from a fork and names no Environment, \
                             so this step gets no credential for cloud identity `{n}`"
                        )
                    })
                }
                Err(NotOwnCode::NoTenant | NotOwnCode::NoTrigger | NotOwnCode::Comment) => {
                    return withhold_all(Cause::NotRepositoryCode, &|n| {
                        format!(
                            "the run names no Environment and may not build the repository's \
                             own code (a comment started it, or it recorded no trigger), so \
                             this step gets no credential for cloud identity `{n}`"
                        )
                    })
                }
            }
        }
    };
    let repository_id = launch.repository_id(db, &step.run, &org, &project).await?;
    let governed_by = environment.as_ref().map(|(id, name)| (id, name.as_str()));
    let credential_step = |identity: &CloudIdentity| CredentialStep {
        org: org.clone(),
        project: project.clone(),
        repository_id,
        environment: identity.credential_environment(governed_by),
        run_id: step.run.0.clone(),
        attempt: step
            .current_attempt()
            .map(|a| a.id.0.clone())
            .unwrap_or_default(),
        step_id: step.step.0.clone(),
    };
    // Read for the first identity that needs it.
    let mut skips_approval: Option<bool> = None;
    let mut decisions = Vec::with_capacity(names.len());
    for name in names {
        let found = launch
            .resolve(&org, &project, governed_by.map(|(_, name)| name), name)
            .await?;
        let changed = occasion
            .launched_id(name)
            .zip(found.as_ref())
            .is_some_and(|(launched, now)| now.id.to_string() != launched);
        let limit = found.as_ref().and_then(|i| i.only_library.as_ref());
        let refused = match limit {
            Some(limit) => {
                let entry = library.identities.iter().find(|i| i.identity == *name);
                match entry {
                    Some(entry) if entry.version.is_empty() => {
                        Some(from_before_limits(name, limit))
                    }
                    entry => {
                        let written_by = match (libraries, entry) {
                            (Some(l), Some(entry)) => Some(
                                l.held_by_version(&org, &entry.version)
                                    .await
                                    .map_err(|e| ExecError::Other(format!("library store: {e}")))?,
                            ),
                            _ => None,
                        };
                        (!within(limit, written_by.as_ref())).then(|| {
                            format!(
                                "{}, so it gets no credential for it",
                                outside_limit(name, limit)
                            )
                        })
                    }
                }
            }
            None => None,
        };
        if let Some(why) = refused {
            decisions.push(CloudIdentityDecision::Withheld(withheld::cloud_identity(
                Cause::OtherLibrary,
                why,
            )));
            continue;
        }
        decisions.push(match found {
            Some(_) if changed => CloudIdentityDecision::Withheld(withheld::cloud_identity(
                Cause::Changed,
                format!(
                    "cloud identity `{name}` now names another identity than the one this step \
                     launched with (it was deleted and created again, or one of the name was \
                     defined for a narrower scope), so its credential is not renewed"
                ),
            )),
            Some(identity) => {
                if before_approval {
                    let why = if !identity.usable_before_approval {
                        Some("it is not usable before approval")
                    } else {
                        let skips = match skips_approval {
                            Some(known) => known,
                            None => {
                                let trigger = recorded_trigger(db, &step.run).await?;
                                may_skip_approval(db, trigger.as_ref())
                                    .await
                                    .map_err(ExecError::Other)?
                            }
                        };
                        skips_approval = Some(skips);
                        (!skips).then_some(
                            "the run may not build a branch or tag of the repository's own code",
                        )
                    };
                    if let Some(why) = why {
                        let why = format!(
                            "no approval admits this step, and cloud identity `{name}` cannot be \
                             used without one: {why}"
                        );
                        if matches!(occasion, Occasion::Launch { .. }) {
                            return Err(ExecError::Refused(format!("{why}; start a new Run")));
                        }
                        decisions.push(CloudIdentityDecision::Withheld(withheld::cloud_identity(
                            Cause::BeforeApproval,
                            format!("{why}, so {}", occasion.without_it()),
                        )));
                        continue;
                    }
                }
                let service = match identity.service.for_target(occasion.target(name)) {
                    Ok(service) => service,
                    Err(why) => {
                        decisions.push(CloudIdentityDecision::Withheld(withheld::cloud_identity(
                            Cause::NotSet,
                            format!(
                                "cloud identity `{name}` {why}, so {}",
                                occasion.without_it()
                            ),
                        )));
                        continue;
                    }
                };
                let identity = CloudIdentity {
                    service,
                    ..identity
                };
                let serving = launch.serving_plugin(&org, &identity).await?;
                match serving {
                    Ok(plugin) => CloudIdentityDecision::Admitted(Box::new(CredentialToMake {
                        step: credential_step(&identity),
                        identity,
                        plugin,
                    })),
                    Err(NotServing::Unreadable(why)) => {
                        CloudIdentityDecision::Undecided(ExchangeGaveNone {
                            identity: name.to_string(),
                            seen: why,
                            refused: false,
                        })
                    }
                    Err(NotServing::Withheld(why)) => {
                        let plugin = identity.service.plugin().unwrap_or_default();
                        CloudIdentityDecision::Withheld(withheld::cloud_identity(
                            Cause::FormNotServed,
                            format!(
                                "cloud identity `{name}` is a `certificate` identity served by \
                             plugin `{plugin}`, which cannot serve it now ({why}), so this step \
                             gets no credential for it"
                            ),
                        ))
                    }
                }
            }
            None => CloudIdentityDecision::Withheld(withheld::cloud_identity(
                Cause::NotSet,
                match &environment {
                    Some((_, env)) => format!(
                        "cloud identity `{name}` is not defined for Environment `{env}`, this \
                         repository or its org, so {}",
                        occasion.without_it()
                    ),
                    None => format!(
                        "cloud identity `{name}` is not defined for this repository or its org, \
                         so {}",
                        occasion.without_it()
                    ),
                },
            )),
        });
    }
    Ok(decisions)
}

/// The trigger `run` was created from, when it recorded one.
async fn recorded_trigger(
    db: &dyn Db,
    run: &RunId,
) -> Result<Option<serde_json::Value>, ExecError> {
    let recorded = run_trigger(db, run)
        .await
        .map_err(|e| ExecError::Other(format!("reading the Run's trigger: {e}")))?;
    Ok(recorded.map(|(event, _actor)| event))
}

/// An exchange with a plugin that gave no credential: what everyone who can
/// view the Run is told of it. The rest is in the server's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExchangeGaveNone {
    /// The identity's name.
    pub identity: String,
    /// [`ExchangeFailure::seen`](crate::exec::step_credential::ExchangeFailure::seen).
    pub seen: String,
    /// [`ExchangeFailure::refused`](crate::exec::step_credential::ExchangeFailure::refused).
    pub refused: bool,
}

impl ExchangeGaveNone {
    /// What holds the launch back for it. The Step is not marked as given less
    /// than it declares ([`Withheld`]): one that starts at a later try with
    /// its credential was given everything.
    pub(crate) fn hold(&self) -> LaunchHold {
        LaunchHold {
            condition: InfraCondition::new("CloudIdentityNotGiven", Some(self.to_string())),
            refused: self.refused,
        }
    }
}

impl std::fmt::Display for ExchangeGaveNone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "cloud identity `{}`: {}", self.identity, self.seen)
    }
}

/// Why [`admit_credentials`] admitted nothing.
#[derive(Debug)]
pub(crate) enum NotAdmitted {
    /// A plugin's exchange gave no credential, or this server cannot read the
    /// plugin to start one.
    Exchange(ExchangeGaveNone),
    Exec(ExecError),
}

impl From<ExecError> for NotAdmitted {
    fn from(e: ExecError) -> Self {
        Self::Exec(e)
    }
}

/// The identities of `decisions` the launch admitted, each with its
/// credential, as the launch spec carries them; each withheld one is pushed
/// onto `withheld`. `now` is unix seconds.
///
/// - A `token` identity gets a token `launch` signs for its Step at `now`.
/// - A `certificate` identity gets the credential document its plugin
///   returns from an exchange, and the environment variables the plugin's
///   manifest binds, resolved. Its settings are checked against the
///   manifest again (a plugin upgrade may have changed what it declares):
///   ones it no longer admits withhold the identity.
///
/// A credential that cannot be made (a token not signed, an exchange that
/// fails: [`NotAdmitted::Exchange`]) fails the launch, or the refresh, as an infrastructure failure,
/// before anything is written: the launch can be retried. At a launch, a
/// variable that two identities, or an identity and the Step's own `env:`
/// or a secret it reads as a variable, both set refuses the launch before
/// any plugin is asked: the author must choose (the backend writes identity
/// variables last, so the identity's would win without a word). Run creation refuses the same
/// ([`IdentityLookup::clashes`]); this one is for what changed since, and for
/// a Rerun or a Retry, which Run creation never sees. A refresh does not
/// check it: it sets no variable, and a refusal there would be retried
/// until the Attempt ends.
pub(crate) async fn admit_credentials(
    launch: Option<&CloudIdentityLaunch>,
    decisions: Vec<CloudIdentityDecision>,
    now: i64,
    occasion: &Occasion<'_>,
    withheld: &mut Vec<Withheld>,
) -> Result<Vec<AdmittedCloudIdentity>, NotAdmitted> {
    let step_env = occasion.step_env_names();
    let mut planned: Vec<PlannedCredential> = Vec::with_capacity(decisions.len());
    for decision in decisions {
        let CredentialToMake {
            identity,
            step,
            plugin,
        } = match decision {
            CloudIdentityDecision::Admitted(credential) => *credential,
            CloudIdentityDecision::Withheld(w) => {
                withheld.push(w);
                continue;
            }
            CloudIdentityDecision::Undecided(why) => return Err(NotAdmitted::Exchange(why)),
        };
        let exchange = match plugin {
            None => None,
            Some(plugin) => {
                let Some((env, served)) =
                    certificate_env(&identity, &plugin.installation, withheld)
                else {
                    continue;
                };
                if let Some(step_env) = &step_env {
                    if let Some((name, with)) = launch_clash(&env, step_env, &planned) {
                        return Err(NotAdmitted::Exec(ExecError::Refused(format!(
                            "cloud identity `{}` sets the environment variable `{name}`, and \
                             {with} sets it too",
                            identity.name
                        ))));
                    }
                }
                Some(PlannedExchange {
                    plugin,
                    env,
                    served,
                })
            }
        };
        planned.push(PlannedCredential {
            identity,
            step,
            exchange,
        });
    }

    let mut admitted: Vec<AdmittedCloudIdentity> = Vec::with_capacity(planned.len());
    for PlannedCredential {
        identity,
        step,
        exchange,
    } in planned
    {
        // `decide_cloud_identities` admits nothing without a `launch`.
        let launch = launch.ok_or_else(|| ExecError::Launch(NOT_SET_UP.to_string()))?;
        let (credential, expires_at) = match exchange {
            None => {
                let (jwt, expires_at) = launch.sign_token(&identity, &step, now)?;
                (AdmittedCredential::Token(jwt), expires_at)
            }
            Some(PlannedExchange {
                plugin,
                env,
                served,
            }) => {
                let exchanged = launch
                    .exchange(&plugin, &identity, &step, occasion.exchange_timeout())
                    .await?;
                (
                    AdmittedCredential::Document {
                        document: exchanged.document,
                        env,
                        served,
                    },
                    exchanged.expires_at,
                )
            }
        };
        admitted.push(AdmittedCloudIdentity {
            name: identity.name.to_string(),
            id: identity.id.to_string(),
            environment: match &step.environment {
                CredentialEnvironment::None => None,
                named => Some(named.as_named().into_owned()),
            },
            usable_before_approval: identity.usable_before_approval,
            credential,
            issued_at: now,
            expires_at,
        });
    }
    Ok(admitted)
}

/// An identity a launch or a refresh admits, before its credential is made.
struct PlannedCredential {
    identity: CloudIdentity,
    step: CredentialStep,
    /// `None` for a `token` identity.
    exchange: Option<PlannedExchange>,
}

/// The exchange a `certificate` identity's credential comes from, and what
/// the Step gets with it ([`certificate_env`]).
struct PlannedExchange {
    plugin: ServingPlugin,
    env: Vec<(String, String)>,
    served: bool,
}

/// The first variable of `env`, which an identity binds, that the Step
/// (`step_env`) or an identity of `planned` sets too, and which of them.
fn launch_clash<'e>(
    env: &'e [(String, String)],
    step_env: &[&str],
    planned: &[PlannedCredential],
) -> Option<(&'e str, String)> {
    env.iter().map(|(name, _)| name.as_str()).find_map(|name| {
        if step_env.contains(&name) {
            return Some((name, "the step's `env:` or one of its secrets".to_string()));
        }
        let other = planned.iter().find(|p| {
            p.exchange
                .as_ref()
                .is_some_and(|e| e.env.iter().any(|(n, _)| n == name))
        })?;
        Some((name, format!("cloud identity `{}`", other.identity.name)))
    })
}

/// Why a refresh stops renewing `held`: the Step's launch checks refuse it
/// now, for `why` (the words a refused launch fails the Step with). Names
/// the credential by its form and says when it expires.
pub(crate) fn no_longer_admitted(held: &HeldIdentity, why: &str) -> Withheld {
    let credential = match held.form {
        CloudIdentityForm::Token => "token",
        CloudIdentityForm::Certificate => "credential document",
    };
    let expires = expiry_words(held.identity.expires_at)
        .map(|when| format!("; it expires {when}"))
        .unwrap_or_default();
    withheld::cloud_identity(
        Cause::NoLongerAdmitted,
        format!(
            "the step's launch checks no longer admit it ({why}), so the {credential} of cloud \
             identity `{}` is not renewed{expires}",
            held.identity.name
        ),
    )
}

/// When a credential that expires at `unix_secs` does, as a Run's viewers
/// read it: `at 2026-12-11 09:30:00 UTC`. `None` for a time out of range.
pub(crate) fn expiry_words(unix_secs: i64) -> Option<String> {
    scarab_policy::schema::Timestamp::from_unix_millis(unix_secs.checked_mul(1000)?)
        .map(|t| format!("at {} UTC", t.0.format("%Y-%m-%d %H:%M:%S")))
}

/// A new token for the credential server of one launch's Pod: 32 bytes
/// from the OS RNG, base64url without padding. The Step presents it as an
/// HTTP header, so it is printable.
pub(crate) fn credential_server_token() -> String {
    use base64::Engine as _;
    let mut bytes = [0u8; 32];
    rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

/// The environment `installation`'s manifest binds for the `certificate`
/// identity `identity`, and whether the Step reads the document through
/// the credential server; `Err` with why when the identity's settings do not
/// satisfy the manifest now.
fn bound_env(
    identity: &CloudIdentity,
    installation: &PluginInstallation,
) -> Result<(Vec<(String, String)>, bool), String> {
    let settings = match identity.service.settings() {
        serde_json::Value::Object(map) => map,
        _ => serde_json::Map::new(),
    };
    let registration = installation
        .manifest
        .step_credential()
        .ok_or_else(|| "it registers no step credential".to_string())?;
    // Without the pattern: the withheld list is read by everyone who can view
    // the Run, and a pattern is text of the plugin's.
    registration
        .check_identity_settings(&settings)
        .map_err(|e| e.reason().to_string())?;
    let env = registration.resolve_env(identity.name.as_str(), &settings)?;
    Ok((env, registration.reads_through_credential_server()))
}

/// [`bound_env`] at a launch or a refresh; `None` after pushing why onto
/// `withheld` when the settings are not accepted.
fn certificate_env(
    identity: &CloudIdentity,
    installation: &PluginInstallation,
    withheld: &mut Vec<Withheld>,
) -> Option<(Vec<(String, String)>, bool)> {
    bound_env(identity, installation)
        .map_err(|why| {
            withheld.push(withheld::cloud_identity(
                Cause::FormNotServed,
                format!(
                    "cloud identity `{}` has settings plugin `{}` does not accept now ({why}), so \
                     this step gets no credential for it",
                    identity.name, installation.name
                ),
            ))
        })
        .ok()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{no_longer_admitted, Occasion};
    use crate::logs::HeldIdentity;
    use scarab_cloud_identity::CloudIdentityForm;
    use scarab_pipeline::SecretRef;

    /// Kills: a reason that calls every credential a token living 10
    /// minutes, and gives fixed causes instead of the refusal's own.
    #[test]
    fn a_step_no_longer_admitted_is_told_which_credential_expires_when() {
        let held = |form| HeldIdentity {
            identity: scarab_engine::MountedIdentity {
                name: "deploy".into(),
                id: "cideploy".into(),
                issued_at: 1_765_440_000,
                // 15 minutes later.
                expires_at: 1_765_440_900,
            },
            form,
        };
        let why = "step `build` uses `lib:acme/build` version 0123456789ab, which an org admin \
                   yanked: broken";
        let document = no_longer_admitted(&held(CloudIdentityForm::Certificate), why);
        assert_eq!(
            document.reason,
            format!(
                "the step's launch checks no longer admit it ({why}), so the credential \
                 document of cloud identity `deploy` is not renewed; it expires at \
                 2025-12-11 08:15:00 UTC"
            )
        );
        let token = no_longer_admitted(&held(CloudIdentityForm::Token), why);
        assert!(
            token
                .reason
                .contains("so the token of cloud identity `deploy`"),
            "{}",
            token.reason
        );
    }

    /// Kills: a secret read as a variable left out of the names a
    /// plugin-bound variable is checked against, which let the identity's
    /// value replace the secret's in the Pod.
    #[test]
    fn a_launch_checks_identity_variables_against_env_and_env_secrets() {
        let names = Vec::new();
        let targets = BTreeMap::new();
        let step_env = vec![("REGION".to_string(), "eu".to_string())];
        let secrets = vec![
            SecretRef::file_and_env("AWS_PROFILE"),
            SecretRef::file("ONLY_A_FILE"),
        ];
        let launch = Occasion::Launch {
            names: &names,
            targets: &targets,
            step_env: &step_env,
            secrets: &secrets,
        };
        assert_eq!(launch.step_env_names(), Some(vec!["REGION", "AWS_PROFILE"]));
        let refresh = Occasion::Refresh {
            held: &[],
            targets: &targets,
        };
        assert_eq!(refresh.step_env_names(), None);
    }
}
