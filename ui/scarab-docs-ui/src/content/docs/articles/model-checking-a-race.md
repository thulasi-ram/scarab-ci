---
title: Model checking a race in 72 lines of Rust
description: A complete Stateright model you can paste and run. It finds a bug we had in our CI, a rerun that gets lost, in four moves. Then four habits that keep a passing model from fooling you.
sidebar:
  label: Model checking a race
---

*Published 2 January 2027. The work is from December 2026.*

Here is a bug we had. A build fails, and you press Rerun. At that moment the scheduler is finishing the same build: it has
seen that every step is done, and is about to write down the result. Your rerun goes in first. Then the scheduler writes
"failed" over it. The run is over, your step is waiting, and nothing will ever pick it up.

You could run a test for that a thousand times and never hit the gap. A model checker tries the gap on purpose. This page
is a whole model of that race, using [Stateright](https://github.com/stateright/stateright). You can paste it and run it.

## The model

```sh
cargo new settle-race && cd settle-race
cargo add stateright@0.31
```

Then `src/main.rs`:

```rust
use stateright::{Checker, Model, Property};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Build {
    settled: bool,        // the run has a final result
    step_done: bool,      // its one step has finished
    reruns: u8,           // how many times somebody pressed Rerun
    read: Option<u8>,     // the scheduler saw "all done" at this rerun count
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Action { Finish, SettleRead, SettleWrite, Rerun }

struct Ci { check_count: bool }

impl Model for Ci {
    type State = Build;
    type Action = Action;

    fn init_states(&self) -> Vec<Build> {
        vec![Build { settled: false, step_done: false, reruns: 0, read: None }]
    }

    // What could happen next?
    fn actions(&self, s: &Build, out: &mut Vec<Action>) {
        if !s.step_done && !s.settled { out.push(Action::Finish) }
        if s.step_done && !s.settled && s.read.is_none() { out.push(Action::SettleRead) }
        if s.read.is_some() { out.push(Action::SettleWrite) }
        if s.step_done && s.reruns < 1 { out.push(Action::Rerun) }
    }

    // What does it do?
    fn next_state(&self, s: &Build, action: Action) -> Option<Build> {
        let mut s = s.clone();
        match action {
            Action::Finish => s.step_done = true,
            Action::SettleRead => s.read = Some(s.reruns),
            Action::SettleWrite => {
                let seen = s.read.take();
                if !self.check_count || seen == Some(s.reruns) { s.settled = true }
            }
            Action::Rerun => {
                s.step_done = false;
                s.settled = false;
                s.reruns += 1;
            }
        }
        Some(s)
    }

    // What must never be false, and what must be possible?
    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("a settled run has no step left to do",
                |_, s: &Build| !s.settled || s.step_done),
            Property::sometimes("a rerun can finish",
                |_, s: &Build| s.settled && s.step_done && s.reruns > 0),
        ]
    }
}

fn main() {
    for check_count in [false, true] {
        let result = Ci { check_count }.checker().spawn_bfs().join();
        println!("check_count: {check_count}, {} states", result.unique_state_count());
        match result.discovery("a settled run has no step left to do") {
            Some(path) => println!("  broken by {:?}", path.into_actions()),
            None => println!("  holds"),
        }
        println!("  a rerun can finish: {}", result.discovery("a rerun can finish").is_some());
    }
}
```

The program runs the model twice, first without the fix and then with it. For an `always` rule, Stateright's "discovery" is
a way to break it. For a `sometimes` rule, it is an example that it can happen. `cargo run` prints:

```text
check_count: false, 11 states
  broken by [Finish, SettleRead, Rerun, SettleWrite]
  a rerun can finish: true
check_count: true, 10 states
  holds
  a rerun can finish: true
```

The second line is the bug: the step finishes, the scheduler reads, somebody presses Rerun, the scheduler writes.

With `check_count` on, the scheduler remembers how many reruns there had been when it looked, and writes only if the number is
still the same. We shipped that check, with the count as a column on the run. The
[design record](/scarab-ci/tech/adr/0087-a-human-intervention-is-one-commit/) has the rest of the fix. Once it is in, no order of
those four moves breaks the rule, for one rerun.

We found this bug by reading the code, and modelled it afterwards. [Four others](/scarab-ci/articles/four-bugs-from-a-model-checker/)
came the other way round.

## Four habits

We have two real models, and the longer one is about 20 times this size. These are what we'd tell ourselves at the start.

**Put the bug back.** The `check_count: false` run matters as much as the other one. Our models have 26 of these switches, and
each one adds one mistake. Most are bugs we had, and a few are ones we could have made. A test checks that the model still notices 23 of them. It no longer notices
the other three, because later fixes made them harmless, and the test checks that too.

**Ask what you can reach.** A model that can't do much will pass. `Property::sometimes` is for that: it says *this must be
possible*. Without the line about a rerun finishing, you could break `Rerun` so that it is never offered and get a clean
pass.

**Split a move wherever somebody else could get in.** `SettleRead` and `SettleWrite` are two moves because another process can act
between them. Make them one and the bug disappears from the model, but not from your code. We did this. Our first model
had "the scheduler starts what is ready" as one move. In the code it was a read and then some writes. On 25 December we split it in two,
and reading the code to do so turned up a real bug in the gap: a rerun could land there, and a step behind
it would start on old output. The model had been passing for three weeks.

**Vary the pipelines as well as the order.** All of our early pipelines had an approval in them. One of our rules was applied
only to pipelines *with* an approval, and it should have applied to all. Every order of events passed, in every pipeline
we had thought of.

## What it costs

Each thing you add multiplies the states. That is why the example stops at one rerun, and why our pipelines have two to four
steps. Our largest model has 237,919 states and takes about 0.6 seconds on a laptop, and a test fails if it grows past
300,000.

The bet is that an ordering bug shows up in a small example if it exists at all. Of the 23 mistakes our
models notice, none needs more than 13 moves to show.

We run the models by hand, with `just test model`, after a change to the code they describe. They aren't in our CI yet.

## Try it on yours

Look for a place in your code that reads something, decides, and then writes. Give the read and the write a move each. Add one
more move for whoever else can change that row. Then write down one thing that must be true in every state, whatever the order.

If it passes the first time, put a bug in and check that it fails.

---

**Next in the chronicle:** we check a claim in our own README, and it is wrong.
[What happens to a running build when the CI server restarts?](/scarab-ci/articles/ci-server-restart/)
