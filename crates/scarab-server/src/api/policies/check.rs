//! Checking a policy's YAML without storing it, and the list of checkpoints
//! a policy can be written for.

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::Json;
use scarab_identity::Action;
use scarab_policy::ir::{check_policy, Level, Predicate, RuleIr};
use scarab_policy::policy::Checkpoint;
use scarab_policy::schema::Schema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use utoipa::ToSchema;

use crate::auth::authorize_scoped;
use crate::base::error::{ApiError, StrictJson};
use crate::base::orgs::rbac_scope;
use crate::state::AppState;

use crate::api::policies::yaml::{parse_policy_yaml, YamlRefusal, MAX_POLICY_YAML};
use crate::api::policies::{authored_policy, blocking};

/// `POST …/policies/check`: name exactly one of `policy` and `yaml`.
#[derive(Debug, Deserialize, ToSchema)]
#[serde(deny_unknown_fields)]
pub struct PolicyCheckRequest {
    /// The draft Policy, as `POST …/policies` takes it.
    #[serde(default)]
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// The draft as YAML, such as a `kind: policy` file pasted into the
    /// editor. Read as `POST …/policies` reads `yaml`: at most 64 KiB and
    /// one document; anchors, aliases, tags, directives, duplicate keys,
    /// nesting deeper than 64 levels, NUL, U+2028, U+2029, U+0085 and a
    /// carriage return not followed by a line feed are refused.
    #[serde(default)]
    pub yaml: Option<String>,
}

/// What checking a draft found. Nothing is saved.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyCheckResponse {
    /// No error: saving this Policy at the org level would compile it.
    pub ok: bool,
    /// The draft as `POST …/policies` takes it: what `yaml` parsed to (with
    /// `kind` dropped), or `policy` itself. Absent when the body is not a
    /// Policy.
    #[schema(value_type = Option<Object>)]
    pub policy: Option<Value>,
    /// Errors first, then the `has()` warnings of the rules that compiled.
    pub diagnostics: Vec<PolicyDiagnosticDto>,
    /// Each rule that compiled, with the input fields it reads.
    pub rules: Vec<RuleReadsDto>,
}

/// One finding about a draft.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyDiagnosticDto {
    /// `error` (the Policy cannot be saved) or `warning`.
    pub severity: String,
    /// Where in the Policy: `name`, `match.projects`, `rules[0].when`,
    /// `rules[0].message`. Empty when the body is not a Policy.
    pub at: String,
    /// 1-based line and column in the rule's `when`; 0 for a finding that
    /// is not about CEL.
    pub line: u32,
    pub column: u32,
    /// The sub-expression the finding is about, as the checker renders it.
    pub expr: String,
    pub message: String,
}

impl PolicyDiagnosticDto {
    /// The one error about a body that is not a Policy: not at any path.
    pub(super) fn not_a_policy(message: String) -> Self {
        PolicyDiagnosticDto {
            severity: "error".into(),
            at: String::new(),
            line: 0,
            column: 0,
            expr: String::new(),
            message,
        }
    }
}

pub(super) fn diagnostic_dto(
    severity: &str,
    d: &scarab_policy::check::Diagnostic,
) -> PolicyDiagnosticDto {
    PolicyDiagnosticDto {
        severity: severity.to_string(),
        at: d.at.clone(),
        line: d.line,
        column: d.column,
        expr: d.expr.clone(),
        message: d.message.clone(),
    }
}

#[derive(Debug, Serialize, ToSchema)]
pub struct RuleReadsDto {
    /// The rule's index in `rules`; 0 for a typed setting.
    pub index: usize,
    /// `cel` or `typed`.
    pub predicate: String,
    /// The input fields a CEL rule reads (`trigger.ref`, `steps`); empty for
    /// a typed setting, which reads Step and gate origins.
    pub reads: Vec<String>,
}

pub(super) fn rule_reads(index: usize, r: &RuleIr) -> RuleReadsDto {
    match &r.predicate {
        Predicate::Cel(c) => RuleReadsDto {
            index,
            predicate: "cel".into(),
            reads: c.reads.clone(),
        },
        Predicate::Typed(_) => RuleReadsDto {
            index,
            predicate: "typed".into(),
            reads: Vec::new(),
        },
    }
}

/// Compile a draft org Policy and answer every finding, without saving it:
/// the policy editor calls this as the author types. Errors and warnings
/// carry where they are (`rules[0].when`) and, for CEL, the line and column
/// in the rule. A body that is not a Policy is one error. `yaml` takes the
/// draft as YAML (a pasted `kind: policy` file) and answers it as JSON in
/// `policy`, so the editor can load it. Needs Administer
/// on the org, as testing a draft does: the checker runs on what the caller
/// wrote.
#[utoipa::path(
    post,
    path = "/v1/orgs/{org}/policies/check",
    params(("org" = String, Path, description = "org")),
    request_body = PolicyCheckRequest,
    summary = "Check a draft org Policy without saving it",
    responses(
        (status = 200, body = PolicyCheckResponse),
        (status = 400, description = "not exactly one of `policy` and `yaml`, or `yaml` over 64 KiB"),
        (status = 403, description = "not an org admin")
    )
)]
pub(crate) async fn check_org_policy(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    StrictJson(body): StrictJson<PolicyCheckRequest>,
) -> Result<Json<PolicyCheckResponse>, ApiError> {
    authorize_scoped(
        &st,
        &headers,
        Action::Administer,
        Some(&rbac_scope(&org, None)),
    )
    .await?;
    let not_a_policy = |message: String| {
        Json(PolicyCheckResponse {
            ok: false,
            policy: None,
            diagnostics: vec![PolicyDiagnosticDto::not_a_policy(message)],
            rules: Vec::new(),
        })
    };
    let raw = match (body.policy, body.yaml) {
        (Some(p), None) => p,
        (None, Some(y)) if y.len() > MAX_POLICY_YAML => {
            return Err(ApiError::BadRequest(format!(
                "`yaml` is at most {MAX_POLICY_YAML} bytes; this one is {}",
                y.len()
            )))
        }
        (None, Some(y)) => match blocking(move || parse_policy_yaml(&y)).await? {
            Ok(v) => v,
            Err(e @ YamlRefusal::TooLarge(_)) => return Err(ApiError::BadRequest(e.to_string())),
            Err(YamlRefusal::Invalid(m)) => return Ok(not_a_policy(m)),
        },
        _ => {
            return Err(ApiError::BadRequest(
                "name exactly one of `policy` and `yaml`".into(),
            ))
        }
    };
    let policy = match authored_policy(raw) {
        Ok(p) => p,
        Err(e) => return Ok(not_a_policy(format!("invalid Policy: {e}"))),
    };
    let parsed = serde_json::to_value(&policy).ok();
    let checked = blocking(move || check_policy(&policy, Level::Org)).await?;
    let mut diagnostics: Vec<PolicyDiagnosticDto> = checked
        .errors
        .iter()
        .map(|d| diagnostic_dto("error", d))
        .collect();
    diagnostics.extend(checked.warnings().map(|d| diagnostic_dto("warning", d)));
    Ok(Json(PolicyCheckResponse {
        ok: checked.errors.is_empty(),
        policy: parsed,
        diagnostics,
        rules: checked
            .rules
            .iter()
            .map(|(i, r)| rule_reads(*i, r))
            .collect(),
    }))
}

/// One PolicyCheckpoint as the policy editor needs it.
#[derive(Debug, Serialize, ToSchema)]
pub struct PolicyCheckpointDto {
    /// `run.create`, `step.admit` or `gate.resolve`.
    pub checkpoint: String,
    pub schema_version: u32,
    /// The effects a Policy saved here may use. Only `deny` is evaluated
    /// today, at every checkpoint.
    pub effects: Vec<String>,
    /// The `match` keys a Policy here may set: `projects`,
    /// `except_projects`, `environments`, and `trigger_kinds` at
    /// `run.create` only.
    pub match_keys: Vec<String>,
    /// The values `match.trigger_kinds` takes; empty where it is refused.
    pub trigger_kinds: Vec<String>,
    /// The input schema: `variables` (the CEL variables a rule reads), and
    /// `structs` and `enums` by name. Each field has `name`, `ty` (`{kind,
    /// of}`), `optional`, `max_len` and `doc`.
    #[schema(value_type = Object)]
    pub schema: Schema,
}

/// Each PolicyCheckpoint's input schema, the effects a Policy there may use
/// and its `match` keys: what the policy editor completes field names from.
/// Generated from the Rust types that build each input, so it is the schema
/// the checker uses.
#[utoipa::path(
    get,
    path = "/v1/policy-checkpoints",
    summary = "Each PolicyCheckpoint's input schema",
    responses(
        (status = 200, body = [PolicyCheckpointDto]),
        (status = 401, description = "not signed in")
    )
)]
pub(crate) async fn list_policy_checkpoints(
    State(st): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PolicyCheckpointDto>>, ApiError> {
    crate::auth::authenticate(&st, &headers, Action::Read).await?;
    Ok(Json(
        Checkpoint::ALL
            .into_iter()
            .filter(|c| c.is_consulted())
            .map(checkpoint_dto)
            .collect(),
    ))
}

fn checkpoint_dto(c: Checkpoint) -> PolicyCheckpointDto {
    let version = scarab_policy::ir::schema_version(c).expect("a consulted checkpoint");
    let schema = scarab_policy::ir::schema_for(c, version).expect("its current schema");
    let run_create = c == Checkpoint::RunCreate;
    let mut match_keys = vec!["projects", "except_projects", "environments"];
    if run_create {
        match_keys.push("trigger_kinds");
    }
    PolicyCheckpointDto {
        checkpoint: c.as_str().to_string(),
        schema_version: version,
        // `compile` refuses every other effect, here or not yet built.
        effects: vec!["deny".to_string()],
        match_keys: match_keys.into_iter().map(str::to_string).collect(),
        trigger_kinds: if run_create {
            schema.enum_decl("TriggerKind").variants.clone()
        } else {
            Vec::new()
        },
        schema,
    }
}
