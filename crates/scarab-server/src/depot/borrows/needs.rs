//! Which rows each record needs, and what expiry can delete then, in memory.
//!
//! A record keeps the fences it has rows to, and if one of those rows is
//! flagged (`via_chain`) also all that these lead to. [`Needs::of`] gives each
//! record that was walked rows to the fences it needs and to no other. Each new
//! row is a shortcut of an old way, so no record holds a fence it did not hold.
//!
//! A record that was walked in vain keeps its rows, and so does every record it
//! leans on: its flagged row counts on theirs.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

use crate::depot::depot_expiry::Past;

/// A fence, by number.
type Fence = usize;

/// The rows of `depot_fence_borrows` whose borrower has a record.
#[derive(Default)]
pub(super) struct Rows {
    fences: Vec<String>,
    number: HashMap<String, Fence>,
    /// Per borrower its owners, and whether the row is flagged.
    owners: HashMap<Fence, BTreeMap<Fence, bool>>,
    count: usize,
}

impl Rows {
    pub fn add(&mut self, borrower: &str, owner: &str, flagged: bool) {
        let (borrower, owner) = (self.fence(borrower), self.fence(owner));
        let owners = self.owners.entry(borrower).or_default();
        if owners.insert(owner, flagged).is_none() {
            self.count += 1;
        }
    }

    pub fn len(&self) -> usize {
        self.count
    }

    fn fence(&mut self, name: &str) -> Fence {
        if let Some(&fence) = self.number.get(name) {
            return fence;
        }
        let fence = self.fences.len();
        self.fences.push(name.to_string());
        self.number.insert(name.to_string(), fence);
        fence
    }

    pub fn has(&self, borrower: &str, owner: &str, flagged: bool) -> bool {
        let find = |name: &str| self.number.get(name);
        find(borrower)
            .and_then(|borrower| self.owners.get(borrower))
            .zip(find(owner))
            .is_some_and(|(owners, owner)| owners.get(owner) == Some(&flagged))
    }

    pub fn rows_of(&self, borrower: &str) -> usize {
        let borrower = self.number.get(borrower);
        borrower
            .and_then(|borrower| self.owners.get(borrower))
            .map_or(0, BTreeMap::len)
    }

    fn is_flagged(&self, borrower: Fence) -> bool {
        self.owners
            .get(&borrower)
            .is_some_and(|owners| owners.values().any(|flagged| *flagged))
    }

    /// What stays while `borrower` lives. Only the rows of `walked` records lead
    /// on: others are deleted without a look at who borrows from them.
    fn kept_by(&self, borrower: Fence, walked: &HashSet<Fence>) -> HashSet<Fence> {
        let direct = |fence| self.owners.get(&fence).into_iter().flat_map(BTreeMap::keys);
        let mut kept: HashSet<Fence> = direct(borrower).copied().collect();
        if self.is_flagged(borrower) {
            let mut left: Vec<Fence> = kept.iter().copied().collect();
            while let Some(fence) = left.pop() {
                if walked.contains(&fence) {
                    left.extend(direct(fence).filter(|&&owner| kept.insert(owner)));
                }
            }
        }
        kept
    }
}

/// What the walk of each record said.
#[derive(Default)]
pub(super) struct Found {
    /// The fences that have a good copy of what the record's own packs lack.
    whole: BTreeMap<Fence, BTreeSet<Fence>>,
    /// Those with a member that has no good copy in reach.
    harmed: BTreeSet<Fence>,
}

impl Found {
    /// Answers how many rows the record needs.
    pub fn whole<'a>(
        &mut self,
        rows: &mut Rows,
        record: &str,
        owners: impl Iterator<Item = &'a str>,
    ) -> usize {
        let owners: BTreeSet<Fence> = owners.map(|owner| rows.fence(owner)).collect();
        let needs = owners.len();
        self.whole.insert(rows.fence(record), owners);
        needs
    }

    pub fn harmed(&mut self, rows: &mut Rows, record: &str) {
        self.harmed.insert(rows.fence(record));
    }
}

/// The rows as they are to be.
pub(super) struct Needs {
    /// Per converted record the fences it needs.
    converted: BTreeMap<Fence, BTreeSet<Fence>>,
    /// The other records: those walked in vain, and all that they lean on.
    kept: BTreeSet<Fence>,
    /// Per record walked in vain, how many others it holds back.
    holds_back: BTreeMap<Fence, usize>,
}

impl Needs {
    /// Decide it and check it. An error is a fault in Scarab.
    pub fn of(rows: &Rows, found: Found) -> Result<Self, String> {
        let Found { whole, harmed } = found;
        let walked: HashSet<Fence> = whole.keys().chain(&harmed).copied().collect();

        let mut kept = harmed.clone();
        let mut holds_back = BTreeMap::new();
        for &record in &harmed {
            let leans_on: Vec<Fence> = if rows.is_flagged(record) {
                let all = rows.kept_by(record, &walked).into_iter();
                all.filter(|fence| whole.contains_key(fence)).collect()
            } else {
                Vec::new()
            };
            holds_back.insert(record, leans_on.len());
            kept.extend(leans_on);
        }
        let mut converted = whole;
        converted.retain(|record, _| !kept.contains(record));
        let needs = Self {
            converted,
            kept,
            holds_back,
        };
        needs.prove(rows, &walked)?;
        Ok(needs)
    }

    /// Check it against the rows that were read, by nothing [`Self::of`]
    /// computed.
    fn prove(&self, rows: &Rows, walked: &HashSet<Fence>) -> Result<(), String> {
        let name = |fence: Fence| &rows.fences[fence];
        for (&record, owners) in &self.converted {
            let held = rows.kept_by(record, walked);
            if let Some(&owner) = owners.iter().find(|&owner| !held.contains(owner)) {
                return Err(format!(
                    "the record {} would newly borrow from {}",
                    name(record),
                    name(owner)
                ));
            }
        }
        for &record in self.kept.iter().filter(|&&record| rows.is_flagged(record)) {
            let held = rows.kept_by(record, walked);
            if let Some(&owner) = held.iter().find(|&o| self.converted.contains_key(o)) {
                return Err(format!(
                    "the record {} leans on {}, whose rows would change",
                    name(record),
                    name(owner)
                ));
            }
        }
        for &record in walked {
            if rows.is_flagged(record)
                && !self.converted.contains_key(&record)
                && !self.keeps_rows(record)
            {
                return Err(format!("the flagged record {} was left out", name(record)));
            }
        }
        Ok(())
    }

    /// The rows of `record` stay as they are.
    fn keeps_rows(&self, record: Fence) -> bool {
        self.kept.contains(&record)
    }

    /// The records that keep their rows.
    pub fn unconverted(&self) -> usize {
        self.kept.len()
    }

    /// Per record walked in vain, how many others keep their rows for it.
    pub fn holding_back<'a>(&'a self, rows: &'a Rows) -> impl Iterator<Item = (&'a str, usize)> {
        let named = |(&record, &others): (&Fence, &usize)| (rows.fences[record].as_str(), others);
        self.holds_back.iter().map(named)
    }

    /// The rows to delete and those to write, borrower and owner. A flag goes by
    /// both: its row is deleted and written again without it.
    pub fn change<'a>(&self, rows: &'a Rows) -> Change<'a> {
        let mut change = Change::default();
        let name = |fence: Fence| rows.fences[fence].as_str();
        for (&record, owners) in &self.converted {
            let before = rows.owners.get(&record);
            let stays = |owner| before.and_then(|b| b.get(owner)) == Some(&false);
            for (&owner, &flagged) in before.into_iter().flatten() {
                if flagged || !owners.contains(&owner) {
                    change.delete.push((name(record), name(owner)));
                }
            }
            for &owner in owners.iter().filter(|owner| !stays(owner)) {
                change.insert.push((name(record), name(owner)));
            }
        }
        change
    }

    /// `rows` after the change.
    pub fn applied(&self, rows: &Rows) -> Rows {
        let mut owners = rows.owners.clone();
        for (&record, needed) in &self.converted {
            owners.insert(record, needed.iter().map(|&owner| (owner, false)).collect());
        }
        Rows {
            fences: rows.fences.clone(),
            number: rows.number.clone(),
            count: owners.values().map(BTreeMap::len).sum(),
            owners,
        }
    }
}

#[derive(Default)]
pub(super) struct Change<'a> {
    pub delete: Vec<(&'a str, &'a str)>,
    pub insert: Vec<(&'a str, &'a str)>,
}

/// How many outputs, and what their packs take.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Sum {
    pub outputs: u64,
    pub packs: i64,
    pub bytes: i64,
    pub members: i64,
}

impl Sum {
    fn add(&mut self, past: &Past) {
        self.outputs += 1;
        self.packs += past.packs;
        self.bytes += past.bytes;
        self.members += past.members;
    }
}

/// What expiry can do with the outputs past their retention.
#[derive(Debug, Default)]
pub(super) struct Forecast {
    pub past: Sum,
    /// What nothing holds now.
    pub at_once: Sum,
    /// With what only those hold, and so on.
    pub in_the_end: Sum,
    /// What stays, by the first of these reasons that is true: an output within
    /// its retention needs a file of it;
    pub needed: Sum,
    /// one of a Run that no longer exists does;
    pub without_run: Sum,
    /// the floor for Runs from before borrow tracking holds it;
    pub floor: Sum,
    /// an output that the floor holds needs a file of it;
    pub by_floor: Sum,
    /// or only rows that could not be converted do.
    pub unconverted: Sum,
    /// The outputs within their retention that hold the most of it directly.
    pub holders: Vec<(String, Sum)>,
}

/// Holders that a [`Forecast`] names.
const HOLDERS: usize = 10;

impl Forecast {
    /// Expiry over `rows`: it deletes what is `past`, off the floor, and what no
    /// record borrows from, and the rows of a record go with it. Of the rows of
    /// the records that keep theirs nobody knows which are needed.
    pub fn of(rows: &Rows, needs: &Needs, past: &[Past], without_run: &HashSet<&str>) -> Self {
        let mut forecast = Self::default();
        let mut past_of: HashMap<Fence, &Past> = HashMap::new();
        for output in past {
            forecast.past.add(output);
            // Nobody has a row to a fence without a number.
            match rows.number.get(&output.fence_key) {
                Some(&fence) => {
                    past_of.insert(fence, output);
                }
                None if output.off_floor => {
                    forecast.at_once.add(output);
                    forecast.in_the_end.add(output);
                }
                None => forecast.floor.add(output),
            }
        }

        let mut borrowers: HashMap<Fence, usize> = HashMap::new();
        for owner in rows.owners.values().flat_map(BTreeMap::keys) {
            *borrowers.entry(*owner).or_default() += 1;
        }
        let mut free: VecDeque<Fence> = past_of
            .iter()
            .filter(|(fence, past)| past.off_floor && !borrowers.contains_key(fence))
            .map(|(fence, _)| *fence)
            .collect();
        for fence in &free {
            forecast.at_once.add(past_of[fence]);
        }
        let owners_of = |fence: &Fence| rows.owners.get(fence).into_iter().flat_map(BTreeMap::keys);
        let mut stay: BTreeMap<Fence, &Past> = past_of.iter().map(|(f, p)| (*f, *p)).collect();
        while let Some(fence) = free.pop_front() {
            if let Some(gone) = stay.remove(&fence) {
                forecast.in_the_end.add(gone);
            }
            for owner in owners_of(&fence) {
                let left = borrowers.entry(*owner).or_default();
                *left = left.saturating_sub(1);
                if *left == 0 && stay.get(owner).is_some_and(|past| past.off_floor) {
                    free.push_back(*owner);
                }
            }
        }

        let living = || rows.owners.keys().filter(|f| !past_of.contains_key(f));
        let is_without_run = |fence: &Fence| without_run.contains(rows.fences[*fence].as_str());
        // Which of `stay` the rows of `from` lead to.
        let led_to = |from: Vec<Fence>| {
            let mut seen: HashSet<Fence> = HashSet::new();
            let mut left = from;
            while let Some(fence) = left.pop() {
                if !needs.keeps_rows(fence) {
                    let next = owners_of(&fence).filter(|o| stay.contains_key(o));
                    left.extend(next.filter(|&&owner| seen.insert(owner)));
                }
            }
            seen
        };
        let needed = led_to(living().filter(|f| !is_without_run(f)).copied().collect());
        let lost = led_to(living().filter(|f| is_without_run(f)).copied().collect());
        let on_floor = stay.iter().filter(|(_, past)| !past.off_floor);
        let by_floor = led_to(on_floor.map(|(fence, _)| *fence).collect());
        for (fence, past) in &stay {
            let reason = if needed.contains(fence) {
                &mut forecast.needed
            } else if lost.contains(fence) {
                &mut forecast.without_run
            } else if !past.off_floor {
                &mut forecast.floor
            } else if by_floor.contains(fence) {
                &mut forecast.by_floor
            } else {
                &mut forecast.unconverted
            };
            reason.add(past);
        }

        let mut holders: Vec<(String, Sum)> = living()
            .map(|holder| {
                let mut held = Sum::default();
                for past in owners_of(holder).filter_map(|owner| stay.get(owner)) {
                    held.add(past);
                }
                (rows.fences[*holder].clone(), held)
            })
            .filter(|(_, held)| held.outputs > 0)
            .collect();
        holders.sort_by(|(a, x), (b, y)| y.bytes.cmp(&x.bytes).then_with(|| a.cmp(b)));
        holders.truncate(HOLDERS);
        forecast.holders = holders;
        forecast
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(of: &[(&str, &str, bool)]) -> Rows {
        let mut rows = Rows::default();
        for (borrower, owner, flagged) in of {
            rows.add(borrower, owner, *flagged);
        }
        rows
    }

    fn needs(rows: &mut Rows, whole: &[(&str, &[&str])], harmed: &[&str]) -> Result<Needs, String> {
        let mut found = Found::default();
        for (record, owners) in whole {
            found.whole(rows, record, owners.iter().copied());
        }
        for record in harmed {
            found.harmed(rows, record);
        }
        Needs::of(rows, found)
    }

    fn past(fences: &[&str]) -> Vec<Past> {
        let past = |fence: &&str| Past {
            fence_key: fence.to_string(),
            off_floor: true,
            packs: 2,
            bytes: 10,
            members: 3,
        };
        fences.iter().map(past).collect()
    }

    /// `d` leans on the chain and needs only `a` of it. `c` is walked in vain, so
    /// `b` and `a` keep their rows, and `d`, which nobody leans on, does not.
    ///
    /// Mutations killed: only the direct owners of a harmed record are kept; the
    /// harmed one freezes everything.
    #[test]
    fn a_harmed_record_keeps_the_rows_it_leans_on() {
        let chain = [("b", "a", true), ("c", "b", true), ("d", "c", true)];
        let mut before = rows(&chain);
        let whole: &[(&str, &[&str])] = &[("a", &[]), ("b", &[]), ("d", &["a"])];
        let needs = needs(&mut before, whole, &["c"]).expect("proved");
        assert_eq!(needs.unconverted(), 3);
        let held: Vec<_> = needs.holding_back(&before).collect();
        assert_eq!(held, [("c", 2)]);
        let change = needs.change(&before);
        assert_eq!(change.delete, [("d", "c")]);
        assert_eq!(change.insert, [("d", "a")]);
    }

    /// Rows without a flag protect by themselves: what they lead to is free to
    /// change. An unchanged row is not written again; a flag alone is.
    #[test]
    fn only_what_differs_is_written() {
        let of = [("b", "a", false), ("c", "b", false), ("d", "a", true)];
        let mut before = rows(&of);
        let whole: &[(&str, &[&str])] = &[("a", &[]), ("b", &["a"]), ("d", &["a"])];
        let needs = needs(&mut before, whole, &["c"]).expect("proved");
        assert_eq!(needs.unconverted(), 1, "c alone");
        let change = needs.change(&before);
        assert_eq!(change.delete, [("d", "a")]);
        assert_eq!(change.insert, [("d", "a")]);
        let after = needs.applied(&before);
        assert_eq!(after.len(), 3);
        assert!(after.has("d", "a", false) && after.has("c", "b", false));
    }

    /// A noted owner that the record did not reach is a fault, and so is an
    /// unflagged way through another record.
    #[test]
    fn an_owner_out_of_reach_is_not_proved() {
        let mut before = rows(&[("b", "a", false), ("c", "b", false)]);
        let whole: &[(&str, &[&str])] = &[("a", &[]), ("b", &["a"]), ("c", &["a"])];
        let error = needs(&mut before, whole, &[]).err().expect("a fault");
        assert!(error.contains("c would newly borrow from a"), "{error}");
    }

    /// Past their retention: `a` to `f`. `f` holds `e`; both go. The living `x`
    /// needs `a`, which needs `b`. The Run of `y` is gone; it needs `c`. `z` was
    /// walked in vain; it has a row to `d`. The floor holds `g`, which needs `h`.
    ///
    /// Mutations killed: only the first pass is counted; a reason that ends at
    /// the direct owners; the rows of a harmed record count as a need.
    #[test]
    fn the_forecast_says_what_goes_and_why_the_rest_stays() {
        let mut before = rows(&[
            ("f", "e", false),
            ("x", "a", false),
            ("a", "b", false),
            ("y", "c", false),
            ("z", "d", false),
            ("g", "h", false),
        ]);
        let whole: &[(&str, &[&str])] = &[
            ("a", &["b"]),
            ("f", &["e"]),
            ("x", &["a"]),
            ("y", &["c"]),
            ("g", &["h"]),
        ];
        let needs = needs(&mut before, whole, &["z"]).expect("proved");
        let mut past = past(&["a", "b", "c", "d", "e", "f", "without a row", "g", "h"]);
        past[7].off_floor = false;
        let forecast = Forecast::of(&before, &needs, &past, &HashSet::from(["y"]));
        let sum = |outputs: u64| Sum {
            outputs,
            packs: 2 * outputs as i64,
            bytes: 10 * outputs as i64,
            members: 3 * outputs as i64,
        };
        assert_eq!(forecast.past, sum(9));
        assert_eq!(forecast.at_once, sum(2));
        assert_eq!(forecast.in_the_end, sum(3));
        assert_eq!(forecast.needed, sum(2));
        assert_eq!(forecast.without_run, sum(1));
        assert_eq!(forecast.unconverted, sum(1));
        assert_eq!(forecast.floor, sum(1));
        assert_eq!(forecast.by_floor, sum(1));
        let holders: Vec<&str> = forecast.holders.iter().map(|(f, _)| f.as_str()).collect();
        assert_eq!(holders, ["x", "y", "z"]);
    }
}
