//! How many audit records this process lost: what they record was done, and
//! the log did not take the row. A change that is refused when its record
//! cannot be written loses nothing and is not counted.
//!
//! Each store that logs such an error counts it here, where it is known, and
//! the server shows the numbers on `/metrics`. They start at 0 with the
//! process, and a process killed between a change and its record counts
//! nothing.

use std::sync::atomic::{AtomicU64, Ordering};

static SECURITY_EVENTS: AtomicU64 = AtomicU64::new(0);
static SIGN_IN_RECORDS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn count_security_event() {
    SECURITY_EVENTS.fetch_add(1, Ordering::Relaxed);
}

pub(crate) fn count_sign_in_record() {
    SIGN_IN_RECORDS.fetch_add(1, Ordering::Relaxed);
}

/// Security events that a change the store made stands without.
pub fn lost_security_events() -> u64 {
    SECURITY_EVENTS.load(Ordering::Relaxed)
}

/// Sessions that started or ended without their row in the sign-in log.
pub fn lost_sign_in_records() -> u64 {
    SIGN_IN_RECORDS.load(Ordering::Relaxed)
}
