use std::cell::Cell;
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

/// Keys that differ only in their low 6 bits share an entry, so that neighbouring rows are cheap to lock.
type FastLockMap = HashMap<(TableId, u64), BlockLocks, BuildHasherDefault<FxHasher>>;

/// The locks on the 64 keys of a block, one bit each. No key is in two of the sets.
struct BlockLocks {
    owner: TxnId,
    keys: u64,
    /// Further owners, which are rare.
    #[allow(clippy::box_collection)]
    others: Option<Box<Vec<(TxnId, u64)>>>,
}

impl BlockLocks {
    fn others(&self) -> &[(TxnId, u64)] {
        self.others.as_deref().map_or(&[], Vec::as_slice)
    }

    /// Another transaction that holds one of `keys`.
    fn conflict(&self, keys: u64, txn_id: TxnId) -> Option<TxnId> {
        let own = (self.owner, self.keys);
        std::iter::once(&own)
            .chain(self.others())
            .find(|(owner, held)| *owner != txn_id && held & keys != 0)
            .map(|(owner, _)| *owner)
    }

    /// The set of `txn_id`, which is added if it has none.
    fn keys_of(&mut self, txn_id: TxnId) -> &mut u64 {
        if self.owner == txn_id {
            return &mut self.keys;
        }
        let others = self.others.get_or_insert_with(Default::default);
        let i = others.iter().position(|(owner, _)| *owner == txn_id).unwrap_or_else(|| {
            others.push((txn_id, 0));
            others.len() - 1
        });
        &mut others[i].1
    }

    /// Releases `keys` of `txn_id`. Returns whether any lock is left.
    fn release(&mut self, keys: u64, txn_id: TxnId) -> bool {
        if self.owner == txn_id {
            self.keys &= !keys;
        } else if let Some(others) = &mut self.others {
            others.iter_mut().filter(|(owner, _)| *owner == txn_id).for_each(|(_, held)| *held &= !keys);
            others.retain(|(_, held)| *held != 0);
        }
        if self.keys == 0 {
            match self.others.as_mut().and_then(|others| others.pop()) {
                Some((owner, held)) => (self.owner, self.keys) = (owner, held),
                None => return false,
            }
        }
        true
    }
}

/// A lock that was refused, and who has it.
#[derive(Debug, Clone, Copy)]
pub struct Blocker {
    pub table: TableId,
    pub block: u64,
    pub keys: u64,
    pub holder: TxnId,
    pub kind: LockKind,
}

/// What a [`Blocker`] has. Only the locks of rows are in this manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockKind {
    Row,
    /// A share of the row, whose key is `block`.
    Share,
    /// The definition of the table.
    Table,
    /// The right to change the schema. `table` is not used.
    Schema,
}

thread_local! {
    static BLOCKER: Cell<Option<Blocker>> = const { Cell::new(None) };
}

/// Remembers what the running statement could not lock.
pub fn note_blocker(blocker: Blocker) {
    BLOCKER.set(Some(blocker));
}

/// What was refused last in this thread since the last call.
pub fn take_blocker() -> Option<Blocker> {
    BLOCKER.take()
}

/// The block of a key, and its bit there.
#[inline]
pub fn lock_block(key: [u8; 8]) -> (u64, u64) {
    let k = u64::from_be_bytes(key);
    (k >> 6, 1 << (k & 63))
}

#[inline]
fn block_shard(table_id: TableId, block: u64) -> usize {
    let h = (table_id as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        ^ block.wrapping_mul(0x517C_C1B7_2722_0A95);
    ((h ^ (h >> 32)) as usize) & (LOCK_SHARDS - 1)
}

#[inline]
fn lock_shard(table_id: TableId, key: &[u8]) -> usize {
    let mut h = (table_id as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for &b in key.iter().take(8) {
        h = h.wrapping_mul(0x100000001b3) ^ (b as u64);
    }
    (h as usize) & (LOCK_SHARDS - 1)
}

/// From this number on, locks are released by going through their shards.
const MANY_LOCKS: usize = 128;

/// Locks of a transaction in one block of keys (see [`lock_block`]), a bit for each.
#[derive(Debug, Clone, Copy)]
pub struct LockedBlock {
    pub table: TableId,
    pub block: u64,
    pub keys: u64,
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
        let (block, bit) = lock_block(key);
        let (new, shard) = self.try_lock_block(table_id, block, bit, txn_id)?;
        Ok((new != 0).then_some(shard))
    }

    /// `try_lock_8` for several keys of one block (see `lock_block`): all of them or, after an error, none.
    /// Returns those that `txn_id` did not hold yet, and the shard.
    pub fn try_lock_block(
        &self,
        table_id: TableId,
        block: u64,
        keys: u64,
        txn_id: TxnId,
    ) -> Result<(u64, usize)> {
        use std::collections::hash_map::Entry;
        let shard = block_shard(table_id, block);
        let mut st = self.fast_shards[shard].lock().unwrap();
        let new = match st.map.entry((table_id, block)) {
            Entry::Occupied(mut e) => {
                let locks = e.get_mut();
                if let Some(holder) = locks.conflict(keys, txn_id) {
                    note_blocker(Blocker { table: table_id, block, keys, holder, kind: LockKind::Row });
                    return Err(DovetailError::sql("40001", "could not serialize access due to concurrent update"));
                }
                let held = locks.keys_of(txn_id);
                let new = keys & !*held;
                *held |= keys;
                new
            }
            Entry::Vacant(e) => {
                e.insert(BlockLocks { owner: txn_id, keys, others: None });
                keys
            }
        };
        if st.sole_owner.is_none() && !st.mixed {
            st.sole_owner = Some(txn_id);
        } else if st.sole_owner != Some(txn_id) {
            st.sole_owner = None;
            st.mixed = true;
        }
        Ok((new, shard))
    }

    /// Another transaction than `txn_id` that holds one of `keys`.
    pub fn holder(&self, table_id: TableId, block: u64, keys: u64, txn_id: TxnId) -> Option<TxnId> {
        let st = self.fast_shards[block_shard(table_id, block)].lock().unwrap();
        st.map.get(&(table_id, block)).and_then(|locks| locks.conflict(keys, txn_id))
    }

    /// Releases a single 8-byte key lock if held by `txn_id` (used when an in-txn insert fails before mutating).
    #[inline]
    pub fn unlock_one_8(&self, table_id: TableId, key: [u8; 8], txn_id: TxnId) {
        let (block, bit) = lock_block(key);
        self.unlock_block(table_id, block, bit, txn_id);
    }

    /// Releases those of `keys` that `txn_id` holds.
    pub fn unlock_block(&self, table_id: TableId, block: u64, keys: u64, txn_id: TxnId) {
        let mut st = self.fast_shards[block_shard(table_id, block)].lock().unwrap();
        if st.map.get_mut(&(table_id, block)).is_some_and(|locks| !locks.release(keys, txn_id)) {
            st.map.remove(&(table_id, block));
            st.released();
        }
    }

    /// Zero-allocation batch release for 8-byte `[u8; 8]` keys.
    /// When `keys.len() >= 128`, switches to shard-masked O(1) clear (when uncontended) or bulk `retain`.
    pub fn release_all_8(&self, txn_id: TxnId, keys: &[(TableId, [u8; 8])], shard_mask: u64) {
        if keys.is_empty() {
            return;
        }
        self.release_foreign(txn_id);
        if keys.len() >= MANY_LOCKS {
            return self.release_shards(txn_id, shard_mask);
        }
        for &(table_id, key) in keys {
            self.unlock_one_8(table_id, key, txn_id);
        }
    }

    /// Releases all locks of a transaction: those that it knows of, and others that it was given.
    /// `shard_mask` has a bit for the shard of every lock.
    pub fn release_blocks(&self, txn_id: TxnId, blocks: &[LockedBlock], shard_mask: u64) {
        if blocks.is_empty() {
            return;
        }
        self.release_foreign(txn_id);
        if blocks.len() >= MANY_LOCKS {
            return self.release_shards(txn_id, shard_mask);
        }
        for held in blocks {
            self.unlock_block(held.table, held.block, held.keys, txn_id);
        }
    }

    fn release_foreign(&self, txn_id: TxnId) {
        if self.foreign_owners.load(Ordering::Acquire) != 0 {
            let mut foreign = self.foreign.lock().unwrap();
            for (table_id, key) in foreign.remove(&txn_id).into_iter().flatten() {
                self.unlock_one_8(table_id, key, txn_id);
            }
            self.foreign_owners.store(foreign.len(), Ordering::Release);
        }
    }

    fn release_shards(&self, txn_id: TxnId, mut mask: u64) {
        while mask != 0 {
            let shard = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let mut st = self.fast_shards[shard].lock().unwrap();
            if !st.mixed && st.sole_owner == Some(txn_id) {
                st.map.clear();
            } else {
                st.map.retain(|_, locks| locks.release(u64::MAX, txn_id));
            }
            st.released();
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
                self.unlock_one_8(*table_id, key.as_slice().try_into().unwrap(), txn_id);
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

#[cfg(test)]
mod tests {
    use super::*;

    fn key(k: u64) -> [u8; 8] {
        k.to_be_bytes()
    }

    #[test]
    fn neighbours_belong_to_different_transactions() {
        let m = RowLockManager::new();
        for txn in 1..=4 {
            assert!(m.try_lock_8(1, key(txn), txn).unwrap().is_some());
            assert!(m.try_lock_8(1, key(txn), txn).unwrap().is_none());
        }
        for txn in 1..=4 {
            for other in (1..=4).filter(|&other| other != txn) {
                assert!(m.try_lock_8(1, key(other), txn).is_err());
            }
        }
        // The first owner leaves; the others keep their locks.
        m.unlock_one_8(1, key(1), 1);
        assert!(m.try_lock_8(1, key(3), 5).is_err());
        assert!(m.try_lock_8(1, key(1), 5).unwrap().is_some());
        // Only the owner can release a lock.
        m.unlock_one_8(1, key(3), 5);
        assert!(m.try_lock_8(1, key(3), 5).is_err());
        for txn in 2..=5 {
            m.release_all_8(txn, &[(1, key(if txn == 5 { 1 } else { txn }))], u64::MAX);
        }
        assert!(m.fast_shards.iter().all(|st| st.lock().unwrap().map.is_empty()));
    }

    #[test]
    fn a_block_is_locked_completely_or_not_at_all() {
        let m = RowLockManager::new();
        assert!(m.try_lock_8(1, key(70), 1).unwrap().is_some());
        let (block, bit) = lock_block(key(70));
        assert!(m.try_lock_block(1, block, u64::MAX, 2).is_err());
        assert!(m.try_lock_8(1, key(71), 3).unwrap().is_some());
        m.unlock_one_8(1, key(71), 3);
        assert_eq!(m.try_lock_block(1, block, u64::MAX, 1).unwrap().0, !bit);
        // Other tables are independent.
        assert_eq!(m.try_lock_block(2, block, u64::MAX, 2).unwrap().0, u64::MAX);
    }

    #[test]
    fn many_locks_are_released_together() {
        let m = RowLockManager::new();
        let mut held = [(Vec::new(), 0u64), (Vec::new(), 0u64)];
        for k in 0..2000 {
            let txn = k % 2;
            let shard = m.try_lock_8(1, key(k), txn + 1).unwrap().unwrap();
            held[txn as usize].0.push((1, key(k)));
            held[txn as usize].1 |= 1 << shard;
        }
        m.release_all_8(1, &held[0].0, held[0].1);
        for k in 0..2000 {
            assert_eq!(m.try_lock_8(1, key(k), 3).is_ok(), k % 2 == 0, "{k}");
        }
        m.release_all_8(2, &held[1].0, held[1].1);
        assert!(m.try_lock_8(1, key(1), 3).is_ok());
    }
}
