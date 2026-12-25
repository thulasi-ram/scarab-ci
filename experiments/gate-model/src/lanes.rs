//! A model of how a Check lane's verdict reaches the forge.
//!
//! One Run with one lane of one Step. The lane's verdict is derived from the
//! Step; `advance` writes a message for each new verdict to the outbox, and
//! two servers drain it (`drain_forge_statuses`), each posting to the forge
//! over HTTP. A post is three moves (read the verdict, the forge takes the
//! post, read again and retire the message), so the posts of two servers can
//! land in either order.
//!
//! One Step is enough: how several Steps make one verdict is a pure function
//! (`check_lanes`), with unit tests of its own.

use stateright::{Model, Property};

/// One switch per seeded bug.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Flags {
    /// B1: `advance` reads the Steps before the Run's guard, so it can write
    /// an old verdict under a new round.
    pub b1_steps_before_guard: bool,
    /// B2: a message's key has no round, so a verdict told once is never told
    /// again.
    pub b2_key_without_round: bool,
    /// B3: a post says what its message says, whatever the lane's verdict is
    /// by then.
    pub b3_post_the_messages_verdict: bool,
    /// B4: only `advance` tells the lanes. It does not visit an ended Run, so
    /// a Cancel is never told.
    pub b4_only_advance_tells: bool,
    /// B6 (fixed in 11b2c861): the drain before that commit. The message is
    /// retired once the forge took the post, without reading the verdict
    /// again, and a message of an older round or of another verdict is
    /// retired without a post.
    pub b6_retire_without_recheck: bool,
    /// B7: today's drain, except that a message of an older round is still
    /// retired without a post.
    pub b7_drop_old_rounds: bool,
    /// B8: today's drain, except that a claim can end while its post is on
    /// the way, so a second server takes the same message.
    pub b8_claim_ends_during_post: bool,
}

impl Flags {
    pub fn all() -> Vec<(&'static str, Flags)> {
        let f = Flags::default;
        vec![
            ("B1 the Steps are read before the guard", Flags { b1_steps_before_guard: true, ..f() }),
            ("B2 a message's key has no round", Flags { b2_key_without_round: true, ..f() }),
            ("B3 a post says what its message says", Flags { b3_post_the_messages_verdict: true, ..f() }),
            ("B4 a Cancel is not told", Flags { b4_only_advance_tells: true, ..f() }),
            ("B6 a post is retired without reading the verdict again", Flags { b6_retire_without_recheck: true, ..f() }),
            ("B7 a redelivery of an older round is dropped", Flags { b7_drop_old_rounds: true, ..f() }),
            ("B8 a claim ends while its post is on the way", Flags { b8_claim_ends_during_post: true, ..f() }),
        ]
    }
}

/// The lane's verdict, which with one Step is that Step's status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Verdict {
    Pending,
    Succeeded,
    Failed,
    Cancelled,
}

/// A message's idempotency key: the round it was written in (the Run's
/// intervention count) and the verdict it tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Key {
    pub round: u8,
    pub verdict: Verdict,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Message {
    pub key: Key,
    /// Not retired yet.
    pub open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Stage {
    /// The server read the verdict and sent the post.
    Sent,
    /// The forge took it.
    Landed,
}

/// A server at work on one message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Post {
    pub message: Key,
    /// The verdict in the post.
    pub verdict: Verdict,
    pub stage: Stage,
}

/// `advance` between its first read and its write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Tell {
    /// It has read the guard: this round.
    Round(u8),
    /// B1: it has read the Steps: this verdict.
    Lane(Verdict),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct State {
    pub lane: Verdict,
    /// The Run has not ended, so `advance` visits it.
    pub live: bool,
    pub reruns: u8,
    pub cancels: u8,
    /// Messages about the Run's own status not drained yet. The drain tells
    /// the lanes when it takes one.
    pub run_messages: u8,
    pub tell: Option<Tell>,
    /// In the order written, one per key.
    pub outbox: Vec<Message>,
    /// What each server has in hand, sorted: the servers are interchangeable.
    pub posts: Vec<Post>,
    /// The lane's status on the forge.
    pub forge: Option<Verdict>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    /// The lane's Step ends.
    Finish(Verdict),
    /// `advance` reads the guard, before the Steps.
    TellRead,
    /// `advance` reads the Steps and writes the message.
    TellWrite,
    /// `advance` ends the Run, once the verdict is told.
    Settle,
    /// A person cancels the Run: an unfinished Step is Cancelled.
    Cancel,
    /// A person reruns the Step.
    Rerun,
    /// A server drains a message about the Run's status and tells the lanes.
    DrainRunStatus,
    /// A server that claimed this message and a later one of the lane
    /// retires this one without a post (`newest_of_each`).
    Coalesce(Key),
    /// A server claims a message and reads the lane's verdict.
    Check(Key),
    /// The forge takes the post.
    Land(Post),
    /// The server reads the verdict again. It retires the message if the
    /// verdict is the one it posted, and posts again otherwise.
    Recheck(Post),
    /// The server is done with the message and leaves it open, to be claimed
    /// again: the forge refused the post, the server stopped, or the verdict
    /// changed under each of the posts one delivery makes.
    GiveUp(Post),
}

#[derive(Clone)]
pub struct LaneModel {
    pub flags: Flags,
    pub servers: usize,
    pub max_reruns: u8,
    pub max_cancels: u8,
}

pub const SCENARIO: &str = "L one lane, two servers, a Rerun and a Cancel";

impl LaneModel {
    pub fn new(flags: Flags) -> Self {
        LaneModel { flags, servers: 2, max_reruns: 1, max_cancels: 1 }
    }

    /// The Run's round: its intervention count.
    fn round(&self, st: &State) -> u8 {
        if self.flags.b2_key_without_round {
            0
        } else {
            st.reruns + st.cancels
        }
    }

    /// Whether the lane's verdict in this round has a message.
    fn told(&self, st: &State) -> bool {
        let key = Key { round: self.round(st), verdict: st.lane };
        st.outbox.iter().any(|m| m.key == key)
    }

    /// `enqueue_outbox`: a key already written adds nothing.
    fn enqueue(st: &mut State, key: Key) {
        if !st.outbox.iter().any(|m| m.key == key) {
            st.outbox.push(Message { key, open: true });
        }
    }

    fn retire(st: &mut State, key: Key) {
        for m in st.outbox.iter_mut().filter(|m| m.key == key) {
            m.open = false;
        }
    }

    /// `Drain::standing`: the verdict to post for `key`, or `None` when the
    /// message is retired without a post (B6, B7).
    fn verdict_to_post(&self, st: &State, key: Key) -> Option<Verdict> {
        let old = key.round < self.round(st);
        let superseded = old || key.verdict != st.lane;
        if (self.flags.b6_retire_without_recheck && superseded)
            || (self.flags.b7_drop_old_rounds && old)
        {
            return None;
        }
        if self.flags.b3_post_the_messages_verdict {
            return Some(key.verdict);
        }
        Some(st.lane)
    }

    /// Nothing is left to deliver or to tell.
    fn quiet(&self, st: &State) -> bool {
        st.tell.is_none()
            && st.run_messages == 0
            && st.posts.is_empty()
            && st.outbox.iter().all(|m| !m.open)
            && (!st.live || self.told(st))
    }

    /// Two states that differ only in what no move reads are one state: which
    /// server is which, and a retired message of an earlier round once nobody
    /// can write its key again.
    fn normalize(&self, st: &mut State) {
        if st.tell.is_none() && !self.flags.b2_key_without_round {
            let round = self.round(st);
            let posts = &st.posts;
            st.outbox.retain(|m| {
                m.open || m.key.round == round || posts.iter().any(|p| p.message == m.key)
            });
        }
        st.posts.sort();
    }
}

impl Model for LaneModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<State> {
        vec![State {
            lane: Verdict::Pending,
            live: true,
            reruns: 0,
            cancels: 0,
            run_messages: 0,
            tell: None,
            outbox: vec![],
            posts: vec![],
            forge: None,
        }]
    }

    fn actions(&self, st: &State, out: &mut Vec<Action>) {
        if st.live {
            if st.lane == Verdict::Pending {
                out.push(Action::Finish(Verdict::Succeeded));
                out.push(Action::Finish(Verdict::Failed));
            }
            if st.tell.is_none() {
                if !self.told(st) {
                    out.push(Action::TellRead);
                } else if st.lane != Verdict::Pending {
                    out.push(Action::Settle);
                }
            }
            if st.cancels < self.max_cancels {
                out.push(Action::Cancel);
            }
        }
        if st.tell.is_some() {
            out.push(Action::TellWrite);
        }
        if st.run_messages > 0 {
            out.push(Action::DrainRunStatus);
        }
        if st.lane != Verdict::Pending && st.reruns < self.max_reruns {
            out.push(Action::Rerun);
        }
        let in_hand = |k: Key| st.posts.iter().any(|p| p.message == k);
        if st.posts.len() < self.servers {
            for m in st.outbox.iter().filter(|m| m.open) {
                if !in_hand(m.key) || self.flags.b8_claim_ends_during_post {
                    out.push(Action::Check(m.key));
                }
            }
        }
        if !self.flags.b6_retire_without_recheck {
            let free: Vec<Key> =
                st.outbox.iter().filter(|m| m.open && !in_hand(m.key)).map(|m| m.key).collect();
            for &key in free.iter().rev().skip(1) {
                out.push(Action::Coalesce(key));
            }
        }
        for &p in &st.posts {
            out.push(match p.stage {
                Stage::Sent => Action::Land(p),
                Stage::Landed => Action::Recheck(p),
            });
            out.push(Action::GiveUp(p));
        }
    }

    fn next_state(&self, last: &State, action: Action) -> Option<State> {
        let mut st = last.clone();
        // The server that had `p` in hand is done with it.
        let put_down = |st: &mut State, p: Post| {
            let i = st.posts.iter().position(|q| *q == p).expect("a post in hand");
            st.posts.remove(i);
        };
        match action {
            Action::Finish(verdict) => st.lane = verdict,
            Action::TellRead => {
                st.tell = Some(if self.flags.b1_steps_before_guard {
                    Tell::Lane(st.lane)
                } else {
                    Tell::Round(self.round(&st))
                });
            }
            Action::TellWrite => {
                let key = match st.tell.take()? {
                    Tell::Round(round) => Key { round, verdict: st.lane },
                    Tell::Lane(verdict) => Key { round: self.round(&st), verdict },
                };
                Self::enqueue(&mut st, key);
            }
            Action::Settle => st.live = false,
            Action::Cancel => {
                st.live = false;
                st.cancels += 1;
                st.run_messages += 1;
                if st.lane == Verdict::Pending {
                    st.lane = Verdict::Cancelled;
                }
            }
            Action::Rerun => {
                st.live = true;
                st.reruns += 1;
                st.lane = Verdict::Pending;
            }
            Action::DrainRunStatus => {
                st.run_messages -= 1;
                if !self.flags.b4_only_advance_tells {
                    let key = Key { round: self.round(&st), verdict: st.lane };
                    Self::enqueue(&mut st, key);
                }
            }
            Action::Coalesce(key) => Self::retire(&mut st, key),
            Action::Check(key) => match self.verdict_to_post(&st, key) {
                Some(verdict) => {
                    st.posts.push(Post { message: key, verdict, stage: Stage::Sent });
                }
                None => Self::retire(&mut st, key),
            },
            Action::Land(p) => {
                put_down(&mut st, p);
                st.posts.push(Post { stage: Stage::Landed, ..p });
                st.forge = Some(p.verdict);
            }
            Action::Recheck(p) => {
                put_down(&mut st, p);
                let no_recheck = self.flags.b6_retire_without_recheck
                    || self.flags.b3_post_the_messages_verdict;
                if no_recheck || p.verdict == st.lane {
                    Self::retire(&mut st, p.message);
                } else {
                    let verdict = st.lane;
                    st.posts.push(Post { verdict, stage: Stage::Sent, ..p });
                }
            }
            Action::GiveUp(p) => put_down(&mut st, p),
        }
        self.normalize(&mut st);
        Some(st)
    }

    fn format_action(&self, a: &Action) -> String {
        let post = |p: &Post| {
            format!("round {} {:?}, says {:?}", p.message.round, p.message.verdict, p.verdict)
        };
        match a {
            Action::Coalesce(k) => format!("Coalesce(round {} {:?})", k.round, k.verdict),
            Action::Check(k) => format!("Check(round {} {:?})", k.round, k.verdict),
            Action::Land(p) => format!("Land({})", post(p)),
            Action::Recheck(p) => format!("Recheck({})", post(p)),
            Action::GiveUp(p) => format!("GiveUp({})", post(p)),
            other => format!("{other:?}"),
        }
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("L1 with nothing left to deliver or tell, the forge shows the lane's verdict", |m: &LaneModel, s: &State| {
                !m.quiet(s) || s.forge == Some(s.lane)
            }),
            // Reachability.
            Property::sometimes("LR1 a Rerun's success is what the forge ends with", |m: &LaneModel, s: &State| {
                m.quiet(s) && s.reruns > 0 && s.forge == Some(Verdict::Succeeded)
            }),
            Property::sometimes("LR2 a post lands after the verdict has changed", |_: &LaneModel, s: &State| {
                s.posts.iter().any(|p| p.stage == Stage::Landed && p.verdict != s.lane)
            }),
            Property::sometimes("LR3 two servers hold posts that disagree", |_: &LaneModel, s: &State| {
                s.posts.len() == 2 && s.posts[0].verdict != s.posts[1].verdict
            }),
            Property::sometimes("LR4 a Cancel is what the forge ends with", |m: &LaneModel, s: &State| {
                m.quiet(s) && s.forge == Some(Verdict::Cancelled)
            }),
        ]
    }
}
