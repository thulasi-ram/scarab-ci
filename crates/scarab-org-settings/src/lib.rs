//! Org settings the Helm chart owns (ADR-0101): Environments and Policies.
//!
//! [`OrgSettings::parse`] reads the chart's values. [`compare`] says what
//! they do to a database, given as a [`ChartState`]: what is created, taken
//! over, changed, released, refused, and which approvers nobody is yet. The
//! server's start and `scarab-server config check` both use it, so the check
//! and the start cannot disagree. The Postgres store reads the state and
//! writes the outcome.

mod approvers;
mod compare;
mod entry;
mod settings;
mod store;

pub use approvers::{approver_list, KnownApprovers, RecordedApprover};
pub use compare::{
    compare, Change, ChangeKind, ChartState, Comparison, EditedOutside, ItemRecord, Refusal,
    StoredEnvironment, Target, WaitingApprover, MAX_POLICIES_PER_SCOPE,
};
pub use entry::{EnvironmentEntry, ItemKey, ItemKind, OrgSettings, PolicyEntry, SettingsError};
pub use settings::environment_settings;
pub use store::{ChartItem, ChartItemError, ChartItemStore, CHART_ACTOR};
