//! The Environments and Policies the Helm chart owns (ADR-0101): written
//! once at start (`serve::boot`), then read-only here. The store refuses a write in the
//! write's own transaction; [`ChartItems::refuse_environment`] and
//! [`ChartItems::refuse_policy`] only answer first, before a passkey is
//! asked for or a secret is deleted.

use std::collections::HashMap;
use std::sync::Arc;

use scarab_engine::DbError;
use scarab_identity::{ApproverKind, IdentityStore};
use scarab_org_settings::{ChartItem, ChartItemError, ChartItemStore, ItemKey, RecordedApprover};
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
    /// Nobody of that name was known when the chart first named them, or a
    /// person of that name was not a member of the org.
    NotFound,
    /// They left the org, which took them off the approvers.
    LeftOrg,
}

/// What a request reads of the chart's items.
pub(crate) struct ChartItems<'a> {
    /// `None` in a hand-built state: the chart owns nothing.
    store: Option<&'a dyn ChartItemStore>,
    identities: Option<&'a dyn IdentityStore>,
}

impl<'a> ChartItems<'a> {
    pub(crate) fn new(
        store: &'a Option<Arc<dyn ChartItemStore>>,
        identities: &'a Option<Arc<dyn IdentityStore>>,
    ) -> Self {
        Self {
            store: store.as_deref(),
            identities: identities.as_deref(),
        }
    }

    async fn owns(&self, key: &ItemKey) -> Result<bool, ApiError> {
        match self.store {
            Some(store) => Ok(store.chart_item(key).await?.is_some()),
            None => Ok(false),
        }
    }

    /// 409 while the chart owns the Environment `name`.
    pub(crate) async fn refuse_environment(&self, org: &str, name: &str) -> Result<(), ApiError> {
        if self.owns(&ItemKey::environment(org, name)).await? {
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
        if self
            .owns(&ItemKey::policy(scope.org(), scope.project(), name))
            .await?
        {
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
        let Some(item) = items.0.get(&ItemKey::environment(org, name)) else {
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
}

/// One org's records.
pub(crate) struct OrgChartItems(HashMap<ItemKey, ChartItem>);

impl OrgChartItems {
    /// How the page shows that the chart owns the Policy `name` of `scope`.
    pub(crate) fn policy(&self, scope: &PolicyScope, name: &str) -> Option<ManagedByChartDto> {
        self.0
            .get(&ItemKey::policy(scope.org(), scope.project(), name))
            .map(|item| ManagedByChartDto {
                changed_at: item.applied_at,
                waiting: Vec::new(),
            })
    }
}
