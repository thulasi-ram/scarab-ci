//! The scarab-db-postgres integration tests, built as one test binary: each
//! directory below is an area, each file in it a test module.

mod common;

mod contracts;
mod durability;
mod event_fence;
mod gates;
mod identity;
mod migrations;
mod run_expiry;
mod scheduler;
mod services;
mod stores;
mod template;
