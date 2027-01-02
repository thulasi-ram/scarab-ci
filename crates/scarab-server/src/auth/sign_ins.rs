//! The sign-in log as the server holds it: its reader, and the counter that
//! keeps refused sign-ins from filling it. Anyone who reaches the server can
//! have one refused, so each kind of refusal gets a few rows an hour and the
//! rest are counted into one.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use scarab_identity::{LoginKind, SignInLog, SignInRecord, SignInRefusal, SignInVia};

/// How long a [`Window`] is open.
const WINDOW_MS: i64 = 60 * 60 * 1000;
/// How many refusals of one kind get a row of their own in a window.
const ROWS_PER_WINDOW: u32 = 10;

/// What refusals are counted by. Every part comes from a fixed set (the
/// provider is a configured one), so nobody can add keys.
type Key = (SignInRefusal, Option<String>, LoginKind);

/// The refusals of one [`Key`] since `opened`.
struct Window {
    opened: i64,
    /// How many have a row of their own.
    written: u32,
    /// How many are only counted yet, and when the last one was.
    counted: i32,
    last: i64,
}

/// The sign-in log, and this process's open windows of refusals.
pub struct SignIns {
    log: Arc<dyn SignInLog>,
    windows: Mutex<HashMap<Key, Window>>,
}

impl SignIns {
    pub fn new(log: Arc<dyn SignInLog>) -> Self {
        Self {
            log,
            windows: Mutex::default(),
        }
    }

    pub(crate) fn log(&self) -> &dyn SignInLog {
        self.log.as_ref()
    }

    /// Count a sign-in refused at `now`, with a row of its own when the
    /// window has one left. The provider in `via` is a configured one's id.
    /// Only a row of its own has the address: the others come from many.
    pub(crate) async fn refused(
        &self,
        reason: SignInRefusal,
        via: SignInVia<'_>,
        login_kind: LoginKind,
        now: i64,
    ) {
        let key = (reason, via.provider.map(str::to_string), login_kind);
        let mut rows = Vec::new();
        {
            let mut windows = self.windows.lock().expect("sign-in windows");
            if let Some(closed) = windows.get(&key).filter(|w| w.is_over(now)) {
                rows.extend(closed.rest(&key));
                windows.remove(&key);
            }
            let window = windows.entry(key).or_insert(Window {
                opened: now,
                written: 0,
                counted: 0,
                last: now,
            });
            if window.written < ROWS_PER_WINDOW {
                window.written += 1;
                rows.push(SignInRecord {
                    client_address: via.client_address.map(str::to_string),
                    ..SignInRecord::refused(reason, via.provider, login_kind, 1, now)
                });
            } else {
                window.counted = window.counted.saturating_add(1);
                window.last = now;
            }
        }
        self.append(rows).await;
    }

    /// Write the count of every window that is over at `now`, or of every
    /// one (`stopping`: the process ends, and its counts with it).
    pub(crate) async fn flush(&self, now: i64, stopping: bool) {
        let mut rows = Vec::new();
        self.windows
            .lock()
            .expect("sign-in windows")
            .retain(|key, window| {
                let over = stopping || window.is_over(now);
                if over {
                    rows.extend(window.rest(key));
                }
                !over
            });
        self.append(rows).await;
    }

    /// Append `rows`. One that is not taken is logged and counted: the person gets the
    /// same answer either way.
    async fn append(&self, rows: Vec<SignInRecord>) {
        for row in rows {
            if let Err(e) = self.log.append_refused(&row).await {
                crate::base::metrics::record_sign_in_record_lost();
                tracing::error!(
                    error = %e,
                    reason = row.reason.as_deref().unwrap_or("-"),
                    provider = row.provider.as_deref().unwrap_or("-"),
                    count = row.count,
                    "the sign-in log did not take a refused sign-in"
                );
            }
        }
    }
}

impl Window {
    fn is_over(&self, now: i64) -> bool {
        now - self.opened >= WINDOW_MS
    }

    /// The one row for the refusals only counted; `None` when all have
    /// theirs.
    fn rest(&self, (reason, provider, login_kind): &Key) -> Option<SignInRecord> {
        (self.counted > 0).then(|| {
            SignInRecord::refused(
                *reason,
                provider.as_deref(),
                *login_kind,
                self.counted,
                self.last,
            )
        })
    }
}
