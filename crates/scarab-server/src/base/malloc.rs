//! How the process uses glibc's allocator.
//!
//! The CAS GC pass, every 5 minutes on the leader, builds a set of every
//! object reachable from every retained workspace and frees it at the end.
//! glibc's default is 8 arenas per CPU, each keeping what was freed in it for
//! its own thread's next allocation, and the pass moves between the
//! runtime's threads: each pass left its peak in another arena, and the heap
//! grew by about one pass per pass until the Pod's memory limit killed the
//! server. Measured on the kind stack after a pass: 4 MiB in use, the rest
//! freed and kept.
//!
//! Other allocators (musl, macOS) keep no per-thread arenas; there both
//! calls do nothing.

/// Let glibc create at most two arenas, so a pass reuses what the last one
/// freed, unless the operator chose a number (`MALLOC_ARENA_MAX`, or
/// `glibc.malloc.arena_max` in `GLIBC_TUNABLES`). Call it before the process
/// starts a second thread: a thread takes its arena on its first allocation.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub fn cap_arenas() {
    const ARENAS: libc::c_int = 2;
    let operator_set = std::env::var_os("MALLOC_ARENA_MAX").is_some()
        || std::env::var("GLIBC_TUNABLES").is_ok_and(|t| t.contains("glibc.malloc.arena_max"));
    if !operator_set {
        // SAFETY: mallopt sets an allocator parameter; the caller runs it
        // before the process starts a second thread.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, ARENAS);
        }
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub fn cap_arenas() {}

/// Hand the pages of freed memory back to the system, after a pass that
/// freed a large set. What stays is freed memory in pieces smaller than a
/// page.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
pub(crate) fn return_freed() {
    // SAFETY: malloc_trim only releases free memory; it is safe to call
    // from any thread at any time.
    unsafe {
        libc::malloc_trim(0);
    }
}

#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
pub(crate) fn return_freed() {}
