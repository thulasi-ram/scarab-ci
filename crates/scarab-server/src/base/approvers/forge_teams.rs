//! Reading who is in the forge teams an org's approvers name (ADR-0098 §4).
//!
//! Scarab keeps a copy of each team's members. A team is read again when
//! someone approves a gate whose rules name it ([`ForgeTeams::read_for`]),
//! unless the last good read began under 60 s ago, and every 15 minutes with
//! nobody asking ([`ForgeTeams::pass`]). Everything else uses the copy
//! ([`ForgeTeams::copies`]) and never calls the forge.
//!
//! A read that fails changes no members. An approval then counts nobody
//! through the team, whatever the copy says; a launch and a wait timer's
//! release count the copy's people until it is an hour old.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::http::StatusCode;
use scarab_engine::Clock;
use scarab_forge::{
    ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind, ForgeTeam,
};
use scarab_identity::security_event_kind::FORGE_GROUP_MEMBERS_CHANGED;
use scarab_identity::{
    FailedRead, ForgeGroup, ForgeGroupMember, ForgeGroupStore, ForgeLogin, MemberGroupError,
    MemberGroupId, MemberGroupKind, MembersChange, SecurityEvent, COPY_FRESH_MS, COPY_MAX_AGE_MS,
    MAX_GROUP_MEMBERS,
};

use crate::base::error::ApiError;

/// The longest an approval waits for the forge, over all the teams it needs.
const READ_WITHIN: Duration = Duration::from_secs(5);

/// The longest an admin's list of an account's teams takes: more pages.
const LIST_WITHIN: Duration = Duration::from_secs(20);

/// How often a replica looks for teams nobody read for 15 minutes.
const PASS_EVERY: Duration = Duration::from_secs(60);

/// How long after a failed read the next one waits.
const RETRY_MS: i64 = 10 * 1000;

/// The same after a rate limit that did not say how long, and the longest
/// wait taken from one that did.
const RATE_LIMIT_MS: i64 = 60 * 1000;
const RATE_LIMIT_MAX_MS: i64 = 60 * 60 * 1000;

/// How many times one person makes this replica ask a forge about a team in
/// [`ASKING_WINDOW_MS`].
const ASKS_PER_PERSON: usize = 10;
const ASKING_WINDOW_MS: i64 = 60 * 1000;

/// The `caller`, and for want of a person the `subject`, of the event of a
/// team whose members changed.
const TEAM_READ_CALLER: &str = "server:forge_teams";

/// Reads the members of forge teams, and keeps the copies.
pub struct ForgeTeams {
    groups: Arc<dyn ForgeGroupStore>,
    connections: Arc<dyn ForgeConnectionStore>,
    adapters: Arc<dyn ForgeAdapters>,
    /// Each login provider on a forge.
    logins: Vec<ForgeLogin>,
    clock: Arc<dyn Clock>,
    /// When each person made this replica ask a forge, within the window.
    asked: Mutex<HashMap<String, Vec<i64>>>,
}

/// Why an approval could not be judged at all.
#[derive(Debug)]
pub(crate) enum NotJudged {
    /// The person asked too often; they may ask again in this many seconds.
    AskedTooOften {
        retry_after_secs: u64,
    },
    Store(String),
}

impl From<NotJudged> for ApiError {
    fn from(e: NotJudged) -> Self {
        match e {
            NotJudged::AskedTooOften { retry_after_secs } => ApiError::AskedTooOften {
                retry_after_secs,
                message: format!(
                    "you had Scarab ask the forge about teams {ASKS_PER_PERSON} times in the last \
                     minute; try again in {retry_after_secs} s"
                ),
            },
            NotJudged::Store(e) => ApiError::Unavailable(format!(
                "Scarab could not read who may approve, so nothing was recorded; try again: {e}"
            )),
        }
    }
}

/// What reading the teams of an approval came to.
#[derive(Default)]
pub(crate) struct TeamsRead {
    /// Each team that gave no answer, with why, by id.
    pub unanswered: HashMap<String, String>,
    /// The person was over the limit, so no team was asked about: what to
    /// answer someone who counts through a team alone.
    pub too_often: Option<NotJudged>,
}

/// A read that brought no members.
struct NoAnswer {
    /// A clause: "GitHub did not answer".
    cause: String,
    unreadable: bool,
    /// The wait a rate limit asked for.
    rate_limited: Option<i64>,
}

impl NoAnswer {
    fn new(cause: String) -> Self {
        Self {
            cause,
            unreadable: false,
            rate_limited: None,
        }
    }

    fn unreadable(cause: String) -> Self {
        Self {
            unreadable: true,
            ..Self::new(cause)
        }
    }

    /// `e`, which `forge` answered. What the forge sent goes to the log; the
    /// cause a person reads is in fixed words.
    fn from_forge(forge: &str, e: ForgeError) -> Self {
        match e {
            ForgeError::RateLimited {
                retry_after_secs, ..
            } => Self {
                rate_limited: Some(retry_after_secs.map_or(RATE_LIMIT_MS, |s| {
                    i64::try_from(s)
                        .unwrap_or(i64::MAX)
                        .saturating_mul(1000)
                        .clamp(RETRY_MS, RATE_LIMIT_MAX_MS)
                })),
                ..Self::new(format!("{forge}'s rate limit is reached"))
            },
            ForgeError::NotFound(_) => Self::unreadable(format!(
                "{forge} says there is no such team, or hides it from Scarab"
            )),
            ForgeError::Forbidden(why) | ForgeError::Unsupported(why) => {
                Self::unreadable(format!("{forge} does not let Scarab read the team ({why})"))
            }
            other => {
                tracing::warn!(error = %other, "a forge gave no answer about a team");
                Self::new(format!("{forge} did not answer"))
            }
        }
    }
}

/// What people call the forge.
fn forge_name(kind: ForgeKind) -> &'static str {
    match kind {
        ForgeKind::GitHub => "GitHub",
        ForgeKind::Forgejo => "Forgejo",
    }
}

/// `ms` as people read an age or a wait.
fn span(ms: i64) -> String {
    let s = ms.max(0) / 1000;
    match s {
        0..=59 => format!("{s} s"),
        60..=7199 => format!("{} min", s / 60),
        7200..=172_799 => format!("{} hours", s / 3600),
        _ => format!("{} days", s / 86_400),
    }
}

/// Why an approval may not use `g`'s copy now, as a sentence without its full
/// stop; `None` when it may.
fn unanswered(g: &ForgeGroup, now: i64) -> Option<String> {
    if g.is_fresh(now) {
        return None;
    }
    if g.is_being_read(now) {
        return Some(format!(
            "Scarab is asking the forge who is in `{}` right now; try again in a few seconds",
            g.path
        ));
    }
    let wait = g.next_read_at - now;
    Some(match &g.read_error {
        Some(cause) if wait > 0 => format!(
            "{cause}, so Scarab cannot check who is in `{}`; it can ask again in {}",
            g.path,
            span(wait.max(1000))
        ),
        Some(cause) => format!("{cause}, so Scarab cannot check who is in `{}`", g.path),
        None => format!("Scarab has not checked who is in `{}` just now", g.path),
    })
}

/// Why a launch or a wait timer's release counts nobody through `g`'s copy,
/// as a sentence without its full stop; `None` while it is an hour old or
/// less.
pub(crate) fn too_old(g: &ForgeGroup, now: i64) -> Option<String> {
    let age = now - g.read_at;
    if age <= COPY_MAX_AGE_MS {
        return None;
    }
    let last = format!("Scarab last read `{}` {} ago", g.path, span(age));
    Some(match &g.read_error {
        Some(cause) if g.unreadable => format!(
            "{last} and cannot read it now: {cause}. An org admin can list other approvers on \
             the environment"
        ),
        Some(cause) => format!("{last}, so it cannot tell who is still in it: {cause}"),
        None => format!("{last}, so it cannot tell who is still in it"),
    })
}

/// What a page says beside the members of `g` when the last read failed. An
/// old copy alone is no problem: a team no Environment names is not read.
pub(crate) fn problem(g: &ForgeGroup, now: i64) -> Option<String> {
    let cause = g.read_error.as_ref()?;
    let refused = format!("{cause}. Approvals through this team are refused until it can be read");
    Some(if now - g.read_at > COPY_MAX_AGE_MS {
        format!("{refused}, and deploys already approved through it do not start.")
    } else {
        format!("{refused}.")
    })
}

impl ForgeTeams {
    /// `logins`: each login provider's id with its `forge_url`; a provider
    /// without one is left out by the caller.
    pub fn new(
        groups: Arc<dyn ForgeGroupStore>,
        connections: Arc<dyn ForgeConnectionStore>,
        adapters: Arc<dyn ForgeAdapters>,
        logins: Vec<(String, String)>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        let logins = logins
            .into_iter()
            .map(|(provider, url)| ForgeLogin {
                provider,
                forge_url: url.trim_end_matches('/').to_string(),
            })
            .collect();
        Self {
            groups,
            connections,
            adapters,
            logins,
            clock,
            asked: Mutex::default(),
        }
    }

    pub(crate) async fn now(&self) -> i64 {
        self.clock.now().await.0
    }

    /// Those of `ids` that are teams of `org`, as last read.
    pub(crate) async fn copies(
        &self,
        org: &str,
        ids: &[String],
    ) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        self.groups.forge_groups_by_id(org, ids, &self.logins).await
    }

    /// `org`'s teams, as last read.
    pub(crate) async fn all(&self, org: &str) -> Result<Vec<ForgeGroup>, MemberGroupError> {
        self.groups.forge_groups(org, &self.logins).await
    }

    /// Read those of `org`'s teams `ids` whose copy is not fresh, for `who`,
    /// who is approving. Each team that gave no answer comes with why: nobody
    /// counts through it for this approval, whatever its copy says. So does
    /// each team left out because `who` asked too often.
    pub(crate) async fn read_for(
        &self,
        who: &str,
        org: &str,
        ids: &[String],
    ) -> Result<TeamsRead, NotJudged> {
        let store = |e: MemberGroupError| NotJudged::Store(e.to_string());
        let now = self.now().await;
        let mut copies = self.copies(org, ids).await.map_err(store)?;
        let mut due: Vec<&ForgeGroup> = copies
            .iter()
            .filter(|g| !g.is_fresh(now) && g.next_read_at <= now)
            .collect();
        let mut too_often = None;
        if !due.is_empty() {
            // The longest unread first: with more teams than one person may
            // ask about at a time, each gets its turn.
            due.sort_by_key(|g| g.tried_at);
            let may = match self.asks(who, due.len(), now) {
                Ok(may) => may,
                Err(e) => {
                    too_often = Some(e);
                    0
                }
            };
            let mut claimed = Vec::with_capacity(may);
            for g in &due[..may] {
                claimed.extend(self.groups.claim_read(&g.id, now).await.map_err(store)?);
            }
            let mut reads = Vec::with_capacity(claimed.len());
            for g in &claimed {
                reads.push(self.read(g));
            }
            futures::future::join_all(reads).await;
            copies = self.copies(org, ids).await.map_err(store)?;
        }
        let now = self.now().await;
        let unanswered = copies
            .iter()
            .filter_map(|g| Some((g.id.clone(), unanswered(g, now)?)))
            .collect();
        Ok(TeamsRead {
            unanswered,
            too_often,
        })
    }

    /// Count `wanted` requests to a forge against `who`: how many of them
    /// they may make now, at least one.
    fn asks(&self, who: &str, wanted: usize, now: i64) -> Result<usize, NotJudged> {
        let mut asked = self.asked.lock().unwrap();
        for times in asked.values_mut() {
            times.retain(|at| now - at < ASKING_WINDOW_MS);
        }
        asked.retain(|_, times| !times.is_empty());
        let times = asked.entry(who.to_string()).or_default();
        let may = wanted.min(ASKS_PER_PERSON.saturating_sub(times.len()));
        if may == 0 {
            let free_at = times.iter().min().map_or(now, |at| at + ASKING_WINDOW_MS);
            return Err(NotJudged::AskedTooOften {
                retry_after_secs: u64::try_from((free_at - now + 999) / 1000)
                    .unwrap_or(1)
                    .max(1),
            });
        }
        times.extend(std::iter::repeat_n(now, may));
        Ok(may)
    }

    /// Ask the forge who is in `claimed`, whose turn this replica holds, and
    /// record the answer. The turn runs out by itself when it cannot be
    /// recorded.
    async fn read(&self, claimed: &ForgeGroup) {
        let recorded = match self.ask(claimed).await {
            Ok(members) => {
                let event = |g: &ForgeGroup, change: &MembersChange| {
                    members_changed(g, change, claimed.tried_at)
                };
                self.groups
                    .store_read(&claimed.id, claimed.tried_at, &members, &event)
                    .await
                    .map(|_| ())
            }
            Err(no) => {
                tracing::warn!(
                    org = %claimed.org,
                    team = %claimed.path,
                    cause = %no.cause,
                    "could not read who is in a forge team approvers name"
                );
                let at = self.now().await;
                let failure = FailedRead {
                    at,
                    cause: no.cause,
                    unreadable: no.unreadable,
                    next_read_at: at + no.rate_limited.unwrap_or(RETRY_MS),
                    whole_account: no.rate_limited.is_some(),
                };
                self.groups.store_failure(claimed, &failure).await
            }
        };
        if let Err(e) = recorded {
            tracing::warn!(team = %claimed.path, error = %e, "could not record a read of a forge team");
        }
    }

    /// Who is in `group` now, asked through the connection that serves its
    /// org and its account.
    async fn ask(&self, group: &ForgeGroup) -> Result<Vec<ForgeGroupMember>, NoAnswer> {
        let connections = self.connections.list_connections().await.map_err(|e| {
            NoAnswer::new(format!("Scarab could not read its forge connections ({e})"))
        })?;
        let serves = |c: &ForgeConnection| {
            c.org.as_deref() == Some(group.org.as_str())
                && c.account_id == Some(group.account_id)
                && c.base_url.trim_end_matches('/') == group.forge_url
        };
        let Some(connection) = connections.into_iter().find(serves) else {
            return Err(NoAnswer::unreadable(format!(
                "no connection of `{}` serves the forge account the team belongs to",
                group.org
            )));
        };
        self.members(&connection, group.account_id, group.team_id)
            .await
    }

    /// Who is in team `team` of `account`, asked through `connection`.
    async fn members(
        &self,
        connection: &ForgeConnection,
        account: u64,
        team: u64,
    ) -> Result<Vec<ForgeGroupMember>, NoAnswer> {
        let forge = forge_name(connection.kind);
        let read = async {
            self.adapters
                .adapter_for_connection(connection)
                .await?
                .team_members(account, team, MAX_GROUP_MEMBERS)
                .await
        };
        let members = tokio::time::timeout(READ_WITHIN, read)
            .await
            .map_err(|_| {
                NoAnswer::new(format!(
                    "{forge} did not answer within {} s",
                    READ_WITHIN.as_secs()
                ))
            })?
            .map_err(|e| NoAnswer::from_forge(forge, e))?;
        if members.len() > MAX_GROUP_MEMBERS {
            return Err(NoAnswer::unreadable(format!(
                "the team has more than {MAX_GROUP_MEMBERS} members, which is more than Scarab \
                 reads"
            )));
        }
        Ok(members
            .into_iter()
            .map(|m| ForgeGroupMember {
                account_id: m.external_id,
                login: m.login,
                person: None,
            })
            .collect())
    }

    /// Read every team some Environment names that nobody read for 15
    /// minutes, one at a time; how many were read. A replica takes each
    /// team's turn, so several share the work. A rate limit puts off every
    /// team of the connection, so none of them is due any more.
    pub async fn pass(&self) -> usize {
        let mut read = 0;
        loop {
            match self.groups.claim_due(self.now().await).await {
                Ok(Some(claimed)) => {
                    self.read(&claimed).await;
                    read += 1;
                }
                Ok(None) => return read,
                Err(e) => {
                    tracing::warn!(error = %e, "could not look for forge teams to read");
                    return read;
                }
            }
        }
    }

    /// Run [`pass`](Self::pass) at once and then every minute, on each
    /// replica that drives Runs: its own task, until dropped with the
    /// process.
    pub fn spawn(self: Arc<Self>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            loop {
                self.pass().await;
                tokio::time::sleep(PASS_EVERY).await;
            }
        })
    }

    /// `org`'s connections whose teams may be named, each with the account it
    /// serves, or a 409 saying why there is none. With `only`, that one, or a
    /// 404 when the org has no such connection.
    pub(crate) async fn connections_of(
        &self,
        org: &str,
        only: Option<&str>,
    ) -> Result<Vec<(ForgeConnection, u64)>, ApiError> {
        let all = self.connections.list_connections().await;
        let all = all.map_err(|e| ApiError::Unavailable(e.to_string()))?;
        let mut usable = Vec::new();
        let mut why = None;
        for c in all {
            if c.org.as_deref() != Some(org) || only.is_some_and(|id| id != c.id) {
                continue;
            }
            match self.nameable(&c) {
                Ok(account) => usable.push((c, account)),
                Err(e) => why = Some(e),
            }
        }
        match why {
            _ if !usable.is_empty() => Ok(usable),
            Some(why) => Err(ApiError::Conflict(why)),
            None if only.is_some() => Err(ApiError::NotFound),
            None => Err(ApiError::Conflict(format!(
                "`{org}` has no forge connection"
            ))),
        }
    }

    /// The account whose teams `connection` lets an org name, or why it lets
    /// it name none.
    fn nameable(&self, connection: &ForgeConnection) -> Result<u64, String> {
        let forge = forge_name(connection.kind);
        let url = connection.base_url.trim_end_matches('/');
        if !self.logins.iter().any(|l| l.forge_url == url) {
            return Err(format!(
                "nobody signs in to Scarab through {forge}, so Scarab cannot tell who the members \
                 of its teams are; use a Scarab group"
            ));
        }
        connection.account_id.ok_or_else(|| {
            format!(
                "Scarab does not know yet which {forge} account connection `{}` serves; try again \
                 in a few minutes",
                connection.id
            )
        })
    }

    /// The teams of `account` that `connection` can see, asked of the forge
    /// now for `who`.
    pub(crate) async fn teams(
        &self,
        who: &str,
        connection: &ForgeConnection,
        account: u64,
    ) -> Result<Vec<ForgeTeam>, ApiError> {
        self.asks(who, 1, self.now().await)?;
        let forge = forge_name(connection.kind);
        let name = connection
            .account_login
            .as_deref()
            .or(connection.org.as_deref())
            .unwrap_or_default();
        let listed = async {
            self.adapters
                .adapter_for_connection(connection)
                .await?
                .list_teams(name, account)
                .await
        };
        match tokio::time::timeout(LIST_WITHIN, listed).await {
            Ok(Ok(teams)) => Ok(teams),
            Ok(Err(e)) => Err(ApiError::Conflict(NoAnswer::from_forge(forge, e).cause)),
            Err(_) => Err(ApiError::Conflict(format!(
                "{forge} did not answer within {} s",
                LIST_WITHIN.as_secs()
            ))),
        }
    }

    /// `team` of `account`, read now through `connection` for `who`, as a new
    /// group of the connection's org.
    pub(crate) async fn read_new(
        &self,
        who: &str,
        connection: &ForgeConnection,
        account: u64,
        team: ForgeTeam,
    ) -> Result<ForgeGroup, ApiError> {
        let now = self.now().await;
        self.asks(who, 1, now)?;
        let members = self
            .members(connection, account, team.id)
            .await
            .map_err(|no| ApiError::Conflict(no.cause))?;
        let mut random = [0u8; 16];
        rand::RngCore::fill_bytes(&mut rand::rngs::OsRng, &mut random);
        Ok(ForgeGroup {
            id: MemberGroupId::from_random_bytes(MemberGroupKind::Forge, random)
                .as_str()
                .to_string(),
            org: connection.org.clone().unwrap_or_default(),
            forge_url: connection.base_url.trim_end_matches('/').to_string(),
            account_id: account,
            team_id: team.id,
            path: team.path,
            members,
            read_at: now,
            failed_at: None,
            read_error: None,
            unreadable: false,
            tried_at: now,
            next_read_at: now + COPY_FRESH_MS,
            created_by: who.to_string(),
            created_at: now,
        })
    }

    /// Keep `read` with `event`, and answer its id. A team the org already
    /// has keeps its id, takes the members just read and records only what
    /// changed. `confirmed` as for [`ForgeGroupStore::add_forge_group`].
    pub(crate) async fn keep(
        &self,
        read: &ForgeGroup,
        confirmed: bool,
        event: &SecurityEvent,
    ) -> Result<String, MemberGroupError> {
        let id = self.groups.add_forge_group(read, confirmed, event).await?;
        if id != read.id {
            let event =
                |g: &ForgeGroup, change: &MembersChange| members_changed(g, change, read.read_at);
            self.groups
                .store_read(&id, read.read_at, &read.members, &event)
                .await?;
        }
        Ok(id)
    }
}

/// The security event of `group`'s members having changed on the forge.
fn members_changed(group: &ForgeGroup, change: &MembersChange, at: i64) -> SecurityEvent {
    SecurityEvent {
        seq: 0,
        id: uuid::Uuid::new_v4().simple().to_string(),
        org: Some(group.org.clone()),
        at,
        kind: FORGE_GROUP_MEMBERS_CHANGED.to_string(),
        subject: TEAM_READ_CALLER.to_string(),
        caller: TEAM_READ_CALLER.to_string(),
        op: None,
        target: Some(group.path.clone()),
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: serde_json::json!({
            "group": group.id,
            "joined": change.joined,
            "left": change.left,
        }),
    }
}

/// The refusal of an approval by someone who counts, if at all, only through
/// a team that gave no answer: 409, nothing recorded.
pub(crate) fn approver_group_unread(why: &[&str], environment: &str) -> ApiError {
    ApiError::Coded {
        status: StatusCode::CONFLICT,
        code: "approver_group_unread",
        message: format!(
            "{}. Nothing was recorded. Try again, or ask an org admin to add an approver to \
             `{environment}`.",
            why.join(". ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_wait_reads_in_the_unit_people_use() {
        for (ms, read) in [
            (0, "0 s"),
            (59_999, "59 s"),
            (60_000, "1 min"),
            (74 * 60_000, "74 min"),
            (3 * 3_600_000, "3 hours"),
            (50 * 3_600_000, "2 days"),
        ] {
            assert_eq!(span(ms), read);
        }
    }
}
