//! `impl Db for PostgresDb`: the engine's `Db` port on Postgres. One trait
//! impl is one block, so the whole port's SQL lives here; the shared helpers
//! it calls stay in the crate root and in `delivery`.

mod admission;
mod cache;
mod evidence;
mod gates;
mod journal;
mod leases;
mod logs;
mod retention;
mod run_creation;
mod run_facts;
mod runs;
mod steps;

use super::*;

#[async_trait]
impl Db for PostgresDb {}
