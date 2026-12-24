//! What was used last, within a budget.
//!
//! Two halves: what is put or used goes into the young one. When that is full
//! it becomes the old one, and what was not used since the time before is
//! dropped. So at most half is dropped at once, and never what was just used.

use std::collections::HashMap;
use std::hash::Hash;

/// A value and what it counts for.
type Weighed<V> = (V, usize);

pub(super) struct Recent<K, V> {
    young: HashMap<K, Weighed<V>>,
    old: HashMap<K, Weighed<V>>,
    /// Of `young`.
    weight: usize,
    /// The most that `young` holds, unless one value alone is heavier.
    half: usize,
}

impl<K: Eq + Hash, V> Recent<K, V> {
    pub fn within(budget: usize) -> Self {
        Self {
            young: HashMap::new(),
            old: HashMap::new(),
            weight: 0,
            half: budget / 2,
        }
    }

    pub fn put(&mut self, key: K, value: V, weight: usize) {
        self.old.remove(&key);
        if let Some((_, before)) = self.young.remove(&key) {
            self.weight -= before;
        }
        if self.weight + weight > self.half && !self.young.is_empty() {
            self.old = std::mem::take(&mut self.young);
            self.weight = 0;
        }
        self.weight += weight;
        self.young.insert(key, (value, weight));
    }

    /// The value, which counts as used now.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        if let Some((key, (value, weight))) = self.old.remove_entry(key) {
            self.put(key, value, weight);
        }
        self.peek(key)
    }

    /// The value, without a change of what is dropped next.
    pub fn peek(&self, key: &K) -> Option<&V> {
        let found = self.young.get(key).or_else(|| self.old.get(key));
        found.map(|(value, _)| value)
    }
}
