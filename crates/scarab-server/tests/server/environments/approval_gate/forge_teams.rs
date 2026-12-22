//! Forge teams as approvers (ADR-0098 §4), over the same dispatch path,
//! scheduler and API: an approval asks the forge who is in the team, one that
//! cannot be checked is refused and not recorded, and a launch and a timer
//! release use the copy without asking.

use super::*;
use scarab_forge::{
    ForgeAdapters, ForgeConnection, ForgeConnectionStore, ForgeError, ForgeKind, ForgePort,
};
use scarab_identity::{ForgeGroup, ForgeGroupMember, ForgeGroupStore, ProviderIdentity};
use scarab_server::forge_teams::ForgeTeams;
use scarab_testkit::{InMemoryForgeGroups, InMemoryIdentities, InMemorySecurityEvents, TeamAnswer};

const GITHUB: &str = "https://api.github.com";
/// acme's account id on the forge.
const ACME: u64 = 900;
const PLATFORM: &str = "~t_00000000000000000000000000000001";
/// PLATFORM's id on the forge.
const TEAM: u64 = 1;
const MINUTE: i64 = 60_000;

/// The forge, the copies kept of its teams, and what reads them.
pub(super) struct Teams {
    forge: Arc<FakeForge>,
    store: Arc<InMemoryForgeGroups>,
    pub(super) reads: Arc<ForgeTeams>,
}

/// Every connection is served by the one fake.
struct OneForge(Arc<FakeForge>);

#[async_trait::async_trait]
impl ForgeAdapters for OneForge {
    async fn adapter_for_connection(
        &self,
        _conn: &ForgeConnection,
    ) -> Result<Arc<dyn ForgePort>, ForgeError> {
        Ok(self.0.clone())
    }
}

/// Each person's account id on the forge.
fn account(who: &str) -> String {
    format!("id-of-{who}")
}

/// The copy of a team of acme's, last read at `read_at`.
fn copy(id: &str, team_id: u64, path: &str, members: &[&str], read_at: i64) -> ForgeGroup {
    ForgeGroup {
        id: id.into(),
        org: "acme".into(),
        forge_url: GITHUB.into(),
        account_id: ACME,
        team_id,
        path: path.into(),
        members: members
            .iter()
            .map(|who| ForgeGroupMember {
                account_id: account(who),
                login: who.to_string(),
                person: None,
            })
            .collect(),
        read_at,
        failed_at: None,
        read_error: None,
        unreadable: false,
        tried_at: read_at,
        next_read_at: read_at + MINUTE,
        created_by: "amy".into(),
        created_at: 0,
    }
}

/// `prod` with `protection`; ada, bob and carl each a Member of acme and
/// signed in through the forge acme's one connection is on.
async fn stack(protection: EnvironmentProtectionRules) -> Stack {
    let who = ["ada", "bob", "carl"];
    let mut s = Stack::new(protection).await;
    s.db.put_connection(&ForgeConnection {
        id: "acme-gh".into(),
        kind: ForgeKind::GitHub,
        base_url: GITHUB.into(),
        credential_ref: "ref".into(),
        org: Some("acme".into()),
        installation_id: None,
        account_id: Some(ACME),
        account_login: Some("acme".into()),
    })
    .await
    .unwrap();
    sign_in_with_teams(&mut s, &who, |s, log| Some(teams_over(s, log, &who))).await;
    s
}

fn teams_over(s: &Stack, log: &Arc<InMemorySecurityEvents>, who: &[&str]) -> Teams {
    let identities = Arc::new(InMemoryIdentities::new());
    for w in who {
        identities.seed(
            w,
            &ProviderIdentity {
                provider: "github".into(),
                external_id: account(w),
                handle: w.to_string(),
                email: None,
                email_verified: false,
                display_name: None,
            },
        );
    }
    let forge = Arc::new(FakeForge::new());
    let store = Arc::new(InMemoryForgeGroups::new(
        s.governance.clone(),
        identities,
        log.clone(),
    ));
    let reads = Arc::new(ForgeTeams::new(
        store.clone(),
        s.db.clone(),
        Arc::new(OneForge(forge.clone())),
        vec![("github".into(), GITHUB.into())],
        s.clock.clone(),
    ));
    Teams {
        forge,
        store,
        reads,
    }
}

fn teams(s: &Stack) -> &Teams {
    let standing = s.standing.as_ref().expect("signed in");
    standing.teams.as_ref().expect("with teams")
}

/// Who is in PLATFORM on the forge from now on.
fn on_the_forge(s: &Stack, members: &[&str]) {
    let ids: Vec<String> = members.iter().map(|w| account(w)).collect();
    let members: Vec<(&str, &str)> = ids
        .iter()
        .map(String::as_str)
        .zip(members.iter().copied())
        .collect();
    teams(s)
        .forge
        .set_team(ACME, TEAM, "acme/platform", &members);
}

/// Scarab's copy of PLATFORM says `members`, read `age_ms` ago.
async fn copied(s: &Stack, members: &[&str], age_ms: i64) {
    let read_at = s.clock.now().await.0 - age_ms;
    let copy = copy(PLATFORM, TEAM, "acme/platform", members, read_at);
    teams(s).store.seed(copy);
}

fn needing(approvers: &[&str], n: Option<u32>, wait: u32) -> EnvironmentProtectionRules {
    let mut protection = rules(approvers);
    protection.approval_gate.required_approvals = n;
    protection.wait_timer_s = wait;
    protection
}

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

/// Approve as `who`, whose approval must be recorded; whether it released.
async fn approves(s: &Stack, run: &RunId, who: &str) -> bool {
    let (status, body) = approve_as(s, run, who).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{who}: {body}");
    body["released"].as_bool().unwrap()
}

/// The forge decides, not the copy: someone taken out of the team is refused
/// though the copy lists them, and someone who joined since is accepted.
/// Kills: an approval judged by a copy over a minute old.
#[tokio::test]
async fn an_approval_asks_the_forge_who_is_in_the_team() {
    let s = stack(needing(&[PLATFORM], None, 0)).await;
    copied(&s, &["bob"], MINUTE).await;
    on_the_forge(&s, &["ada"]);
    let run = at_the_gate(&s).await;
    let (status, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["code"], "not_an_approver", "{body}");
    assert!(approvers_recorded(&s, &run).await.is_empty());

    let s = stack(needing(&[PLATFORM], None, 0)).await;
    copied(&s, &["bob"], MINUTE).await;
    on_the_forge(&s, &["ada"]);
    let run = at_the_gate(&s).await;
    assert!(approves(&s, &run, "ada").await);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}

/// Whatever keeps the forge from saying who is in the team, an approval that
/// could count only through it is a 409 with the cause, and nothing is
/// recorded: neither the approval nor a change of the copy.
/// Kills: falling back to the copy, which lists ada.
#[tokio::test(start_paused = true)]
async fn an_approval_through_a_team_that_cannot_be_read_is_refused() {
    for (answer, cause) in [
        (TeamAnswer::Unreachable, "GitHub did not answer"),
        (TeamAnswer::Never, "GitHub did not answer within 5 s"),
        (
            TeamAnswer::RateLimited(Some(120)),
            "GitHub's rate limit is reached",
        ),
        (
            TeamAnswer::Forbidden,
            "GitHub does not let Scarab read the team",
        ),
        // The forge answers; the team is not there.
        (TeamAnswer::Members, "GitHub says there is no such team"),
    ] {
        let s = stack(needing(&[PLATFORM], None, 0)).await;
        copied(&s, &["ada"], MINUTE).await;
        teams(&s).forge.set_team_answer(answer);
        let run = at_the_gate(&s).await;
        let (status, body) = approve_as(&s, &run, "ada").await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer:?}: {body}");
        assert_eq!(body["code"], "approver_group_unread", "{answer:?}: {body}");
        let message = body["message"].as_str().unwrap();
        for part in [cause, "acme/platform", "Nothing was recorded", "`prod`"] {
            assert!(message.contains(part), "{answer:?}: {message}");
        }
        assert!(approvers_recorded(&s, &run).await.is_empty(), "{answer:?}");
        let copy = teams(&s).store.stored(PLATFORM).unwrap();
        assert_eq!(copy.members[0].login, "ada", "{answer:?}");
        assert!(copy.read_error.is_some(), "{answer:?}");
        let log = &s.standing.as_ref().unwrap().security_events;
        assert!(log.all().is_empty(), "{answer:?}");
    }
}

/// While the team cannot be read, someone the list names by themselves is
/// recorded, told what was not counted, and another one releases the gate.
/// Someone who is on no list is told the same as a member of the team.
/// Kills: one unread team that holds the whole gate.
#[tokio::test]
async fn people_on_the_list_approve_while_a_team_cannot_be_read() {
    let s = stack(needing(&["ada", "carl", PLATFORM], Some(2), 0)).await;
    copied(&s, &["bob"], MINUTE).await;
    let run = at_the_gate(&s).await;

    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], false, "{body}");
    let note = body["note"].as_str().unwrap_or_default();
    assert!(note.contains("The approval is recorded"), "{body}");
    assert!(note.contains("no such team"), "{body}");

    let (status, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    let (status, body) = approve_as(&s, &run, "carl").await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    assert_eq!(body["released"], true, "{body}");
    assert!(body.get("note").is_none(), "{body}");
    assert_eq!(approvers_recorded(&s, &run).await, ["ada", "carl"]);
}

/// How often the forge is asked: not within a minute of a good read, nor
/// within 10 s of a failed one, nor while another replica asks. In each case
/// the copy does not stand in for the answer.
#[tokio::test]
async fn the_forge_is_asked_once_for_approvals_close_together() {
    let s = stack(needing(&[PLATFORM], Some(3), 0)).await;
    copied(&s, &["ada", "bob"], MINUTE).await;
    on_the_forge(&s, &["ada", "bob"]);
    let run = at_the_gate(&s).await;
    let asked = || teams(&s).forge.team_reads();

    assert!(!approves(&s, &run, "ada").await);
    s.clock.advance(MINUTE - 1);
    assert!(!approves(&s, &run, "ada").await);
    assert_eq!(asked(), 1);

    s.clock.advance(1);
    teams(&s).forge.set_team_answer(TeamAnswer::Unreachable);
    for wait in ["10 s", "1 s"] {
        let (status, body) = approve_as(&s, &run, "bob").await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        let message = body["message"].as_str().unwrap();
        assert!(message.contains("GitHub did not answer"), "{message}");
        assert!(
            message.contains(&format!("ask again in {wait}")),
            "{message}"
        );
        assert_eq!(asked(), 2);
        s.clock.advance(9_000);
    }

    teams(&s).forge.set_team_answer(TeamAnswer::Members);
    let now = s.clock.now().await.0;
    let other_replica = teams(&s).store.claim_read(PLATFORM, now).await.unwrap();
    assert!(other_replica.is_some());
    let (status, body) = approve_as(&s, &run, "bob").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("right now"), "{body}");
    assert_eq!(asked(), 2);
    // That replica stopped without an answer.
    s.clock.advance(15_000);
    assert!(!approves(&s, &run, "bob").await);
    assert_eq!(asked(), 3);
}

/// A gate that needs `n` approvals of `also` and of eleven teams last read a
/// minute ago; ada is in the eleventh alone.
async fn eleven_teams(also: &[&str], n: u32) -> Stack {
    let ids: Vec<String> = (1..=11).map(|n| format!("~t_{n:032x}")).collect();
    let mut named: Vec<&str> = ids.iter().map(String::as_str).collect();
    named.extend(also);
    let s = stack(needing(&named, Some(n), 0)).await;
    let read_at = s.clock.now().await.0 - MINUTE;
    let ada = account("ada");
    let only_ada = [(ada.as_str(), "ada")];
    for (id, n) in ids.iter().zip(1..) {
        let path = format!("acme/team-{n:02}");
        let members: &[(&str, &str)] = if n == 11 { &only_ada } else { &[] };
        teams(&s).forge.set_team(ACME, n, &path, members);
        teams(&s).store.seed(copy(id, n, &path, &["ada"], read_at));
    }
    s
}

/// One person makes a replica ask about 10 teams a minute. The rest wait
/// their turn: the 11th team, which ada is in, is read a minute later.
/// Kills: reading the same 10 of 11 teams each time.
#[tokio::test]
async fn one_person_has_the_forge_asked_ten_times_a_minute() {
    let s = eleven_teams(&[], 1).await;
    let run = at_the_gate(&s).await;
    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert!(body.to_string().contains("acme/team-11"), "{body}");
    let (status, body) = approve_as(&s, &run, "ada").await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert!(body.to_string().contains("try again in 60 s"), "{body}");
    assert_eq!(teams(&s).forge.team_reads(), 10);
    assert!(approvers_recorded(&s, &run).await.is_empty());

    s.clock.advance(MINUTE);
    assert!(approves(&s, &run, "ada").await);
}

/// Over that limit the teams count as unread and no more: carl, whom the
/// list names, is recorded with a note, and ada, who asked for nothing yet,
/// has the last team read and releases the gate.
/// Kills: a 429 for someone whose approval needs no team.
#[tokio::test]
async fn someone_on_the_list_approves_over_the_limit() {
    let s = eleven_teams(&["carl"], 2).await;
    let run = at_the_gate(&s).await;
    for time in 1..=2 {
        let (status, body) = approve_as(&s, &run, "carl").await;
        assert_eq!(status, StatusCode::ACCEPTED, "{time}: {body}");
        assert_eq!(body["released"], false, "{time}: {body}");
        let note = body["note"].as_str().unwrap_or_default();
        assert!(note.contains("acme/team-11"), "{time}: {body}");
        assert_eq!(teams(&s).forge.team_reads(), 10, "{time}");
    }
    assert!(approves(&s, &run, "ada").await);
}

/// Bob approved through the team. While the forge is down ada approves, and
/// the team counts for nobody, so nothing releases the gate. Once the forge
/// answers, ada approves again and it releases with both.
#[tokio::test]
async fn approving_again_counts_what_was_not_counted_while_the_forge_was_down() {
    let s = stack(needing(&["ada", PLATFORM], None, 0)).await;
    copied(&s, &["bob"], MINUTE).await;
    on_the_forge(&s, &["bob"]);
    let run = at_the_gate(&s).await;
    assert!(!approves(&s, &run, "bob").await);

    s.clock.advance(MINUTE);
    teams(&s).forge.set_team_answer(TeamAnswer::Unreachable);
    assert!(!approves(&s, &run, "ada").await);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);

    s.clock.advance(MINUTE);
    teams(&s).forge.set_team_answer(TeamAnswer::Members);
    assert!(approves(&s, &run, "ada").await);
    assert_eq!(approvers_recorded(&s, &run).await, ["bob", "ada"]);
}

/// The 15-minute pass reads the teams that are due and records who came and
/// went. At a rate limit it stops asking, and the copy stays.
#[tokio::test]
async fn the_pass_reads_what_is_due_and_stops_at_a_rate_limit() {
    let second = "~t_00000000000000000000000000000002";
    let s = stack(needing(&[PLATFORM, second], None, 0)).await;
    copied(&s, &["ada", "bob"], 15 * MINUTE).await;
    on_the_forge(&s, &["bob", "carl"]);
    let now = s.clock.now().await.0;
    let fresher = copy(second, 2, "acme/second", &["ada"], now - 14 * MINUTE);
    teams(&s).store.seed(fresher);

    assert_eq!(teams(&s).reads.pass().await, 1);
    let read = teams(&s).store.stored(PLATFORM).unwrap();
    let logins: Vec<_> = read.members.iter().map(|m| m.login.as_str()).collect();
    assert_eq!(logins, ["bob", "carl"]);
    assert_eq!(read.read_at, now);
    let log = s.standing.as_ref().unwrap().security_events.all();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].kind, "forge_group.members_changed");
    assert_eq!(log[0].target.as_deref(), Some("acme/platform"));
    assert_eq!(
        log[0].detail,
        json!({ "group": PLATFORM, "joined": ["carl"], "left": ["ada"] })
    );

    s.clock.advance(15 * MINUTE);
    teams(&s)
        .forge
        .set_team_answer(TeamAnswer::RateLimited(Some(600)));
    assert_eq!(teams(&s).reads.pass().await, 1, "the other is put off too");
    assert_eq!(teams(&s).reads.pass().await, 0);
    assert_eq!(teams(&s).store.stored(PLATFORM).unwrap().members.len(), 2);
}

/// What the launch and the timer release count from the copy, by its age,
/// while the forge answers nobody. Neither asks the forge.
/// Kills: a copy of any age, and a launch that waits on a forge.
#[tokio::test]
async fn a_deploy_goes_by_a_copy_up_to_an_hour_old() {
    /// The copy as it stands once the approval is in.
    struct Case {
        by: &'static str,
        age: i64,
        gone: bool,
        /// What the refusal says; empty when there is none.
        refused: &'static [&'static str],
    }
    let fresh_approval = "for a fresh approval";
    let cases = [
        Case {
            by: "ada",
            age: 60 * MINUTE,
            gone: false,
            refused: &[],
        },
        Case {
            by: "ada",
            age: 61 * MINUTE,
            gone: false,
            refused: &["`acme/platform` 61 min ago", "GitHub did not answer"],
        },
        Case {
            by: "ada",
            age: 61 * MINUTE,
            gone: true,
            refused: &["`acme/platform` 61 min ago", "list other approvers"],
        },
        // carl is on the list himself.
        Case {
            by: "carl",
            age: 61 * MINUTE,
            gone: true,
            refused: &[],
        },
    ];
    for held_by_timer in [false, true] {
        for c in &cases {
            let wait = if held_by_timer { 60 } else { 0 };
            let s = stack(needing(&["carl", PLATFORM], Some(1), wait)).await;
            copied(&s, &[], MINUTE).await;
            on_the_forge(&s, &["ada"]);
            let run = at_the_gate(&s).await;
            assert_eq!(approves(&s, &run, c.by).await, !held_by_timer);

            if held_by_timer {
                s.clock.advance(MINUTE);
            }
            let now = s.clock.now().await.0;
            let mut old = teams(&s).store.stored(PLATFORM).unwrap();
            old.read_at = now - c.age;
            old.failed_at = Some(now);
            old.read_error = Some("GitHub did not answer".into());
            old.unreadable = c.gone;
            teams(&s).store.seed(old);
            let asked = teams(&s).forge.team_reads();
            s.tick(&run, 4).await;

            let (step, says) = if held_by_timer {
                ("approve", "the timer release")
            } else {
                ("ship", "the launch")
            };
            let label = format!("{says}, {} by {}", c.age / MINUTE, c.by);
            if c.refused.is_empty() {
                assert_eq!(s.status(&run, step).await, StepStatus::Succeeded, "{label}");
            } else {
                assert_eq!(s.status(&run, step).await, StepStatus::Failed, "{label}");
                let reason = if held_by_timer {
                    gate_failure(&s, &run).await
                } else {
                    s.refusal(&run, "ship").await
                };
                for part in c.refused.iter().chain([&fresh_approval]) {
                    assert!(reason.contains(part), "{label}: {reason}");
                }
            }
            assert_eq!(teams(&s).forge.team_reads(), asked, "{label}");
        }
    }
}

/// After a refusal for an old copy, a rerun of the gate asks the approver
/// again, which reads the team, and the deploy starts.
#[tokio::test]
async fn a_fresh_approval_starts_a_deploy_refused_for_an_old_copy() {
    let s = stack(needing(&[PLATFORM], None, 0)).await;
    copied(&s, &[], MINUTE).await;
    on_the_forge(&s, &["ada"]);
    let run = at_the_gate(&s).await;
    assert!(approves(&s, &run, "ada").await);
    copied(&s, &["ada"], 61 * MINUTE).await;
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Failed);

    scarab_engine::rerun_step(
        s.db.as_ref(),
        s.clock.as_ref(),
        &run,
        &StepId("approve".into()),
        None,
    )
    .await
    .unwrap();
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "approve").await, StepStatus::Pending);
    assert!(approves(&s, &run, "ada").await);
    s.tick(&run, 4).await;
    assert_eq!(s.status(&run, "ship").await, StepStatus::Succeeded);
}
