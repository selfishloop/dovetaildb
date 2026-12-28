//! What waits for the end of a transaction: checks of `DEFERRABLE` constraints, and temporary tables that
//! are dropped then.

use dovetail_common::Value;

use crate::tx::Key;

/// A constraint: the number of its table and its name.
pub(crate) type ConstraintId = (u32, String);

#[derive(Clone)]
pub(crate) enum Check {
    /// Rows refer to another one, which must exist.
    Needs { keys: Vec<Key>, values: Vec<Value> },
    /// The row that others may refer to is gone or has other values.
    Lost { old: Vec<Value>, new: Option<Vec<Value>> },
    /// Another row had the same unique key as this one.
    Same { key: Key },
}

pub(crate) struct Waiting {
    pub constraint: ConstraintId,
    /// The number of the table with the change.
    pub table: u32,
    pub check: Check,
    /// The step in which it was done, or 0.
    done: u64,
}

#[derive(Default)]
pub(crate) struct Deferred {
    checks: Vec<Waiting>,
    /// What `SET CONSTRAINTS` has said, for one constraint or for all: the step and whether to wait.
    modes: Vec<(u64, Option<ConstraintId>, bool)>,
    /// Temporary tables with `ON COMMIT DROP`
    pub drops: Vec<u32>,
    step: u64,
}

/// A point to go back to.
#[derive(Clone, Copy)]
pub(crate) struct DeferredMark {
    checks: usize,
    drops: usize,
    step: u64,
}

impl Deferred {
    pub fn mark(&self) -> DeferredMark {
        DeferredMark { checks: self.checks.len(), drops: self.drops.len(), step: self.step }
    }

    pub fn undo_to(&mut self, mark: DeferredMark) {
        self.checks.truncate(mark.checks);
        self.drops.truncate(mark.drops);
        // The number of the step is not used again, so that no older mark can mean a later step.
        self.checks.iter_mut().filter(|c| c.done > mark.step).for_each(|c| c.done = 0);
        self.modes.retain(|m| m.0 <= mark.step);
    }

    /// If a constraint waits now. `initially` is what its definition says.
    pub fn waits(&self, table: u32, name: &str, initially: bool) -> bool {
        let is_meant = |of: &Option<ConstraintId>| of.as_ref().is_none_or(|(t, n)| *t == table && n == name);
        self.modes.iter().rev().find(|m| is_meant(&m.1)).map_or(initially, |m| m.2)
    }

    pub fn push(&mut self, constraint: ConstraintId, table: u32, check: Check) {
        self.checks.push(Waiting { constraint, table, check, done: 0 });
    }

    /// `None` for all constraints.
    pub fn set(&mut self, constraints: Option<&[ConstraintId]>, wait: bool) {
        self.step += 1;
        match constraints {
            None => self.modes.push((self.step, None, wait)),
            Some(all) => self.modes.extend(all.iter().map(|c| (self.step, Some(c.clone()), wait))),
        }
    }

    /// The next check from `from` on that is still to be done.
    pub fn next(&self, from: usize) -> Option<(usize, &Waiting)> {
        self.checks.iter().enumerate().skip(from).find(|(_, c)| c.done == 0)
    }

    /// To be called before checks are done, so that going back to any earlier point undoes that.
    pub fn start(&mut self) {
        self.step += 1;
    }

    pub fn done(&mut self, at: usize) {
        self.checks[at].done = self.step;
    }

    pub fn is_empty(&self) -> bool {
        self.drops.is_empty() && self.next(0).is_none()
    }

    /// If something waits because of changes in a table.
    pub fn concerns(&self, table: u32) -> bool {
        self.checks.iter().any(|c| c.done == 0 && c.table == table)
    }
}
