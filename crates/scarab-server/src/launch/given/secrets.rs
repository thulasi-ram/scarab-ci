//! A dispatch's secret inputs (ADR 0108, ADR 0109): checking who gives them, making the
//! text people see in place of each, and sealing them once the Run's first row
//! exists.
//!
//! The plaintext travels apart from the resolved parameters, in
//! [`CheckedSecrets`], which prints nothing and which nothing serializes.

use std::collections::BTreeMap;

use hmac::{Hmac, Mac};
use scarab_engine::ports::NewSecretInput;
use scarab_engine::{Db, DbError, RunId, Timestamp};
use scarab_pipeline::{secret_input_value, sent_secret, ParamSpec, ParamType, PipelineIr};
use scarab_secrets::Sealer;
use serde_json::{json, Value};
use sha2::Sha256;

use crate::exec::secret_executor::sealed_inputs;
use crate::launch::given::files::Claimant;
use crate::launch::origin::TriggerError;

/// The label the key for [`digest_value`] is derived under.
const DIGEST_KEY_LABEL: &str = "scarab-secret-input-digest/v1";

/// A value of at least this many characters, on one line and with none of
/// [`SAYS_MORE`] in it, shows its last [`TAIL`] characters.
const TAIL_FROM: usize = 24;
const TAIL: usize = 4;
/// A value with one of these may be more than the secret (`PASSWORD=…`, a
/// phrase, a list, JSON), so its end may be all of a short secret.
const SAYS_MORE: [char; 8] = ['=', ':', '{', '[', '"', ',', ';', '|'];

/// Why [`check`] refused a dispatch. Nothing of a Run exists yet, and no
/// message quotes a value.
#[derive(Debug, thiserror::Error)]
pub enum SecretRefusal {
    /// A value the input does not take (400).
    #[error("invalid launch parameters:\n  - {0}")]
    Invalid(String),
    /// An app, or a caller with no person behind it, started a Pipeline with
    /// a secret input (403).
    #[error("`{0}` is a secret input: a person gives its value, never an app or an agent")]
    NotAPerson(String),
    /// The server has no key to seal a value with (503).
    #[error("this server cannot store a secret input: it has no secret store")]
    Unavailable,
}

/// The secret inputs of a dispatch, checked, with what seals them.
pub struct CheckedSecrets<'a> {
    sealer: &'a dyn Sealer,
    entries: Vec<CheckedSecret>,
}

struct CheckedSecret {
    name: String,
    value: Vec<u8>,
    shown: String,
}

fn declared(ir: &PipelineIr) -> impl Iterator<Item = &ParamSpec> {
    let inputs = ir.interface.inputs.iter();
    inputs.filter(|p| p.secret)
}

/// Refuse a dispatch of a Pipeline with a secret input by anyone but a
/// person. Before the parameters are resolved, so an app that sent none is
/// not told to send one.
pub(crate) fn refuse_unless_a_person(
    ir: &PipelineIr,
    claimant: Option<&Claimant>,
) -> Result<(), SecretRefusal> {
    match declared(ir).next() {
        Some(p) if !claimant.is_some_and(|c| c.may_claim) => {
            Err(SecretRefusal::NotAPerson(p.name.clone()))
        }
        _ => Ok(()),
    }
}

/// The values `supplied` has for the secret inputs `ir` declares; `None` when
/// it declares none.
pub(crate) fn check<'a>(
    sealer: Option<&'a dyn Sealer>,
    ir: &PipelineIr,
    supplied: &BTreeMap<String, Value>,
) -> Result<Option<CheckedSecrets<'a>>, SecretRefusal> {
    let mut entries = Vec::new();
    for spec in declared(ir) {
        let value = supplied
            .get(&spec.name)
            .ok_or_else(|| "a secret input is always required".to_string())
            .and_then(|raw| secret_input_value(spec, raw))
            .map_err(|why| SecretRefusal::Invalid(format!("`{}`: {why}", spec.name)))?;
        entries.push(CheckedSecret {
            name: spec.name.clone(),
            shown: match std::str::from_utf8(&value) {
                Ok(text) if spec.r#type != ParamType::File => shown_text(text),
                _ => format!("a file of {} bytes", value.len()),
            },
            value,
        });
    }
    if entries.is_empty() {
        return Ok(None);
    }
    let sealer = sealer.ok_or(SecretRefusal::Unavailable)?;
    Ok(Some(CheckedSecrets { sealer, entries }))
}

/// Why a Run of `ir` may not start, one message per secret input:
/// one with no values (`given` false), which a cron tick, a webhook or an
/// upstream Run cannot have, and one of fork code, which no secret reaches.
pub(super) fn not_startable(ir: &PipelineIr, given: bool, fork_code: bool) -> Vec<String> {
    if given && !fork_code {
        return Vec::new();
    }
    let why = if fork_code {
        "a Run of fork code gets no secret. Start this Pipeline at a branch or tag of the \
         repository"
    } else {
        "a Run of this Pipeline takes its value only from a person who starts it"
    };
    declared(ir)
        .map(|p| format!("`{}` is a secret input: {why}", p.name))
        .collect()
}

/// What people see in place of `value`: its length, the lines when it has
/// several, and the last characters of a long one-line value that is nothing
/// but the secret.
fn shown_text(value: &str) -> String {
    let characters = value.chars().count();
    let length = match characters {
        1 => "1 character".to_string(),
        n => format!("{n} characters"),
    };
    let body = value.strip_suffix('\n').unwrap_or(value);
    let body = body.strip_suffix('\r').unwrap_or(body);
    let lines = body.split('\n').count();
    if lines > 1 {
        return format!("{lines} lines, {length}");
    }
    let says_more = |c: char| c.is_whitespace() || c.is_control() || SAYS_MORE.contains(&c);
    let body_len = body.chars().count();
    if body_len < TAIL_FROM || body.contains(says_more) {
        return length;
    }
    let tail: String = body.chars().skip(body_len - TAIL).collect();
    format!("{length}, ends in {tail}")
}

impl CheckedSecrets<'_> {
    /// The secret inputs as a `run.create` Policy reads them.
    pub(crate) fn policy_facts(&self) -> Vec<scarab_policy::run_create::SecretInput> {
        let facts = self.entries.iter();
        facts
            .map(|e| scarab_policy::run_create::SecretInput {
                name: e.name.clone(),
                shown: e.shown.clone(),
            })
            .collect()
    }

    /// Seal every value for `run` and store them, once its first row exists.
    pub(crate) async fn store(
        &self,
        db: &dyn Db,
        run: &RunId,
        now: Timestamp,
    ) -> Result<(), TriggerError> {
        let mut rows = Vec::with_capacity(self.entries.len());
        for e in &self.entries {
            let sealed =
                sealed_inputs::seal(self.sealer, run, &e.name, &e.value).map_err(|err| {
                    DbError::Other(format!(
                        "the secret input `{}` was not sealed: {err}",
                        e.name
                    ))
                })?;
            rows.push(NewSecretInput {
                name: e.name.clone(),
                shown: e.shown.clone(),
                sealed,
            });
        }
        Ok(db.insert_secret_inputs(run, &rows, now).await?)
    }
}

/// `raw`, a parameter's value in a request, as the digest of an Idempotency
/// key covers it: a secret's as a keyed hash, so the stored digest cannot be
/// used to guess it. Any other value is itself.
pub(crate) fn digest_value(sealer: Option<&dyn Sealer>, name: &str, raw: &Value) -> Value {
    let Some(secret) = sent_secret(raw) else {
        return raw.clone();
    };
    // With no key the dispatch is refused, whatever it sent.
    let Some(sealer) = sealer else {
        return json!({ "secret_hmac": null });
    };
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(&sealer.derive_key(DIGEST_KEY_LABEL))
        .expect("HMAC accepts any key length");
    mac.update(name.as_bytes());
    mac.update(b"\0");
    mac.update(secret.to_string().as_bytes());
    json!({ "secret_hmac": format!("{:x}", mac.finalize().into_bytes()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: the end of a short value, or of one that holds more than the
    /// secret, shown to everyone who can see the Run; a value from a file
    /// counted as two lines for its last line break.
    #[test]
    fn a_shown_text_gives_little_away() {
        let long = "abcdefghijklmnopqrstWXYZ";
        let cases = [
            ("x", "1 character"),
            ("hunter2", "7 characters"),
            (&long[1..], "23 characters"),
            (long, "24 characters, ends in WXYZ"),
            ("abcdefghijklmnopqrstWXYZ\n", "25 characters, ends in WXYZ"),
            ("PASSWORD_FOR_THE_DB=hunter2", "27 characters"),
            ("https://hooks.example.com/abcdef", "32 characters"),
            ("{\"password\":\"hunter2hunter2\"}", "29 characters"),
            ("correct horse battery staple", "28 characters"),
            ("administrator-account,pw12", "26 characters"),
            ("[\"administrator\",\"a-pw12\"]", "26 characters"),
            ("one\ntwo\r\n", "2 lines, 9 characters"),
            ("éééééééééééééééééééééabcd", "25 characters, ends in abcd"),
        ];
        for (value, shown) in cases {
            assert_eq!(shown_text(value), shown, "{value:?}");
        }
    }

    /// Kills: a Run of fork code, or one no person started, that is admitted
    /// with a secret input; a refusal of a Pipeline with none.
    #[test]
    fn a_secret_input_needs_its_value_and_the_repositorys_own_code() {
        let with = scarab_pipeline::compile_yaml(
            "on: { manual: {} }\ninterface:\n  inputs:\n    - { name: pw, secret: true }\nsteps:\n  - { id: a, image: busybox, secrets: [{ input: pw }] }\n",
        )
        .unwrap();
        let without = scarab_pipeline::compile_yaml("steps: [{ id: a, image: busybox }]").unwrap();
        assert!(not_startable(&with, true, false).is_empty());
        for (given, fork) in [(false, false), (true, true)] {
            assert_eq!(not_startable(&with, given, fork).len(), 1);
            assert!(not_startable(&without, given, fork).is_empty());
        }
    }
}
