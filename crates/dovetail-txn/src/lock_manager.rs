use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use dovetail_common::{DovetailError, Result, TableId, TxnId};

const LOCK_SHARDS: usize = 64;

#[derive(Default)]
pub(crate) struct FxHasher(u64);

impl Hasher for FxHasher {
    #[inline]
    fn finish(&self) -> u64 {
        // The tables use the low bits, which otherwise ignore the high bits of the key.
        self.0 ^ (self.0 >> 32)
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0.rotate_left(5) ^ (b as u64)).wrapping_mul(0x517C_C1B7_2722_0A95);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.0 = (self.0.rotate_left(5) ^ (i as u64)).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517C_C1B7_2722_0A95);
    }
}

type FastLockMap = HashMap<(TableId, u64), TxnId, BuildHasherDefault<FxHasher>>;

#[inline]
fn lock_shard_u64(table_id: TableId, key_u64: u64) -> usize {
    let h = (table_id as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ key_u64.wrapping_mul(0x517C_C1B7_2722_0A95);
    ((h ^ (h >> 32)) as usize) & (LOCK_SHARDS - 1)
}

#[inline]
fn lock_shard(table_id: TableId, key: &[u8]) -> usize {
    if key.len() == 8 {
        return lock_shard_u64(table_id, u64::from_be_bytes(key.try_into().unwrap()));
    }
    let mut h = (table_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for &b in key.iter().take(8) {
        h = h.wrapping_mul(0x100000001b3) ^ (b as u64);
    }
    (h as usize) & (LOCK_SHARDS - 1)
}

struct FastShard {
    map: FastLockMap,
    sole_owner: Option<TxnId>,
    mixed: bool,
}

impl FastShard {
    fn new() -> Self {
        Self {
            map: FastLockMap::default(),
            sole_owner: None,
            mixed: false,
        }
    }

    /// To be called after locks were released.
    fn released(&mut self) {
        /// A map with at most this capacity keeps its memory when it becomes empty.
        const KEEP_CAPACITY: usize = 128;
        if self.map.is_empty() {
            self.sole_owner = None;
            self.mixed = false;
            if self.map.capacity() > KEEP_CAPACITY {
                self.map = FastLockMap::default();
            }
        }
    }
}

/// Sharded fine-grained exclusive row lock manager (No-Wait First-Committer-Wins -> deadlock-free!).
/// Readers NEVER acquire row locks; only concurrent writers modifying the exact same `(table_id, key)` contend.
/// Optimized with zero-allocation 8-byte key fast shards (covering 100% of i64 primary keys).
pub struct RowLockManager {
    fast_shards: Vec<Mutex<FastShard>>,
    shards: Vec<Mutex<HashMap<(TableId, Vec<u8>), TxnId>>>,
    /// Locks taken by `lock_for`, which their owners do not know about.
    foreign: Mutex<HashMap<TxnId, Vec<(TableId, [u8; 8])>>>,
    foreign_owners: AtomicUsize,
}

impl Default for RowLockManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RowLockManager {
    pub fn new() -> Self {
        let mut fast_shards = Vec::with_capacity(LOCK_SHARDS);
        let mut shards = Vec::with_capacity(LOCK_SHARDS);
        for _ in 0..LOCK_SHARDS {
            fast_shards.push(Mutex::new(FastShard::new()));
            shards.push(Mutex::new(HashMap::new()));
        }
        Self {
            fast_shards,
            shards,
            foreign: Mutex::new(HashMap::new()),
            foreign_owners: AtomicUsize::new(0),
        }
    }

    /// Takes a lock on behalf of another open transaction that has already written something. It is
    /// released with the locks of that transaction.
    pub fn lock_for(&self, table_id: TableId, key: [u8; 8], owner: TxnId) -> Result<()> {
        if self.try_lock_8(table_id, key, owner)?.is_some() {
            let mut foreign = self.foreign.lock().unwrap();
            foreign.entry(owner).or_default().push((table_id, key));
            self.foreign_owners.store(foreign.len(), Ordering::Release);
        }
        Ok(())
    }

    /// Zero-allocation fast path for 8-byte `[u8; 8]` primary keys.
    /// Returns `Ok(Some(shard_idx))` if newly acquired, `Ok(None)` if already held by `txn_id`.
    #[inline]
    pub fn try_lock_8(&self, table_id: TableId, key: [u8; 8], txn_id: TxnId) -> Result<Option<usize>> {
        use std::collections::hash_map::Entry;
        let k = u64::from_be_bytes(key);
        let shard = lock_shard_u64(table_id, k);
        let mut st = self.fast_shards[shard].lock().unwrap();
        match st.map.entry((table_id, k)) {
            Entry::Occupied(e) => {
                let holder = *e.get();
                if holder == txn_id {
                    Ok(None)
                } else {
                    Err(DovetailError::TxnAborted(format!(
                        "Write-write lock conflict on table {} (held by txn {}, requested by txn {})",
                        table_id, holder, txn_id
                    )))
                }
            }
            Entry::Vacant(e) => {
                e.insert(txn_id);
                if st.sole_owner.is_none() && !st.mixed {
                    st.sole_owner = Some(txn_id);
                } else if st.sole_owner != Some(txn_id) {
                    st.sole_owner = None;
                    st.mixed = true;
                }
                Ok(Some(shard))
            }
        }
    }

    /// Releases a single 8-byte key lock if held by `txn_id` (used when an in-txn insert fails before mutating).
    #[inline]
    pub fn unlock_one_8(&self, table_id: TableId, key: [u8; 8], txn_id: TxnId) {
        let k = u64::from_be_bytes(key);
        let shard = lock_shard_u64(table_id, k);
        let mut st = self.fast_shards[shard].lock().unwrap();
        if st.map.get(&(table_id, k)) == Some(&txn_id) {
            st.map.remove(&(table_id, k));
            st.released();
        }
    }

    /// Zero-allocation batch release for 8-byte `[u8; 8]` keys.
    /// When `keys.len() >= 128`, switches to shard-masked O(1) clear (when uncontended) or bulk `retain`.
    pub fn release_all_8(&self, txn_id: TxnId, keys: &[(TableId, [u8; 8])], shard_mask: u64) {
        if keys.is_empty() {
            return;
        }
        if self.foreign_owners.load(Ordering::Acquire) != 0 {
            let mut foreign = self.foreign.lock().unwrap();
            for (table_id, key) in foreign.remove(&txn_id).into_iter().flatten() {
                self.unlock_one_8(table_id, key, txn_id);
            }
            self.foreign_owners.store(foreign.len(), Ordering::Release);
        }
        if keys.len() >= 128 {
            let mut mask = shard_mask;
            while mask != 0 {
                let shard = mask.trailing_zeros() as usize;
                mask &= mask - 1;
                let mut st = self.fast_shards[shard].lock().unwrap();
                if !st.mixed && st.sole_owner == Some(txn_id) {
                    st.map.clear();
                } else {
                    st.map.retain(|_, holder| *holder != txn_id);
                }
                st.released();
            }
            return;
        }
        for &(table_id, key) in keys {
            let k = u64::from_be_bytes(key);
            let shard = lock_shard_u64(table_id, k);
            let mut st = self.fast_shards[shard].lock().unwrap();
            if st.map.get(&(table_id, k)) == Some(&txn_id) {
                st.map.remove(&(table_id, k));
                st.released();
            }
        }
    }

    /// Attempts to acquire an exclusive write lock on `(table_id, key)` for `txn_id`.
    /// Re-entrant if already held by `txn_id`; returns `TxnAborted` on conflict with another active txn.
    pub fn try_lock(&self, table_id: TableId, key: &[u8], txn_id: TxnId) -> Result<()> {
        if key.len() == 8 {
            let mut k8 = [0u8; 8];
            k8.copy_from_slice(key);
            self.try_lock_8(table_id, k8, txn_id)?;
            return Ok(());
        }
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
            if key.len() == 8 {
                let k = u64::from_be_bytes(key.as_slice().try_into().unwrap());
                let shard = lock_shard_u64(*table_id, k);
                let mut st = self.fast_shards[shard].lock().unwrap();
                if st.map.get(&(*table_id, k)) == Some(&txn_id) {
                    st.map.remove(&(*table_id, k));
                    st.released();
                }
                continue;
            }
            let shard = lock_shard(*table_id, key);
            let mut map = self.shards[shard].lock().unwrap();
            let lk = (*table_id, key.clone());
            if map.get(&lk) == Some(&txn_id) {
                map.remove(&lk);
            }
        }
    }
}
