//! The Environments and Policies the Helm chart owns (ADR-0101): written
//! once at start, then read-only here. The store refuses a write in the
//! write's own transaction; [`ChartItems::refuse_environment`] and
//! [`ChartItems::refuse_policy`] only answer first, before a passkey is
//! asked for or a secret is deleted.

use std::collections::HashMap;

use scarab_db_postgres::{ChartApplied, ChartApply, ChartApplyError, PostgresDb};
use scarab_engine::DbError;
use scarab_identity::{ApproverKind, IdentityStore, NamedApproverEntry};
use scarab_org_settings::{
    ChartItem, ChartItemError, ChartItemStore, Comparison, ItemKey, ItemKind, OrgSettings,
    RecordedApprover,
};
use scarab_policy::store::{PolicyScope, PolicyStoreError};
use scarab_project::OrgEnvironmentError;
use serde::Serialize;
use utoipa::ToSchema;

use crate::base::error::ApiError;
use crate::base::people::{ApproverKindDto, People, PersonDto};

impl From<ChartItemError> for ApiError {
    fn from(e: ChartItemError) -> Self {
        match e {
            ChartItemError::NotFound => ApiError::NotFound,
            ChartItemError::Conflict(m) => ApiError::Conflict(m),
            ChartItemError::Store(m) => ApiError::Db(DbError::Other(m)),
        }
    }
}

/// Set on an item the Helm chart owns: nobody changes it here.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct ManagedByChartDto {
    /// When the chart last changed it (unix ms).
    pub changed_at: i64,
    /// The approvers the chart names and nobody can approve as now. Empty
    /// for a Policy.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub waiting: Vec<WaitingApproverDto>,
}

/// An approver the chart names who does not count now.
#[derive(Debug, Clone, Serialize, ToSchema)]
pub struct WaitingApproverDto {
    pub kind: ApproverKindDto,
    /// As the chart's values write it.
    pub name: String,
    pub why: WaitingApproverWhy,
    /// Who has signed in under a person's name. An org admin confirms that
    /// this is who the chart means.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub person: Option<PersonDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum WaitingApproverWhy {
    /// Nobody of that name was known when the chart first named them.
    NotFound,
    /// They left the org, which took them off the approvers.
    LeftOrg,
}

/// What a request reads of the chart's items.
pub(crate) struct ChartItems<'a> {
    /// `None` in a hand-built state: the chart owns nothing.
    pub(crate) store: Option<&'a dyn ChartItemStore>,
    pub(crate) identities: Option<&'a dyn IdentityStore>,
}

/// The record's key of the Environment `name`.
pub(crate) fn environment_key(org: &str, name: &str) -> ItemKey {
    ItemKey {
        org: org.to_string(),
        kind: ItemKind::Environment,
        project: None,
        name: name.to_string(),
    }
}

fn policy_key(scope: &PolicyScope, name: &str) -> ItemKey {
    ItemKey {
        org: scope.org().to_string(),
        kind: ItemKind::Policy,
        project: scope.project().map(scarab_forge::project_name_key),
        name: name.to_string(),
    }
}

impl ChartItems<'_> {
    async fn owns(&self, key: &ItemKey) -> Result<bool, ApiError> {
        match self.store {
            Some(store) => Ok(store.chart_item(key).await?.is_some()),
            None => Ok(false),
        }
    }

    /// 409 while the chart owns the Environment `name`.
    pub(crate) async fn refuse_environment(&self, org: &str, name: &str) -> Result<(), ApiError> {
        if self.owns(&environment_key(org, name)).await? {
            return Err(OrgEnvironmentError::OwnedByChart(name.to_string()).into());
        }
        Ok(())
    }

    /// 409 while the chart owns the Policy `name` of `scope`.
    pub(crate) async fn refuse_policy(
        &self,
        scope: &PolicyScope,
        name: &str,
    ) -> Result<(), ApiError> {
        if self.owns(&policy_key(scope, name)).await? {
            let e = PolicyStoreError::OwnedByChart(name.to_string());
            return Err(ApiError::Conflict(e.to_string()));
        }
        Ok(())
    }

    /// `org`'s records by key; empty when the chart owns nothing there.
    pub(crate) async fn of_org(&self, org: &str) -> Result<OrgChartItems, ApiError> {
        let items = match self.store {
            Some(store) => store.chart_items(org).await?,
            None => Vec::new(),
        };
        Ok(OrgChartItems(
            items.into_iter().map(|i| (i.key.clone(), i)).collect(),
        ))
    }

    /// How the page shows that the chart owns the Environment `name`, whose
    /// approvers are stored as `approvers`.
    pub(crate) async fn environment(
        &self,
        items: &OrgChartItems,
        org: &str,
        name: &str,
        approvers: &[String],
    ) -> Result<Option<ManagedByChartDto>, ApiError> {
        let Some(item) = items.0.get(&environment_key(org, name)) else {
            return Ok(None);
        };
        let mut waiting = Vec::new();
        for a in &item.approvers {
            let why = match &a.id {
                None => WaitingApproverWhy::NotFound,
                Some(id) if !approvers.contains(id) => WaitingApproverWhy::LeftOrg,
                Some(_) => continue,
            };
            waiting.push(WaitingApproverDto {
                kind: a.kind.into(),
                name: a.name.clone(),
                why,
                person: self.person_named(a).await?,
            });
        }
        Ok(Some(ManagedByChartDto {
            changed_at: item.applied_at,
            waiting,
        }))
    }

    /// Who `approver`'s name stands for now.
    async fn person_named(
        &self,
        approver: &RecordedApprover,
    ) -> Result<Option<PersonDto>, ApiError> {
        let (Some(identities), ApproverKind::Person) = (self.identities, approver.kind) else {
            return Ok(None);
        };
        let id = match scarab_identity::resolve_principal(identities, &approver.name).await {
            Ok(Some(id)) => id,
            // Two people whose handles differ in case alone: nobody to offer.
            Ok(None) | Err(scarab_identity::IdentityError::Conflict(_)) => return Ok(None),
            Err(e) => return Err(ApiError::Db(DbError::Other(e.to_string()))),
        };
        let people = People::lookup(self.identities, [id.as_str()]).await;
        Ok(Some(people.person(&id)))
    }

    /// The Environments of `org` where the chart names a group `name` that
    /// was not found, as the sentences an admin confirms before a group
    /// takes the name; empty when none waits.
    pub(crate) async fn approves_by_name(
        &self,
        org: &str,
        kind: ApproverKind,
        name: &str,
    ) -> Result<Vec<String>, ApiError> {
        let Some(store) = self.store else {
            return Ok(Vec::new());
        };
        let named = NamedApproverEntry {
            kind,
            name: name.to_string(),
        };
        let waiting = store.waiting_for(org, &named).await?;
        Ok(waiting
            .into_iter()
            .map(|environment| {
                format!(
                    "the people in `{name}` can approve for environment `{environment}`: the \
                     Helm chart names a group of that name as an approver"
                )
            })
            .collect())
    }
}

/// One org's records.
pub(crate) struct OrgChartItems(HashMap<ItemKey, ChartItem>);

impl OrgChartItems {
    /// How the page shows that the chart owns the Policy `name` of `scope`.
    pub(crate) fn policy(&self, scope: &PolicyScope, name: &str) -> Option<ManagedByChartDto> {
        self.0
            .get(&policy_key(scope, name))
            .map(|item| ManagedByChartDto {
                changed_at: item.applied_at,
                waiting: Vec::new(),
            })
    }
}

/// Write the chart's items as `settings` say, all or none, before the server
/// serves anything, and log what an operator has to know. An error is why
/// the server does not start.
pub async fn apply_at_start(
    pg: &PostgresDb,
    settings: &OrgSettings,
    chart_version: &str,
    pod: Option<&str>,
    now_ms: i64,
) -> Result<(), String> {
    let apply = ChartApply {
        now_ms,
        chart_version,
        pod,
        new_environment_id: &super::org_environments::new_environment_id,
    };
    match pg.apply_chart_items(settings, &apply).await {
        Ok(ChartApplied::Written(did)) => {
            log_applied(&did);
            Ok(())
        }
        Ok(ChartApplied::AnotherPodIsLater) => {
            tracing::warn!(
                "startup: this Pod applied its org settings before, and another Pod has applied \
                 its own since; the settings of the other Pod stay"
            );
            Ok(())
        }
        Err(ChartApplyError::Refused(did)) => {
            let refused: Vec<String> = did.refused.iter().map(|r| format!("- {r}")).collect();
            Err(format!(
                "the Helm chart's org settings were not applied, none of them:\n{}",
                refused.join("\n")
            ))
        }
        Err(e @ ChartApplyError::Store(_)) => Err(e.to_string()),
    }
}

fn log_applied(did: &Comparison) {
    for (what, changes) in [
        ("created", &did.created),
        ("taken over from the UI", &did.taken_over),
        ("changed", &did.changed),
    ] {
        for c in changes {
            tracing::info!(item = %c.key, "startup: org settings from the Helm chart: {what}");
        }
    }
    for edit in &did.edited_outside {
        tracing::warn!("startup: {edit}");
    }
    for (key, _) in &did.released {
        tracing::warn!(
            item = %key,
            "startup: the Helm chart no longer has this item. It keeps its settings and can be \
             edited in the UI"
        );
    }
    for w in &did.waiting {
        tracing::warn!(
            org = %w.org,
            environment = %w.environment,
            approver = %w.approver.name,
            kind = w.approver.kind.as_str(),
            "startup: this approver was not found, so nobody can approve through it. A group is \
             found when an admin creates it; a person is confirmed on the Environment's page \
             after they sign in"
        );
    }
    for line in &did.missing {
        tracing::warn!("startup: {line}");
    }
}
