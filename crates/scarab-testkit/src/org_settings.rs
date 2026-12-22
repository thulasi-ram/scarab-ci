//! In-memory stores of what an org sets for itself: a
//! [`ForkRunApprovalStore`] and a [`LeakCheckLimitsStore`].

use std::collections::BTreeMap;
use std::sync::Mutex;

use async_trait::async_trait;

use scarab_identity::{
    fork_run_approval_org_key, ForkRunApproval, ForkRunApprovalStore, IdentityError,
    LeakCheckLimits, LeakCheckLimitsStore,
};

/// Each org's Fork Run approval setting, in memory.
#[derive(Default)]
pub struct InMemoryForkRunApproval {
    settings: Mutex<BTreeMap<String, ForkRunApproval>>,
}

impl InMemoryForkRunApproval {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl ForkRunApprovalStore for InMemoryForkRunApproval {
    async fn fork_run_approval(&self, org: &str) -> Result<Option<ForkRunApproval>, IdentityError> {
        Ok(self
            .settings
            .lock()
            .unwrap()
            .get(&fork_run_approval_org_key(org))
            .copied())
    }

    async fn put_fork_run_approval(
        &self,
        org: &str,
        expected: ForkRunApproval,
        new: ForkRunApproval,
        _updated_by: &str,
        _updated_at: i64,
    ) -> Result<bool, IdentityError> {
        let mut settings = self.settings.lock().unwrap();
        let key = fork_run_approval_org_key(org);
        if settings.get(&key).copied().unwrap_or_default() != expected {
            return Ok(false);
        }
        settings.insert(key, new);
        Ok(true)
    }
}

/// Each org's leak check limits, in memory.
#[derive(Default)]
pub struct InMemoryLeakCheckLimits {
    limits: Mutex<BTreeMap<String, LeakCheckLimits>>,
}

impl InMemoryLeakCheckLimits {
    pub fn new() -> Self {
        Self::default()
    }
}

#[async_trait]
impl LeakCheckLimitsStore for InMemoryLeakCheckLimits {
    async fn leak_check_limits(&self, org: &str) -> Result<Option<LeakCheckLimits>, IdentityError> {
        Ok(self.limits.lock().unwrap().get(org).copied())
    }

    async fn put_leak_check_limits(
        &self,
        org: &str,
        limits: LeakCheckLimits,
        _updated_by: &str,
        _updated_at: i64,
    ) -> Result<Option<LeakCheckLimits>, IdentityError> {
        Ok(self.limits.lock().unwrap().insert(org.to_string(), limits))
    }
}
