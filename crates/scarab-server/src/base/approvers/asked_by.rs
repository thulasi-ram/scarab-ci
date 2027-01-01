//! Who asked for a Run (ADR 0112 §2), for an Environment where their own
//! approval does not count: what Run creation records, and what it says with
//! the Reruns since, for one gate's wait and for one launch.
//!
//! The record is written for every Run, as the setting may be turned on while
//! a Run waits. It is read only where an Environment refuses self-approval.

use crate::base::run_facts::ASKED_BY;
use scarab_engine::{Db, DbError, EventKind, EventPayload, RunId, StepId};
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
    /// for the Run that finished, so an unknown one stays unknown.
    pub(crate) async fn of_new_run(
        db: &dyn Db,
        event: &Event,
        linked: Option<&str>,
    ) -> Result<Self, DbError> {
        Ok(match event {
            Event::Upstream { run, .. } => {
                let run = RunId(run.clone());
                let record = db.run_trigger_record(&run).await?;
                Self::for_a_follow_up(record.as_ref(), &db.events(&run).await?)
            }
            Event::Cron { .. } => Self::default(),
            _ => Self {
                people: linked.map(str::to_string).into_iter().collect(),
                unknown: linked.is_none(),
            },
        })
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

    /// Also whoever asked for a Rerun; `None` when it was not recorded.
    fn and(&mut self, by: Option<&str>) {
        match by {
            None => self.unknown = true,
            Some(by) if !self.people.iter().any(|p| p == by) => self.people.push(by.to_string()),
            Some(_) => {}
        }
    }

    /// Who asked for what gate `gate` holds: whoever started the Run, and
    /// whoever's Rerun made the gate wait again. With a `step` being launched,
    /// also whoever's Rerun made it run again. A Retry adds nobody: it repeats
    /// what was asked for.
    pub(crate) fn at_gate(
        record: Option<&Value>,
        events: &[EventKind],
        gate: &StepId,
        step: Option<&StepId>,
    ) -> Self {
        let mut asked = Self::of_record(record);
        for s in std::iter::once(gate).chain(step) {
            let latest = reruns(events).rfind(|(_, invalidated)| invalidated.contains(s));
            if let Some((by, _)) = latest {
                asked.and(by);
            }
        }
        asked
    }

    /// Who asked for a Run that starts when this one ends: whoever started
    /// this one, and everyone who reran it.
    fn for_a_follow_up(record: Option<&Value>, events: &[EventKind]) -> Self {
        let mut asked = Self::of_record(record);
        for (by, _) in reruns(events) {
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
        let mut people = Vec::with_capacity(self.people.len());
        let mut unknown = self.unknown;
        for reference in &self.people {
            let Some(store) = identities else {
                people.push(named(reference));
                continue;
            };
            let found = asker(store, reference)
                .await
                .map_err(|e| format!("identities: {e}"))?;
            unknown |= found.is_none();
            people.push(found.unwrap_or_else(|| named(reference)));
        }
        Ok(AskedBy { people, unknown })
    }
}

/// Each Rerun in `events`, oldest first: who asked for it, and the Steps it
/// ran again.
fn reruns(
    events: &[EventKind],
) -> impl DoubleEndedIterator<Item = (Option<&str>, &Vec<StepId>)> + '_ {
    events.iter().filter_map(|e| match &e.kind {
        EventPayload::RunRerunRequested {
            by, invalidated, ..
        } => Some((by.as_deref(), invalidated)),
        _ => None,
    })
}

/// Somebody no Principal stands for: the reference is all there is.
fn named(reference: &str) -> Asker {
    Asker {
        ids: [reference.to_string()].into(),
        shown: reference.to_string(),
    }
}

/// The person `reference` names, under every account linked to theirs; `None`
/// when the store knows nobody by it.
async fn asker(
    store: &dyn IdentityStore,
    reference: &str,
) -> Result<Option<Asker>, scarab_identity::IdentityError> {
    let Some(mut person) = scarab_identity::lookup_principal(store, reference).await? else {
        return Ok(None);
    };
    let mut asker = named(reference);
    // As `resolve_principal_record`: the bound stops a corrupt cycle.
    for _ in 0..16 {
        asker.ids.insert(person.id.clone());
        let Some(into) = person.merged_into.clone() else {
            break;
        };
        match store.principal(&into).await? {
            Some(next) => person = next,
            None => break,
        }
    }
    let linked = store.aliases_of(&person.id).await?;
    asker.ids.extend(linked.into_iter().map(|p| p.id));
    asker.shown = person.handle;
    Ok(Some(asker))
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

#[cfg(test)]
mod tests {
    use super::*;
    use scarab_engine::{Timestamp, EVENT_VERSION};
    use scarab_forge::RepoRef;
    use scarab_identity::{FoldedPasskey, Placeholder, ProviderIdentity};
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

    fn retry(by: &str, step: &str) -> EventKind {
        event(EventPayload::StepRetryRequested {
            target: StepId(step.into()),
            invalidated: vec![StepId(step.into())],
            by: Some(by.into()),
            widened: Vec::new(),
            via: None,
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
    /// who reruns only the deploy and is counted for it (F2); a Retry that
    /// makes its caller an asker; a Run from before the field, or from an older
    /// server, read as one nobody started (F5).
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
            ("bob retried the deploy", alice(), vec![retry("bob", "ship")],
                ask(&["alice"], false), ask(&["alice"], false)),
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
        // A follow-up keeps everyone who reran the Run before it.
        let reruns = [
            rerun(Some("bob"), &["build"]),
            rerun(Some("carl"), &["lint"]),
        ];
        assert_eq!(
            RecordedAsk::for_a_follow_up(alice().as_ref(), &reruns),
            ask(&["alice", "bob", "carl"], false)
        );
    }

    /// Kills: a schedule's Run recorded as one an unknown person started, and
    /// an unlinked push recorded as one nobody started.
    #[tokio::test]
    async fn what_a_new_run_records_says_who_asked() {
        let db = scarab_testkit::InMemoryDb::new();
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
            let new = RecordedAsk::of_new_run(&db, event, linked).await.unwrap();
            assert_eq!(new, asked, "{event:?} {linked:?}");
        }
    }

    /// Kills: a starter who approves through the account they linked after the
    /// Run began, from either side of the link; and a person the store does not
    /// know taken for one whose approval can be told apart.
    #[tokio::test]
    async fn a_linked_account_is_the_same_asker() {
        let store = scarab_testkit::InMemoryIdentities::new();
        let ident = |provider: &str, id: &str| ProviderIdentity {
            provider: provider.into(),
            external_id: id.into(),
            handle: "alice".into(),
            email: None,
            email_verified: false,
            display_name: None,
        };
        let (github, forgejo) = (ident("github", "1"), ident("forgejo", "2"));
        let mut ids = Vec::new();
        for (identity, handle) in [(&github, "github:alice"), (&forgejo, "forgejo:alice")] {
            let signed_in = store.sign_in(identity, handle, Placeholder::Never, 0);
            ids.push(signed_in.await.unwrap().id);
        }
        store
            .link(&ids[0], &forgejo, 1, &FoldedPasskey::Unproven)
            .await
            .unwrap();
        for started_as in &ids {
            let asked = ask(&[started_as.as_str()], false);
            let asked = asked.people(Some(&store)).await.unwrap();
            assert!(!asked.unknown);
            assert_eq!(asked.people[0].shown, "github:alice");
            for approved_as in &ids {
                assert!(asked.includes(approved_as), "{started_as} {approved_as}");
            }
        }
        let nobody = ask(&["p_gone"], false).people(Some(&store)).await.unwrap();
        assert!(nobody.unknown && nobody.includes("p_gone"));
    }
}
