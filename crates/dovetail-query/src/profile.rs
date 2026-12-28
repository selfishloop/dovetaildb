//! What the steps of a plan really did, for `EXPLAIN ANALYZE`. All threads of a statement write to the
//! same profile, once for every run of a step.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use dovetail_common::Result;

use crate::eval::Emit;

#[derive(Debug, Clone, Copy, Default)]
pub struct Stat {
    /// For all loops together, like the times.
    pub rows: u64,
    pub loops: u64,
    /// Rows that a filter of the step itself has left out.
    pub removed: u64,
    /// Nobody has counted what its filter left out.
    pub is_uncounted: bool,
    pub first: Duration,
    pub total: Duration,
}

#[derive(Debug)]
pub struct Profile {
    /// Looks at the clock twice for every row.
    pub has_times: bool,
    /// By the addresses of the steps in memory.
    stats: Mutex<HashMap<usize, Stat>>,
}

/// The address of a step. The plan must live as long as the profile is used.
pub fn key<T>(step: &T) -> usize {
    std::ptr::from_ref(step) as usize
}

impl Profile {
    pub fn new(has_times: bool) -> Profile {
        Profile { has_times, stats: Mutex::default() }
    }

    fn stats(&self) -> MutexGuard<'_, HashMap<usize, Stat>> {
        self.stats.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn of(&self, key: usize) -> Option<Stat> {
        self.stats().get(&key).copied().filter(|stat| stat.loops > 0)
    }

    /// Runs a step. What happens to its rows afterwards is not part of its time.
    pub(crate) fn measured(&self, key: usize, sink: Emit, step: impl FnOnce(Emit) -> Result<bool>) -> Result<bool> {
        let start = Instant::now();
        let (mut rows, mut first, mut outside) = (0, None, Duration::ZERO);
        let result = step(&mut |row| {
            rows += 1;
            if !self.has_times {
                return sink(row);
            }
            let before = Instant::now();
            first.get_or_insert(before - start);
            let more = sink(row);
            outside += before.elapsed();
            more
        });
        let total = start.elapsed().saturating_sub(outside);
        self.add(key, Stat { rows, loops: 1, first: first.unwrap_or(total), total, ..Stat::default() });
        result
    }

    /// Notes one run of a step that gives its rows all at once.
    pub fn ran(&self, key: usize, rows: u64, start: Instant) {
        let total = start.elapsed();
        self.add(key, Stat { rows, loops: 1, first: total, total, ..Stat::default() });
    }

    /// The same for a step that was done together with those above it. `removed` is `None` if nobody
    /// has counted what its filter left out.
    pub fn ran_jointly(&self, key: usize, rows: u64, removed: Option<u64>, start: Instant) {
        self.ran(key, rows, start);
        self.add(key, Stat { is_uncounted: removed.is_none(), removed: removed.unwrap_or(0), ..Stat::default() });
    }

    pub(crate) fn removed(&self, key: usize, removed: u64) {
        self.add(key, Stat { removed, ..Stat::default() });
    }

    fn add(&self, key: usize, more: Stat) {
        let mut stats = self.stats();
        let stat = stats.entry(key).or_default();
        stat.rows += more.rows;
        stat.loops += more.loops;
        stat.removed += more.removed;
        stat.is_uncounted |= more.is_uncounted;
        stat.first += more.first;
        stat.total += more.total;
    }
}
