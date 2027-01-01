//! `GET /v1/access-review`: who has access to what, for an access review
//! (ADR-0111 §5). One row for each grant, as JSON or CSV. It names everyone, so
//! each read is a security event.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_db_postgres::{AccessGrant, ReviewedPerson};
use scarab_identity::{security_event_kind as kind, Action, ForgeLogin};

use crate::api::auth::all_orgs::install_owner;
use crate::api::auth::rbac::administered_org;
use crate::auth::{AuthState, Caller};
use crate::base::config::{is_email_owner_entry, SignInReads};
use crate::base::error::ApiError;
use crate::state::AppState;
use crate::step_up::{self, ops};

/// `?org&format`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccessReviewQuery {
    #[serde(default)]
    pub org: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
}

/// One grant, or one place that names somebody. An absent field is one that
/// Scarab does not store, or that the kind does not have.
#[derive(Debug, Default, Serialize, ToSchema)]
pub struct AccessReviewRow {
    /// `install_owner` | `all_orgs_role` | `org_role` | `repository_role` |
    /// `approver` | `group_member` | `maintainer` | `api_token` |
    /// `connected_app` | `service_account_role` | `service_account_token` |
    /// `reads_without_role`.
    pub kind: String,
    /// The person's or service account's id. Absent for an owners entry nobody
    /// has signed in with, a group on an approver list, and a team member who
    /// never signed in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person_id: Option<String>,
    /// Their handle; or what the row names where there is no person.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub handle: Option<String>,
    /// `provider:login` of each linked account.
    pub accounts: Vec<String>,
    /// Unix ms, as every time here.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_sign_in: Option<i64>,
    /// An install-wide owner removed the person: the row gives nothing.
    pub removed: bool,
    /// Absent: every org.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repository: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// The group's, token's, app's or service account's name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Where it came from: `native` (given in Scarab), `import:<provider>` (a
    /// forge's collaborators), `owners_list`, `forge_team`, and so on.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// The handle of who gave it. A role in an org or a repository has none:
    /// the security events have who gave it, and when.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub given_by: Option<String>,
    /// The handle of who answers for the service account.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub contact: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_used_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<i64>,
    /// When the forge listed the team's members.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_at: Option<i64>,
}

/// An access review.
#[derive(Debug, Serialize, ToSchema)]
pub struct AccessReviewDto {
    /// Unix ms.
    pub read_at: i64,
    /// Absent: the whole install.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub org: Option<String>,
    pub rows: Vec<AccessReviewRow>,
}

#[derive(Clone, Copy)]
enum Format {
    Json,
    Csv,
}

/// Who has access: every role, approver, group member, maintainer, API token,
/// connected app and service account, each a row. With `org`, an Admin of the
/// org, also with an API token of role Admin; without it, an install-wide owner
/// in a session. CSV quotes every cell, and puts a `'` before one that a
/// spreadsheet would run as a formula. It holds no token and no secret. Each
/// read is a security event.
#[utoipa::path(
    get,
    path = "/v1/access-review",
    params(
        ("org" = Option<String>, Query, description = "only access to this org; without it, the whole install"),
        ("format" = Option<String>, Query, description = "`json` (the default) or `csv`")
    ),
    summary = "Who has access, for an access review",
    responses(
        (status = 200, body = AccessReviewDto, description = "as `text/csv` with `format=csv`"),
        (status = 400, description = "an unknown format or parameter"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "not an Admin of the org; or, without `org`, not an install-wide owner or an API token"),
        (status = 404, description = "no such org, or this server has no sign-in"),
        (status = 503, description = "the security event log is unavailable, so the review was not answered")
    )
)]
pub(crate) async fn access_review(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(q): Query<AccessReviewQuery>,
) -> Result<Response, ApiError> {
    let typed = q.org.as_deref().map(str::trim).filter(|o| !o.is_empty());
    let (org, caller) = match typed {
        Some(org) => {
            let (org, caller) = administered_org(&st, &headers, org, None, None).await?;
            (Some(org), caller)
        }
        None => {
            let refusal = "only an install-wide owner, signed in, reads who has access to every \
                           org; name an org with `org` to review one";
            let caller = install_owner(&st, &headers, Action::Read, refusal).await?;
            (None, caller)
        }
    };
    let format = match q.format.as_deref().unwrap_or("json") {
        "json" => Format::Json,
        "csv" => Format::Csv,
        other => {
            return Err(ApiError::BadRequest(format!(
                "unknown format `{other}`: want json or csv"
            )))
        }
    };
    let now = st.clock.now().await.0;
    let rows = rows(&st, org.as_deref(), now).await?;
    record(&st, &caller, org.as_deref(), rows.len(), now).await?;
    let review = AccessReviewDto {
        read_at: now,
        org,
        rows,
    };
    Ok(download(review, format))
}

/// The review's rows, the install's owners first.
async fn rows(
    st: &AppState,
    org: Option<&str>,
    now: i64,
) -> Result<Vec<AccessReviewRow>, ApiError> {
    let access = st.person_access.as_ref().ok_or(ApiError::NotFound)?;
    let owners = owners(st).await?;
    let everyone_reads = st.sign_in_reads == SignInReads::Everyone;
    let logins: Vec<ForgeLogin> = st
        .auth_ports()
        .oauth_providers
        .iter()
        .filter_map(|p| {
            Some(ForgeLogin {
                provider: p.provider_id().to_string(),
                forge_url: p.forge_url()?.trim_end_matches('/').to_string(),
            })
        })
        .collect();
    let review = access
        .review(org, now, everyone_reads, &logins, &owners.people)
        .await?;
    let people = review.people;
    let mut out: Vec<AccessReviewRow> = owners
        .people
        .iter()
        .map(|id| owner_row(Some(id), &people))
        .collect();
    // An entry nobody signed in with. An Admin of one org is not shown the
    // address of an entry by email.
    out.extend(owners.unmatched.into_iter().map(|entry| {
        let shown = match org {
            Some(_) if is_email_owner_entry(&entry) => "(an email address)".to_string(),
            _ => entry,
        };
        AccessReviewRow {
            handle: Some(shown),
            ..owner_row(None, &people)
        }
    }));
    let owner_ids: BTreeSet<&String> = owners.people.iter().collect();
    out.extend(
        review
            .grants
            .into_iter()
            .filter(|g| {
                g.kind != "reads_without_role"
                    || !g.person.as_ref().is_some_and(|p| owner_ids.contains(p))
            })
            .map(|g| row(g, &people)),
    );
    Ok(out)
}

/// The owners list: who it names, and the entries nobody has signed in with.
struct Owners {
    people: Vec<String>,
    unmatched: Vec<String>,
}

async fn owners(st: &AppState) -> Result<Owners, ApiError> {
    let access = st.person_access.as_ref().ok_or(ApiError::NotFound)?;
    let ports = st.auth_ports();
    let entries: BTreeSet<String> = ports
        .oauth_providers
        .iter()
        .flat_map(|p| p.owners().iter().cloned())
        .collect();
    let entries: Vec<String> = entries.into_iter().collect();
    let candidates = access.owner_candidates(&entries).await?;
    let mut people = Vec::new();
    let mut matched: BTreeSet<&String> = BTreeSet::new();
    for c in &candidates {
        let names: Vec<&str> = c.names.iter().map(String::as_str).collect();
        let mut is_owner = false;
        for entry in &entries {
            // The login provider's own rule, one entry at a time.
            let one = std::slice::from_ref(entry);
            let hit = ports.oauth_providers.iter().any(|p| {
                let emails = c.emails.iter().filter(|(from, _)| from == p.provider_id());
                p.entries_name(one, &names, None)
                    || emails
                        .into_iter()
                        .any(|(_, email)| p.entries_name(one, &[], Some(email)))
            });
            if hit {
                is_owner = true;
                matched.insert(entry);
            }
        }
        if is_owner {
            people.push(c.id.clone());
        }
    }
    let unmatched = entries
        .iter()
        .filter(|e| !matched.contains(e))
        .cloned()
        .collect();
    Ok(Owners { people, unmatched })
}

fn owner_row(id: Option<&String>, people: &BTreeMap<String, ReviewedPerson>) -> AccessReviewRow {
    AccessReviewRow {
        kind: "install_owner".into(),
        role: Some("owner".into()),
        origin: Some("owners_list".into()),
        ..about(id, people)
    }
}

/// A row with what is known of `who` and nothing else.
fn about(who: Option<&String>, people: &BTreeMap<String, ReviewedPerson>) -> AccessReviewRow {
    let Some(who) = who else {
        return AccessReviewRow::default();
    };
    let Some(person) = people.get(who) else {
        // A name nobody has a record under, as it is stored.
        return AccessReviewRow {
            handle: Some(who.clone()),
            ..Default::default()
        };
    };
    AccessReviewRow {
        person_id: Some(person.id.clone()),
        handle: Some(person.handle.clone()),
        accounts: person.accounts.clone(),
        last_sign_in: person.last_sign_in,
        removed: person.removed_at.is_some(),
        ..Default::default()
    }
}

fn row(g: AccessGrant, people: &BTreeMap<String, ReviewedPerson>) -> AccessReviewRow {
    let handle =
        |name: Option<String>| name.map(|n| people.get(&n).map_or(n, |p| p.handle.clone()));
    AccessReviewRow {
        kind: g.kind,
        org: g.org,
        repository: g.repository,
        environment: g.environment,
        name: g.name,
        role: g.role,
        origin: g.origin,
        given_by: handle(g.given_by),
        contact: handle(g.contact),
        created_at: g.created_at,
        last_used_at: g.last_used_at,
        expires_at: g.expires_at,
        read_at: g.read_at,
        ..about(g.person.as_ref(), people)
    }
}

/// Record the read. One that cannot be recorded is not answered.
async fn record(
    st: &AppState,
    caller: &Caller,
    org: Option<&str>,
    rows: usize,
    now: i64,
) -> Result<(), ApiError> {
    let Some(log) = st.security_events.as_deref() else {
        return Ok(());
    };
    let mut event = step_up::caller_event(
        caller,
        kind::ACCESS_REVIEW_READ,
        &ops::ACCESS_REVIEW_READ,
        org.map(str::to_string),
        org.unwrap_or_default(),
        now,
    );
    event.detail = serde_json::json!({ "rows": rows });
    log.append(&event).await.map(|_| ()).map_err(|e| {
        tracing::error!(error = %e, "access_review.read could not be recorded; refusing");
        ApiError::Unavailable(
            "the security event log is unavailable, so the review was not answered".into(),
        )
    })
}

/// The review as a file to save, which nothing on the way keeps.
fn download(review: AccessReviewDto, format: Format) -> Response {
    let day = utc(review.read_at);
    let day = day.split('T').next().unwrap_or_default();
    let scope = review.org.as_deref().unwrap_or("all-orgs");
    // An org's name goes into a header: only what a file name takes as it is.
    let scope: String = scope
        .chars()
        .map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' | '_' | '.' => c,
            _ => '-',
        })
        .collect();
    let (mut response, extension) = match format {
        Format::Json => (Json(review).into_response(), "json"),
        Format::Csv => (
            (
                [(header::CONTENT_TYPE, "text/csv; charset=utf-8")],
                csv(&review.rows),
            )
                .into_response(),
            "csv",
        ),
    };
    let name = format!("attachment; filename=\"scarab-access-{scope}-{day}.{extension}\"");
    let headers = response.headers_mut();
    if let Ok(name) = HeaderValue::from_str(&name) {
        headers.insert(header::CONTENT_DISPOSITION, name);
    }
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

const COLUMNS: [&str; 18] = [
    "kind",
    "person_id",
    "handle",
    "accounts",
    "last_sign_in",
    "removed",
    "org",
    "repository",
    "environment",
    "name",
    "role",
    "origin",
    "given_by",
    "contact",
    "created_at",
    "last_used_at",
    "expires_at",
    "read_at",
];

fn csv(rows: &[AccessReviewRow]) -> String {
    let mut out = COLUMNS.map(cell).join(",");
    out.push_str("\r\n");
    for r in rows {
        let text = |v: &Option<String>| v.clone().unwrap_or_default();
        let time = |v: Option<i64>| v.map(utc).unwrap_or_default();
        let cells: [String; COLUMNS.len()] = [
            r.kind.clone(),
            text(&r.person_id),
            text(&r.handle),
            r.accounts.join(" "),
            time(r.last_sign_in),
            if r.removed { "yes" } else { "no" }.into(),
            text(&r.org),
            text(&r.repository),
            text(&r.environment),
            text(&r.name),
            text(&r.role),
            text(&r.origin),
            text(&r.given_by),
            text(&r.contact),
            time(r.created_at),
            time(r.last_used_at),
            time(r.expires_at),
            time(r.read_at),
        ];
        out.push_str(&cells.map(|c| cell(&c)).join(","));
        out.push_str("\r\n");
    }
    out
}

/// One CSV cell. People choose their own names, and a spreadsheet runs a cell
/// that starts with one of these as a formula, quoted or not.
fn cell(value: &str) -> String {
    let guard = match value.chars().next() {
        Some('=' | '+' | '-' | '@' | '\t' | '\r' | '\n') => "'",
        // Their full-width forms, which some spreadsheets read alike.
        Some('\u{ff1d}' | '\u{ff0b}' | '\u{ff0d}' | '\u{ff20}') => "'",
        _ => "",
    };
    format!("\"{guard}{}\"", value.replace('"', "\"\""))
}

/// Unix ms as RFC 3339, in UTC.
fn utc(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Kills: a handle that a spreadsheet runs, and one that ends its cell and
    /// writes the next.
    #[test]
    fn a_cell_is_quoted_and_never_starts_a_formula() {
        for (value, wanted) in [
            ("ada", "\"ada\""),
            ("", "\"\""),
            ("=1+1", "\"'=1+1\""),
            ("+1", "\"'+1\""),
            ("-1", "\"'-1\""),
            ("@SUM(A1)", "\"'@SUM(A1)\""),
            ("\tx", "\"'\tx\""),
            ("\rx", "\"'\rx\""),
            ("\n=1", "\"'\n=1\""),
            ("\u{ff1d}1", "\"'\u{ff1d}1\""),
            ("a=b", "\"a=b\""),
            ("a\",\"=b", "\"a\"\",\"\"=b\""),
            ("a\nb,c", "\"a\nb,c\""),
        ] {
            assert_eq!(cell(value), wanted, "{value:?}");
        }
    }

    /// Kills: a column added in one place, which moves every cell after it.
    #[test]
    fn every_row_has_a_cell_for_each_column() {
        let rows = [AccessReviewRow {
            kind: "api_token".into(),
            read_at: Some(0),
            ..Default::default()
        }];
        let csv = csv(&rows);
        let mut lines = csv.lines();
        let (head, row) = (lines.next().unwrap(), lines.next().unwrap());
        assert_eq!(head.split(',').count(), row.split(',').count());
        assert!(row.starts_with("\"api_token\"") && row.ends_with("\"1970-01-01T00:00:00Z\""));
    }
}
