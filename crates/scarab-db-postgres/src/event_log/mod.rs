//! The logs that are read by `seq`: how a store writes a security event with
//! its change, up to which row a reader may go, and how far a receiver of
//! events has been sent each one.
//!
//! The two halves depend on each other through Postgres alone: the fence holds
//! because each row is written by an INSERT that draws its own number, in the
//! transaction that commits it.

pub(crate) mod cursors;
mod fence;
mod lost;
pub(crate) mod security_events;

pub use cursors::{
    EventCursors, LogPlace, LogRecord, LogRow, NextRows, Passed, RunEntries, RunLabel,
};
pub use fence::{EventLog, EventLogMark, LogPoint, MarkedRows};
pub(crate) use lost::count_sign_in_record;
pub use lost::{lost_security_events, lost_sign_in_records};
