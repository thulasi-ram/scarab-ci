//! B1: no Step's blob read falls outside what its token covers
//! (`workspace.blobAuthz`). In `log` mode the Depot serves such a read and
//! counts it; in `enforce` mode it refuses it with a 403 and counts it. The
//! gate adds both counters up, so it reads the same in either mode.
//!
//! The counters live in the Depot's process: they start at zero with it and
//! are gone with it. A [`Record`] therefore keeps one entry per process, and
//! the lines each process logged. `just test e2e` keeps one over the whole
//! suite and `just test chaos` one per scenario. Reading the cluster is
//! [`pods`]; everything here is a function of what was read.

use std::collections::BTreeSet;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::time::parse_rfc3339_ms;

pub mod control;
pub mod pods;

/// The file a scenario's record is written to, beside `scenario.json`.
pub const FILE: &str = "depot-authz.json";

/// What the Depot logs for a read outside the token's roots: the 1st, the
/// 101st and so on of each process.
const DENIED_LINE: &str = "blob read outside the token's roots closure";
/// What the Depot logs at start when its volume cannot say which Org stored a
/// file. A Cache restore is then a miss unless the Org also published all of
/// it, so reads of a restored Cache are not checked.
const NO_XATTRS_LINE: &str = "does not keep extended attributes";

/// How far the Depot's clock may be behind ours: a line this much older than
/// the record is still its own. Scenarios are further apart than this.
const CLOCK_SLACK_MS: i64 = 5_000;

/// The blob authorization counters of one Depot process.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Counters {
    /// Reads outside the token's roots that were served (`log`).
    log: u64,
    /// The same, refused (`enforce`).
    enforce: u64,
    /// How often the Depot worked out what a token covers. It does so when
    /// the token's `/flat` went to another replica; in mode `off`, never.
    pub walks: u64,
}

impl Counters {
    /// From a `/metrics` body. A series that is absent is an error, not a
    /// zero: a renamed counter must not read as "nothing was denied".
    pub fn parse(metrics: &str) -> Result<Counters, String> {
        let series = |name: &str| {
            metrics
                .lines()
                .find_map(|l| l.strip_prefix(name)?.strip_prefix(' '))
                .ok_or_else(|| format!("the Depot's /metrics has no {name}"))?
                .trim()
                .parse::<u64>()
                .map_err(|e| format!("the Depot's {name}: {e}"))
        };
        Ok(Counters {
            log: series(r#"scarab_depot_blob_authz_would_deny_total{mode="log"}"#)?,
            enforce: series(r#"scarab_depot_blob_authz_would_deny_total{mode="enforce"}"#)?,
            walks: series("scarab_depot_blob_authz_walks_total")?,
        })
    }

    /// Reads outside the token's roots, served or refused.
    pub fn denied(&self) -> u64 {
        self.log + self.enforce
    }

    /// What was counted after `earlier`, in the same process.
    pub fn since(&self, earlier: &Counters) -> Counters {
        Counters {
            log: self.log.saturating_sub(earlier.log),
            enforce: self.enforce.saturating_sub(earlier.enforce),
            walks: self.walks.saturating_sub(earlier.walks),
        }
    }

    /// Whether the counted reads were refused (`enforce`).
    pub fn refused(&self) -> bool {
        self.enforce > 0
    }
}

/// One Depot process's counters, as read.
#[derive(Debug, Clone)]
pub struct Reading {
    pub pod: String,
    pub uid: String,
    pub restarts: i64,
    pub counters: Counters,
}

/// One Depot process over the record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Process {
    pod: String,
    uid: String,
    restarts: i64,
    /// Zero for a process that started during the record.
    first: Counters,
    last: Counters,
    /// Whether it ran when the record was closed.
    alive: bool,
    /// Whether its log was read to the end.
    log_read: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    started_at_ms: i64,
    processes: Vec<Process>,
    /// One sentence per logged read outside its token's roots.
    denied: BTreeSet<String>,
    /// Pods whose volume keeps no extended attributes.
    no_xattrs: BTreeSet<String>,
}

impl Record {
    /// Start at `readings`: what was counted before is not this record's.
    pub fn start(now_ms: i64, readings: Vec<Reading>) -> Record {
        let mut record = Record {
            started_at_ms: now_ms,
            ..Default::default()
        };
        for r in readings {
            record.processes.push(Process {
                first: r.counters,
                ..process(r)
            });
        }
        record
    }

    /// A later reading. A counter that went down is a process that restarted,
    /// also when the Pod's restart count does not say so yet.
    pub fn sample(&mut self, r: Reading) {
        let prev = self.processes.iter_mut().rfind(|p| p.uid == r.uid);
        let restarts = match prev {
            Some(p)
                if p.restarts >= r.restarts
                    && r.counters.denied() >= p.last.denied()
                    && r.counters.walks >= p.last.walks =>
            {
                p.last = r.counters;
                return;
            }
            Some(p) => r.restarts.max(p.restarts + 1),
            None => r.restarts,
        };
        self.processes.push(Process {
            restarts,
            ..process(r)
        });
    }

    /// One line of a Depot Pod's log.
    pub fn line(&mut self, pod: &str, line: &str) {
        if line.contains(NO_XATTRS_LINE) {
            self.no_xattrs.insert(pod.to_string());
        }
        if !line.contains(DENIED_LINE) {
            return;
        }
        let v: serde_json::Value = serde_json::from_str(line).unwrap_or_default();
        let at = v["timestamp"].as_str().and_then(parse_rfc3339_ms);
        if at.is_some_and(|at| at < self.started_at_ms - CLOCK_SLACK_MS) {
            return;
        }
        let field = |k: &str| v["fields"][k].as_str();
        self.denied.insert(match field("blob") {
            Some(blob) => format!(
                "Run {} Step {} Attempt {} read blob {blob} on {pod}, which its token does not \
                 cover (mode {}; `enforce` refuses this read and the Step fails)",
                field("run").unwrap_or("?"),
                field("step").unwrap_or("?"),
                field("attempt").unwrap_or("?"),
                field("mode").unwrap_or("?"),
            ),
            None => format!("{pod}: {line}"),
        });
    }

    /// The log of `uid`'s process was read to its end.
    pub fn log_ended(&mut self, uid: &str, restarts: i64) {
        for p in &mut self.processes {
            p.log_read |= p.uid == uid && p.restarts <= restarts;
        }
    }

    /// The last readings: every Depot process that still runs.
    pub fn close(&mut self, readings: Vec<Reading>) {
        for r in readings {
            let uid = r.uid.clone();
            self.sample(r);
            for p in &mut self.processes {
                p.alive &= p.uid != uid;
            }
            if let Some(p) = self.processes.iter_mut().rfind(|p| p.uid == uid) {
                p.alive = true;
            }
        }
    }

    fn total(&self) -> Counters {
        self.processes
            .iter()
            .map(|p| p.last.since(&p.first))
            .fold(Counters::default(), |a, b| Counters {
                log: a.log + b.log,
                enforce: a.enforce + b.enforce,
                walks: a.walks + b.walks,
            })
    }

    /// The Depot processes whose counters were read.
    pub fn processes(&self) -> usize {
        self.processes.len()
    }

    pub fn walks(&self) -> u64 {
        self.total().walks
    }

    /// The reads outside their token's roots, and a volume on which no Cache
    /// read is checked. Empty is what the gate wants.
    pub fn findings(&self) -> Vec<String> {
        let mut out: Vec<String> = self.denied.iter().cloned().collect();
        let n = self.total();
        if n.denied() as usize > self.denied.len() {
            out.push(format!(
                "the Depot counted {} read(s) outside their token's roots ({} served in log mode, \
                 {} refused in enforce mode), and its log names {} of them: each process logs only \
                 its 1st, 101st, ... In enforce mode the 403 in the failed Step names the blob",
                n.denied(),
                n.log,
                n.enforce,
                self.denied.len()
            ));
        }
        out.extend(self.no_xattrs.iter().map(|pod| {
            format!(
                "{pod}: the volume does not keep extended attributes, so Cache restores are \
                 misses and reads of a restored Cache were not checked"
            )
        }));
        out
    }

    /// Why no finding does not mean no such read: a process went away that
    /// `expected` (its Pod's name and UID) does not know of, or its log was
    /// not read to the end.
    pub fn unproven(&self, expected: impl Fn(&str, &str) -> bool) -> Vec<String> {
        let mut out = Vec::new();
        for p in self.processes.iter().filter(|p| !p.alive) {
            let name = format!("Depot {} (uid {}, restarts {})", p.pod, p.uid, p.restarts);
            if !expected(&p.pod, &p.uid) {
                out.push(format!(
                    "{name} ended and its counters went with it; nothing here stops it, so find \
                     out why (`kubectl describe pod`, an OOM kill?) and run again"
                ));
            } else if !p.log_read {
                out.push(format!(
                    "{name} was stopped and its log was not read to the end"
                ));
            } else if p.first.denied() > 0 {
                out.push(format!(
                    "{name} was stopped after it had counted {} such read(s) before this \
                     scenario, so it may not have logged one of this scenario's",
                    p.first.denied()
                ));
            }
        }
        out
    }

    pub fn write(&self, path: &Path) -> Result<(), String> {
        let text = serde_json::to_string_pretty(self).map_err(|e| e.to_string())? + "\n";
        std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
    }

    /// `None` when there is no such file.
    pub fn read(path: &Path) -> Result<Option<Record>, String> {
        let text = match std::fs::read_to_string(path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|e| format!("{}: {e}", path.display()))
    }
}

fn process(r: Reading) -> Process {
    Process {
        pod: r.pod,
        uid: r.uid,
        restarts: r.restarts,
        first: Counters::default(),
        last: r.counters,
        alive: false,
        log_read: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metrics(log: u64, enforce: u64, walks: u64) -> String {
        format!(
            "# TYPE scarab_depot_blob_authz_would_deny_total counter\n\
             scarab_depot_blob_authz_would_deny_total{{mode=\"log\"}} {log}\n\
             scarab_depot_blob_authz_would_deny_total{{mode=\"enforce\"}} {enforce}\n\
             scarab_depot_blob_authz_walks_total {walks}\n"
        )
    }

    fn reading(uid: &str, log: u64, enforce: u64, walks: u64) -> Reading {
        Reading {
            pod: "scarab-workspace-0".into(),
            uid: uid.into(),
            restarts: 0,
            counters: Counters::parse(&metrics(log, enforce, walks)).unwrap(),
        }
    }

    fn denied_line(at: &str, run: &str) -> String {
        format!(
            r#"{{"timestamp":"{at}","level":"WARN","fields":{{"message":"workspace service: blob read outside the token's roots closure (ticket 52ef3aa; sampled 1-in-100)","run":"{run}","step":"consume","attempt":"a1","blob":"abc","mode":"log"}}}}"#
        )
    }

    const NEVER: fn(&str, &str) -> bool = |_, _| false;
    const ALWAYS: fn(&str, &str) -> bool = |_, _| true;

    /// Reading one mode's series would pass a release that runs the other.
    #[test]
    fn a_read_counted_in_either_mode_is_a_finding() {
        for (log, enforce) in [(3, 0), (0, 3)] {
            let mut r = Record::start(0, vec![reading("a", 0, 0, 0)]);
            r.close(vec![reading("a", log, enforce, 1)]);
            assert_eq!(r.findings().len(), 1);
            assert!(r.findings()[0].contains("counted 3"), "{:?}", r.findings());
        }
    }

    #[test]
    fn a_missing_series_is_an_error_and_not_a_zero() {
        let text = metrics(0, 0, 1).replace("enforce", "strict");
        assert!(Counters::parse(&text).unwrap_err().contains("enforce"));
    }

    /// A control of an earlier session leaves the counter at one.
    #[test]
    fn what_was_counted_before_the_record_is_not_a_finding() {
        let mut r = Record::start(0, vec![reading("a", 1, 0, 9)]);
        r.close(vec![reading("a", 1, 0, 12)]);
        assert_eq!(r.findings(), Vec::<String>::new());
        assert_eq!(r.unproven(NEVER), Vec::<String>::new());
        assert_eq!(r.walks(), 3);
    }

    #[test]
    fn a_logged_read_is_named_and_an_earlier_scenarios_is_left_out() {
        let mut r = Record::start(
            parse_rfc3339_ms("2026-12-22T10:00:00Z").unwrap(),
            vec![reading("a", 0, 0, 0)],
        );
        r.line(
            "scarab-workspace-0",
            &denied_line("2026-12-22T09:59:00.5Z", "run-old"),
        );
        assert_eq!(r.findings(), Vec::<String>::new());
        r.line(
            "scarab-workspace-0",
            &denied_line("2026-12-22T10:00:10.5Z", "run-1"),
        );
        r.close(vec![reading("a", 1, 0, 1)]);
        let found = r.findings();
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(
                "Run run-1 Step consume Attempt a1 read blob abc on scarab-workspace-0"
            ),
            "{found:?}"
        );
    }

    /// The counter of a killed process is gone; its last reading and its log
    /// are what is left.
    #[test]
    fn a_stopped_process_counts_as_read_last_and_needs_its_log() {
        let mut r = Record::start(0, vec![reading("a", 0, 0, 0)]);
        r.sample(reading("a", 0, 0, 4));
        r.close(vec![reading("b", 0, 0, 2)]);
        assert_eq!(r.walks(), 6);
        assert!(r.unproven(NEVER)[0].contains("find out why"));
        assert!(r.unproven(ALWAYS)[0].contains("not read to the end"));
        r.log_ended("a", 0);
        assert_eq!(r.unproven(ALWAYS), Vec::<String>::new());
    }

    /// The container restarts in the same Pod: the UID stays, the counters
    /// start again from zero, and a sum of first and last would hide it.
    #[test]
    fn a_container_restart_in_the_same_pod_is_seen() {
        let mut r = Record::start(0, vec![reading("a", 0, 0, 8)]);
        r.close(vec![reading("a", 0, 0, 1)]);
        assert_eq!(r.unproven(NEVER).len(), 1);
        let mut r = Record::start(0, vec![reading("a", 0, 0, 0)]);
        r.close(vec![Reading {
            restarts: 1,
            ..reading("a", 0, 0, 0)
        }]);
        assert_eq!(r.unproven(NEVER).len(), 1);
    }
}
