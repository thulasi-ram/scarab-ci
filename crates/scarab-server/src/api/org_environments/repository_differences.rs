//! `GET /v1/orgs/{org}/repository-differences`: everything an org's repositories
//! set differently from it, the weakest first, as a page of rows or as CSV. What
//! differs is [`govern::differences`](crate::govern::differences)'s; this reads
//! what is stored, in a fixed number of queries, and says who may see what.

use std::collections::{BTreeMap, BTreeSet};

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use base64::Engine;
use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use scarab_cloud_identity::CloudIdentity;
use scarab_db_postgres::{Change, ChangeOf, PostgresDb, RepositorySettings};
use scarab_forge::project_name_key;
use scarab_identity::{security_event_kind as kind, Action};
use scarab_secrets::SecretScope;

use crate::auth::{authorize_scoped_caller, Caller};
use crate::base::error::ApiError;
use crate::base::orgs::rbac_scope;
use crate::base::people::People;
use crate::base::text::csv;
use crate::govern::differences::{
    Difference, Kind, LastChange, RepositoryState, SortKey, Stored, Verdict,
};
use crate::state::AppState;
use crate::step_up::{self, ops};

/// The most rows of a page, and how many it has by default.
const MAX_LIMIT: usize = 1_000;
const DEFAULT_LIMIT: usize = 200;

/// The most rows a CSV has. It is made in memory.
const MAX_CSV_ROWS: usize = 50_000;

/// How many repositories that are not enabled are named. The CSV has them all.
const MAX_LEFT: usize = 200;

/// How many differing repositories are named, for a filter to offer.
const MAX_NAMED: usize = 1_000;

/// How many last changes one query asks the security log for.
const LOG_BATCH: usize = 500;

/// What to list.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DifferencesQuery {
    #[serde(default)]
    pub verdict: Option<String>,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub repository: Option<String>,
    #[serde(default)]
    pub include_own: bool,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    #[serde(default)]
    pub cursor: Option<String>,
    #[serde(default)]
    pub format: Option<String>,
}

/// One setting of one repository that is not the org's.
#[derive(Debug, Serialize, ToSchema)]
pub struct DifferenceDto {
    pub repository: String,
    /// `enabled`, `unreachable` (the forge no longer lets Scarab reach it) or
    /// `left` (not enabled: what it set applies again if it is).
    pub repository_state: String,
    /// `environment_rules` | `privilege_grant` | `policy_exception` | `policy` |
    /// `cloud_identity` | `secret`.
    pub kind: String,
    /// The name of the secret, cloud identity, Policy or Environment.
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    /// The Policy's or cloud identity's id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// `weaker` | `different` | `stricter` | `own`.
    pub verdict: String,
    /// What the org has, in words. Never a secret's value.
    pub org: String,
    /// What the repository has, in words. Never a secret's value.
    pub here: String,
    /// What the difference means.
    pub explanation: String,
    /// Unix ms. Absent: not recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<i64>,
    /// The handle of who changed it last. Absent: not recorded.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<String>,
}

/// Counts over the enabled repositories, whatever the filters.
#[derive(Debug, Serialize, ToSchema)]
pub struct DifferencesSummaryDto {
    /// How many repositories the org has enabled.
    pub repositories: usize,
    /// How many of them have a row that is not `own`.
    pub differing: usize,
    pub weaker: usize,
    pub different: usize,
    pub stricter: usize,
    /// Settings of a repository that replace or change nothing of the org's.
    pub own: usize,
    /// Rows that are not `own`, by kind.
    pub by_kind: BTreeMap<String, usize>,
}

/// A repository that is not enabled and has settings.
#[derive(Debug, Serialize, ToSchema)]
pub struct LeftRepositoryDto {
    pub repository: String,
    pub settings: usize,
}

/// What gives access to one repository, which other pages list.
#[derive(Debug, Serialize, ToSchema)]
pub struct ElsewhereDto {
    pub roles: i64,
    /// API tokens that work now.
    pub tokens: i64,
    /// Roles of service accounts.
    pub service_account_roles: i64,
}

/// Whether a part of the list was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum PartState {
    Read,
    /// Its names are for an Admin of the org.
    AdminOnly,
    NotConfigured,
    /// It could not be read. The list has no row of it, which says nothing of
    /// whether there are any.
    Failed,
}

impl PartState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::AdminOnly => "admin_only",
            Self::NotConfigured => "not_configured",
            Self::Failed => "failed",
        }
    }
}

/// What an org's repositories set differently from it.
#[derive(Debug, Serialize, ToSchema)]
pub struct RepositoryDifferencesDto {
    /// Unix ms.
    pub read_at: i64,
    pub summary: DifferencesSummaryDto,
    /// The enabled repositories that have a row that is not `own`, by name; at
    /// most 1000. None with `limit=0`.
    pub repositories: Vec<String>,
    pub secrets: PartState,
    pub cloud_identities: PartState,
    pub rows: Vec<DifferenceDto>,
    /// Ask for the next page with it. Absent: this is the last.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
    /// Repositories that are not enabled and have settings, by name; at most
    /// 200.
    pub left: Vec<LeftRepositoryDto>,
    pub left_total: usize,
    pub elsewhere: ElsewhereDto,
}

/// Everything the repositories of an org set differently from it, the weakest
/// first. Read on the org; the names of secrets and cloud identities are for an
/// Admin of it. CSV has every row, those of repositories that are not enabled
/// too, and ends with a row of the kind `end_of_differences` that has the number
/// of rows before it as its name: a file without it is not whole. Each CSV is a
/// security event. No answer holds a secret's value.
#[utoipa::path(
    get,
    path = "/v1/orgs/{org}/repository-differences",
    params(
        ("org" = String, Path, description = "org"),
        ("verdict" = Option<String>, Query, description = "only `weaker`, `different`, `stricter` or `own`"),
        ("kind" = Option<String>, Query, description = "only one kind of setting"),
        ("repository" = Option<String>, Query, description = "only this repository; also with `format=csv`"),
        ("include_own" = Option<bool>, Query, description = "also settings that replace or change nothing of the org's"),
        ("state" = Option<String>, Query, description = "`enabled` (the default), or `left`: the repositories that are not enabled"),
        ("limit" = Option<usize>, Query, description = "rows of a page, at most 1000 (200 by default); 0 gives the counts only"),
        ("cursor" = Option<String>, Query, description = "`next_cursor` of the page before"),
        ("format" = Option<String>, Query, description = "`json` (the default) or `csv`")
    ),
    summary = "What repositories set differently from the org",
    responses(
        (status = 200, body = RepositoryDifferencesDto, description = "as `text/csv` with `format=csv`"),
        (status = 400, description = "an unknown parameter or value, or a filter that CSV does not take"),
        (status = 401, description = "not signed in"),
        (status = 403, description = "no Read on the org"),
        (status = 404, description = "not configured"),
        (status = 413, description = "a CSV of more than 50,000 rows (`repository_differences_too_large`, JSON): name a repository"),
        (status = 503, description = "a CSV: a part of the list could not be read, or the security event log is unavailable")
    )
)]
pub(crate) async fn repository_differences(
    State(st): State<AppState>,
    headers: HeaderMap,
    Path(org): Path<String>,
    Query(q): Query<DifferencesQuery>,
) -> Result<Response, ApiError> {
    let scope = rbac_scope(&org, None);
    let caller = authorize_scoped_caller(&st, &headers, Action::Read, Some(&scope)).await?;
    let asked = Asked::parse(q)?;
    let admin = caller.may_globally(Action::Administer)
        || caller.may(&st, Action::Administer, &scope).await?;
    let db = st.repository_settings.clone().ok_or(ApiError::NotFound)?;
    let now = st.clock.now().await.0;
    let settings = db.repository_settings(&org, now).await?;
    let read = Read {
        st: &st,
        db: &db,
        org: &org,
        now,
        secrets: secrets(&st, &org, admin).await,
        identities: identities(&st, &org, admin).await,
        settings,
    };
    match asked {
        Asked::Csv { repository } => read.csv(&caller, repository).await,
        Asked::Page(page) => Ok(Json(read.page(page).await?).into_response()),
    }
}

/// A checked [`DifferencesQuery`].
enum Asked {
    Csv { repository: Option<String> },
    Page(Page),
}

struct Page {
    verdict: Option<Verdict>,
    kind: Option<Kind>,
    /// By its key.
    repository: Option<String>,
    include_own: bool,
    left: bool,
    limit: usize,
    after: Option<SortKey>,
}

impl Asked {
    fn parse(q: DifferencesQuery) -> Result<Self, ApiError> {
        let repository = q
            .repository
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty());
        match q.format.as_deref().unwrap_or("json") {
            "json" => {}
            "csv" => {
                let filtered = q.verdict.is_some()
                    || q.kind.is_some()
                    || q.include_own
                    || q.state.is_some()
                    || q.limit.is_some()
                    || q.cursor.is_some();
                if filtered {
                    return Err(ApiError::BadRequest(
                        "a CSV has every row: of the filters it takes `repository` only".into(),
                    ));
                }
                return Ok(Self::Csv { repository });
            }
            other => {
                return Err(ApiError::BadRequest(format!(
                    "unknown format `{other}`: want json or csv"
                )))
            }
        }
        let verdict = q
            .verdict
            .map(|v| verdict_of(&v).ok_or_else(|| unknown("verdict", &v)))
            .transpose()?;
        let kind = q
            .kind
            .map(|k| kind_of(&k).ok_or_else(|| unknown("kind", &k)))
            .transpose()?;
        let left = match q.state.as_deref() {
            None | Some("enabled") => false,
            Some("left") => true,
            Some(other) => return Err(unknown("state", other)),
        };
        let limit = q.limit.unwrap_or(DEFAULT_LIMIT);
        if limit > MAX_LIMIT {
            return Err(ApiError::BadRequest(format!(
                "limit is at most {MAX_LIMIT}"
            )));
        }
        let after = q
            .cursor
            .map(|c| {
                cursor_key(&c)
                    .ok_or_else(|| ApiError::BadRequest("the cursor does not read".into()))
            })
            .transpose()?;
        Ok(Self::Page(Page {
            include_own: q.include_own || left || verdict == Some(Verdict::Own),
            verdict,
            kind,
            repository: repository.map(|r| project_name_key(&r)),
            left,
            limit,
            after,
        }))
    }
}

fn unknown(what: &str, value: &str) -> ApiError {
    ApiError::BadRequest(format!("unknown {what} `{value}`"))
}

fn verdict_of(s: &str) -> Option<Verdict> {
    Verdict::ALL.into_iter().find(|v| v.as_str() == s)
}

fn kind_of(s: &str) -> Option<Kind> {
    Kind::ALL.into_iter().find(|k| k.as_str() == s)
}

impl Page {
    fn admits(&self, d: &Difference) -> bool {
        (d.state == RepositoryState::Left) == self.left
            && (self.include_own || d.verdict != Verdict::Own)
            && self.verdict.is_none_or(|v| v == d.verdict)
            && self.kind.is_none_or(|k| k == d.kind)
            && self
                .repository
                .as_ref()
                .is_none_or(|r| *r == project_name_key(&d.repository))
            && self
                .after
                .as_ref()
                .is_none_or(|after| d.sort_key() > *after)
    }
}

/// A row's sort key as an opaque string.
fn cursor(d: &Difference) -> String {
    let (verdict, repository, kind, name, environment, id) = d.sort_key();
    let key = serde_json::json!([
        verdict.as_str(),
        repository,
        kind.as_str(),
        name,
        environment,
        id
    ]);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(key.to_string())
}

fn cursor_key(cursor: &str) -> Option<SortKey> {
    let json = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(cursor)
        .ok()?;
    let (verdict, repository, kind, name, environment, id): (
        String,
        String,
        String,
        String,
        String,
        String,
    ) = serde_json::from_slice(&json).ok()?;
    Some((
        verdict_of(&verdict)?,
        repository,
        kind_of(&kind)?,
        name,
        environment,
        id,
    ))
}

/// A part of the list that not everybody may read.
struct Part<T> {
    state: PartState,
    found: Vec<T>,
}

impl<T> Part<T> {
    fn without(state: PartState) -> Self {
        Self {
            state,
            found: Vec::new(),
        }
    }

    fn of<E: std::fmt::Display>(read: Result<Vec<T>, E>, what: &str) -> Self {
        match read {
            Ok(found) => Self {
                state: PartState::Read,
                found,
            },
            Err(e) => {
                tracing::warn!(error = %e, "repository differences: the {what} could not be read");
                Self::without(PartState::Failed)
            }
        }
    }
}

/// The names of the org's secrets by scope.
async fn secrets(st: &AppState, org: &str, admin: bool) -> Part<(SecretScope, Vec<String>)> {
    match &st.secrets {
        None => Part::without(PartState::NotConfigured),
        Some(_) if !admin => Part::without(PartState::AdminOnly),
        Some(store) => Part::of(store.secret_scopes(org).await, "secret names"),
    }
}

async fn identities(st: &AppState, org: &str, admin: bool) -> Part<CloudIdentity> {
    match &st.cloud_identities {
        None => Part::without(PartState::NotConfigured),
        Some(_) if !admin => Part::without(PartState::AdminOnly),
        Some(store) => Part::of(store.cloud_identities_of(org).await, "cloud identities"),
    }
}

/// What was read for one answer.
struct Read<'a> {
    st: &'a AppState,
    db: &'a PostgresDb,
    org: &'a str,
    now: i64,
    settings: RepositorySettings,
    secrets: Part<(SecretScope, Vec<String>)>,
    identities: Part<CloudIdentity>,
}

impl Read<'_> {
    /// `named`: also look up who the approvers are, which counts do not need.
    async fn differences(&self, named: bool) -> Vec<Difference> {
        let approvers = if named {
            Stored::approvers(&self.settings)
        } else {
            BTreeSet::new()
        };
        let people = self.st.approvers().people(self.org, approvers, false).await;
        Stored::new(
            self.org,
            &self.settings,
            &self.secrets.found,
            &self.identities.found,
            &people,
        )
        .compare()
    }

    async fn page(&self, page: Page) -> Result<RepositoryDifferencesDto, ApiError> {
        let all = self.differences(page.limit > 0).await;
        let summary = summary(&all, self.settings.repositories.len());
        let (left, left_total) = left(&all);
        let repositories = differing(&all)
            .into_iter()
            .take(if page.limit > 0 { MAX_NAMED } else { 0 })
            .map(str::to_string)
            .collect();
        // One more than asked for says whether there is a next page.
        let mut rows: Vec<Difference> = all
            .into_iter()
            .filter(|d| page.limit > 0 && page.admits(d))
            .take(page.limit + 1)
            .collect();
        let more = rows.len() > page.limit;
        rows.truncate(page.limit);
        let next_cursor = rows.last().filter(|_| more).map(cursor);
        Ok(RepositoryDifferencesDto {
            read_at: self.now,
            summary,
            repositories,
            secrets: self.secrets.state,
            cloud_identities: self.identities.state,
            rows: self.rows(rows).await?,
            next_cursor,
            left,
            left_total,
            elsewhere: ElsewhereDto {
                roles: self.settings.elsewhere.roles,
                tokens: self.settings.elsewhere.tokens,
                service_account_roles: self.settings.elsewhere.service_account_roles,
            },
        })
    }

    /// Each difference with who changed it last, and when.
    async fn rows(&self, differences: Vec<Difference>) -> Result<Vec<DifferenceDto>, ApiError> {
        let wanted: Vec<ChangeOf> = differences
            .iter()
            .filter_map(|d| match &d.change {
                LastChange::Known(_) => None,
                LastChange::Logged(of) | LastChange::TimeKnown { who: of, .. } => Some(of.clone()),
            })
            .collect();
        let mut logged = Vec::with_capacity(wanted.len());
        for batch in wanted.chunks(LOG_BATCH) {
            logged.extend(self.db.last_changes(self.org, batch).await?);
        }
        let mut logged = logged.into_iter();
        let changes: Vec<Option<Change>> = differences
            .iter()
            .map(|d| match &d.change {
                LastChange::Known(change) => Some(change.clone()),
                LastChange::Logged(_) => logged.next().flatten(),
                LastChange::TimeKnown { at, .. } => Some(Change {
                    at: *at,
                    by: logged.next().flatten().and_then(|c| c.by),
                }),
            })
            .collect();
        let authors = changes.iter().flatten().filter_map(|c| c.by.as_deref());
        let people = People::lookup(self.st.identities.as_deref(), authors).await;
        Ok(differences
            .into_iter()
            .zip(changes)
            .map(|(d, change)| DifferenceDto {
                repository: d.repository,
                repository_state: d.state.as_str().to_string(),
                kind: d.kind.as_str().to_string(),
                name: d.name,
                environment: d.environment,
                id: d.id,
                verdict: d.verdict.as_str().to_string(),
                org: d.org,
                here: d.here,
                explanation: d.explanation,
                changed_at: change.as_ref().map(|c| c.at),
                changed_by: change.and_then(|c| people.handle_opt(c.by.as_deref())),
            })
            .collect())
    }

    /// Every row as a file. One that would leave out a part that could not be
    /// read is not answered, and neither is one that cannot be recorded.
    async fn csv(&self, caller: &Caller, repository: Option<String>) -> Result<Response, ApiError> {
        if [self.secrets.state, self.identities.state].contains(&PartState::Failed) {
            return Err(ApiError::Unavailable(
                "the names of secrets or cloud identities could not be read, so the file would \
                 not be whole; try again"
                    .into(),
            ));
        }
        let mut all = self.differences(true).await;
        if let Some(only) = repository.as_deref().map(project_name_key) {
            all.retain(|d| project_name_key(&d.repository) == only);
        }
        if all.len() > MAX_CSV_ROWS {
            return Err(ApiError::Coded {
                status: StatusCode::PAYLOAD_TOO_LARGE,
                code: "repository_differences_too_large",
                message: format!(
                    "the list has more than {MAX_CSV_ROWS} rows, too many for one file: name a \
                     repository with `repository`"
                ),
            });
        }
        let rows = self.rows(all).await?;
        self.record(caller, repository.as_deref()).await?;
        let hidden = [
            ("secrets", self.secrets.state),
            ("cloud identities", self.identities.state),
        ];
        let body = csv_file(&rows, &hidden);
        let response = ([(header::CONTENT_TYPE, "text/csv; charset=utf-8")], body).into_response();
        let of: Vec<&str> = std::iter::once(self.org)
            .chain(repository.as_deref())
            .collect();
        Ok(csv::download(response, "differences", &of, self.now, "csv"))
    }

    /// Record the export: it names what every repository sets, and leaves.
    async fn record(&self, caller: &Caller, repository: Option<&str>) -> Result<(), ApiError> {
        let Some(log) = self.st.security_events.as_deref() else {
            return Ok(());
        };
        let mut event = step_up::caller_event(
            caller,
            kind::REPOSITORY_DIFFERENCES_READ,
            &ops::REPOSITORY_DIFFERENCES_READ,
            Some(self.org.to_string()),
            self.org,
            self.now,
        );
        event.detail = serde_json::json!({ "format": "csv", "repository": repository });
        log.append(&event).await.map(|_| ()).map_err(|e| {
            tracing::error!(error = %e, "repository_differences.read could not be recorded; refusing");
            ApiError::Unavailable(
                "the security event log is unavailable, so the file was not answered".into(),
            )
        })
    }
}

/// The enabled repositories with a row that is not `own`, by name.
fn differing(all: &[Difference]) -> BTreeSet<&str> {
    all.iter()
        .filter(|d| d.state != RepositoryState::Left && d.verdict != Verdict::Own)
        .map(|d| d.repository.as_str())
        .collect()
}

fn summary(all: &[Difference], repositories: usize) -> DifferencesSummaryDto {
    let here = || all.iter().filter(|d| d.state != RepositoryState::Left);
    let count = |v: Verdict| here().filter(|d| d.verdict == v).count();
    let mut by_kind = BTreeMap::new();
    for d in here().filter(|d| d.verdict != Verdict::Own) {
        *by_kind.entry(d.kind.as_str().to_string()).or_insert(0) += 1;
    }
    DifferencesSummaryDto {
        repositories,
        differing: differing(all).len(),
        weaker: count(Verdict::Weaker),
        different: count(Verdict::Different),
        stricter: count(Verdict::Stricter),
        own: count(Verdict::Own),
        by_kind,
    }
}

/// The repositories that are not enabled, the first [`MAX_LEFT`] by name, and
/// how many there are.
fn left(all: &[Difference]) -> (Vec<LeftRepositoryDto>, usize) {
    let mut left: BTreeMap<String, LeftRepositoryDto> = BTreeMap::new();
    for d in all.iter().filter(|d| d.state == RepositoryState::Left) {
        left.entry(project_name_key(&d.repository))
            .or_insert_with(|| LeftRepositoryDto {
                repository: d.repository.clone(),
                settings: 0,
            })
            .settings += 1;
    }
    let total = left.len();
    (left.into_values().take(MAX_LEFT).collect(), total)
}

const COLUMNS: [&str; 12] = [
    "kind",
    "name",
    "repository",
    "enabled",
    "environment",
    "verdict",
    "org_has",
    "repository_has",
    "explanation",
    "changed_at",
    "changed_by",
    "id",
];

/// The `kind` of the last CSV row, which has the number of rows before it as its
/// `name`.
const END: &str = "end_of_differences";

/// The `kind` of a row that says a part is left out, and why.
const NOT_SHOWN: &str = "not_shown";

fn csv_file(rows: &[DifferenceDto], parts: &[(&str, PartState)]) -> String {
    let mut out = csv::row(&COLUMNS);
    let mut before = 0;
    let mut push = |cells: [String; COLUMNS.len()]| {
        out.push_str(&csv::row(&cells));
        before += 1;
        before
    };
    let note = |kind: &str, name: String, explanation: &str| {
        let mut cells: [String; COLUMNS.len()] = Default::default();
        cells[0] = kind.to_string();
        cells[1] = name;
        cells[8] = explanation.to_string();
        cells
    };
    let text = |v: &Option<String>| v.clone().unwrap_or_default();
    let mut written = 0;
    for r in rows {
        written = push([
            r.kind.clone(),
            r.name.clone(),
            r.repository.clone(),
            if r.repository_state == RepositoryState::Left.as_str() {
                "no"
            } else {
                "yes"
            }
            .into(),
            text(&r.environment),
            r.verdict.clone(),
            r.org.clone(),
            r.here.clone(),
            r.explanation.clone(),
            r.changed_at.map_or_else(|| "not recorded".into(), csv::utc),
            r.changed_by
                .clone()
                .unwrap_or_else(|| "not recorded".into()),
            text(&r.id),
        ]);
    }
    for (what, state) in parts.iter().filter(|(_, s)| *s != PartState::Read) {
        written = push(note(NOT_SHOWN, (*what).to_string(), state.as_str()));
    }
    push(note(END, written.to_string(), ""));
    out
}
