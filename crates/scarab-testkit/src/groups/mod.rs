//! In-memory stores of the groups an Environment's approvers may name
//! (ADR-0098).

mod forge_groups;
mod member_groups;

pub use forge_groups::InMemoryForgeGroups;
pub use member_groups::InMemoryMemberGroups;
