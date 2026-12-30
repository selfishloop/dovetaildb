//! Rows by the number of their table: single writes and batches outside of a transaction, and reads.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dovetail_common::{DovetailError, Result, TableId, TxnId, Value};
use dovetail_storage::{decode_i64_key, encode_i64_key, encode_row, row_xmin_xmax, RowView};
use dovetail_txn::{RowLockManager, Snapshot};
use dovetail_wal::WalPayload;

use crate::catalog::{TableEntry, TableState};
use crate::json_index::{IndexKeys, JsonIndex, KeyChange};
use crate::tx::Key;
use crate::Database;

/// Result of `Database::index_candidates`.
pub(crate) struct IndexCandidates {
    /// Rows to check, without duplicates.
    pub(crate) pks: Vec<i64>,
    /// Rows for which the index may not describe the version that the snapshot sees.
    pub(crate) changed: HashSet<i64>,
}

/// Set in the table number of locks on unique keys, which must not collide with row locks.
const UNIQUE_KEY_LOCKS: TableId = 1 << 31;

/// Locks of a write outside of a transaction, released on drop.
struct HeldLocks<'a> {
    mgr: &'a RowLockManager,
    txn_id: TxnId,
    keys: Vec<(TableId, Key)>,
    shard_mask: u64,
}

impl<'a> HeldLocks<'a> {
    fn new(mgr: &'a RowLockManager, txn_id: TxnId) -> Self {
        Self { mgr, txn_id, keys: Vec::new(), shard_mask: 0 }
    }

    fn add(&mut self, lock: (TableId, Key), shard: usize) {
        self.keys.push(lock);
        self.shard_mask |= 1u64 << shard;
    }

    fn lock_row(&mut self, table_id: TableId, key: Key) -> Result<()> {
        if let Some(shard) = self.mgr.try_lock_8(table_id, key, self.txn_id)? {
            self.add((table_id, key), shard);
        }
        Ok(())
    }
}

impl Drop for HeldLocks<'_> {
    fn drop(&mut self) {
        self.mgr.release_all_8(self.txn_id, &self.keys, self.shard_mask);
    }
}

/// A write outside of a transaction, during which nobody changes the definition of the table.
struct Writing(Arc<TableState>);

impl Drop for Writing {
    fn drop(&mut self) {
        self.0.writers.fetch_sub(1, Ordering::SeqCst);
    }
}

/// For writes that change all their rows in every index.
fn begin_key_changes(entry: &TableEntry) -> Vec<KeyChange> {
    entry.indexes.iter().map(|index| index.begin_key_change()).collect()
}

fn is_live(row: &[u8]) -> bool {
    row_xmin_xmax(row).map_or(true, |(_, xmax)| xmax == 0)
}

impl Database {
    fn table_to_write(&self, table: TableId) -> Result<(Arc<TableEntry>, Writing)> {
        let end = std::time::Instant::now().checked_add(self.lock_wait);
        loop {
            let entry = self.get_table(table)?;
            match self.enter_table(&entry, 0) {
                Ok(None) => {
                    let writing = Writing(entry.state.clone());
                    return Ok((entry, writing));
                }
                Ok(Some(_)) => {
                    dovetail_common::error::check_query_canceled()?;
                    if end.is_some_and(|end| std::time::Instant::now() >= end) {
                        return Err(crate::waits::lock_timeout());
                    }
                    std::thread::sleep(std::time::Duration::from_micros(200));
                }
                Err(DovetailError::StalePlan) => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// Locks the unique keys that a row gives up and gets. If another row has one of the new ones, returns
    /// the number of the index and the key of that row. With `later`, indexes whose check can wait are
    /// added there instead.
    pub(crate) fn lock_unique_keys(
        &self,
        entry: &TableEntry,
        key: &Key,
        old_row: Option<&[u8]>,
        new_row: Option<&[u8]>,
        txn_id: TxnId,
        mut later: Option<&mut Vec<usize>>,
        mut locked: impl FnMut((TableId, Key), usize),
    ) -> Result<Option<(usize, Key)>> {
        // Deleted rows are in no index.
        let old_row = old_row.filter(|row| is_live(row));
        let table = entry.table_id() | UNIQUE_KEY_LOCKS;
        for (i, index) in entry.indexes.iter().enumerate().filter(|(_, index)| index.unique) {
            let key_of = |row: Option<&[u8]>| match row {
                Some(row) => index.unique_key(&entry.schema, row),
                None => Ok(None),
            };
            let (old_key, new_key) = (key_of(old_row)?, key_of(new_row)?);
            if old_key == new_key {
                continue;
            }
            for unique_key in [&old_key, &new_key].into_iter().flatten() {
                let lock = index.unique_key_lock(unique_key);
                if let Some(shard) = self.lock_mgr.try_lock_8(table, lock, txn_id)? {
                    locked((table, lock), shard);
                }
            }
            if let Some(new_key) = new_key {
                if let Some(other) = index.other_row_with(&new_key, key)? {
                    match &mut later {
                        Some(later) if index.is_deferrable => later.push(i),
                        _ => return Ok(Some((i, other))),
                    }
                }
            }
        }
        Ok(None)
    }

    /// Like `lock_unique_keys` for rows that are all written at once.
    fn lock_unique_keys_of_batch<'r>(
        &self,
        entry: &TableEntry,
        new_rows: impl Iterator<Item = (&'r Key, &'r [u8])> + Clone,
        locks: &mut HeldLocks<'_>,
    ) -> Result<()> {
        let table = entry.table_id() | UNIQUE_KEY_LOCKS;
        for index in entry.indexes.iter().filter(|index| index.unique) {
            let mut taken: HashMap<Vec<u8>, Key> = HashMap::new();
            let mut taken_before: Vec<Key> = Vec::new();
            for (key, new_row) in new_rows.clone() {
                let old_row = entry.tree.get(key)?.filter(|row| is_live(row));
                let old_key = match &old_row {
                    Some(old_row) => index.unique_key(&entry.schema, old_row)?,
                    None => None,
                };
                let new_key = index.unique_key(&entry.schema, new_row)?;
                for unique_key in [&old_key, &new_key].into_iter().flatten() {
                    let lock = index.unique_key_lock(unique_key);
                    if let Some(shard) = self.lock_mgr.try_lock_8(table, lock, locks.txn_id)? {
                        locks.add((table, lock), shard);
                    }
                }
                if let Some(new_key) = new_key {
                    taken_before.extend(index.other_row_with(&new_key, key)?);
                    if taken.insert(new_key, *key).is_some_and(|other| other != *key) {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
            }
            // A row that is itself replaced gives up its key; `taken` has the one it gets.
            if !taken_before.is_empty() {
                let replaced: HashSet<&Key> = new_rows.clone().map(|(key, _)| key).collect();
                if taken_before.iter().any(|key| !replaced.contains(key)) {
                    return Err(DovetailError::DuplicateKey);
                }
            }
        }
        Ok(())
    }

    /// Keeps the row that the autocommit write `txn_id` is about to replace, for everyone who does not see
    /// that write. This includes snapshots that are taken before it commits, so it is always necessary.
    /// Returns whether the row was live.
    fn keep_superseded_row(
        &self,
        table_id: TableId,
        key: &[u8; 8],
        old_row: &[u8],
        txn_id: dovetail_common::TxnId,
    ) -> bool {
        let Some((xmin, xmax)) = dovetail_storage::row_xmin_xmax(old_row) else {
            return false;
        };
        if xmax == 0 {
            self.version_store.push_old_version(table_id, key, xmin, txn_id, old_row);
        } else if xmax != txn_id && self.txn_mgr.has_snapshots() {
            // Only snapshots older than the deletion see a deleted row.
            self.version_store.push_old_version(table_id, key, xmin, xmax, old_row);
        }
        xmax == 0
    }

    /// Durable single-row autocommit upsert using Group Commit WAL + MVCC + B+Tree.
    pub fn put_row_i64(&self, table_id: TableId, pk: i64, values: &[Value]) -> Result<()> {
        self.write_row_i64_inner(table_id, pk, values, true)
    }

    /// Durable single-row autocommit strict INSERT (atomically rejects live duplicate PK with
    /// `DovetailError::DuplicateKey` / SQLSTATE `23505` BEFORE writing WAL or mutating storage!).
    pub fn insert_row_i64_strict(&self, table_id: TableId, pk: i64, values: &[Value]) -> Result<()> {
        self.write_row_i64_inner(table_id, pk, values, false)
    }

    fn write_row_i64_inner(
        &self,
        table_id: TableId,
        pk: i64,
        values: &[Value],
        allow_overwrite: bool,
    ) -> Result<()> {
        let _op = self.ops.enter();
        self.ensure_writable()?;
        let (entry, _writing) = self.table_to_write(table_id)?;
        let key = encode_i64_key(pk);
        let _index_change = (!entry.indexes.is_empty())
            .then(|| self.version_store.begin_index_change(table_id, vec![key]));
        let txn_id = self.txn_mgr.reserve_txn_id();

        // Acquire exclusive row lock BEFORE PK check & WAL commit -> ZERO check-then-insert race!
        self.wait_for_checkpoint();
        let mut locks = HeldLocks::new(&self.lock_mgr, txn_id);
        locks.lock_row(table_id, key)?;

        let idxs: Vec<Arc<JsonIndex>> =
            entry.indexes.clone();
        let old_row_known = !allow_overwrite || !idxs.is_empty();
        let old_row = if old_row_known {
            entry.tree.get(&key)?
        } else {
            None
        };

        if !allow_overwrite {
            if let Some(ref old_b) = old_row {
                if let Some((old_xmin, old_xmax)) = dovetail_storage::row_xmin_xmax(old_b) {
                    let vis = self.txn_mgr.visibility_guard();
                    if vis.is_live_for_insert(old_xmin, old_xmax, txn_id) {
                        return Err(DovetailError::DuplicateKey);
                    }
                } else {
                    return Err(DovetailError::DuplicateKey);
                }
            }
        }

        let mut row_buf = Vec::with_capacity(entry.schema.payload_arena_offset + 64);
        encode_row(&entry.schema, txn_id, 0, values, &mut row_buf)?;
        if entry.has_unique_index() {
            let old = old_row.as_deref();
            let taken = self.lock_unique_keys(&entry, &key, old, Some(&row_buf), txn_id, None, |lock, shard| {
                locks.add(lock, shard)
            })?;
            if taken.is_some() {
                return Err(DovetailError::DuplicateKey);
            }
        }
        self.log_json_keys()?;

        let live_row = old_row
            .as_deref()
            .filter(|old| dovetail_storage::row_xmin_xmax(old).map_or(true, |(_, xmax)| xmax == 0));
        let mut key_changes = Vec::new();
        for idx in &idxs {
            idx.check_row(&entry.schema, &row_buf)?;
            if idx.has_other_keys(&entry.schema, &key, live_row, &row_buf)? {
                key_changes.push(idx.begin_key_change());
            }
        }

        {
            let _ckpt_guard = self.checkpoint_gate.read().unwrap();
            // Write-Ahead: log compact physiological record & commit via Group Commit BEFORE page mutation!
            let lsn = self.wal.append_batch_and_commit(
                txn_id,
                &[WalPayload::PutRow {
                    table_id,
                    key: key.to_vec(),
                    value: row_buf.clone(),
                }],
            )?;
            let applying = self.txn_mgr.apply_reserved(txn_id);

            let mut superseded = false;
            if old_row_known {
                if let Some(ref old_b) = old_row {
                    superseded = self.keep_superseded_row(table_id, &key, old_b, txn_id);
                }
                entry.tree.insert(&key, &row_buf, lsn, true)?;
            } else {
                entry.tree.upsert_checked(&key, &row_buf, lsn, |old_b| {
                    if !superseded {
                        superseded = self.keep_superseded_row(table_id, &key, old_b, txn_id);
                    }
                    Ok(())
                })?;
            }

            // Maintain any secondary indexes (cleaning stale entries if overwriting a live row!)
            let old_is_live_indexed = old_row
                .as_deref()
                .and_then(dovetail_storage::row_xmin_xmax)
                .map_or(old_row.is_some(), |(_, xmax)| xmax == 0);
            for idx in idxs {
                let old = old_row.as_deref().filter(|_| old_is_live_indexed);
                idx.replace_row(&entry.schema, &key, old, &row_buf, lsn)?;
            }
            drop(applying);
            if superseded && !self.txn_mgr.has_snapshots() {
                self.version_store.drop_version(table_id, &key, txn_id);
            }
        }
        self.collect_old_versions();
        self.maybe_auto_checkpoint();
        Ok(())
    }

    /// High-speed transactional batch upsert (all rows committed atomically in 1 WAL Group Commit
    /// with ZERO per-row heap allocations and cached rightmost-leaf B+Tree bulk insert).
    pub fn insert_batch_i64(&self, table_id: TableId, rows: &[(i64, Vec<Value>)]) -> Result<()> {
        let _op = self.ops.enter();
        self.insert_batch_i64_inner(table_id, rows, true)
    }

    /// Atomic multi-row strict INSERT: rejects intra-batch OR existing live PK collisions with
    /// `DovetailError::DuplicateKey` (SQLSTATE `23505`) BEFORE writing WAL, B+Tree, or indexes.
    pub fn insert_batch_i64_strict(&self, table_id: TableId, rows: &[(i64, Vec<Value>)]) -> Result<()> {
        let _op = self.ops.enter();
        self.insert_batch_i64_inner(table_id, rows, false)
    }

    fn insert_batch_i64_inner(
        &self,
        table_id: TableId,
        rows: &[(i64, Vec<Value>)],
        allow_overwrite: bool,
    ) -> Result<()> {
        self.ensure_writable()?;
        if rows.is_empty() {
            return Ok(());
        }
        let (entry, _writing) = self.table_to_write(table_id)?;

        // 1. Strict mode: detect intra-batch duplicate PKs (O(N) zero-alloc fast check for monotonic batches!)
        let mut min_pk = rows[0].0;
        if !allow_overwrite && rows.len() > 1 {
            let mut monotonic = true;
            for w in rows.windows(2) {
                if w[1].0 <= w[0].0 {
                    monotonic = false;
                    break;
                }
            }
            if !monotonic {
                let mut seen: std::collections::HashSet<i64> =
                    std::collections::HashSet::with_capacity(rows.len());
                for (pk, _) in rows {
                    if *pk < min_pk {
                        min_pk = *pk;
                    }
                    if !seen.insert(*pk) {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
            }
        }

        let _key_changes = begin_key_changes(&entry);
        let _index_change = (!entry.indexes.is_empty())
            .then(|| {
                let keys = rows.iter().map(|(pk, _)| encode_i64_key(*pk)).collect();
                self.version_store.begin_index_change(table_id, keys)
            });
        let txn_id = self.txn_mgr.reserve_txn_id();


        // 2. Strict mode: hold exclusive row locks on ALL batch keys across PK check + WAL + B+Tree insert!
        //    So must every batch that changes unique keys.
        self.wait_for_checkpoint();
        let mut locks = HeldLocks::new(&self.lock_mgr, txn_id);
        let has_unique_index = entry.has_unique_index();
        if !allow_overwrite || has_unique_index {
            locks.keys.reserve(rows.len());
            for (pk, _) in rows {
                locks.lock_row(table_id, encode_i64_key(*pk))?;
            }
        }

        // 3. Strict mode: verify NO key already has a live row in the B+Tree BEFORE touching WAL!
        //    O(1) fast path when `min_pk` is strictly after the rightmost key in the B+Tree!
        if !allow_overwrite {
            let min_key = encode_i64_key(min_pk);
            if !entry.tree.is_strictly_after_max(&min_key)? {
                let vis = self.txn_mgr.visibility_guard();
                for (pk, _) in rows {
                    let key = encode_i64_key(*pk);
                    if let Some(old_b) = entry.tree.get(&key)? {
                        if let Some((old_xmin, old_xmax)) = dovetail_storage::row_xmin_xmax(&old_b) {
                            if vis.is_live_for_insert(old_xmin, old_xmax, txn_id) {
                                return Err(DovetailError::DuplicateKey);
                            }
                        } else {
                            return Err(DovetailError::DuplicateKey);
                        }
                    }
                }
            }
        }

        let est_row_size = entry.schema.payload_arena_offset + 48;
        let mut row_arena = Vec::with_capacity(rows.len() * est_row_size);
        let mut row_spans: Vec<([u8; 8], usize, usize)> = Vec::with_capacity(rows.len());
        let mut scratch = Vec::with_capacity(est_row_size);

        for (pk, vals) in rows {
            let key = encode_i64_key(*pk);
            encode_row(&entry.schema, txn_id, 0, vals, &mut scratch)?;
            let start = row_arena.len();
            row_arena.extend_from_slice(&scratch);
            let end = row_arena.len();
            row_spans.push((key, start, end));
        }

        for index in &entry.indexes {
            row_spans.iter().try_for_each(|(_, s, e)| index.check_row(&entry.schema, &row_arena[*s..*e]))?;
        }
        if has_unique_index {
            let new_rows = row_spans.iter().map(|(k, s, e)| (k, &row_arena[*s..*e]));
            self.lock_unique_keys_of_batch(&entry, new_rows, &mut locks)?;
        }

        self.log_json_keys()?;

        {
            let _ckpt_guard = self.checkpoint_gate.read().unwrap();
            const WAL_BATCH_CHUNK: usize = 4096;
            let rec_count = (row_spans.len() + WAL_BATCH_CHUNK - 1) / WAL_BATCH_CHUNK;
            let lsn = self.wal.commit_streaming_batch(
                txn_id,
                rec_count,
                |first_lsn, out| {
                    out.reserve(row_arena.len() + row_spans.len() * 14 + rec_count * 64 + 64);
                    let mut cur_lsn = first_lsn;
                    let mut prev_lsn = 0u64;
                    for chunk in row_spans.chunks(WAL_BATCH_CHUNK) {
                        dovetail_wal::WalRecord::encode_batch_ops_into(
                            cur_lsn,
                            txn_id,
                            prev_lsn,
                            out,
                            |w| {
                                for (key, start, end) in chunk {
                                    w.put_row(table_id, key, &row_arena[*start..*end]);
                                }
                            },
                        );
                        prev_lsn = cur_lsn;
                        cur_lsn += 1;
                    }
                    Ok(())
                },
            )?;
            let _applying = self.txn_mgr.apply_reserved(txn_id);

            // Capture any overwritten rows/tombstones. A strict insert overwrites tombstones at most.
            let idxs: Vec<Arc<JsonIndex>> =
                entry.indexes.clone();
            let mut overwritten_old: Vec<([u8; 8], Vec<u8>)> = Vec::new();
            let min_key = row_spans.iter().map(|(k, _, _)| *k).min().unwrap_or_default();
            if (allow_overwrite || !idxs.is_empty() || self.txn_mgr.has_snapshots())
                && !entry.tree.is_strictly_after_max(&min_key)?
            {
                for (k, _, _) in &row_spans {
                    if let Some(old_b) = entry.tree.get(k)? {
                        self.keep_superseded_row(table_id, k, &old_b, txn_id);
                        if !idxs.is_empty() {
                            overwritten_old.push((*k, old_b));
                        }
                    }
                }
            }

            entry.tree.insert_batch(
                row_spans
                    .iter()
                    .map(|(k, s, e)| (k.as_slice(), &row_arena[*s..*e])),
                lsn,
                true,
            )?;

            // Batch-maintain secondary Scalar / JSON Expression / GIN indexes (skipping dead tombstones!)
            for idx in idxs {
                for (k, old_b) in &overwritten_old {
                    let old_is_live = dovetail_storage::row_xmin_xmax(old_b)
                        .map_or(true, |(_, xmax)| xmax == 0);
                    if old_is_live {
                        idx.unindex_row(&entry.schema, k, old_b, lsn)?;
                    }
                }
                idx.index_batch(
                    &entry.schema,
                    row_spans
                        .iter()
                        .map(|(k, s, e)| (k, &row_arena[*s..*e])),
                    lsn,
                )?;
            }
        }
        drop(locks);
        self.collect_old_versions();
        self.maybe_auto_checkpoint();
        Ok(())
    }

    /// Durable single-row autocommit delete by i64 primary key.
    pub fn delete_row_i64(&self, table_id: TableId, pk: i64) -> Result<bool> {
        let _op = self.ops.enter();
        self.ensure_writable()?;
        let (entry, _writing) = self.table_to_write(table_id)?;
        let key = encode_i64_key(pk);
        let _index_change = (!entry.indexes.is_empty())
            .then(|| self.version_store.begin_index_change(table_id, vec![key]));
        let _key_changes = begin_key_changes(&entry);
        let txn_id = self.txn_mgr.reserve_txn_id();

        // Acquire exclusive row lock BEFORE deleting -> prevents lost deletes & resurrection races!
        self.wait_for_checkpoint();
        let mut locks = HeldLocks::new(&self.lock_mgr, txn_id);
        locks.lock_row(table_id, key)?;

        let deleted = {
            let _ckpt_guard = self.checkpoint_gate.read().unwrap();
            let idxs: Vec<Arc<JsonIndex>> =
                entry.indexes.clone();
            let old_row = entry.tree.get(&key)?;
            let is_live = match old_row.as_deref() {
                Some(old_b) => match dovetail_storage::row_xmin_xmax(old_b) {
                    Some((xmin, xmax)) => {
                        let vis = self.txn_mgr.visibility_guard();
                        vis.is_live_for_insert(xmin, xmax, txn_id)
                    }
                    None => true,
                },
                None => false,
            };
            if !is_live {
                false
            } else {
                if entry.has_unique_index() {
                    let old = old_row.as_deref();
                    self.lock_unique_keys(&entry, &key, old, None, txn_id, None, |lock, shard| {
                        locks.add(lock, shard)
                    })?;
                }
                let lsn = self.wal.append_batch_and_commit(
                    txn_id,
                    &[WalPayload::DeleteRow {
                        table_id,
                        key: key.to_vec(),
                    }],
                )?;
                let applying = self.txn_mgr.apply_reserved(txn_id);

                if let Some(ref old_b) = old_row {
                    self.keep_superseded_row(table_id, &key, old_b, txn_id);
                    // Stamp tombstone in B+Tree so that scans look for the old version, and concurrent
                    // writers detect the delete via First-Committer-Wins instead of resurrecting the row!
                    let tombstoned = dovetail_storage::tombstone_row_bytes(old_b, txn_id);
                    entry.tree.insert(&key, &tombstoned, lsn, true)?;
                    for idx in idxs {
                        idx.unindex_row(&entry.schema, &key, old_b, lsn)?;
                    }
                }
                drop(applying);
                if !self.txn_mgr.has_snapshots() {
                    let _ = entry.tree.delete(&key, lsn)?;
                    self.version_store.drop_version(table_id, &key, txn_id);
                }
                true
            }
        };
        self.collect_old_versions();
        self.maybe_auto_checkpoint();
        Ok(deleted)
    }

    /// High-throughput atomic batch delete by primary key: 1 streaming WAL commit + 1 `BTree::delete_batch_8`.
    pub fn delete_batch_i64(&self, table_id: TableId, pks: &[i64]) -> Result<usize> {
        let _op = self.ops.enter();
        self.ensure_writable()?;
        if pks.is_empty() {
            return Ok(0);
        }
        let (entry, _writing) = self.table_to_write(table_id)?;
        let _key_changes = begin_key_changes(&entry);
        let _index_change = (!entry.indexes.is_empty())
            .then(|| {
                let keys = pks.iter().map(|&pk| encode_i64_key(pk)).collect();
                self.version_store.begin_index_change(table_id, keys)
            });
        let txn_id = self.txn_mgr.reserve_txn_id();
        let keys: Vec<[u8; 8]> = pks.iter().map(|&pk| encode_i64_key(pk)).collect();

        self.wait_for_checkpoint();
        let mut locks = HeldLocks::new(&self.lock_mgr, txn_id);
        locks.keys.reserve(keys.len());
        for &key in &keys {
            locks.lock_row(table_id, key)?;
        }
        if entry.has_unique_index() {
            for key in &keys {
                let old_row = entry.tree.get(key)?;
                self.lock_unique_keys(&entry, key, old_row.as_deref(), None, txn_id, None, |lock, shard| {
                    locks.add(lock, shard)
                })?;
            }
        }

        let deleted = {
            let _ckpt_guard = self.checkpoint_gate.read().unwrap();
            const WAL_BATCH_CHUNK: usize = 4096;
            let rec_count = (keys.len() + WAL_BATCH_CHUNK - 1) / WAL_BATCH_CHUNK;
            let lsn = self.wal.commit_streaming_batch(
                txn_id,
                rec_count,
                |first_lsn, out| {
                    out.reserve(keys.len() * 10 + rec_count * 64 + 64);
                    let mut cur_lsn = first_lsn;
                    let mut prev_lsn = 0u64;
                    for chunk in keys.chunks(WAL_BATCH_CHUNK) {
                        dovetail_wal::WalRecord::encode_batch_ops_into(
                            cur_lsn,
                            txn_id,
                            prev_lsn,
                            out,
                            |w| {
                                for key in chunk {
                                    w.delete_row(table_id, key);
                                }
                            },
                        );
                        prev_lsn = cur_lsn;
                        cur_lsn += 1;
                    }
                    Ok(())
                },
            )?;
            let applying = self.txn_mgr.apply_reserved(txn_id);

            let idxs: Vec<Arc<JsonIndex>> =
                entry.indexes.clone();
            let mut count = 0usize;
            for k in &keys {
                let old_row = entry.tree.get(k)?;
                // Rows deleted earlier, or listed twice, are not deleted again.
                let is_live = |b: &Vec<u8>| row_xmin_xmax(b).map_or(true, |(_, xmax)| xmax == 0);
                let Some(old_b) = old_row.filter(is_live) else {
                    continue;
                };
                self.keep_superseded_row(table_id, k, &old_b, txn_id);
                let tombstoned = dovetail_storage::tombstone_row_bytes(&old_b, txn_id);
                entry.tree.insert(k, &tombstoned, lsn, true)?;
                for idx in &idxs {
                    idx.unindex_row(&entry.schema, k, &old_b, lsn)?;
                }
                count += 1;
            }
            drop(applying);
            if !self.txn_mgr.has_snapshots() {
                entry.tree.delete_batch_8(&keys, lsn)?;
            }
            count
        };
        drop(locks);
        self.collect_old_versions();
        self.maybe_auto_checkpoint();
        Ok(deleted)
    }

    /// The version of a row that `snapshot` sees, as encoded bytes.
    pub(crate) fn row_bytes_at_snapshot(
        &self,
        entry: &TableEntry,
        key: &[u8],
        snapshot: &Snapshot,
    ) -> Result<Option<Vec<u8>>> {
        loop {
            let rollbacks = self.version_store.rollbacks();
            let current = {
                let vis = self.txn_mgr.visibility_guard();
                entry.tree.get_with(key, |bytes| {
                    let (xmin, xmax) = row_xmin_xmax(bytes)?;
                    vis.is_visible(xmin, xmax, snapshot).then(|| bytes.to_vec())
                })?
            };
            if let Some(Some(bytes)) = current {
                return Ok(Some(bytes));
            }
            let tid = entry.schema.table_id;
            let old = self.version_store.find_visible(tid, key, snapshot, &self.txn_mgr)?;
            // A rollback puts the old version back into the tree and then removes it from the store.
            // If one did so between the two lookups, both missed it.
            if old.is_some() || self.version_store.rollbacks() == rollbacks {
                return Ok(old);
            }
        }
    }

    /// The version that `snapshot` sees of a row whose version in the tree was not visible during a
    /// scan. It is usually in the version store, but a rollback may have put it back into the tree.
    pub(crate) fn find_older_version(
        &self,
        entry: &TableEntry,
        key: &[u8],
        snapshot: &Snapshot,
    ) -> Result<Option<Vec<u8>>> {
        let tid = entry.schema.table_id;
        match self.version_store.find_visible(tid, key, snapshot, &self.txn_mgr)? {
            Some(old) => Ok(Some(old)),
            None => self.row_bytes_at_snapshot(entry, key, snapshot),
        }
    }

    /// Calls `f` with the key and the version that `snapshot` sees of every row, in no fixed order.
    pub(crate) fn scan_visible_rows(
        &self,
        entry: &TableEntry,
        snapshot: &Snapshot,
        mut f: impl FnMut(&[u8], &RowView<'_>),
    ) -> Result<()> {
        let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
        {
            let vis = self.txn_mgr.visibility_guard();
            entry.tree.scan_range(None, None, |k, bytes| {
                if let Ok(view) = RowView::new(bytes, &entry.schema) {
                    if vis.is_visible(view.xmin(), view.xmax(), snapshot) {
                        f(k, &view);
                    } else if vis.may_have_older_version(view.xmin(), snapshot) {
                        fallback_keys.push(k.to_vec());
                    }
                }
                true
            })?;
        }
        for k in fallback_keys {
            if let Some(old_bytes) = self.find_older_version(entry, &k, snapshot)? {
                f(&k, &RowView::new(&old_bytes, &entry.schema)?);
            }
        }
        Ok(())
    }

    /// Runs `lookup` on the current keys of `index` and on those of the old row versions.
    ///
    /// A row in the result may only match in a version that `snapshot` does not see. Callers must
    /// therefore check the condition again on the version it sees, at least for the rows in
    /// `IndexCandidates::changed`.
    pub(crate) fn index_candidates(
        &self,
        entry: &TableEntry,
        index: &JsonIndex,
        lookup: impl FnMut(IndexKeys<'_>) -> Result<Vec<i64>>,
    ) -> Result<IndexCandidates> {
        let mut changed = HashSet::new();
        let pks = self.find_candidates(entry, index, lookup, Some(&mut changed))?;
        Ok(IndexCandidates { pks, changed })
    }

    /// Like `index_candidates`, for callers that check the condition on every row as `snapshot` sees it.
    pub(crate) fn unchecked_candidates(
        &self,
        entry: &TableEntry,
        index: &JsonIndex,
        snapshot: &Snapshot,
        mut lookup: impl FnMut(IndexKeys<'_>) -> Result<Vec<i64>>,
    ) -> Result<Vec<i64>> {
        if let Some(settled) = index.settled_keys(snapshot, &self.txn_mgr) {
            let pks = lookup(index.current_keys())?;
            if index.keys_unchanged(settled) {
                return Ok(pks);
            }
        }
        self.find_candidates(entry, index, lookup, None)
    }

    fn find_candidates(
        &self,
        entry: &TableEntry,
        index: &JsonIndex,
        mut lookup: impl FnMut(IndexKeys<'_>) -> Result<Vec<i64>>,
        mut changed: Option<&mut HashSet<i64>>,
    ) -> Result<Vec<i64>> {
        let tid = entry.schema.table_id;
        let mut pks: Vec<i64> = Vec::new();
        loop {
            let rollbacks = self.version_store.rollbacks();
            let mut extra: Vec<i64> = Vec::new();
            // Changes may end or begin during the lookup, so collect them before and after it.
            self.version_store
                .for_each_index_change(tid, |k| extra.push(decode_i64_key(k)));
            let found = lookup(index.current_keys())?;
            self.version_store
                .for_each_index_change(tid, |k| extra.push(decode_i64_key(k)));
            if !self.version_store.is_empty() {
                extra.extend(lookup(index.old_keys(&self.version_store, &entry.schema)?.keys())?);
                if let Some(changed) = changed.as_deref_mut() {
                    let keys = found.iter().map(|pk| encode_i64_key(*pk));
                    self.version_store.for_each_with_versions(tid, keys, |k| {
                        changed.insert(decode_i64_key(&k));
                    });
                }
            }
            if let Some(changed) = changed.as_deref_mut() {
                changed.extend(&extra);
            }
            if pks.is_empty() {
                pks = found;
            } else {
                extra.extend(found);
            }
            if !extra.is_empty() {
                let mut known: HashSet<i64> = pks.iter().copied().collect();
                pks.extend(extra.into_iter().filter(|pk| known.insert(*pk)));
            }
            if self.version_store.rollbacks() == rollbacks {
                return Ok(pks);
            }
            // They may have been found by what is no longer in the index.
            if let Some(changed) = changed.as_deref_mut() {
                changed.extend(&pks);
            }
        }
    }

    /// `Some` if every index entry belongs to a row that `snapshot` sees. If the value is the same
    /// before and after reading an index, that was true all along.
    pub(crate) fn settled_indexes(&self, snapshot: &Snapshot) -> Option<dovetail_common::TxnId> {
        let next_txn = self.txn_mgr.next_txn_id_hint();
        if self.txn_mgr.has_active_txns() || self.version_store.has_index_changes() {
            return None;
        }
        if !self.version_store.is_empty() {
            self.collect_old_versions();
        }
        let settled = self.version_store.is_empty()
            && self.txn_mgr.current_commit_ts() == snapshot.read_ts;
        settled.then_some(next_txn)
    }

    /// Reads a single row outside a transaction without the cost of registering a snapshot.
    ///
    /// If the row changed after the snapshot was taken, the version it sees may be gone and the row
    /// looks missing. In that case the read is repeated with a registered snapshot.
    pub(crate) fn read_one_row<R>(
        &self,
        read: impl Fn(&Snapshot) -> Result<R>,
        is_missing: impl Fn(&R) -> bool,
    ) -> Result<R> {
        let snap = self.txn_mgr.read_only_snapshot();
        let result = read(&snap)?;
        if !is_missing(&result) || self.txn_mgr.current_commit_ts() == snap.read_ts {
            return Ok(result);
        }
        read(&self.txn_mgr.read_snapshot())
    }

    /// Reads the version of a row that `snapshot` sees.
    pub(crate) fn read_row<R>(
        &self,
        entry: &TableEntry,
        key: &Key,
        snapshot: &Snapshot,
        read: impl Fn(&RowView<'_>) -> R,
    ) -> Result<Option<R>> {
        let current = {
            let vis = self.txn_mgr.visibility_guard();
            entry.tree.get_with(key, |bytes| {
                let view = RowView::new(bytes, &entry.schema).ok()?;
                vis.is_visible(view.xmin(), view.xmax(), snapshot).then(|| read(&view))
            })?
        };
        if let Some(Some(result)) = current {
            return Ok(Some(result));
        }
        match self.find_older_version(entry, key, snapshot)? {
            Some(old) => Ok(Some(read(&RowView::new(&old, &entry.schema)?))),
            None => Ok(None),
        }
    }

    /// Reads a row that everybody sees now.
    pub fn get_row_i64(&self, table_id: TableId, pk: i64) -> Result<Option<Vec<Value>>> {
        let _op = self.ops.enter();
        let entry = self.get_table(table_id)?;
        self.read_one_row(|snap| self.read_row(&entry, &encode_i64_key(pk), snap, |row| row.decode_all()), Option::is_none)
    }

    /// Reads one integer column of a row.
    pub fn fast_get_i64_col(&self, table_id: TableId, pk: i64, col_idx: usize) -> Result<Option<i64>> {
        let _op = self.ops.enter();
        let entry = self.get_table(table_id)?;
        let key = encode_i64_key(pk);
        self.read_one_row(|snap| self.fast_get_at_snapshot(&entry, &key, col_idx, snap), Option::is_none)
    }

    pub(crate) fn fast_get_at_snapshot(&self, entry: &TableEntry, key: &Key, column: usize, snapshot: &Snapshot) -> Result<Option<i64>> {
        Ok(self.read_row(entry, key, snapshot, |view| view.get_i64(column))?.flatten())
    }

    /// The number of rows with `filter_col > min_exclusive` and the sum of `sum_col` over them.
    pub fn scan_filter_sum_i64(
        &self,
        table_id: TableId,
        filter_col: usize,
        min_exclusive: i64,
        sum_col: usize,
    ) -> Result<(u64, i64)> {
        let _op = self.ops.enter();
        let entry = self.get_table(table_id)?;
        self.filter_sum_at_snapshot(&entry, filter_col, min_exclusive, sum_col, &self.txn_mgr.read_snapshot())
    }

    pub(crate) fn filter_sum_at_snapshot(
        &self,
        entry: &TableEntry,
        filter_col: usize,
        min_exclusive: i64,
        sum_col: usize,
        snapshot: &Snapshot,
    ) -> Result<(u64, i64)> {
        let (mut count, mut sum) = (0u64, Some(0i64));
        self.scan_visible_rows(entry, snapshot, |_, view| {
            if view.get_i64(filter_col).is_some_and(|n| n > min_exclusive) {
                count += 1;
                sum = sum.and_then(|sum| sum.checked_add(view.get_i64(sum_col).unwrap_or(0)));
            }
        })?;
        let sum = sum.ok_or_else(|| DovetailError::sql("22003", "bigint out of range"))?;
        Ok((count, sum))
    }
}
