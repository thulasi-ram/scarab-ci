//! Who asked for a Run (ADR 0112 §2), for an Environment where their own
//! approval does not count: what Run creation records, and what it says with
//! the Reruns and Retries since, for one gate's wait and for one launch.
//!
//! The record is written for every Run, as the setting may be turned on while
//! a Run waits. It is read only where an Environment refuses self-approval.

use std::collections::{BTreeSet, HashMap};

use crate::base::run_facts::ASKED_BY;
use scarab_engine::{Db, DbError, EventKind, EventPayload, RunId, RunStatus, StepId};
use scarab_forge::Event;
use scarab_identity::IdentityStore;
use scarab_project::{AskedBy, Asker};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Who asked, as it is stored: ids, or handles in history from before ids.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RecordedAsk {
    people: Vec<String>,
    /// Somebody else asked, and it is not known who.
    unknown: bool,
}

impl RecordedAsk {
    /// Who asks for the Run `event` starts, whose actor is `linked` to a
    /// Principal (an id). A schedule names nobody. A follow-up keeps who asked
    /// for the Run that finished, whose trigger record is `upstream`, so an
    /// unknown one stays unknown, and adds whoever made that Run run again.
    pub(crate) fn of_new_run(
        event: &Event,
        linked: Option<&str>,
        upstream: Option<&Value>,
    ) -> Self {
        match event {
            Event::Upstream { rerun_by, .. } => {
                let mut asked = Self::of_record(upstream);
                for by in rerun_by {
                    asked.and(by.as_deref());
                }
                asked
            }
            Event::Cron { .. } => Self::default(),
            _ => Self {
                people: linked.map(str::to_string).into_iter().collect(),
                unknown: linked.is_none(),
            },
        }
    }

    /// Who started a Run, from its trigger record. A record from a server that
    /// did not write who asked has at most the starter: unknown without one,
    /// and for a follow-up, whose upstream somebody may have rerun.
    fn of_record(record: Option<&Value>) -> Self {
        let unknown = Self {
            people: Vec::new(),
            unknown: true,
        };
        let Some(record) = record else {
            return unknown;
        };
        if let Some(asked) = record.get(ASKED_BY) {
            return serde_json::from_value(asked.clone()).unwrap_or(unknown);
        }
        let Some(starter) = record["started_by"]["id"].as_str() else {
            return unknown;
        };
        Self {
            people: vec![starter.to_string()],
            unknown: record["trigger"]["event"]["kind"] == "upstream",
        }
    }

    /// Also whoever asked for it again; `None` when it was not recorded.
    fn and(&mut self, by: Option<&str>) {
        match by {
            None => self.unknown = true,
            Some(by) if !self.people.iter().any(|p| p == by) => self.people.push(by.to_string()),
            Some(_) => {}
        }
    }

    /// Who asked for what gate `gate` holds: whoever started the Run, and
    /// whoever made the gate wait again. With a `step` being launched, also
    /// whoever made it run again ([`asked_again`]).
    pub(crate) fn at_gate(
        record: Option<&Value>,
        events: &[EventKind],
        gate: &StepId,
        step: Option<&StepId>,
    ) -> Self {
        let mut asked = Self::of_record(record);
        let of_step = step.and_then(|s| asked_again(events, s, false));
        for by in asked_again(events, gate, true).into_iter().chain(of_step) {
            asked.and(by);
        }
        asked
    }

    /// The people as they are now, each under every account linked to theirs,
    /// also one linked since. A reference the store knows nobody by is somebody
    /// unknown. A store that does not answer is an error: a person is not taken
    /// for two.
    pub(crate) async fn people(
        &self,
        identities: Option<&dyn IdentityStore>,
    ) -> Result<AskedBy, String> {
        let mut one = Self::people_of(std::slice::from_ref(self), identities).await?;
        Ok(one.remove(0))
    }

    /// [`people`](Self::people) of each of `asks`, in one read of the store.
    async fn people_of(
        asks: &[Self],
        identities: Option<&dyn IdentityStore>,
    ) -> Result<Vec<AskedBy>, String> {
        let references: BTreeSet<&String> = asks.iter().flat_map(|a| &a.people).collect();
        let references: Vec<String> = references.into_iter().cloned().collect();
        let known = match identities {
            Some(store) if !references.is_empty() => store
                .same_people(&references)
                .await
                .map_err(|e| format!("identities: {e}"))?,
            _ => HashMap::new(),
        };
        let asker = |reference: &String| {
            let accounts = known.get(reference).map_or(&[][..], Vec::as_slice);
            let ids = accounts.iter().map(|p| p.id.clone());
            Asker {
                ids: ids.chain([reference.clone()]).collect(),
                shown: accounts.first().map_or(reference, |p| &p.handle).clone(),
            }
        };
        let all_known = |a: &Self| a.people.iter().all(|r| known.contains_key(r));
        Ok(asks
            .iter()
            .map(|a| AskedBy {
                people: a.people.iter().map(asker).collect(),
                unknown: a.unknown || (identities.is_some() && !all_known(a)),
            })
            .collect())
    }
}

/// Who last asked for `step`, a gate or a Step being launched, again; the inner
/// `None` when it was not recorded.
///
/// A Rerun of it, or of a Step before it, asks again. So does a Retry when
/// `step` had started since it was last asked for: what was done once is done
/// again, as after a gate was rejected. A Retry before `step` was ever reached,
/// of a Step that failed on the way to it, repeats what was asked for. So does
/// the Retry of a launched Step itself; of a gate it opens a new wait
/// (`own_retry_asks`).
fn asked_again<'e>(
    events: &'e [EventKind],
    step: &StepId,
    own_retry_asks: bool,
) -> Option<Option<&'e str>> {
    let mut asked = None;
    let mut started = false;
    for e in events {
        let (by, invalidated, asks) = match &e.kind {
            EventPayload::AttemptStarted { step: s, .. } => {
                started |= s == step;
                continue;
            }
            EventPayload::RunRerunRequested {
                by, invalidated, ..
            } => (by, invalidated, true),
            EventPayload::StepRetryRequested {
                target,
                by,
                invalidated,
                ..
            } => (
                by,
                invalidated,
                started && (own_retry_asks || target != step),
            ),
            _ => continue,
        };
        if asks && invalidated.contains(step) {
            asked = Some(by.as_deref());
            started = false;
        }
    }
    asked
}

/// Who made the Run of `events`, which ended `to`, run again, for the Runs that
/// follow it ([`Event::Upstream`]'s `rerun_by`): each Rerun, and each Retry of
/// a Run that had ended so before, whose follow-ups then start once more. A
/// Retry of one that had not repeats what was asked for.
pub(crate) fn rerun_by(events: &[EventKind], to: RunStatus) -> Vec<Option<String>> {
    let mut out = Vec::new();
    let mut ended_so = false;
    for e in events {
        match &e.kind {
            EventPayload::RunTransitioned { to: t, .. } => ended_so |= *t == to,
            EventPayload::StepRetryRequested { .. } if !ended_so => {}
            EventPayload::RunRerunRequested { by, .. }
            | EventPayload::StepRetryRequested { by, .. } => {
                if !out.contains(by) {
                    out.push(by.clone());
                }
                ended_so = false;
            }
            _ => {}
        }
    }
    out
}

/// Who asked for what gate `gate` of `run` holds, from the Run's `events` and
/// its trigger record ([`RecordedAsk::at_gate`]).
pub(crate) async fn asked_at_gate(
    db: &dyn Db,
    identities: Option<&dyn IdentityStore>,
    run: &RunId,
    events: &[EventKind],
    gate: &StepId,
) -> Result<AskedBy, DbError> {
    let record = db.run_trigger_record(run).await?;
    RecordedAsk::at_gate(record.as_ref(), events, gate, None)
        .people(identities)
        .await
        .map_err(DbError::Other)
}

/// [`asked_at_gate`] of each of `gates`, in order, in one read of the journals
/// and one of the identities. No gate reads nothing.
pub(crate) async fn asked_at_gates(
    db: &dyn Db,
    identities: Option<&dyn IdentityStore>,
    gates: &[(RunId, StepId)],
) -> Result<Vec<AskedBy>, DbError> {
    if gates.is_empty() {
        return Ok(Vec::new());
    }
    let told = db.asks_of_gates(gates).await?;
    let asks: Vec<RecordedAsk> = gates
        .iter()
        .map(|(run, gate)| {
            let events = told.get(run).map_or(&[][..], Vec::as_slice);
            let record = events.iter().find_map(|e| match &e.kind {
                EventPayload::Raw(v) if v["trigger"]["event"].is_object() => Some(v),
                _ => None,
            });
            RecordedAsk::at_gate(record, events, gate, None)
        })
        .collect();
    RecordedAsk::people_of(&asks, identities)
        .await
        .map_err(DbError::Other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_engine::{AttemptId, Timestamp, EVENT_VERSION};
    use scarab_forge::RepoRef;
    use serde_json::json;

    fn event(kind: EventPayload) -> EventKind {
        EventKind {
            version: EVENT_VERSION,
            run: RunId("r".into()),
            kind,
            at: Timestamp(1),
        }
    }

    fn rerun(by: Option<&str>, invalidated: &[&str]) -> EventKind {
        event(EventPayload::RunRerunRequested {
            target: StepId(invalidated[0].into()),
            invalidated: invalidated.iter().map(|s| StepId(s.to_string())).collect(),
            by: by.map(str::to_string),
            widened: Vec::new(),
            via: None,
        })
    }

    fn retry(by: &str, invalidated: &[&str]) -> EventKind {
        event(EventPayload::StepRetryRequested {
            target: StepId(invalidated[0].into()),
            invalidated: invalidated.iter().map(|s| StepId(s.to_string())).collect(),
            by: Some(by.into()),
            widened: Vec::new(),
            via: None,
        })
    }

    fn started(step: &str) -> EventKind {
        event(EventPayload::AttemptStarted {
            step: StepId(step.into()),
            attempt: AttemptId("a".into()),
        })
    }

    fn ended(to: RunStatus) -> EventKind {
        event(EventPayload::RunTransitioned {
            from: RunStatus::Running,
            to,
        })
    }

    fn ask(people: &[&str], unknown: bool) -> RecordedAsk {
        RecordedAsk {
            people: people.iter().map(|p| p.to_string()).collect(),
            unknown,
        }
    }

    /// Who asked, from what a Run has recorded: for its gate `approve`, and
    /// for the launch of `ship` behind it.
    /// Kills: the latest Rerun of any Step taken for the gate's; an approver
    /// who reruns only the deploy and is counted for it (F2); a Retry as the
    /// way to open a gate again and release it oneself, and one of a flaky build
    /// or deploy that makes its caller an asker; a Run from before the field, or
    /// from an older server, read as one nobody started (F5).
    #[test]
    fn who_asked_is_the_starter_and_whoever_reran_up_to_the_gate() {
        let by = |people: &[&str], unknown| json!({ "asked_by": ask(people, unknown) });
        let alice = || Some(by(&["alice"], false));
        let old = |who: &str, kind: &str| {
            Some(json!({
                "trigger": { "event": { "kind": kind } },
                "started_by": { "id": who, "handle": who },
            }))
        };
        #[rustfmt::skip]
        let cases = [
            ("started by alice", alice(), vec![], ask(&["alice"], false), ask(&["alice"], false)),
            ("by a schedule", Some(by(&[], false)), vec![], ask(&[], false), ask(&[], false)),
            ("by an unlinked push", Some(by(&[], true)), vec![], ask(&[], true), ask(&[], true)),
            ("bob reran the gate", alice(), vec![rerun(Some("bob"), &["approve", "ship"])],
                ask(&["alice", "bob"], false), ask(&["alice", "bob"], false)),
            ("bob reran the deploy alone", alice(), vec![rerun(Some("bob"), &["ship"])],
                ask(&["alice"], false), ask(&["alice", "bob"], false)),
            ("bob reran another Step later", alice(),
                vec![rerun(Some("carl"), &["approve", "ship"]), rerun(Some("bob"), &["lint"])],
                ask(&["alice", "carl"], false), ask(&["alice", "carl"], false)),
            ("bob's Rerun of the gate, then carl's", alice(),
                vec![rerun(Some("bob"), &["approve", "ship"]), rerun(Some("carl"), &["approve", "ship"])],
                ask(&["alice", "carl"], false), ask(&["alice", "carl"], false)),
            ("bob retried the deploy", alice(), vec![started("approve"), started("ship"), retry("bob", &["ship"])],
                ask(&["alice"], false), ask(&["alice"], false)),
            ("bob retried the gate carol rejected", alice(),
                vec![started("approve"), retry("bob", &["approve", "ship"]), started("approve")],
                ask(&["alice", "bob"], false), ask(&["alice", "bob"], false)),
            ("bob retried a lint that may fail, after the deploy", alice(),
                vec![started("lint"), started("approve"), started("ship"), retry("bob", &["lint", "approve", "ship"])],
                ask(&["alice", "bob"], false), ask(&["alice", "bob"], false)),
            ("the same lint, before the deploy only", alice(),
                vec![started("approve"), started("ship"), retry("bob", &["lint", "ship"])],
                ask(&["alice"], false), ask(&["alice", "bob"], false)),
            ("bob retried a build before the gate was reached", alice(),
                vec![retry("bob", &["build", "approve", "ship"]), started("approve")],
                ask(&["alice"], false), ask(&["alice"], false)),
            ("bob reran all, carl retried the build that failed then", alice(),
                vec![started("approve"), rerun(Some("bob"), &["build", "approve", "ship"]),
                    retry("carl", &["build", "approve", "ship"]), started("approve")],
                ask(&["alice", "bob"], false), ask(&["alice", "bob"], false)),
            ("a Rerun nobody is named for", alice(), vec![rerun(None, &["approve"])],
                ask(&["alice"], true), ask(&["alice"], true)),
            ("an older Run of alice", old("alice", "manual"), vec![], ask(&["alice"], false), ask(&["alice"], false)),
            ("an older follow-up", old("alice", "upstream"), vec![], ask(&["alice"], true), ask(&["alice"], true)),
            ("an older Run with no starter", Some(json!({ "trigger": { "event": { "kind": "cron" } } })), vec![],
                ask(&[], true), ask(&[], true)),
            ("a record that cannot be read", Some(json!({ "asked_by": "alice" })), vec![], ask(&[], true), ask(&[], true)),
            ("no record", None, vec![], ask(&[], true), ask(&[], true)),
        ];
        let (gate, ship) = (StepId("approve".into()), StepId("ship".into()));
        for (what, record, events, at_gate, at_launch) in cases {
            let r = record.as_ref();
            assert_eq!(
                RecordedAsk::at_gate(r, &events, &gate, None),
                at_gate,
                "{what}"
            );
            let launch = RecordedAsk::at_gate(r, &events, &gate, Some(&ship));
            assert_eq!(launch, at_launch, "{what}, launching");
        }
    }

    /// Who a Run that follows this one adds to its starter.
    /// Kills: a Rerun, or a Retry of a Run that had already succeeded, as the
    /// way to start a deploy pipeline again and release it oneself; a Retry of
    /// a flaky build that keeps its caller from approving.
    #[test]
    fn a_follow_up_adds_whoever_made_the_run_before_it_end_so_again() {
        use RunStatus::{Failed, Succeeded};
        let bob = || retry("bob", &["lint"]);
        let cases = [
            (
                "bob reran it",
                vec![rerun(Some("bob"), &["build"])],
                vec![Some("bob")],
            ),
            ("somebody did", vec![rerun(None, &["build"])], vec![None]),
            (
                "bob retried a failed build",
                vec![ended(Failed), bob()],
                vec![],
            ),
            (
                "bob retried an allowed failure",
                vec![ended(Succeeded), bob()],
                vec![Some("bob")],
            ),
            (
                "carl reran it, bob retried the build that failed then",
                vec![
                    ended(Succeeded),
                    rerun(Some("carl"), &["build"]),
                    ended(Failed),
                    bob(),
                ],
                vec![Some("carl")],
            ),
        ];
        for (what, mut events, asked) in cases {
            events.push(ended(Succeeded));
            let asked: Vec<Option<String>> = asked.iter().map(|a| a.map(String::from)).collect();
            assert_eq!(rerun_by(&events, Succeeded), asked, "{what}");
        }
    }

    /// Kills: a schedule's Run recorded as one an unknown person started, and
    /// an unlinked push recorded as one nobody started.
    #[test]
    fn what_a_new_run_records_says_who_asked() {
        let repo = || RepoRef {
            owner: "acme".into(),
            name: "web".into(),
        };
        let push = Event::Push {
            actor: "octocat".into(),
            actor_id: "1".into(),
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            after: "a".into(),
            message: String::new(),
            before: String::new(),
            changed_paths: Default::default(),
        };
        let cron = Event::Cron {
            repo: repo(),
            r#ref: "refs/heads/main".into(),
            sha: "a".into(),
            schedule: "0 0 * * *".into(),
        };
        for (event, linked, asked) in [
            (&push, Some("alice"), ask(&["alice"], false)),
            (&push, None, ask(&[], true)),
            (&cron, None, ask(&[], false)),
        ] {
            let new = RecordedAsk::of_new_run(event, linked, None);
            assert_eq!(new, asked, "{event:?} {linked:?}");
        }
    }

    /// Kills: a person the store does not know taken for one whose approval can
    /// be told apart. Linked accounts are a test on Postgres, which links them.
    #[tokio::test]
    async fn an_asker_the_store_does_not_know_is_somebody_unknown() {
        let store = scarab_testkit::InMemoryIdentities::new();
        let nobody = ask(&["p_gone"], false).people(Some(&store)).await.unwrap();
        assert!(nobody.unknown && nobody.includes("p_gone"));
    }
}
