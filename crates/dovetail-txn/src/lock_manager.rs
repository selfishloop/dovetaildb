use std::collections::HashMap;
use std::sync::Mutex;

use dovetail_common::{DovetailError, Result, TableId, TxnId};

const LOCK_SHARDS: usize = 64;

#[inline]
fn lock_shard(table_id: TableId, key: &[u8]) -> usize {
    let mut h = (table_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for &b in key.iter().take(8) {
        h = h.wrapping_mul(0x100000001b3) ^ (b as u64);
    }
    (h as usize) & (LOCK_SHARDS - 1)
}

/// Sharded fine-grained exclusive row lock manager (No-Wait First-Committer-Wins -> deadlock-free!).
/// Readers NEVER acquire row locks; only concurrent writers modifying the exact same `(table_id, key)` contend.
pub struct RowLockManager {
    shards: Vec<Mutex<HashMap<(TableId, Vec<u8>), TxnId>>>,
}

impl Default for RowLockManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RowLockManager {
    pub fn new() -> Self {
        let mut shards = Vec::with_capacity(LOCK_SHARDS);
        for _ in 0..LOCK_SHARDS {
            shards.push(Mutex::new(HashMap::new()));
        }
        Self { shards }
    }

    /// Attempts to acquire an exclusive write lock on `(table_id, key)` for `txn_id`.
    /// Re-entrant if already held by `txn_id`; returns `TxnAborted` on conflict with another active txn.
    pub fn try_lock(&self, table_id: TableId, key: &[u8], txn_id: TxnId) -> Result<()> {
        let shard = lock_shard(table_id, key);
        let mut map = self.shards[shard].lock().unwrap();
        let lk = (table_id, key.to_vec());
        match map.get(&lk) {
            Some(&holder) if holder == txn_id => Ok(()),
            Some(&holder) => Err(DovetailError::TxnAborted(format!(
                "Write-write lock conflict on table {} (held by txn {}, requested by txn {})",
                table_id, holder, txn_id
            ))),
            None => {
                map.insert(lk, txn_id);
                Ok(())
            }
        }
    }

    /// Releases a batch of row locks held by `txn_id` (called at COMMIT or ROLLBACK).
    pub fn release_all(&self, txn_id: TxnId, keys: &[(TableId, Vec<u8>)]) {
        for (table_id, key) in keys {
            let shard = lock_shard(*table_id, key);
            let mut map = self.shards[shard].lock().unwrap();
            let lk = (*table_id, key.clone());
            if map.get(&lk) == Some(&txn_id) {
                map.remove(&lk);
            }
        }
    }
}
