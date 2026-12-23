//! Member groups as approvers (ADR-0098), over the same dispatch path,
//! scheduler and API: whose approval counts through a group, that a group
//! nobody can be read from lets nobody through, and that a launch and a
//! timer release judge the members again.

use super::*;
use scarab_identity::MemberGroupStore;
use scarab_policy::store::PolicyStore;

const DEPLOYERS: &str = "~g_00000000000000000000000000000001";
const OTHERS: &str = "~g_00000000000000000000000000000002";

/// `prod` needing `n` approvals of `approvers`, held `wait` seconds once
/// they are in; ada, bob and carl each a Member of acme.
async fn stack(approvers: &[&str], n: Option<u32>, wait: u32) -> Stack {
    let mut protection = rules(approvers);
    protection.approval_gate.required_approvals = n;
    protection.wait_timer_s = wait;
    let mut s = Stack::new(protection).await;
    sign_in_approvers(&mut s, &["ada", "bob", "carl"]).await;
    s
}

fn groups(s: &Stack) -> &scarab_testkit::InMemoryMemberGroups {
    &s.standing.as_ref().expect("signed in").groups
}

/// A Run of [`GATED`] at its gate.
async fn at_the_gate(s: &Stack) -> RunId {
    let run = s.dispatch(GATED).await.expect("admitted");
    s.tick(&run, 6).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    run
}

async fn approvers_recorded(s: &Stack, run: &RunId) -> Vec<String> {
    let events = s.db.events(run).await.unwrap();
    scarab_engine::gate_approvers(&events, &StepId("approve".into()))
}

/// Take `who` out of [`DEPLOYERS`], as an admin does.
async fn remove(s: &Stack, who: &str) {
    let event = event(
        scarab_identity::security_event_kind::MEMBER_GROUP_MEMBER_REMOVED,
        who,
        s.clock.now().await.0,
    );
    assert!(groups(s)
        .remove_group_member("acme", DEPLOYERS, who, &event)
        .await
        .unwrap());
}

/// Two approvals through one group need two of its members. The journal
/// names the people, never the group, and a writer who is in no group is
/// refused.
/// Kills: a group that counts as one approver whoever approves through it,
/// and one member who counts for the group's size.
#[tokio::test]
async fn two_members_of_one_group_release_a_gate_that_needs_two() {
    let s = stack(&[DEPLOYERS], Some(2), 0).await;
    groups(&s).seed("acme", DEPLOYERS, "deployers", &["ada", "bob"]);
    let run = at_the_gate(&s).await;

    let (status, body) = approve_as(&s, &run, "carl").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "not_an_approver", "{body}");

    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "{body}");
    let (status, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
    assert_eq!(approvers_recorded(&s, &run).await, ["ada", "bob"]);

    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// An entry that stands for nobody lets nobody through, and never turns the
/// gate into one any writer releases.
#[tokio::test]
async fn a_group_with_nobody_in_it_lets_nobody_approve() {
    let unknown = "~x_00000000000000000000000000000003";
    for (entry, why) in [
        (DEPLOYERS, "an empty group"),
        (OTHERS, "another org's group"),
        ("~g_0000000000000000000000000000000f", "a deleted group"),
        (unknown, "an entry a later version wrote"),
        ("~", "a prefix alone"),
        (
            "~person:ada",
            "a person the Helm chart names, not confirmed",
        ),
    ] {
        let s = stack(&[entry], None, 0).await;
        groups(&s).seed("acme", DEPLOYERS, "deployers", &[]);
        groups(&s).seed("globex", OTHERS, "deployers", &["ada"]);
        let run = at_the_gate(&s).await;
        let (status, body) = approve_as(&s, &run, "ada").await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{why}: {body}");
        assert_eq!(body["code"], "not_an_approver", "{why}: {body}");
        assert!(approvers_recorded(&s, &run).await.is_empty(), "{why}");
        assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    }
}

/// Bob approved, then an admin took him out of the group: the launch behind
/// the released gate is refused, and a gate his approval holds on its wait
/// timer fails instead of releasing.
#[tokio::test]
async fn an_approver_taken_out_of_the_group_no_longer_lets_the_deploy_through() {
    let s = stack(&[DEPLOYERS], None, 0).await;
    groups(&s).seed("acme", DEPLOYERS, "deployers", &["ada", "bob"]);
    let run = at_the_gate(&s).await;
    let (_, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(body["released"], true, "{body}");
    remove(&s, "bob").await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
    let refusal = s.refusal(&run, "ship").await;
    assert!(refusal.contains("approver groups changed"), "{refusal}");

    let s = stack(&[DEPLOYERS], Some(1), 60).await;
    groups(&s).seed("acme", DEPLOYERS, "deployers", &["ada", "bob"]);
    let run = at_the_gate(&s).await;
    let (status, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "the timer holds it: {body}");
    remove(&s, "bob").await;
    s.clock.advance(60_000);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Failed);
    let reason = gate_failure(&s, &run).await;
    assert!(reason.contains("approver groups changed"), "{reason}");
}

/// Ada approved and then lost Write on the repository, so bob and carl
/// released the gate that needs two. The launch counts the same two: it
/// starts, and once bob is out of the group it is refused, saying whose
/// approval does not count.
/// Kills: a launch that counts every recorded approval, which makes two of
/// ada's and carl's.
#[tokio::test]
async fn an_approver_who_lost_write_does_not_let_the_deploy_through() {
    use scarab_testkit::SeedRoles;
    for bob_leaves in [false, true] {
        let s = stack(&[DEPLOYERS], Some(2), 0).await;
        groups(&s).seed("acme", DEPLOYERS, "deployers", &["ada", "bob", "carl"]);
        let run = at_the_gate(&s).await;
        let (_, body) = approve_as(&s, &run, "ada").await;
        assert_eq!(body["released"], false, "{body}");
        let rbac = &s.standing.as_ref().unwrap().rbac;
        rbac.revoke("ada", &scarab_identity::Scope::Org("acme".into()))
            .await
            .unwrap();
        let (_, body) = approve_as(&s, &run, "bob").await;
        assert_eq!(body["released"], false, "ada does not count: {body}");
        let (_, body) = approve_as(&s, &run, "carl").await;
        assert_eq!(body["released"], true, "{body}");
        if !bob_leaves {
            s.tick(&run, 4).await;
            assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
            continue;
        }
        remove(&s, "bob").await;
        s.tick(&run, 4).await;
        assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);
        let refusal = s.refusal(&run, "ship").await;
        for part in ["the approval of `ada` does not count", "Write"] {
            assert!(refusal.contains(part), "{refusal}");
        }
    }
}

/// A group renamed after the approval is the same group: the deploy
/// launches, and the decision its launch records names the group as it is
/// called now, with its id.
#[tokio::test]
async fn a_renamed_group_still_admits_the_launch_and_its_decision_names_it() {
    let s = stack(&[DEPLOYERS], Some(1), 0).await;
    groups(&s).seed("acme", DEPLOYERS, "deployers", &["ada"]);
    let run = at_the_gate(&s).await;
    let (_, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(body["released"], true, "{body}");
    let event = event(
        scarab_identity::security_event_kind::MEMBER_GROUP_RENAMED,
        "amy",
        s.clock.now().await.0,
    );
    groups(&s)
        .rename_group("acme", DEPLOYERS, "release-managers", false, &event)
        .await
        .unwrap();
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);

    let decisions = s.policies.decisions_for_run(&run.0).await.unwrap();
    let admit = decisions
        .iter()
        .find(|d| d.step_id.as_deref() == Some("ship"))
        .expect("the launch recorded its decision");
    let recorded = serde_json::to_string(&admit.decision).unwrap();
    assert!(recorded.contains("release-managers"), "{recorded}");
    assert!(recorded.contains(DEPLOYERS), "{recorded}");
}

/// An event `kind` about `subject` in acme's log.
fn event(kind: &str, subject: &str, at: i64) -> scarab_identity::SecurityEvent {
    scarab_identity::SecurityEvent {
        seq: 0,
        id: format!("{kind}-{subject}-{at}"),
        org: Some("acme".into()),
        at,
        kind: kind.into(),
        subject: subject.into(),
        caller: "test".into(),
        op: None,
        target: None,
        confirmation_id: None,
        request_id: None,
        passkey_id: None,
        session_hash: None,
        detail: json!({}),
    }
}

/// While the groups cannot be read, an approval is a 503 and is not
/// recorded, and a launch behind an approved gate is tried again: it fails
/// neither the Step nor the Run.
/// Kills: reading a store error as an empty group, which would refuse for
/// good what a second try allows.
#[tokio::test]
async fn an_unreadable_group_store_refuses_the_approval_and_delays_the_launch() {
    let s = stack(&[DEPLOYERS], Some(1), 0).await;
    groups(&s).seed("acme", DEPLOYERS, "deployers", &["ada"]);
    let run = at_the_gate(&s).await;
    groups(&s).fail_reads(true);
    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert!(approvers_recorded(&s, &run).await.is_empty());

    groups(&s).fail_reads(false);
    let (_, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(body["released"], true, "{body}");
    groups(&s).fail_reads(true);
    // The scheduler counts a launch that errs and delivers it again; the tick
    // itself is no error.
    let asked = groups(&s).reads();
    s.tick_redelivering(&run, 3).await;
    assert!(groups(&s).reads() > asked, "the launch asked for the group");
    let steps = s.db.steps_of_run(&run).await.unwrap();
    let ship = steps.iter().find(|s| s.step.0 == "ship").unwrap();
    let unit = scarab_testkit::FakeExecutor::handle_for(ship);
    assert_eq!(s.exec.launch_count(&unit), 0, "it went ahead unread");
    assert_eq!(ship.status, StepStatus::Running);

    groups(&s).fail_reads(false);
    s.tick_redelivering(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
    assert_eq!(s.exec.launch_count(&unit), 1);
}

/// A server from before groups recorded that ada left the org and kept her
/// row in the group. Her approval is refused at the gate; one given before
/// she left does not launch the deploy; added again, she counts.
#[tokio::test]
async fn a_member_who_left_the_org_does_not_count_until_added_again() {
    let s = stack(&[DEPLOYERS], Some(1), 0).await;
    groups(&s).seed("acme", DEPLOYERS, "deployers", &["ada"]);
    let approved = at_the_gate(&s).await;
    let (_, body) = approve_as(&s, &approved, "ada").await;
    assert_eq!(body["released"], true, "{body}");

    s.clock.advance(1_000);
    left_org(&s, "ada").await;
    s.tick(&approved, 4).await;
    assert_eq!(s.status(&approved, "ship").await, StepStatus::Failed);

    let run = at_the_gate(&s).await;
    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "not_an_approver", "{body}");

    s.clock.advance(1_000);
    let now = s.clock.now().await.0;
    let event = event(
        scarab_identity::security_event_kind::MEMBER_GROUP_MEMBER_ADDED,
        "amy",
        now,
    );
    groups(&s)
        .add_group_members("acme", DEPLOYERS, &["ada".into()], "amy", now, &event)
        .await
        .unwrap();
    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// Record in acme's log that `who` left it.
async fn left_org(s: &Stack, who: &str) {
    use scarab_identity::OrgSecurityEventLog;
    let event = event(
        scarab_identity::security_event_kind::LEFT_ORG_BINDING_REMOVED,
        who,
        s.clock.now().await.0,
    );
    let log = &s.standing.as_ref().unwrap().security_events;
    log.append(&event).await.unwrap();
}
