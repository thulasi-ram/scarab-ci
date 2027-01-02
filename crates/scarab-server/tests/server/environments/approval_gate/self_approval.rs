//! An Environment that refuses self-approval (ADR 0112): whoever started a Run
//! does not release it, whether the approve route, the wait timer or the
//! launch behind the gate asks.

use super::*;
use scarab_project::{SelfApproval, UnknownStarter};

/// [`GATED`], started by a push.
const ON_PUSH: &str = r#"
on:
  push: {}
environment: prod
steps:
  - { id: build, image: busybox, command: ["true"] }
  - { id: approve, gate: manual, needs: [build] }
  - { id: ship, image: busybox, command: ["true"], deploy: true, needs: [approve] }
"#;

/// Who starts a Run: a person, or a push by an account linked to nobody.
#[derive(Clone, Copy, Debug)]
enum Start {
    By(&'static str),
    Push,
}

fn protection(approvers: &[&str], n: Option<u32>, own: SelfApproval) -> EnvironmentProtectionRules {
    let mut p = rules(approvers);
    p.approval_gate.required_approvals = n;
    p.approval_gate.self_approval = own;
    p
}

async fn signed_in(protection: EnvironmentProtectionRules) -> Stack {
    let mut s = Stack::new(protection).await;
    sign_in_approvers(&mut s, &["alice", "bob", "carl"]).await;
    s
}

/// A Run of `start` at its gate.
async fn at_the_gate(s: &Stack, start: Start) -> RunId {
    let run = match start {
        Start::By(who) => s.dispatch_as(who, GATED).await.expect("admitted"),
        Start::Push => {
            let push = scarab_forge::Event::Push {
                actor: "octocat".into(),
                actor_id: "1".into(),
                repo: RepoRef {
                    owner: "acme".into(),
                    name: "web".into(),
                },
                r#ref: "refs/heads/main".into(),
                after: "1234567890abcdef1234567890abcdef12345678".into(),
                message: "ship it".into(),
                before: String::new(),
                changed_paths: Default::default(),
            };
            let forge = FakeForge::new().with_file(".scarab/deploy.yaml", ON_PUSH);
            let ports = scarab_server::AdmissionPorts::governance(Some(s.governance.as_ref()));
            let started = scarab_server::trigger_runs_from_event(
                &forge,
                s.db.as_ref(),
                s.clock.as_ref(),
                ports,
                &push,
            );
            started.await.expect("admitted").runs.remove(0)
        }
    };
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    run
}

/// Why the latest Attempt of `ship` was refused.
async fn ship_refusal(s: &Stack, run: &RunId) -> String {
    let ship = StepId("ship".into());
    let attempts = s.db.attempts_of_step(run, &ship).await.unwrap();
    let last = attempts.last().expect("an Attempt");
    last.failure_detail.clone().unwrap_or_default()
}

/// What the case is, the approvers, how many must approve, who starts the Run,
/// who approves, and what the refusal says (`None`: released).
type Case<'a> = (
    &'a str,
    &'a [&'a str],
    Option<u32>,
    Start,
    &'a [&'a str],
    Option<&'a str>,
);

/// One table, asked three ways: on the approve route, when the wait timer runs
/// out, and at the launch behind a released gate. For the last two the setting
/// is turned on after the approvals were given.
/// Kills: the rule missing from one of the three, or read there with another
/// answer to who asked; a refused approval that is recorded.
#[tokio::test]
async fn the_route_the_timer_and_the_launch_leave_out_whoever_started_it() {
    use Start::{By, Push};
    let all: &[&str] = &["alice", "bob", "carl"];
    let others: &[&str] = &["bob", "carl"];
    #[rustfmt::skip]
    let cases: [Case; 6] = [
        ("the starter and one more", all, Some(2), By("alice"), &["alice", "bob"], Some("`alice` does not count")),
        ("two others", all, Some(2), By("alice"), others, None),
        ("the only approver", &["alice"], None, By("alice"), &["alice"], Some("no other approver")),
        ("nobody knows who, one approval", others, Some(1), Push, &["bob"], Some("2 different people")),
        ("nobody knows who, two approvals", others, Some(2), Push, others, None),
        ("no approvers", &[], None, By("alice"), &["alice"], Some("somebody who did not ask")),
    ];
    for (what, approvers, n, start, given, refused) in cases {
        let with = |own, wait| {
            let mut p = protection(approvers, n, own);
            p.wait_timer_s = wait;
            p
        };

        let s = signed_in(with(SelfApproval::Refuse, 0)).await;
        let run = at_the_gate(&s, start).await;
        for who in given {
            let (st, b) = approve_as(&s, &run, who).await;
            if matches!(start, By(starter) if starter == *who) {
                assert_eq!(st, StatusCode::FORBIDDEN, "{what}: {b}");
                assert_eq!(b["code"], "self_approval_refused", "{what}: {b}");
            } else {
                assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
            }
        }
        let released = s.status(&run, "approve").await == StepStatus::Succeeded;
        assert_eq!(released, refused.is_none(), "{what}, on the route");
        let events = s.db.events(&run).await.unwrap();
        let recorded = scarab_engine::gate_approvers(&events, &StepId("approve".into()));
        assert!(!recorded.contains(&"alice".to_string()), "{what}");

        // With no approvers the Environment has no wait timer.
        if !approvers.is_empty() {
            let s = signed_in(with(SelfApproval::Allow, 60)).await;
            let run = at_the_gate(&s, start).await;
            for who in given {
                let (st, b) = approve_as(&s, &run, who).await;
                assert_eq!(st, StatusCode::ACCEPTED, "{what}: {b}");
            }
            s.set_protection(with(SelfApproval::Refuse, 60)).await;
            s.clock.advance(60_000);
            s.tick(&run, 4).await;
            let gate = s.status(&run, "approve").await;
            match refused {
                None => assert_eq!(gate, StepStatus::Succeeded, "{what}, at the timer"),
                Some(why) => {
                    assert_eq!(gate, StepStatus::Failed, "{what}, at the timer");
                    let said = gate_failure(&s, &run).await;
                    assert!(said.contains(why), "{what}, at the timer: {said}");
                }
            }
        }

        let s = signed_in(with(SelfApproval::Allow, 0)).await;
        let run = at_the_gate(&s, start).await;
        for who in given {
            approve_as(&s, &run, who).await;
        }
        assert_eq!(s.status(&run, "approve").await, StepStatus::Succeeded);
        s.set_protection(with(SelfApproval::Refuse, 0)).await;
        s.tick(&run, 4).await;
        let ship = s.status(&run, "ship").await;
        match refused {
            None => assert_eq!(ship, StepStatus::Succeeded, "{what}, at launch"),
            Some(why) => {
                assert_eq!(ship, StepStatus::Failed, "{what}, at launch");
                let said = ship_refusal(&s, &run).await;
                assert!(
                    said.contains(why) && said.contains("rerun the gate"),
                    "{what}, at launch: {said}"
                );
            }
        }
    }
}

/// A push by an unlinked account, where the Environment wants the usual
/// approvals for a starter it does not know: one of the two is enough, on the
/// route and at the launch.
/// Kills: the setting stored and not read by the gate or by the launch.
#[tokio::test]
async fn one_approver_releases_an_unknown_starters_run_when_the_environment_says_so() {
    let mut p = protection(&["bob", "carl"], Some(1), SelfApproval::Refuse);
    p.approval_gate.unknown_starter = UnknownStarter::UsualApprovals;
    let s = signed_in(p).await;
    let run = at_the_gate(&s, Start::Push).await;
    let gate = &s.step_dto_as(&run, "approve", "bob").await["self_approval"];
    assert_eq!(gate["starter_unknown"], true, "{gate}");
    assert_eq!(gate["two_people_needed"], false, "{gate}");
    let (_, b) = approve_as(&s, &run, "bob").await;
    assert_eq!(b["released"], true, "{b}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// Bob approved alice's Run, then reruns the deploy Step alone: he asked for
/// this launch, so his approval does not carry it. Rerunning the gate asks
/// again, and carl, who asked for nothing, releases it.
/// Kills: a check at launch that knows only who started the Run (F2).
#[tokio::test]
async fn an_approver_who_reruns_the_deploy_does_not_approve_it() {
    let s = signed_in(protection(
        &["alice", "bob", "carl"],
        Some(1),
        SelfApproval::Refuse,
    ))
    .await;
    let run = at_the_gate(&s, Start::By("alice")).await;
    let (_, b) = approve_as(&s, &run, "bob").await;
    assert_eq!(b["released"], true, "{b}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);

    let rerun = |step: &'static str| {
        let (db, clock, run) = (s.db.clone(), s.clock.clone(), run.clone());
        async move {
            let by = Some("bob".to_string());
            scarab_engine::rerun_step(&*db, &*clock, &run, &StepId(step.into()), by).await
        }
    };
    rerun("ship").await.unwrap();
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let said = ship_refusal(&s, &run).await;
    for part in ["the approval of `bob` does not count", "rerun the gate"] {
        assert!(said.contains(part), "{said}");
    }

    rerun("approve").await.unwrap();
    s.tick(&run, 4).await;
    let gate = s.step_dto_as(&run, "approve", "bob").await;
    assert_eq!(
        gate["self_approval"],
        json!({
            "asked_by": ["alice", "bob"],
            "you_asked": true,
            "starter_unknown": false,
            "two_people_needed": false,
            "nobody_left": false,
        }),
        "{gate}"
    );
    let (st, b) = approve_as(&s, &run, "bob").await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    let (_, b) = approve_as(&s, &run, "carl").await;
    assert_eq!(b["released"], true, "{b}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// Carl rejected alice's Run. Bob retries the gate, which opens a new wait for
/// a deploy nobody else asks for now, so carl has to approve it.
/// Kills: a Retry as the way to bring back a rejected deploy and release it
/// oneself.
#[tokio::test]
async fn an_approver_who_retries_a_rejected_gate_does_not_release_it() {
    let approvers = ["alice", "bob", "carl"];
    let s = signed_in(protection(&approvers, Some(1), SelfApproval::Refuse)).await;
    let run = at_the_gate(&s, Start::By("alice")).await;
    let mut reject = crate::common::approve_body(s.db.as_ref(), &run, "approve").await;
    reject["reason"] = "not today".into();
    let (st, b) = post_as(&s, &run, "gates/approve/reject", "carl", reject.to_string()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Failed);

    let (st, b) = post_as(&s, &run, "steps/approve/retry", "bob", String::new()).await;
    assert_eq!(st, StatusCode::ACCEPTED, "{b}");
    s.tick(&run, 4).await;
    let (st, b) = approve_as(&s, &run, "bob").await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "self_approval_refused", "{b}");
    let (_, b) = approve_as(&s, &run, "carl").await;
    assert_eq!(b["released"], true, "{b}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// Alice started the Run as one account, and links it to another one of hers
/// before she approves.
/// Kills: an asker compared with the approver by the id the Run recorded.
#[tokio::test]
async fn an_account_linked_after_the_start_is_the_starter() {
    use scarab_identity::{
        FoldedPasskey, IdentityStore, LinkOutcome, Placeholder, ProviderIdentity,
    };
    let Some((tdb, store)) = crate::common::fresh_pg().await else {
        eprintln!("skipping: SCARAB_TEST_DATABASE_URL unset");
        return;
    };
    let ident = |provider: &str, id: &str, handle: &str| ProviderIdentity {
        provider: provider.into(),
        external_id: id.into(),
        handle: handle.into(),
        email: None,
        email_verified: false,
        display_name: None,
    };
    let second = ident("forgejo", "2", "alice");
    let mut ids = Vec::new();
    for (identity, handle) in [
        (&ident("github", "1", "alice"), "github:alice"),
        (&second, "forgejo:alice"),
        (&ident("github", "3", "bob"), "github:bob"),
    ] {
        let p = store.sign_in(identity, handle, Placeholder::Never, 0).await;
        ids.push(p.unwrap().id);
    }
    let [kept, folded, bob] = [&ids[0], &ids[1], &ids[2]].map(String::as_str);
    let mut s = Stack::new(protection(&[kept, bob], Some(1), SelfApproval::Refuse)).await;
    s.identities = Some(store.clone());
    sign_in_approvers(&mut s, &[kept, bob]).await;
    let run = s.dispatch_as(folded, GATED).await.expect("admitted");
    s.tick(&run, 6).await;
    let linked = store
        .link(kept, &second, 1, &FoldedPasskey::Unproven)
        .await
        .unwrap();
    assert!(
        matches!(&linked, LinkOutcome::Merged { from, .. } if from == folded),
        "{linked:?}"
    );

    let (st, b) = approve_as(&s, &run, kept).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{b}");
    assert_eq!(b["code"], "self_approval_refused", "{b}");
    let (_, b) = approve_as(&s, &run, bob).await;
    assert_eq!(b["released"], true, "{b}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
    tdb.cleanup().await;
}

/// The record of who started the Run cannot be read at the launch.
/// Kills: an approval or a launch that reads it where self-approval is allowed, which costs
/// every install a query, and one that goes on where it is refused.
#[tokio::test]
async fn who_started_it_is_read_only_where_it_matters_and_must_be_known() {
    for (own, ships) in [(SelfApproval::Allow, true), (SelfApproval::Refuse, false)] {
        let s = signed_in(protection(&["bob"], None, own)).await;
        let run = at_the_gate(&s, Start::By("alice")).await;
        let (_, b) = approve_as(&s, &run, "bob").await;
        assert_eq!(b["released"], true, "{own:?}: {b}");
        let reads = u64::from(own == SelfApproval::Refuse);
        assert_eq!(s.db.ask_reads(), reads, "{own:?}");
        s.db.fail_trigger_reads(&run);
        s.tick(&run, 4).await;
        let shipped = s.status(&run, "ship").await == StepStatus::Succeeded;
        assert_eq!(shipped, ships, "{own:?}");
    }
}
