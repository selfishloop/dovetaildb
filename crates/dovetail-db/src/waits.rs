//! Waiting for the locks of other transactions.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use dovetail_common::{check_query_canceled, DovetailError, Result, TxnId};
use dovetail_txn::lock_manager::Blocker;

use crate::Database;

/// What the transactions that hold locks themselves are waiting for.
pub(crate) type Waits = Mutex<HashMap<TxnId, Blocker>>;

impl Database {
    /// If the transaction still has what `waiter` wants.
    fn is_blocked(&self, waiter: TxnId, by: &Blocker) -> bool {
        match by.is_share {
            true => self.shares.find(by.table, by.block.to_be_bytes(), |id| id == by.holder).is_some(),
            false => self.lock_mgr.holder(by.table, by.block, by.keys, waiter) == Some(by.holder),
        }
    }

    /// Waits until a lock is free, and returns whether it is before `end`. `waiter` is 0 if it has no
    /// locks, so that nobody waits for it.
    pub(crate) fn wait_for(&self, waiter: TxnId, blocker: Blocker, end: Instant) -> Result<bool> {
        let result = self.wait(waiter, &blocker, end);
        if waiter != 0 {
            self.waits.lock().unwrap().remove(&waiter);
        }
        result
    }

    fn wait(&self, waiter: TxnId, blocker: &Blocker, end: Instant) -> Result<bool> {
        for tries in 0.. {
            if !self.is_blocked(waiter, blocker) {
                return Ok(true);
            }
            check_query_canceled()?;
            if Instant::now() >= end {
                return Ok(false);
            }
            // Most locks are free again before it is worth looking for a circle.
            if waiter != 0 && tries >= 6 {
                self.check_deadlock(waiter, blocker)?;
            }
            // Its holder may be behind somebody who wants to run exclusively.
            self.ops.pause(|| std::thread::sleep(Duration::from_micros(20 << tries.min(6))));
        }
        Ok(false)
    }

    /// Fails if the holder of the lock waits, maybe through others, for `waiter`.
    fn check_deadlock(&self, waiter: TxnId, blocker: &Blocker) -> Result<()> {
        // Held to the end, so that only one of the transactions in a circle gives up.
        let mut waits = self.waits.lock().unwrap();
        waits.insert(waiter, *blocker);
        let mut at = blocker.holder;
        for _ in 0..waits.len() {
            let Some(next) = waits.get(&at).filter(|next| self.is_blocked(at, next)) else { return Ok(()) };
            if next.holder == waiter {
                waits.remove(&waiter);
                return Err(DovetailError::sql("40P01", "deadlock detected"));
            }
            at = next.holder;
        }
        Ok(())
    }
}
