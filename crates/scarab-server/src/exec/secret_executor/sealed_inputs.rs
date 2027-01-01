//! The sealed values of a Run's secret inputs (ADR 0108, ADR 0109), as a
//! dispatch writes them, and a Step's launch and a plugin gate read them.

use std::collections::BTreeMap;

use scarab_engine::ports::SecretInputStore;
use scarab_engine::{Db, DbError, RunId, StepSpec};
use scarab_pipeline::params::coerce;
use scarab_pipeline::{referenced_secret, ParamSpec, ParamType, SecretRef};
use scarab_secrets::{Sealer, SecretError};

/// How many stored values one read of [`reseal_all`] takes.
const RESEAL_BATCH: u32 = 100;

/// `value`, sealed as the secret input `name` of `run`.
pub(crate) fn seal(
    sealer: &dyn Sealer,
    run: &RunId,
    name: &str,
    value: &[u8],
) -> Result<Vec<u8>, SecretError> {
    sealer.seal(value, &aad(run, name))
}

/// What a sealed value is bound to: a row copied to another Run or another
/// input does not open.
fn aad(run: &RunId, name: &str) -> Vec<u8> {
    format!("run-secret-input:{}\0{name}", run.0).into_bytes()
}

/// Why a Step that names a secret input cannot have its value.
#[derive(Debug, thiserror::Error)]
pub(crate) enum NotOpened {
    /// The value is gone, or was never there: no later try finds it.
    #[error("the secret input has expired; start a new Run")]
    Expired,
    /// The stored value does not open with this server's keys.
    #[error("the secret input `{input}` cannot be read: {why}")]
    Unreadable { input: String, why: SecretError },
    #[error(transparent)]
    Db(#[from] DbError),
}

/// The value of the secret input `name` of `run`, out of its `stored` ones.
fn open(
    sealer: Option<&dyn Sealer>,
    run: &RunId,
    stored: &BTreeMap<String, Vec<u8>>,
    name: &str,
) -> Result<Vec<u8>, NotOpened> {
    let sealed = stored.get(name).ok_or(NotOpened::Expired)?;
    let unreadable = |why| NotOpened::Unreadable {
        input: name.to_string(),
        why,
    };
    sealer
        .ok_or_else(|| unreadable(SecretError::Backend("no secret store".into())))?
        .open(sealed, &aad(run, name))
        .map_err(unreadable)
}

/// Put the values of `run`'s secret inputs in the places `inputs`, what a
/// plugin gate of it stored, names them ([`referenced_secret`]): each as the
/// plugin's manifest types it, text or a number, as `declared` by the Run's
/// Pipeline. Only for the answer to the plugin itself: what is stored, and
/// everything a person sees, keeps the names.
pub(crate) async fn fill_references(
    db: &dyn Db,
    sealer: Option<&dyn Sealer>,
    run: &RunId,
    declared: &[ParamSpec],
    inputs: &mut serde_json::Value,
) -> Result<(), NotOpened> {
    let named = |v: &serde_json::Value| referenced_secret(v).map(str::to_string);
    let Some(inputs) = inputs
        .as_object_mut()
        .filter(|o| o.values().any(|v| named(v).is_some()))
    else {
        return Ok(());
    };
    let stored = db.sealed_secret_inputs(run).await?.into_iter().collect();
    for value in inputs.values_mut() {
        let Some(name) = named(value) else { continue };
        let text = String::from_utf8(open(sealer, run, &stored, &name)?).unwrap_or_default();
        let number = declared
            .iter()
            .any(|p| p.name == name && p.r#type == ParamType::Number);
        let text = serde_json::Value::String(text);
        // A number was checked to be one before the Run started.
        *value = match number.then(|| coerce(&text, ParamType::Number)) {
            Some(Ok(number)) => number,
            _ => text,
        };
    }
    Ok(())
}

/// The values of the secret inputs a Step names, opened for one launch.
#[derive(Default)]
pub(crate) struct OpenedSecrets(Vec<(SecretRef, String, Vec<u8>)>);

impl OpenedSecrets {
    /// The values `spec` names, of `run`.
    pub(crate) async fn of(
        db: &dyn Db,
        sealer: Option<&dyn Sealer>,
        run: &RunId,
        spec: &StepSpec,
    ) -> Result<Self, NotOpened> {
        if spec.secret_inputs.is_empty() {
            return Ok(Self::default());
        }
        let stored = db.sealed_secret_inputs(run).await?.into_iter().collect();
        let mut opened = Vec::with_capacity(spec.secret_inputs.len());
        for named in &spec.secret_inputs {
            let value = open(sealer, run, &stored, &named.input)?;
            opened.push((
                SecretRef {
                    name: named.name.clone(),
                    env: named.env,
                    input: None,
                },
                named.name.clone(),
                value,
            ));
        }
        Ok(Self(opened))
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Each as the Step's `secrets:` would name it.
    pub(crate) fn refs(&self) -> impl Iterator<Item = SecretRef> + '_ {
        self.0.iter().map(|(named, _, _)| named.clone())
    }

    /// Put them in the launch copy `spec` beside its stored secrets, so the
    /// executor mounts both and the value ledger records both.
    pub(crate) fn mount(self, spec: &mut StepSpec) {
        for (named, name, value) in self.0 {
            spec.secrets.push(named);
            spec.resolved_secrets.0.push((name, value));
        }
    }
}

/// Seal every stored value again that is not under `keys`' active key, at
/// start; how many are still under another one. Every replica may run it at
/// once: a value is replaced only while it is the one that was read.
pub async fn reseal_all(
    db: &(impl SecretInputStore + ?Sized),
    keys: &scarab_secrets_postgres::KeySealer,
) -> Result<u64, DbError> {
    let active = keys.active_seal_prefix();
    let mut left = 0;
    let mut after: Option<(RunId, String)> = None;
    loop {
        let from = after.as_ref().map(|(run, name)| (run, name.as_str()));
        let batch = db
            .secret_inputs_not_sealed_with(&active, from, RESEAL_BATCH)
            .await?;
        let Some(last) = batch.last() else {
            return Ok(left);
        };
        after = Some((last.run.clone(), last.name.clone()));
        for old in &batch {
            let aad = aad(&old.run, &old.name);
            match keys
                .open(&old.sealed, &aad)
                .and_then(|v| keys.seal(&v, &aad))
            {
                // One that changed meanwhile was sealed by another replica.
                Ok(sealed) => {
                    db.reseal_secret_input(old, &sealed).await?;
                }
                Err(e) => {
                    left += 1;
                    tracing::warn!(run = %old.run.0, input = %old.name, error = %e,
                        "a secret input does not open under any master key");
                }
            }
        }
    }
}
