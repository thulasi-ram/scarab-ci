//! How a Step's `skip_when` decided its current reach, as `GET /v1/runs/{id}`
//! shows it ([`scarab_engine::skip_when_reach`]): skipped by condition, not
//! skipped and why, re-armed by **Ask anyway**, or a gate a person
//! rejected earlier in the Run, which asks a person again.

use serde::Serialize;
use std::collections::BTreeMap;
use utoipa::ToSchema;

use scarab_engine::SkipWhenReach;

use crate::base::people::People;

/// How a `skip_when` decided a Step's current reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkipConditionState {
    /// The condition was true: the Step is Skipped by condition, and the
    /// Steps after it are Skipped.
    Skipped,
    /// The condition was false or had no value (`error`), so the Step was
    /// not skipped. A gate is then decided as without the key; a container
    /// Step runs, or fails with failure class `config` when the condition
    /// had no value.
    NotSkipped,
    /// A person asked for the gate anyway: it was re-armed without its
    /// condition for this reach.
    AskedAnyway,
    /// A person rejected the gate earlier in the Run: whatever re-armed it,
    /// it waits for a person, without its conditions, for the rest of the
    /// Run.
    AskedAgain,
}

/// How a Step's `skip_when` decided its current reach. Absent before the
/// Step is reached (again, after a Rerun or Retry). An `asked_again` gate
/// has it even without a `skip_when`, with an empty `expression`: its
/// `approve_when` is not decided for that reach either.
#[derive(Debug, Serialize, ToSchema)]
pub struct SkipConditionDto {
    pub state: SkipConditionState,
    /// The condition as written.
    pub expression: String,
    /// The values the condition read, by the path it read them at
    /// (`outputs.plan`). A read with no value is absent. Empty for
    /// `asked_anyway`.
    pub values: BTreeMap<String, serde_json::Value>,
    /// Why it did not skip: the condition is false, or why it has no value
    /// (a missing Result, a value that is not a boolean, an error); for
    /// `asked_again`, that `by` rejected it earlier in the Run. Absent
    /// otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The condition had no value, rather than being false. Omitted when
    /// false.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub error: bool,
    /// Who asked for the gate anyway, or who rejected it earlier in the Run
    /// (`asked_again`), by handle. Absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// The principal an **Ask anyway** names in `reach`, for one handle lookup
/// over every Step.
pub(crate) fn asked_by(reach: &SkipWhenReach) -> Option<&str> {
    match reach {
        SkipWhenReach::AskedAnyway { by } => by.as_deref(),
        SkipWhenReach::AskedAgain { rejected_by } => Some(rejected_by),
        _ => None,
    }
}

/// The reason an `asked_again` reach shows.
const ASKED_AGAIN_REASON: &str = "rejected by a person earlier in this run";

/// `reach` as the API shows it. `skip_when` is the Step's condition as the
/// stored Pipeline has it, the expression an Ask anyway shows; `people`
/// names who asked.
pub(crate) fn skip_condition_dto(
    reach: SkipWhenReach,
    skip_when: Option<&str>,
    people: &People,
) -> SkipConditionDto {
    match reach {
        SkipWhenReach::Skipped { condition } => SkipConditionDto {
            state: SkipConditionState::Skipped,
            expression: condition.expression,
            values: condition.values,
            reason: None,
            error: false,
            by: None,
        },
        SkipWhenReach::NotSkipped {
            condition,
            reason,
            error,
        } => SkipConditionDto {
            state: SkipConditionState::NotSkipped,
            expression: condition.expression,
            values: condition.values,
            reason: Some(reason),
            error,
            by: None,
        },
        SkipWhenReach::AskedAnyway { by } => SkipConditionDto {
            state: SkipConditionState::AskedAnyway,
            expression: skip_when.unwrap_or_default().to_string(),
            values: BTreeMap::new(),
            reason: None,
            error: false,
            by: people.handle_opt(by.as_deref()),
        },
        SkipWhenReach::AskedAgain { rejected_by } => SkipConditionDto {
            state: SkipConditionState::AskedAgain,
            expression: skip_when.unwrap_or_default().to_string(),
            values: BTreeMap::new(),
            reason: Some(ASKED_AGAIN_REASON.to_string()),
            error: false,
            by: Some(people.handle(&rejected_by)),
        },
    }
}
