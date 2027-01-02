//! The **org-level Environment** (ADR-0071): a name, a description and —
//! since the full migration (c-full sub-slice c2) — its baseline protection
//! rules and EnvironmentProjectEligibility.
//!
//! This is CONTEXT §4.1's **Environment**. It is named [`OrgEnvironment`]
//! only because the per-Project ADR-0037 struct still owns the name
//! [`Environment`](crate::Environment) as the legacy shape the migration
//! reads; the mechanical rename to `Environment` is sub-slice c3.
//!
//! The two **no longer coexist** for admission: an OrgEnvironment **is** what
//! governs a Deploy Run (`resolve_governance` in the server, through
//! [`EnvironmentGovernanceStore`](crate::EnvironmentGovernanceStore)), and a
//! name with no OrgEnvironment is refused (ADR-0071 §10).

use async_trait::async_trait;
use scarab_identity::{names_a_group, MAX_GROUP_MEMBERS};

use crate::glob_match;

/// The longest OrgEnvironment description, in characters.
pub const MAX_ORG_ENVIRONMENT_DESCRIPTION_CHARS: usize = 1000;

/// The longest OrgEnvironment display name, in characters.
pub const MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS: usize = 200;

/// What a duplicate's display name ends with when the caller gives none.
pub const DUPLICATE_DISPLAY_NAME_SUFFIX: &str = " (copy)";

/// The longest PluginInstallation name: a DNS-1123 label (ADR-0072 names an
/// installation the way Kubernetes names a label).
pub const MAX_INSTALLATION_NAME_CHARS: usize = 63;

/// What an Environment id starts with.
pub const ENVIRONMENT_ID_PREFIX: &str = "en";

/// How many random characters follow [`ENVIRONMENT_ID_PREFIX`]: 24
/// characters of lowercase base32, 120 random bits.
pub const ENVIRONMENT_ID_RANDOM_CHARS: usize = 24;

/// An Environment's id: [`ENVIRONMENT_ID_PREFIX`] and
/// [`ENVIRONMENT_ID_RANDOM_CHARS`] random characters of lowercase base32
/// (`en` + `[a-z2-7]{24}`, 26 ASCII characters).
///
/// Given when the Environment is created and never changed. An Environment
/// deleted and created again under its name gets a new id, so a cloud's
/// trust rule that pins the id (ADR-0090) does not trust the new one. A
/// Duplicate gets a new id too. The id names nothing and cannot be guessed.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EnvironmentId(String);

impl EnvironmentId {
    /// The id for 24 random bytes: each byte's low 5 bits pick one
    /// character of the step key's alphabet, as a cloud identity id's do.
    /// The caller draws the bytes from a CSPRNG (this crate does no I/O);
    /// 256 is a multiple of 32, so a uniform byte gives a uniform character.
    pub fn from_random_bytes(bytes: [u8; ENVIRONMENT_ID_RANDOM_CHARS]) -> Self {
        let random: String = bytes
            .iter()
            .map(|b| scarab_engine::STEP_KEY_ALPHABET[usize::from(b & 31)] as char)
            .collect();
        Self(format!("{ENVIRONMENT_ID_PREFIX}{random}"))
    }

    /// `s` as an id, when it has an id's shape.
    pub fn parse(s: &str) -> Result<Self, OrgEnvironmentError> {
        let shaped = s.strip_prefix(ENVIRONMENT_ID_PREFIX).is_some_and(|random| {
            random.len() == ENVIRONMENT_ID_RANDOM_CHARS
                && random
                    .bytes()
                    .all(|b| scarab_engine::STEP_KEY_ALPHABET.contains(&b))
        });
        if shaped {
            Ok(Self(s.to_string()))
        } else {
            Err(OrgEnvironmentError::Invalid(format!(
                "`{}` is not an environment id: `{ENVIRONMENT_ID_PREFIX}` and \
                 {ENVIRONMENT_ID_RANDOM_CHARS} characters of `a-z` and `2-7`",
                s.escape_debug()
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for EnvironmentId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// An org-level Environment (ADR-0071 §1). Per-Project overlays and privilege
/// grants are not part of it — they belong to one Project each and are read
/// with it only through
/// [`DeployGovernance`](crate::DeployGovernance). See the module docs for why
/// it is not yet called `Environment`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgEnvironment {
    /// Given by the caller of the create and kept from then on:
    /// [`OrgEnvironmentStore::put_org_environment`] uses it only when it
    /// creates the Environment, and a replace keeps the stored one.
    pub id: EnvironmentId,
    pub org: String,
    /// The Environment's name, the key per-Project Environments share
    /// (exact, case-sensitive).
    pub name: String,
    /// What people see in headings, lists and pickers in place of the name
    /// (git-bug d002a0c). `None` shows the name. Editable, unlike the name,
    /// which pipeline YAML refers to from outside Scarab.
    pub display_name: Option<String>,
    /// Free text for people; never interpreted.
    pub description: String,
    /// The baseline protection rules every eligible Project's Deploy Runs
    /// obey (ADR-0071 §1), before any Project's overlay. Written only by an
    /// `EnvironmentGovernanceChange::Baseline`:
    /// [`OrgEnvironmentStore::put_org_environment`] ignores it, so the c-min
    /// whole-Environment replace can never reset it by omission.
    pub protection: EnvironmentProtectionRules,
    /// Which Projects may deploy here (ADR-0071 §2). Written only by an
    /// `EnvironmentGovernanceChange::Eligibility`, for the
    /// same reason; a new Environment starts with none (fail-closed).
    pub eligibility: EnvironmentProjectEligibility,
    /// Unix-ms it was first created. Kept across replaces.
    pub created_at: i64,
    /// Unix-ms it was last written.
    pub updated_at: i64,
    /// The subject of the Principal that last wrote it.
    pub updated_by: String,
}

impl OrgEnvironment {
    /// Check everything the type does not already guarantee: the name rule,
    /// the display name rule, the description length and the eligibility
    /// patterns.
    pub fn validate(&self) -> Result<(), OrgEnvironmentError> {
        validate_org_environment_name(&self.name)?;
        if let Some(display_name) = &self.display_name {
            validate_org_environment_display_name(display_name)?;
        }
        if self.description.chars().count() > MAX_ORG_ENVIRONMENT_DESCRIPTION_CHARS {
            return Err(OrgEnvironmentError::Invalid(format!(
                "description is longer than {MAX_ORG_ENVIRONMENT_DESCRIPTION_CHARS} characters"
            )));
        }
        self.eligibility.validate()
    }

    /// What people see: the display name, or the name when there is none.
    pub fn shown_name(&self) -> &str {
        self.display_name.as_deref().unwrap_or(&self.name)
    }

    /// The entity tag of this Environment as stored: a digest of every
    /// field, so any change to it (its description, its baseline, its
    /// eligibility) gives a different tag. The whole-Environment PUT checks
    /// `If-Match` against it (git-bug 66cce00). Stable within one build;
    /// after an upgrade a client holding an older tag reloads once.
    pub fn etag(&self) -> String {
        // FNV-1a, 64-bit: a change detector, not a security boundary.
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for b in format!("{self:?}").bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        format!("\"{h:016x}\"")
    }
}

/// A display name as a caller sent it, normalised: trimmed, and an empty one
/// read as none (show the name).
pub fn normalize_display_name(display_name: Option<&str>) -> Option<String> {
    display_name
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(str::to_string)
}

/// Invisible characters that change how text around them reads: bidi
/// embeddings, overrides and isolates, zero-width spaces and joiners, the
/// word joiner and its kin, the byte order mark and the soft hyphen. A
/// display name holding one could show as another Environment's name.
fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
    )
}

/// The display name rule: not empty or blank (none is `None`), no control
/// characters, no invisible bidi or zero-width characters, at most
/// [`MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS`].
fn validate_org_environment_display_name(display_name: &str) -> Result<(), OrgEnvironmentError> {
    let invalid = |m: String| Err(OrgEnvironmentError::Invalid(m));
    if display_name.trim().is_empty() {
        return invalid("display name must not be blank; leave it out to show the name".into());
    }
    if display_name.chars().any(char::is_control) {
        return invalid("display name must not contain control characters".into());
    }
    if display_name.chars().any(is_invisible_format_char) {
        return invalid(
            "display name must not contain invisible bidi or zero-width characters".into(),
        );
    }
    if display_name.chars().count() > MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS {
        return invalid(format!(
            "display name is longer than {MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS} characters"
        ));
    }
    Ok(())
}

/// The display name of an Environment a Duplicate creates: one that passed
/// the display name rule. Reads as the text it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrgEnvironmentDisplayName(String);

impl OrgEnvironmentDisplayName {
    /// What a duplicate of `source` shows. `sent` is the display name the
    /// caller asked for, normalised as [`normalize_display_name`] does; with
    /// none it is what `source` shows plus
    /// [`DUPLICATE_DISPLAY_NAME_SUFFIX`], cut so the whole stays within
    /// [`MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS`]. Either is refused
    /// ([`OrgEnvironmentError::Invalid`]) when it breaks the display name
    /// rule.
    pub fn for_duplicate(
        sent: Option<&str>,
        source: &OrgEnvironment,
    ) -> Result<Self, OrgEnvironmentError> {
        let display_name = normalize_display_name(sent).unwrap_or_else(|| {
            let room = MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS
                - DUPLICATE_DISPLAY_NAME_SUFFIX.chars().count();
            let shown: String = source.shown_name().chars().take(room).collect();
            format!("{shown}{DUPLICATE_DISPLAY_NAME_SUFFIX}")
        });
        validate_org_environment_display_name(&display_name)?;
        Ok(Self(display_name))
    }
}

impl std::ops::Deref for OrgEnvironmentDisplayName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for OrgEnvironmentDisplayName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// What a whole-Environment write requires of the stored Environment
/// (git-bug 66cce00): HTTP's `If-None-Match: *` and `If-Match`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WritePrecondition {
    /// No requirement: create or replace.
    Any,
    /// Create only: no Environment by that name may exist.
    Absent,
    /// Replace only: the stored Environment's [`OrgEnvironment::etag`] is
    /// one of these (HTTP `If-Match`, strong comparison). `*` matches any
    /// stored Environment; a weak tag (`W/"…"`) never matches.
    Matches(Vec<String>),
}

impl WritePrecondition {
    /// Does it hold for a stored value whose entity tag is `current`
    /// (`None`: nothing is stored)?
    pub fn holds(&self, current: Option<&str>) -> bool {
        match (self, current) {
            (Self::Any, _) => true,
            (Self::Absent, current) => current.is_none(),
            (Self::Matches(tags), Some(current)) => tags.iter().any(|t| t == "*" || t == current),
            (Self::Matches(_), None) => false,
        }
    }
}

/// The OrgEnvironment name rule: non-empty, no control characters, and not
/// `.` or `..`. Nothing else — no length cap, and `/` and whitespace are
/// allowed — because a pipeline's `environment:` and a per-Project
/// Environment's name only have to be non-empty today, and every such name
/// must be registrable here or the full migration (which merges them by
/// name, ADR-0071 §10) would strand it. The one exception is `.` / `..`:
/// a client normalises those path segments away, so an Environment so named
/// could be created but never addressed again.
fn validate_org_environment_name(name: &str) -> Result<(), OrgEnvironmentError> {
    let invalid = |m: String| Err(OrgEnvironmentError::Invalid(m));
    if name.is_empty() {
        return invalid("environment name must not be empty".into());
    }
    if name == "." || name == ".." {
        return invalid(format!("environment name must not be `{name}`"));
    }
    if name.chars().any(char::is_control) {
        return invalid(format!(
            "environment name `{}` must not contain control characters",
            name.escape_debug()
        ));
    }
    Ok(())
}

/// The name a new Environment may not take: `none`. A cloud identity's
/// credential names the Environment as `none` in a Run with no
/// Environment, so an Environment of that name would read like one. Checked when an
/// Environment is created (a PUT of a name that does not exist, or a
/// Duplicate), not on later writes, so an Environment created before the
/// rule can still be edited and deleted.
pub const RESERVED_ORG_ENVIRONMENT_NAME: &str = "none";

/// A name a new Environment may take: one that passed the name rule and is
/// not [`RESERVED_ORG_ENVIRONMENT_NAME`]. What a create checks and what a
/// Duplicate names its copy. Reads as the text it holds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewOrgEnvironmentName(String);

impl NewOrgEnvironmentName {
    /// `name` as a new Environment's name, or
    /// [`OrgEnvironmentError::Invalid`]: the name rule first, then the
    /// reserved name.
    pub fn parse(name: &str) -> Result<Self, OrgEnvironmentError> {
        validate_org_environment_name(name)?;
        if name == RESERVED_ORG_ENVIRONMENT_NAME {
            return Err(OrgEnvironmentError::Invalid(format!(
                "environment name `{name}` is reserved: a step's cloud identity names the \
                 Environment as `{name}` in a run with no Environment"
            )));
        }
        Ok(Self(name.to_string()))
    }
}

impl std::ops::Deref for NewOrgEnvironmentName {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for NewOrgEnvironmentName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Errors from [`OrgEnvironment`] validation and the [`OrgEnvironmentStore`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OrgEnvironmentError {
    /// The OrgEnvironment (or one of its parts) breaks a rule; nothing was
    /// stored.
    #[error("{0}")]
    Invalid(String),
    /// No Environment by that name exists in the Org (ADR-0071): refused by
    /// a governance write that names one. Nothing was stored.
    #[error("org `{org}` has no environment `{environment}`")]
    NotFound { org: String, environment: String },
    /// The Environment is still referenced — Projects hold overlays or
    /// privilege grants in it (ADR-0071 §3, §8) — so it cannot be deleted.
    /// Nothing changed.
    #[error("{0}")]
    InUse(String),
    /// A governance change found the stored value changed since the
    /// caller read it (ADR-0073 §3 optimistic concurrency). Nothing was
    /// stored; the caller reloads and decides again.
    #[error("{0}")]
    Conflict(String),
    /// A [`WritePrecondition`] did not hold: the Environment exists (create
    /// only), or is gone or changed since the caller read it. Nothing was
    /// stored.
    #[error("{0}")]
    PreconditionFailed(String),
    /// The Helm chart owns the Environment (ADR-0101 §1): nobody changes it
    /// here. Nothing was stored.
    #[error(
        "environment `{0}` is managed by configuration: change it in the values of the \
         Helm chart"
    )]
    OwnedByChart(String),
    /// The backing store failed, or held a row this binary cannot read.
    #[error("org environment store: {0}")]
    Store(String),
}

impl OrgEnvironmentError {
    /// The [`Conflict`](Self::Conflict) every store answers when a
    /// governance change lost to a concurrent one.
    pub fn changed_concurrently() -> Self {
        Self::Conflict("changed concurrently; reload and retry".into())
    }

    /// The [`Conflict`](Self::Conflict) a duplicate answers when its new
    /// name is taken.
    pub fn already_exists(org: &str, name: &str) -> Self {
        Self::Conflict(format!("org `{org}` already has an environment `{name}`"))
    }
}

/// Durable store for OrgEnvironments, keyed by `(org, name)`.
#[async_trait]
pub trait OrgEnvironmentStore: Send + Sync {
    /// Create `env`, or replace the one with its `(org, name)` — its display
    /// name and description. On a replace the stored `id` and `created_at`
    /// are kept and `env.id` and `env.created_at` ignored. `env.protection` and `env.eligibility` are
    /// **ignored** too: a new Environment starts permissive and with no
    /// eligible Project, a replace keeps what is stored, and the returned
    /// value carries the stored ones (they have their own writes on
    /// [`EnvironmentGovernanceStore`](crate::EnvironmentGovernanceStore)).
    /// Refuses an invalid `env` ([`OrgEnvironmentError::Invalid`]); nothing
    /// changes then. Returns the OrgEnvironment as stored.
    async fn put_org_environment(
        &self,
        env: &OrgEnvironment,
    ) -> Result<OrgEnvironment, OrgEnvironmentError> {
        self.put_org_environment_if(env, &WritePrecondition::Any)
            .await
    }

    /// [`put_org_environment`](Self::put_org_environment), only while
    /// `precondition` holds, checked and written atomically. A failed check
    /// is [`OrgEnvironmentError::PreconditionFailed`]; nothing changes then.
    async fn put_org_environment_if(
        &self,
        env: &OrgEnvironment,
        precondition: &WritePrecondition,
    ) -> Result<OrgEnvironment, OrgEnvironmentError>;

    /// One OrgEnvironment.
    async fn get_org_environment(
        &self,
        org: &str,
        name: &str,
    ) -> Result<Option<OrgEnvironment>, OrgEnvironmentError>;

    /// Every OrgEnvironment in `org`, by name.
    async fn list_org_environments(
        &self,
        org: &str,
    ) -> Result<Vec<OrgEnvironment>, OrgEnvironmentError>;

    /// Remove an OrgEnvironment and its eligibility. `false` if there was
    /// none. Refused with [`OrgEnvironmentError::InUse`] while any Project
    /// holds an overlay or privilege grant in it.
    async fn delete_org_environment(
        &self,
        org: &str,
        name: &str,
    ) -> Result<bool, OrgEnvironmentError>;
}

/// The protection rules an Environment's admin sets as its **baseline**, and
/// the shape a Project's [`EnvironmentProjectOverlay`](crate::EnvironmentProjectOverlay) tightens it with
/// (ADR-0071 §1, §3). The same four rules either way, so a baseline and an
/// overlay can be compared field by field.
///
/// [`Default`] is the **permissive** rule set — no approvers, any ref, no
/// timer, no reason — which is what the migration gives
/// every Environment it creates (ADR-0071 §10 step 1) and what an overlay that
/// tightens nothing holds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EnvironmentProtectionRules {
    /// Principals who approve a deploy. Every one must approve (AND) unless
    /// the baseline's
    /// [`ApprovalGateRules::required_approvals`] says how many.
    pub approvers: Vec<String>,
    /// Ref globs (`*` wildcards) a deploy's symbolic ref must match. Empty
    /// means **any** ref — which is why two layers are never intersected
    /// (see [`AllowedRefConstraint`](crate::AllowedRefConstraint)).
    pub allowed_refs: Vec<String>,
    /// A minimum wait (seconds) on the Environment approval gate, counted
    /// on the gate's own wait clock (ADR-0078 §4). It applies only with
    /// approvers: an Environment with none ignores it.
    pub wait_timer_s: u32,
    /// A human dispatch (`manual`/`api`) must carry a reason (ADR-0057 §3).
    pub require_reason: bool,
    /// The Environment approval gate's settings (ADR-0078 §3). **Baseline
    /// only**: an overlay holds the default here, stores nothing for it, and
    /// [`effective_protection`](crate::effective_protection) reads the baseline's alone.
    pub approval_gate: ApprovalGateRules,
}

/// The default maximum approval age, in seconds: 24 hours (ADR-0078 §3).
pub const DEFAULT_MAX_APPROVAL_AGE_S: u32 = 24 * 60 * 60;

/// What an Environment with approvers does at Run creation when a Step that
/// uses its authority has no `manual` gate upstream (ADR-0078 §3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum MissingGateMode {
    /// Add one Environment approval gate to the Run (the default).
    #[default]
    Add,
    /// Refuse the Run, naming the Steps and the YAML to add.
    Refuse,
}

impl MissingGateMode {
    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Add => "add",
            Self::Refuse => "refuse",
        }
    }

    /// The mode a wire or column name names; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "add" => Some(Self::Add),
            "refuse" => Some(Self::Refuse),
            _ => None,
        }
    }
}

/// Whether a newer Run of a `replace-waiting` concurrency group may replace
/// a Run of this Environment that has not reached its commit point
/// (ADR-0092 §3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ReplaceWaitingRuns {
    /// It may (the default).
    #[default]
    Allow,
    /// It may not: the newer Run waits, as under `queue`.
    Refuse,
}

impl ReplaceWaitingRuns {
    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Refuse => "refuse",
        }
    }

    /// The setting a wire or column name names; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "allow" => Some(Self::Allow),
            "refuse" => Some(Self::Refuse),
            _ => None,
        }
    }
}

/// Whether whoever asked for a Run counts as an approver of its Environment
/// approval gates (ADR 0112 §1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SelfApproval {
    /// They count like any other approver (the default).
    #[default]
    Allow,
    /// Their approval does not count ([`AskedBy`](crate::AskedBy)).
    Refuse,
}

impl SelfApproval {
    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Refuse => "refuse",
        }
    }

    /// The setting a wire or column name names; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "allow" => Some(Self::Allow),
            "refuse" => Some(Self::Refuse),
            _ => None,
        }
    }
}

/// What a Run needs when somebody asked for it and Scarab does not know who,
/// where self-approval is refused (ADR 0112 §2). Any one approver may be them.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum UnknownStarter {
    /// At least two different people approve, so one of them is somebody else
    /// (the default).
    #[default]
    TwoApprovals,
    /// The approvals the Environment asks for anyway.
    UsualApprovals,
}

impl UnknownStarter {
    /// The wire and column name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TwoApprovals => "two_approvals",
            Self::UsualApprovals => "usual_approvals",
        }
    }

    /// The setting a wire or column name names; `None` for anything else.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "two_approvals" => Some(Self::TwoApprovals),
            "usual_approvals" => Some(Self::UsualApprovals),
            _ => None,
        }
    }
}

/// An Environment's settings for its **Environment approval gate**
/// (ADR-0078 §3), and for the Runs waiting at it (ADR-0092 §3), set on the
/// baseline only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalGateRules {
    /// Add a gate, or refuse the Run, when an authority Step has no
    /// `manual` gate upstream.
    pub missing_gate: MissingGateMode,
    /// The expiry (seconds) of the gate the Environment adds; `None` waits
    /// until someone approves or rejects it. An authored gate keeps its own.
    pub added_gate_expiry_s: Option<u32>,
    /// How many of the baseline's approvers must approve; `None` means every
    /// one of them (the rule before ADR-0078). A Project overlay's approvers
    /// are always each required, so an overlay still only tightens.
    pub required_approvals: Option<u32>,
    /// The longest (seconds) an approval stays good for: a Step launched
    /// later than this after its approval gate released is refused.
    pub max_approval_age_s: u32,
    /// Whether a newer Run of a `replace-waiting` group may replace a Run of
    /// this Environment before its commit point (ADR-0092 §3).
    pub replace_waiting_runs: ReplaceWaitingRuns,
    /// Whether whoever asked for a Run may approve it (ADR 0112 §1).
    pub self_approval: SelfApproval,
    /// What a Run with an unknown starter needs (ADR 0112 §2). Read only
    /// where `self_approval` refuses.
    pub unknown_starter: UnknownStarter,
}

impl Default for ApprovalGateRules {
    fn default() -> Self {
        Self {
            missing_gate: MissingGateMode::Add,
            added_gate_expiry_s: None,
            required_approvals: None,
            max_approval_age_s: DEFAULT_MAX_APPROVAL_AGE_S,
            replace_waiting_runs: ReplaceWaitingRuns::Allow,
            self_approval: SelfApproval::Allow,
            unknown_starter: UnknownStarter::TwoApprovals,
        }
    }
}

impl ApprovalGateRules {
    /// Check the settings against the baseline's `approvers`: a count of at
    /// least one and at most the number of approvers, and a non-zero expiry
    /// and maximum age. A list that names a member group may ask for more
    /// people than it has entries, up to the most its groups may hold.
    pub fn validate(&self, approvers: &[String]) -> Result<(), OrgEnvironmentError> {
        let invalid = |m: String| Err(OrgEnvironmentError::Invalid(m));
        if let Some(n) = self.required_approvals {
            if n == 0 {
                return invalid("required approvals must be at least 1".into());
            }
            let groups = approvers.iter().filter(|a| names_a_group(a)).count();
            let people = approvers.len() - groups;
            if n as usize > people + groups * MAX_GROUP_MEMBERS {
                return invalid(format!(
                    "required approvals is {n}, but the baseline lists {} approver(s)",
                    approvers.len()
                ));
            }
        }
        if self.added_gate_expiry_s == Some(0) {
            return invalid("the added gate's expiry must be at least 1 second".into());
        }
        if self.max_approval_age_s == 0 {
            return invalid("the maximum approval age must be at least 1 second".into());
        }
        Ok(())
    }
}

/// Which Projects an Environment admits Deploy Runs from (ADR-0071 §2).
/// Owned by the Environment, never the Project: the YAML's `environment:`
/// is the request, this is the authority.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvironmentProjectEligibility {
    /// Every Project in the Org — what the migration gives a name that was
    /// only ever referenced, never defined (ADR-0071 §10 step 6).
    AllProjects,
    /// Exactly the Projects matching one of these name globs (`*`
    /// wildcards). An **empty list admits no Project**: a list is never read
    /// as "unrestricted", unlike an empty `allowed_refs`, because eligibility
    /// starts closed (ADR-0071 §2).
    Projects(Vec<String>),
}

impl Default for EnvironmentProjectEligibility {
    /// A new Environment is **fail-closed**: no eligible Project until an
    /// admin names one (ADR-0071 §2).
    fn default() -> Self {
        Self::Projects(Vec::new())
    }
}

impl EnvironmentProjectEligibility {
    /// Whether `project` may run Deploy Runs into this Environment.
    ///
    /// A pattern matches a Project name **ignoring ASCII case**
    /// ([`project_name_key`](scarab_forge::project_name_key), the rule every
    /// Project-keyed lookup uses). Project names keep the case the forge
    /// reported, and GitHub and Forgejo both treat a repository name
    /// case-insensitively, so `Web*` admits `web-api`. A pattern is matched as stored: a row written before
    /// patterns were trimmed on write is not trimmed here, so it admits no
    /// Project it did not admit before.
    pub fn admits(&self, project: &str) -> bool {
        match self {
            Self::AllProjects => true,
            Self::Projects(patterns) => {
                let project = scarab_forge::project_name_key(project);
                patterns
                    .iter()
                    .any(|p| glob_match(&scarab_forge::project_name_key(p), &project))
            }
        }
    }

    /// The eligibility as a write stores it: each pattern trimmed of
    /// surrounding whitespace. Case is kept, as the admin typed it;
    /// [`admits`](Self::admits) ignores it.
    pub(crate) fn normalized(&self) -> Self {
        match self {
            Self::AllProjects => Self::AllProjects,
            Self::Projects(patterns) => {
                Self::Projects(patterns.iter().map(|p| p.trim().to_string()).collect())
            }
        }
    }

    /// Shape-check the project patterns as a write stores them (trimmed):
    /// not empty, no control characters, not only `*` (that is
    /// [`AllProjects`](Self::AllProjects)), and none listed twice once
    /// trimmed and compared ignoring ASCII case. An empty pattern matches no
    /// Project name, so it is refused as a typo rather than kept as a row
    /// that silently does nothing.
    ///
    /// Applies on write only. A row stored before a rule existed still
    /// reads, and still matches as stored.
    pub(crate) fn validate(&self) -> Result<(), OrgEnvironmentError> {
        let Self::Projects(patterns) = self else {
            return Ok(());
        };
        let mut seen = std::collections::BTreeSet::new();
        for pattern in patterns {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                return Err(OrgEnvironmentError::Invalid(
                    "an eligible project pattern must not be empty".into(),
                ));
            }
            if pattern.chars().any(char::is_control) {
                return Err(OrgEnvironmentError::Invalid(format!(
                    "eligible project pattern `{}` must not contain control characters",
                    pattern.escape_debug()
                )));
            }
            if pattern.chars().all(|c| c == '*') {
                return Err(OrgEnvironmentError::Invalid(format!(
                    "eligible project pattern `{pattern}` admits every project: set \
                     `all_projects` instead (\"Every project\" on the Environment's page)"
                )));
            }
            if !seen.insert(pattern.to_ascii_lowercase()) {
                return Err(OrgEnvironmentError::Invalid(format!(
                    "eligible project pattern `{pattern}` is listed twice (case is ignored)"
                )));
            }
        }
        Ok(())
    }
}

/// An eligibility as a write stores it: each pattern trimmed, and the list
/// checked by the write rules. [`parse`](Self::parse) is the only way to make
/// one, so a store that takes one stores it as it is.
///
/// Separate from [`EnvironmentProjectEligibility`], which is also what a
/// store reads back: a row stored before a rule existed still reads, and
/// still matches as stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEnvironmentProjectEligibility(EnvironmentProjectEligibility);

impl NewEnvironmentProjectEligibility {
    /// `raw` as a write stores it, or [`OrgEnvironmentError::Invalid`]: its
    /// patterns trimmed, then checked (not empty, no control characters, not
    /// only `*`, none listed twice ignoring ASCII case).
    pub fn parse(raw: EnvironmentProjectEligibility) -> Result<Self, OrgEnvironmentError> {
        let eligibility = raw.normalized();
        eligibility.validate()?;
        Ok(Self(eligibility))
    }
}

impl std::ops::Deref for NewEnvironmentProjectEligibility {
    type Target = EnvironmentProjectEligibility;
    fn deref(&self) -> &EnvironmentProjectEligibility {
        &self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env(name: &str) -> OrgEnvironment {
        OrgEnvironment {
            id: EnvironmentId::from_random_bytes([0; ENVIRONMENT_ID_RANDOM_CHARS]),
            org: "acme".into(),
            name: name.into(),
            display_name: None,
            description: String::new(),
            protection: EnvironmentProtectionRules::default(),
            eligibility: EnvironmentProjectEligibility::default(),
            created_at: 0,
            updated_at: 0,
            updated_by: "amy".into(),
        }
    }

    /// A count may exceed the number of entries only when a group is one of
    /// them.
    #[test]
    fn a_count_above_the_entries_takes_a_group() {
        let asks = |n| ApprovalGateRules {
            required_approvals: Some(n),
            ..Default::default()
        };
        let (people, group) = (["amy".to_string()], ["amy".to_string(), "~g_1".into()]);
        assert!(asks(1).validate(&people).is_ok());
        assert!(asks(2).validate(&people).is_err());
        assert!(asks(3).validate(&group).is_ok());
        assert!(asks(502).validate(&group).is_err());
        assert!(asks(0).validate(&group).is_err());
    }

    /// An id is the prefix and 24 base32 characters; anything else is
    /// refused. Kills: a parser that accepts `none` (the claim a Step with
    /// no Environment gets) or characters outside `[a-z0-9]`, which a
    /// certificate OU and a token claim carry.
    #[test]
    fn an_environment_id_is_the_prefix_and_24_base32_characters() {
        let id = EnvironmentId::from_random_bytes([255; ENVIRONMENT_ID_RANDOM_CHARS]);
        assert_eq!(id.as_str(), format!("en{}", "7".repeat(24)));
        assert_eq!(EnvironmentId::parse(id.as_str()).unwrap(), id);
        for bad in [
            "",
            "none",
            "en",
            &format!("en{}", "a".repeat(23)),
            &format!("en{}", "a".repeat(25)),
            &format!("ci{}", "a".repeat(24)),
            &format!("en{}1", "a".repeat(23)),
            &format!("en{}A", "a".repeat(23)),
        ] {
            assert!(EnvironmentId::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn name_rule_admits_every_name_a_pipeline_can_deploy_to() {
        let long = "x".repeat(500);
        for name in [
            "prod",
            "Prod-EU",
            "staging_2",
            "prod.eu-west-1",
            "ünïcode",
            "a",
            "Production EU",
            "prod/eu",
            " prod",
            "...",
            ".prod",
            long.as_str(),
        ] {
            assert_eq!(env(name).validate(), Ok(()), "{name}");
        }
    }

    #[test]
    fn name_rule_refuses_empty_dot_segments_and_control_characters() {
        for name in ["", ".", "..", "prod\t", "prod\n", "prod\u{0}", "prod\u{7f}"] {
            assert!(
                matches!(env(name).validate(), Err(OrgEnvironmentError::Invalid(_))),
                "{name:?}"
            );
        }
    }

    #[test]
    fn display_name_rule_and_normalisation() {
        let mut e = env("prod");
        e.display_name = Some("Production (EU)".into());
        assert_eq!(e.validate(), Ok(()));
        assert_eq!(e.shown_name(), "Production (EU)");
        for bad in [
            "",
            "   ",
            "Prod\n",
            "Prod\u{202E}",
            "Pro\u{200B}d",
            "\u{2066}prod\u{2069}",
            &"d".repeat(MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS + 1),
        ] {
            e.display_name = Some(bad.to_string());
            assert!(
                matches!(e.validate(), Err(OrgEnvironmentError::Invalid(_))),
                "{bad:?}"
            );
        }
        e.display_name = None;
        assert_eq!(e.shown_name(), "prod");
        assert_eq!(normalize_display_name(Some("  ")), None);
        assert_eq!(normalize_display_name(Some(" EU ")), Some("EU".into()));
        assert_eq!(normalize_display_name(None), None);
    }

    #[test]
    fn a_duplicate_is_named_after_what_its_source_shows() {
        let shown = |sent: Option<&str>, source: &OrgEnvironment| {
            OrgEnvironmentDisplayName::for_duplicate(sent, source).map(|d| d.to_string())
        };
        let mut e = env("prod");
        assert_eq!(shown(None, &e), Ok("prod (copy)".into()));
        // A blank one is none.
        assert_eq!(shown(Some("  "), &e), Ok("prod (copy)".into()));
        assert_eq!(shown(Some(" EU "), &e), Ok("EU".into()));
        assert!(matches!(
            shown(Some("a\u{202E}b"), &e),
            Err(OrgEnvironmentError::Invalid(_))
        ));
        e.display_name = Some("Production".into());
        assert_eq!(shown(None, &e), Ok("Production (copy)".into()));
        e.display_name = Some("p".repeat(MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS));
        let long = shown(None, &e).unwrap();
        assert_eq!(long.chars().count(), MAX_ORG_ENVIRONMENT_DISPLAY_NAME_CHARS);
        assert!(long.ends_with(" (copy)"));
    }

    #[test]
    fn a_new_name_passes_the_name_rule_and_is_not_reserved() {
        assert_eq!(
            &*NewOrgEnvironmentName::parse("prod/eu").unwrap(),
            "prod/eu"
        );
        for bad in ["", "..", RESERVED_ORG_ENVIRONMENT_NAME] {
            assert!(
                matches!(
                    NewOrgEnvironmentName::parse(bad),
                    Err(OrgEnvironmentError::Invalid(_))
                ),
                "{bad}"
            );
        }
    }

    #[test]
    fn description_is_bounded() {
        let mut e = env("prod");
        e.description = "d".repeat(MAX_ORG_ENVIRONMENT_DESCRIPTION_CHARS);
        assert_eq!(e.validate(), Ok(()));
        e.description.push('d');
        assert!(matches!(e.validate(), Err(OrgEnvironmentError::Invalid(_))));
    }
}
