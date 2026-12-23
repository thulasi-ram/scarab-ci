//! The port the server's pages and handlers read the chart's records
//! through. The start's own write is the Postgres store's.

use async_trait::async_trait;
use scarab_identity::{NamedApproverEntry, SecurityEvent};

use crate::compare::ItemRecord;
use crate::entry::ItemKey;

/// The actor of everything the chart changes, shown as "Helm chart".
pub const CHART_ACTOR: &str = "server:chart";

/// An item's record, as a page shows it.
pub type ChartItem = ItemRecord;

/// Why a [`ChartItemStore`] call did nothing.
#[derive(Debug, thiserror::Error)]
pub enum ChartItemError {
    /// The chart has no such Environment, or it names no such approver.
    #[error("not found")]
    NotFound,
    /// Someone else acted first; read again.
    #[error("{0}")]
    Conflict(String),
    #[error("chart item store: {0}")]
    Store(String),
}

/// The items the chart owns.
#[async_trait]
pub trait ChartItemStore: Send + Sync {
    /// `org`'s records, Environments and Policies.
    async fn chart_items(&self, org: &str) -> Result<Vec<ChartItem>, ChartItemError>;

    /// One item's record; `None` when the UI owns it.
    async fn chart_item(&self, key: &ItemKey) -> Result<Option<ChartItem>, ChartItemError>;

    /// The Environments of `org` where `approver` waits: the ones a group of
    /// that name would approve in.
    async fn waiting_for(
        &self,
        org: &str,
        approver: &NamedApproverEntry,
    ) -> Result<Vec<String>, ChartItemError>;

    /// Bind the person the chart names in `environment` to `principal`, as
    /// of `now_ms`, with `event`. Refused with
    /// [`Conflict`](ChartItemError::Conflict) while the name is bound to
    /// somebody who did not leave.
    async fn confirm_person(
        &self,
        org: &str,
        environment: &str,
        approver: &NamedApproverEntry,
        principal: &str,
        now_ms: i64,
        event: &SecurityEvent,
    ) -> Result<(), ChartItemError>;
}
