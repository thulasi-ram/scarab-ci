//! The InMemoryDb's `Db` impl.

use async_trait::async_trait;
use scarab_engine::Db;

use super::InMemoryDb;

#[async_trait]
impl Db for InMemoryDb {}
