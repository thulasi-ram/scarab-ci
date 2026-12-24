//! What this process sets for itself before it starts a second thread.

/// Which log lines the process writes.
pub mod log_filter;
/// How the process uses glibc's allocator: two arenas, and freed memory
/// handed back after the CAS GC pass.
pub mod malloc;
/// The name of this process's Postgres sessions.
pub mod session;
