//! The scarab-server integration tests, built as one test binary: each
//! directory below is an area, each file in it a test module. One binary
//! links once after a change to the server, where a binary per file linked
//! once per file.

mod common;
mod step_up_harness;

mod api;
mod auth;
mod environments;
mod forge;
mod libraries;
mod logs;
mod plugin;
mod policy;
mod runs;
mod secrets;
mod triggers;
mod workspace;
