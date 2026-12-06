//! Migration tests, grouped by what each migration changes. Each test walks
//! a database up to just before its migration, seeds the rows an older
//! server stored, and runs the migration (and its rollback, where it has
//! one) over them.

mod environments;
mod forge;
mod identity;
mod libraries;
mod plugins;
mod runs;
mod secrets;
