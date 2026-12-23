//! Which rows of `depot_fence_borrows` say what others say already, in memory.
//!
//! `A -> C` can go when `A -> B -> ... -> C` is there and each fence on the way
//! has a success record from after borrow tracking began. Such a record is
//! deleted only once nobody borrows from it, and its rows go with it. So while
//! `A` lives `B` does, and while `B` lives so does `C`.

use std::collections::HashMap;
use std::fmt;

/// A set of fences, by number.
#[derive(Clone, Default)]
struct Bits(Vec<u64>);

impl Bits {
    /// `false` when it was there already.
    fn insert(&mut self, n: usize) -> bool {
        let (word, bit) = (n / 64, 1 << (n % 64));
        if self.0.len() <= word {
            self.0.resize(word + 1, 0);
        }
        let new = self.0[word] & bit == 0;
        self.0[word] |= bit;
        new
    }

    fn has(&self, n: usize) -> bool {
        self.0.get(n / 64).is_some_and(|w| w & (1 << (n % 64)) != 0)
    }

    fn add_all(&mut self, other: &Self) {
        if self.0.len() < other.0.len() {
            self.0.resize(other.0.len(), 0);
        }
        for (word, more) in self.0.iter_mut().zip(&other.0) {
            *word |= more;
        }
    }

    fn len(&self) -> usize {
        self.0.iter().map(|w| w.count_ones() as usize).sum()
    }

    /// The first one at or after the word `from` that is not in `but`, and the
    /// word it is in.
    fn first_without(&self, but: &Self, from: usize) -> Option<(usize, usize)> {
        (from..self.0.len()).find_map(|word| {
            let left = self.0[word] & !but.0.get(word).copied().unwrap_or(0);
            (left != 0).then(|| (word * 64 + left.trailing_zeros() as usize, word))
        })
    }

    fn iter(&self) -> impl Iterator<Item = usize> + '_ {
        self.0.iter().enumerate().flat_map(|(at, &word)| {
            let mut left = word;
            std::iter::from_fn(move || {
                (left != 0).then(|| {
                    let bit = left.trailing_zeros() as usize;
                    left &= left - 1;
                    at * 64 + bit
                })
            })
        })
    }
}

/// Why the rows are left as they are.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Stop {
    /// More fences than this keeps in memory.
    TooMany(usize),
    /// Records that borrow from each other. A drain cannot write that: it
    /// borrows only from packs that were committed before.
    Circle(String),
    /// The rows to keep do not say the same as those that were read.
    Unproved(String),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooMany(most) => write!(
                f,
                "there are more than {most} records and fences they borrow from, which is the \
                 most this command handles. The rows stay as they are"
            ),
            Self::Circle(fence) => write!(
                f,
                "the record {fence} borrows from itself by way of others, which no version of \
                 Scarab writes"
            ),
            Self::Unproved(why) => write!(f, "{why}"),
        }
    }
}

/// The rows of the records that can be on the way between two others.
pub(super) struct Graph {
    /// Those records first, then the other fences they borrow from.
    fences: Vec<String>,
    number: HashMap<String, usize>,
    most: usize,
    /// Per record, whom it borrows from.
    owners: Vec<Bits>,
}

/// The rows to keep.
pub(super) struct Kept {
    /// Per record, the owners.
    owners: Vec<Vec<usize>>,
    /// Per record, whether it loses a row.
    loses: Vec<bool>,
}

impl Graph {
    pub fn of(records: Vec<String>, most: usize) -> Result<Self, Stop> {
        if records.len() > most {
            return Err(Stop::TooMany(most));
        }
        let number = records.iter().cloned().zip(0..).collect();
        Ok(Self {
            owners: vec![Bits::default(); records.len()],
            fences: records,
            number,
            most,
        })
    }

    /// Add a row of one of the records.
    pub fn add(&mut self, borrower: &str, owner: String) -> Result<(), Stop> {
        let borrower = self.number[borrower];
        let owner = match self.number.get(&owner) {
            Some(&n) => n,
            None => {
                let n = self.fences.len();
                if n >= self.most {
                    return Err(Stop::TooMany(self.most));
                }
                self.fences.push(owner.clone());
                self.number.insert(owner, n);
                n
            }
        };
        self.owners[borrower].insert(owner);
        Ok(())
    }

    pub fn rows(&self) -> usize {
        self.owners.iter().map(Bits::len).sum()
    }

    /// Decide what to keep of each record with more than `above` rows. The
    /// others keep all of theirs.
    pub fn reduce(&self, above: usize) -> Result<Kept, Stop> {
        let order = self.owners_first()?;
        // 0 is a fence that leads nowhere.
        let mut at = vec![0; self.fences.len()];
        let mut reach = vec![Bits::default(); self.owners.len()];
        let mut kept = Kept {
            owners: vec![Vec::new(); self.owners.len()],
            loses: vec![false; self.owners.len()],
        };
        for (n, record) in order.into_iter().enumerate() {
            at[record] = n + 1;
            let mut owners: Vec<usize> = self.owners[record].iter().collect();
            // The last one first: it can lead to those before it, and none of
            // them to it.
            owners.sort_unstable_by_key(|&owner| std::cmp::Reverse(at[owner]));
            let all = owners.len();
            let mut reached = Bits::default();
            owners.retain(|&owner| {
                let new = reached.insert(owner);
                if new {
                    if let Some(further) = reach.get(owner) {
                        reached.add_all(further);
                    }
                }
                new || all <= above
            });
            reach[record] = reached;
            kept.loses[record] = owners.len() < all;
            kept.owners[record] = owners;
        }
        Ok(kept)
    }

    /// The records, each after all that it borrows from.
    fn owners_first(&self) -> Result<Vec<usize>, Stop> {
        let records = self.owners.len();
        let mut done = Bits::default();
        for end in records..self.fences.len() {
            done.insert(end);
        }
        let mut open = Bits::default();
        let mut order = Vec::with_capacity(records);
        for start in 0..records {
            if done.has(start) {
                continue;
            }
            open.insert(start);
            // A record, and the word of its owners to go on from.
            let mut path = vec![(start, 0)];
            while let Some((record, from)) = path.last_mut() {
                match self.owners[*record].first_without(&done, *from) {
                    Some((owner, word)) => {
                        *from = word;
                        if !open.insert(owner) {
                            return Err(Stop::Circle(self.fences[owner].clone()));
                        }
                        path.push((owner, 0));
                    }
                    None => {
                        done.insert(*record);
                        order.push(*record);
                        path.pop();
                    }
                }
            }
        }
        Ok(order)
    }

    /// Check `kept` against what was read, without anything [`Self::reduce`]
    /// computed: every row to keep was there, and each owner that a record
    /// loses can still be reached from it over the rows to keep.
    pub fn prove(&self, kept: &Kept) -> Result<(), Stop> {
        let wrong = |record: usize, owner: usize, what: &str| {
            Stop::Unproved(format!(
                "the record {} would {what} {}",
                self.fences[record], self.fences[owner]
            ))
        };
        for (record, before) in self.owners.iter().enumerate() {
            let now = &kept.owners[record];
            if let Some(&owner) = now.iter().find(|&&owner| !before.has(owner)) {
                return Err(wrong(record, owner, "newly borrow from"));
            }
            let mut reached = Bits::default();
            let mut left = now.clone();
            while let Some(fence) = left.pop() {
                if reached.insert(fence) && kept.loses[record] {
                    left.extend(kept.owners.get(fence).into_iter().flatten());
                }
            }
            if let Some((owner, _)) = before.first_without(&reached, 0) {
                return Err(wrong(record, owner, "no longer hold"));
            }
        }
        Ok(())
    }

    /// The rows to keep: borrower, owner, whether the borrower loses others.
    pub fn named<'a>(&'a self, kept: &'a Kept) -> impl Iterator<Item = (&'a str, &'a str, bool)> {
        kept.owners.iter().enumerate().flat_map(move |(n, owners)| {
            owners.iter().map(move |&owner| {
                (
                    self.fences[n].as_str(),
                    self.fences[owner].as_str(),
                    kept.loses[n],
                )
            })
        })
    }
}

impl Kept {
    pub fn rows(&self) -> usize {
        self.owners.iter().map(Vec::len).sum()
    }

    /// Lose one more row, as a fault in [`Graph::reduce`] would.
    #[cfg(test)]
    pub fn damage(&mut self) {
        let record = self.owners.iter().position(|owners| !owners.is_empty());
        let record = record.expect("a record that borrows");
        self.owners[record].pop();
        self.loses[record] = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::{Rng, SeedableRng};

    fn graph(records: usize, rows: &[(usize, usize)]) -> Graph {
        let names = (0..records).map(|n| n.to_string()).collect();
        let mut graph = Graph::of(names, 100).expect("few records");
        for (borrower, owner) in rows {
            graph
                .add(&borrower.to_string(), owner.to_string())
                .expect("few fences");
        }
        graph
    }

    fn rows_of(graph: &Graph, kept: &Kept) -> Vec<(usize, usize)> {
        let mut rows: Vec<(usize, usize)> = graph
            .named(kept)
            .map(|(b, o, _)| (b.parse().unwrap(), o.parse().unwrap()))
            .collect();
        rows.sort_unstable();
        rows
    }

    /// Who can be deleted among `living`: those nobody living borrows from.
    fn free(rows: &[(usize, usize)], living: &[usize]) -> Vec<usize> {
        let held = |fence: &usize| {
            let holds = |(b, o): &(usize, usize)| o == fence && living.contains(b);
            rows.iter().any(holds)
        };
        living.iter().copied().filter(|f| !held(f)).collect()
    }

    /// Each record holds every earlier one, as before 0.28.1: a chain is left.
    /// A fence without a record that can be on the way is only an end.
    #[test]
    fn a_full_graph_becomes_a_chain() {
        // 70: more than one word of bits.
        let mut rows: Vec<(usize, usize)> =
            (1..70).flat_map(|b| (0..b).map(move |o| (b, o))).collect();
        rows.extend([(3, 90), (4, 90), (0, 91)]);
        let graph = graph(70, &rows);
        assert_eq!(graph.rows(), rows.len());
        let kept = graph.reduce(1).expect("no circle");
        assert_eq!(graph.prove(&kept), Ok(()));
        let mut want: Vec<(usize, usize)> = (1..70).map(|b| (b, b - 1)).collect();
        want.extend([(3, 90), (0, 91)]);
        want.sort_unstable();
        assert_eq!(rows_of(&graph, &kept), want);
        assert_eq!(kept.loses.iter().filter(|l| **l).count(), 68);

        let all = graph.reduce(70).expect("no circle");
        assert_eq!(rows_of(&graph, &all).len(), rows.len(), "few rows each");
        assert_eq!(graph.prove(&all), Ok(()));
    }

    /// Random rows, and random deletions of what nobody borrows from: at every
    /// step the same fences are free before and after.
    #[test]
    fn whatever_goes_first_the_same_fences_are_free() {
        for seed in 0..200 {
            let mut rng = StdRng::seed_from_u64(seed);
            let mut rows = Vec::new();
            for borrower in 1..14 {
                rows.extend((0..borrower).map(|owner| (borrower, owner)));
            }
            rows.retain(|_| rng.gen_bool(0.4));
            let graph = graph(14, &rows);
            let above = rng.gen_range(0..4);
            let kept = graph.reduce(above).expect("no circle");
            assert_eq!(graph.prove(&kept), Ok(()), "seed {seed}");
            let kept = rows_of(&graph, &kept);
            let mut living: Vec<usize> = (0..14).collect();
            while !living.is_empty() {
                let can_go = free(&rows, &living);
                assert_eq!(can_go, free(&kept, &living), "seed {seed}");
                let gone = can_go[rng.gen_range(0..can_go.len())];
                living.retain(|f| *f != gone);
            }
        }
    }

    /// Mutations killed: a proof that looks at the number of rows, or only at
    /// the rows that are kept.
    #[test]
    fn a_wrong_result_is_not_proved() {
        let graph = graph(4, &[(1, 0), (2, 0), (2, 1), (3, 2)]);
        let good = || graph.reduce(0).expect("no circle");
        assert_eq!(graph.prove(&good()), Ok(()));

        let mut lost = good();
        lost.damage();
        assert!(matches!(graph.prove(&lost), Err(Stop::Unproved(_))));
        // As many rows as before, one of them another.
        let mut other = good();
        other.owners[3] = vec![1];
        assert!(matches!(graph.prove(&other), Err(Stop::Unproved(_))));
    }

    #[test]
    fn a_circle_and_too_many_fences_are_refused() {
        let circle = graph(4, &[(1, 0), (2, 1), (3, 2), (1, 3)]);
        assert!(matches!(circle.reduce(0), Err(Stop::Circle(_))));

        let names = || vec!["a".to_string(), "b".to_string()];
        assert!(matches!(Graph::of(names(), 1), Err(Stop::TooMany(1))));
        let mut full = Graph::of(names(), 2).expect("two records");
        assert_eq!(full.add("a", "b".to_string()), Ok(()));
        assert_eq!(full.add("a", "c".to_string()), Err(Stop::TooMany(2)));
    }
}
