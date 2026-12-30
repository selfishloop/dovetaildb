//! Waiting for the locks of other transactions.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dovetail_common::{check_query_canceled, DovetailError, Result, TableId, TxnId};
use dovetail_txn::lock_manager::{Blocker, LockKind};

use crate::Database;

/// What a transaction waits for.
#[derive(Clone, Copy)]
pub(crate) enum Wanted {
    Lock(Blocker),
    /// That nobody else has changed rows of the table.
    Writers(TableId),
}

/// A transaction that waits, and the tables whose rows it has changed.
pub(crate) struct Waiting {
    wanted: Wanted,
    written: Vec<TableId>,
}

/// The transactions that wait. One that does not cannot be part of a circle.
pub(crate) type Waits = Mutex<HashMap<TxnId, Waiting>>;

pub(crate) fn lock_timeout() -> DovetailError {
    DovetailError::sql("55P03", "canceling statement due to lock timeout")
}

impl Database {
    /// If the transaction still has what `waiter` wants.
    pub(crate) fn is_blocked(&self, waiter: TxnId, by: &Blocker) -> bool {
        match by.kind {
            LockKind::Row => self.lock_mgr.holder(by.table, by.block, by.keys, waiter) == Some(by.holder),
            LockKind::Share => self.shares.find(by.table, by.block.to_be_bytes(), |id| id == by.holder).is_some(),
            LockKind::Table => {
                self.catalog().by_id.get(&by.table).is_some_and(|entry| entry.state.changing.load(Ordering::SeqCst) == by.holder)
            }
            LockKind::Schema => self.schema_lock.load(Ordering::SeqCst) == by.holder,
        }
    }

    /// Waits until `is_free`, and returns whether that is before `end`. `waiter` is 0 if it has no locks, so
    /// that nobody waits for it. `written` gives the tables that it has changed.
    pub(crate) fn wait_for(
        &self,
        waiter: TxnId,
        wanted: &Wanted,
        written: impl Fn() -> Vec<TableId>,
        end: Option<Instant>,
        is_free: impl Fn() -> bool,
    ) -> Result<bool> {
        let mut is_known = false;
        let mut wait = || {
            for tries in 0u64.. {
                if is_free() {
                    return Ok(true);
                }
                check_query_canceled()?;
                if end.is_some_and(|end| Instant::now() >= end) {
                    return Ok(false);
                }
                // Most locks are free again before it is worth looking for a circle.
                if waiter != 0 && tries >= 6 {
                    if !std::mem::replace(&mut is_known, true) {
                        let waiting = Waiting { wanted: *wanted, written: written() };
                        self.waits.lock().unwrap().insert(waiter, waiting);
                    }
                    self.check_deadlock(waiter)?;
                }
                // Its holder may be behind somebody who wants to run exclusively.
                self.ops.pause(|| std::thread::sleep(Duration::from_micros(20 << tries.min(6))));
            }
            Ok(false)
        };
        let result = wait();
        if is_known {
            self.waits.lock().unwrap().remove(&waiter);
        }
        result
    }

    /// Fails if `waiter` waits, maybe through others, for itself.
    fn check_deadlock(&self, waiter: TxnId) -> Result<()> {
        // Held to the end, so that only one of the transactions in a circle gives up.
        let mut waits = self.waits.lock().unwrap();
        let mut seen = HashSet::new();
        let mut next = vec![waiter];
        while let Some(at) = next.pop() {
            let Some(waiting) = waits.get(&at) else { continue };
            let mut holders = vec![];
            match &waiting.wanted {
                Wanted::Lock(blocker) if self.is_blocked(at, blocker) => holders.push(blocker.holder),
                Wanted::Lock(_) => {}
                Wanted::Writers(table) => {
                    holders.extend(waits.iter().filter(|(id, other)| **id != at && other.written.contains(table)).map(|(id, _)| *id));
                }
            }
            if holders.contains(&waiter) {
                waits.remove(&waiter);
                return Err(DovetailError::sql("40P01", "deadlock detected"));
            }
            next.extend(holders.into_iter().filter(|id| seen.insert(*id)));
        }
        Ok(())
    }
}
