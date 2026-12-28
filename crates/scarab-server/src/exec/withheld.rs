//! The launch side of "no silent downgrades" (git-bug 869e9e3): a launch
//! that gives a Step less than its Pipeline declares logs a warning naming
//! the Run, the Step and the reason, and, when the decision rests on state
//! read at that moment, records it on the Run's event log
//! ([`scarab_engine::withheld`]). A decision the stored Run already says is
//! derived when the Run is read, from the functions here that start with
//! `stored_`, so the Run page and the log say the same thing.
//!
//! Only notices: nothing here refuses or fails a launch. A record that cannot
//! be written is logged and the launch goes on.
//!
//! [`GivenLog`] is the other side: what each launch gives a Step, by name. A
//! launch whose record cannot be written fails, so that no Step holds a
//! credential nothing says it was given.

use std::collections::HashMap;
use std::sync::Mutex;

use scarab_engine::{
    Db, DeployContext, EventKind, ExecError, StepCredentials, StepRun, StepSpec, StepWithheld,
    Timestamp, Withheld, WithheldCause as Cause, WithheldKind as Kind, WithheldLog, EVENT_VERSION,
};

/// The most launches [`GivenLog`] remembers the record of.
const MAX_REMEMBERED: usize = 1024;

/// Records what each launch gives a Step ([`StepCredentials`]) on the Run's
/// event log: one insert, and nothing read. A launch the backend refuses is
/// tried again for the same Attempt, so it remembers what it recorded until
/// the launch succeeds and does not write the same again. Another server, or
/// this one after a restart, may: a reader takes the last of an Attempt.
#[derive(Default)]
pub(crate) struct GivenLog(Mutex<HashMap<(String, String, String), StepCredentials>>);

impl GivenLog {
    fn key(step: &StepRun, given: &StepCredentials) -> (String, String, String) {
        (
            step.run.0.clone(),
            given.step.clone(),
            given.attempt.clone(),
        )
    }

    /// Record what the launch copy `spec` gives `step`, before the backend
    /// starts it. Nothing when it gives no credential. The record to hand
    /// [`launched`](Self::launched).
    pub(crate) async fn record(
        &self,
        db: &dyn Db,
        step: &StepRun,
        spec: &StepSpec,
        at: Timestamp,
    ) -> Result<Option<StepCredentials>, ExecError> {
        let Some(given) = spec.credentials_given(step) else {
            return Ok(None);
        };
        let key = Self::key(step, &given);
        if self.remembered().get(&key) == Some(&given) {
            return Ok(Some(given));
        }
        db.append_event(&EventKind {
            version: EVENT_VERSION,
            run: step.run.clone(),
            kind: given.payload(),
            at,
        })
        .await
        .map_err(|e| {
            ExecError::Other(format!(
                "recording the credentials this launch gives the step failed: {e}"
            ))
        })?;
        let mut remembered = self.remembered();
        if remembered.len() >= MAX_REMEMBERED {
            remembered.clear();
        }
        remembered.insert(key, given.clone());
        Ok(Some(given))
    }

    /// The launch that `given` was recorded for succeeded: nothing tries it
    /// again.
    pub(crate) fn launched(&self, step: &StepRun, given: Option<&StepCredentials>) {
        if let Some(given) = given {
            self.remembered().remove(&Self::key(step, given));
        }
    }

    fn remembered(
        &self,
    ) -> std::sync::MutexGuard<'_, HashMap<(String, String, String), StepCredentials>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The number of the Attempt being launched, from 1. The `StepRun` a launch
/// receives carries only that Attempt (the scheduler rebuilds it fenced to
/// the one it launches), so its id says which it is, not the list's length.
pub(crate) fn attempt_number(step: &StepRun) -> u32 {
    step.current_attempt()
        .and_then(|a| a.id.number())
        .unwrap_or(step.attempts.len() as u32)
}

/// Log that `step` launches with `w`: a warning naming the Run, the Step
/// and the reason, never a value.
fn log(step: &StepRun, w: &Withheld) {
    tracing::warn!(
        run = %step.run.0,
        step = %step.step.0,
        attempt = attempt_number(step),
        kind = %w.kind,
        cause = %w.cause,
        reason = %w.reason,
        "the step launches with less than its pipeline declares"
    );
}

/// Warn of `w`, a decision the stored Run says, once per Step: at its first
/// Attempt, not again at each retry.
pub(crate) fn warn(step: &StepRun, w: &Withheld) {
    if attempt_number(step) == 1 {
        log(step, w);
    }
}

/// Record each of `items` for the Attempt `step` launches, on the Run's event
/// log in `db`, and warn of it: at the first Attempt, or at each one for a
/// cause that can differ between Attempts. A record already in the log (a
/// redelivered launch of the same Attempt) is neither written nor logged
/// again. Best effort: a failed read or write is logged, and the launch goes
/// on. With no `db`, it only warns.
pub(crate) async fn record(
    db: Option<&dyn Db>,
    step: &StepRun,
    items: Vec<Withheld>,
    at: Timestamp,
) {
    let attempt = step.current_attempt().map(|a| a.id.clone());
    let (Some(db), Some(attempt)) = (db, attempt) else {
        for w in &items {
            warn(step, w);
        }
        return;
    };
    let records = items
        .into_iter()
        .map(|withheld| StepWithheld {
            step: step.step.clone(),
            attempt: attempt.clone(),
            withheld,
        })
        .collect();
    for r in scarab_engine::withheld::record(db, &step.run, records, at).await {
        let per_attempt = r
            .withheld
            .known_cause()
            .is_some_and(|c| c.varies_by_attempt());
        if per_attempt {
            log(step, &r.withheld);
        } else {
            warn(step, &r.withheld);
        }
    }
}

/// Backticked names, comma-separated.
fn names<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    names
        .into_iter()
        .map(|n| format!("`{n}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The secrets a Step with stored `spec` gets none of, in a Run with deploy
/// context `ctx`: all it declares, when the Run is fork code (locked out of
/// its Environment), or names no Environment. Run creation refuses the
/// second (flow audit S2); a Run created before that refusal still launches
/// such a Step, without its secrets, and says so.
pub(crate) fn stored_secrets(spec: &StepSpec, ctx: Option<&DeployContext>) -> Option<Withheld> {
    if spec.secrets.is_empty() {
        return None;
    }
    let declared = names(spec.secrets.iter().map(|s| s.name.as_str()));
    match ctx {
        Some(ctx) if ctx.locked_out => Some(Withheld::new(
            Kind::Secrets,
            Cause::ForkCode,
            format!(
                "the run is treated as code from a fork, so this step gets none of the secrets it \
                 declares: {declared}"
            ),
        )),
        Some(_) => None,
        None => Some(Withheld::new(
            Kind::Secrets,
            Cause::NoEnvironment,
            format!(
                "the run names no Environment, and only a run an Environment governs is given \
                 secrets, so this step gets none of the secrets it declares: {declared}"
            ),
        )),
    }
}

/// A `forge_token: write` Step given `read`: its stored config is locked to
/// read (fork code), and `asked` (from the stored Pipeline) is `write`.
pub(crate) fn stored_forge_token(
    spec: &StepSpec,
    asked: Option<scarab_pipeline::ForgeToken>,
) -> Option<Withheld> {
    let config = spec.forge_token.as_ref()?;
    (config.read_only && asked == Some(scarab_pipeline::ForgeToken::Write)).then(|| {
        Withheld::new(
            Kind::ForgeToken,
            Cause::ForkCode,
            "the run is treated as code from a fork, so this step's `forge_token: write` gives \
             read access only; a push from it fails",
        )
    })
}

/// A `registry_auth` Step its stored `config` gives no credential at any
/// launch: fork code, or a Step no trusted library defines. The second is a
/// Step from a library the org did not trust with the registry credential
/// when the Run was created, or, in a Run created before Run creation
/// refused it (flow audit R2), the repository's own Step, which
/// `written_by_repository` says ([`written_by_repository`] of the stored
/// Pipeline's Step). The two are told apart: the repository's own Step has
/// no library to blame. `identities` are the cloud identities the Step holds
/// ([`held_identities`]).
pub(crate) fn stored_registry_credential(
    config: &scarab_engine::RegistryAuthConfig,
    written_by_repository: bool,
    identities: &[&str],
) -> Option<Withheld> {
    if config.locked_out {
        return Some(registry_fork_code());
    }
    if config.library.is_some() {
        return None;
    }
    Some(NoRegistryCredential::stored(written_by_repository).withheld(identities))
}

/// A `registry_auth` Step that gets no registry credential, and why. What
/// follows from it depends on the cloud identities the Step holds: with none,
/// a push from it fails; with one, the Step asks with that instead.
pub(crate) struct NoRegistryCredential {
    cause: Cause,
    why: String,
    /// The stored Run says it, so the launch only logs it.
    stored: bool,
}

impl NoRegistryCredential {
    /// Decided from state read at the launch, for `cause`; `why` is the
    /// start of the sentence, with no full stop.
    pub(crate) fn at_launch(cause: Cause, why: impl Into<String>) -> Self {
        Self {
            cause,
            why: why.into(),
            stored: false,
        }
    }

    /// A Step stored with no library: see [`stored_registry_credential`].
    pub(crate) fn stored(written_by_repository: bool) -> Self {
        let why = if written_by_repository {
            "this step is written in the repository (in the Pipeline file or a `file:` \
             library), and such a step never gets the registry credential"
        } else {
            "this step's library is not one the org trusts with the registry credential, so it \
             gets none"
        };
        Self {
            cause: Cause::NotTrusted,
            why: why.to_string(),
            stored: true,
        }
    }

    fn withheld(&self, identities: &[&str]) -> Withheld {
        let then = match identities {
            [] => "a push from it fails at the registry".to_string(),
            [one] => format!("it asks with its cloud identity `{one}` instead"),
            many => format!(
                "it asks with its cloud identities {} instead",
                names(many.iter().copied())
            ),
        };
        registry(self.cause, format!("{}; {then}", self.why))
    }

    /// Tell `step`, which holds no cloud identity: onto `items`, which the
    /// launch records, or only logged when the stored Run says it.
    pub(crate) fn tell(&self, step: &StepRun, items: &mut Vec<Withheld>) {
        self.tell_holding(step, &[], items);
    }

    fn tell_holding(&self, step: &StepRun, identities: &[&str], items: &mut Vec<Withheld>) {
        let w = self.withheld(identities);
        if self.stored {
            warn(step, &w);
        } else {
            items.push(w);
        }
    }

    /// Tell `step`, which was stored with cloud identities `asked`, once it
    /// has launched: that launch recorded the ones it did not give. One more
    /// read of the Run's event log; when it fails, the Step counts as holding
    /// all of them.
    pub(crate) async fn tell_launched(
        &self,
        db: Option<&dyn Db>,
        step: &StepRun,
        asked: &[String],
        at: Timestamp,
    ) {
        if self.stored && attempt_number(step) != 1 {
            return;
        }
        let events = match db {
            Some(db) => db.events(&step.run).await.unwrap_or_else(|e| {
                tracing::warn!(run = %step.run.0, error = %e, "reading which cloud identities a step was launched without failed");
                Vec::new()
            }),
            None => Vec::new(),
        };
        let log = WithheldLog::from_events(&events);
        let not_given = step
            .current_attempt()
            .map(|a| log.of_attempt(&step.step, &a.id))
            .unwrap_or_default();
        let mut items = Vec::new();
        self.tell_holding(step, &held_identities(asked, not_given), &mut items);
        record(db, step, items, at).await;
    }
}

/// Those of `asked`, a Step's stored cloud identities, that its Attempt was
/// given: all but the ones a launch recorded in `recorded` as withheld. Each
/// such record names its identity as "cloud identity `<name>`". One that a
/// refresh stopped renewing was given.
pub(crate) fn held_identities<'a>(asked: &'a [String], recorded: &[Withheld]) -> Vec<&'a str> {
    asked
        .iter()
        .map(String::as_str)
        .filter(|name| {
            let named = format!("cloud identity `{name}`");
            !recorded.iter().any(|w| {
                w.kind == Kind::CloudIdentity.as_str()
                    && !matches!(
                        w.known_cause(),
                        Some(Cause::Changed | Cause::NoLongerAdmitted)
                    )
                    && w.reason.contains(&named)
            })
        })
        .collect()
}

/// Whether the stored Pipeline's `step` is the repository's own: written
/// in the Pipeline file or reached only through `invoke: file:`, so no
/// installed library defines it.
pub(crate) fn written_by_repository(step: &scarab_pipeline::StepSpec) -> bool {
    !step
        .origin
        .last()
        .is_some_and(|link| link.kind == scarab_pipeline::OriginKind::Library)
}

/// A `registry_auth` Step of fork code gets no credential.
pub(crate) fn registry_fork_code() -> Withheld {
    Withheld::new(
        Kind::RegistryCredential,
        Cause::ForkCode,
        "the run is treated as code from a fork, so this step gets no registry credential, and \
         a build library pushes nothing from it",
    )
}

/// A secret the Step declares is set in no scope it reads.
pub(crate) fn secret_not_set(name: &str, environment: &str) -> Withheld {
    Withheld::new(
        Kind::Secrets,
        Cause::NotSet,
        format!(
            "secret `{name}` is not set for Environment `{environment}`, this repository or its \
             org, so the step was not started"
        ),
    )
}

/// A secret the Step's library lists as optional was set when the Run was
/// created and is set in no scope now.
pub(crate) fn optional_secret_not_set(name: &str, environment: &str) -> Withheld {
    Withheld::new(
        Kind::Secrets,
        Cause::NotSet,
        format!(
            "this step runs without the secret `{name}`, which its library lists as optional: it \
             is no longer set for Environment `{environment}`, this repository or its org"
        ),
    )
}

/// A cloud identity the Step asks for withheld.
pub(crate) fn cloud_identity(cause: Cause, reason: impl Into<String>) -> Withheld {
    Withheld::new(Kind::CloudIdentity, cause, reason)
}

/// The Step's registry credential withheld.
pub(crate) fn registry(cause: Cause, reason: impl Into<String>) -> Withheld {
    Withheld::new(Kind::RegistryCredential, cause, reason)
}

/// The Step's forge read token could not be minted.
pub(crate) fn forge_read_unavailable() -> Withheld {
    Withheld::new(
        Kind::ForgeToken,
        Cause::Unavailable,
        "the forge gave no read token for this repository, so the step starts without one; \
         cloning a private repository fails",
    )
}
