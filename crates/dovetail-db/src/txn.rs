use std::sync::Arc;

use dovetail_common::{DovetailError, Result, TableId, TxnId, Value};
use dovetail_storage::{
    encode_i64_key, encode_row, row_xmin_xmax, tombstone_row_bytes, RowView,
};
use dovetail_txn::Snapshot;
use dovetail_wal::WalRecord;

use crate::{Database, TableEntry};

const TXN_WAL_BATCH_CHUNK: usize = 4096;

enum UndoEntry {
    /// Key did not exist in B+Tree before this transaction; rollback deletes it.
    DeleteInserted { table_id: TableId, key: [u8; 8] },
    /// Key existed in B+Tree before this transaction; rollback restores `prev_bytes` and pops VersionStore entry.
    RestorePrevious {
        table_id: TableId,
        key: [u8; 8],
        prev_bytes: Arc<[u8]>,
        pushed_to_version_store: bool,
    },
}

struct TxnWalEntry {
    table_id: TableId,
    key: [u8; 8],
    start: usize,
    end: usize,
    is_delete: bool,
}

/// Explicit ACID Snapshot-Isolation Transaction (`BEGIN / COMMIT / ROLLBACK`).
///
/// - Readers never block writers and writers never block readers.
/// - First-Committer-Wins write-write conflict detection (zero deadlocks).
/// - Buffered physiological WAL flushed atomically via Group Commit on `commit()`.
/// - Automatically rolls back on `Drop` if not explicitly committed!
pub struct Transaction<'a> {
    db: &'a Database,
    snapshot: Snapshot,
    locked_keys: Vec<(TableId, [u8; 8])>,
    locked_shard_mask: u64,
    undo_log: Vec<UndoEntry>,
    wal_entries: Vec<TxnWalEntry>,
    wal_arena: Vec<u8>,
    scratch_row_buf: Vec<u8>,
    has_written: bool,
    finished: bool,
}

impl<'a> Transaction<'a> {
    pub(crate) fn new(db: &'a Database, snapshot: Snapshot) -> Self {
        Self {
            db,
            snapshot,
            locked_keys: Vec::new(),
            locked_shard_mask: 0,
            undo_log: Vec::new(),
            wal_entries: Vec::new(),
            wal_arena: Vec::new(),
            scratch_row_buf: Vec::new(),
            has_written: false,
            finished: false,
        }
    }

    #[inline]
    pub fn txn_id(&self) -> TxnId {
        self.snapshot.txn_id
    }

    #[inline]
    pub fn read_ts(&self) -> u64 {
        self.snapshot.read_ts
    }

    #[inline]
    pub(crate) fn snapshot(&self) -> Snapshot {
        self.snapshot
    }

    fn ensure_active(&self) -> Result<()> {
        if self.finished {
            Err(DovetailError::TxnAborted(
                "Transaction has already been committed or rolled back".into(),
            ))
        } else {
            Ok(())
        }
    }

    /// Inserts or updates a row inside this transaction under Snapshot Isolation.
    pub fn put_row_i64(&mut self, table_id: TableId, pk: i64, values: &[Value]) -> Result<()> {
        let _op = self.db.ops.enter();
        let entry = self.db.get_table(table_id)?;
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        self.write_row_i64_entry(table_id, &entry, has_indexes, pk, values, true)
    }

    /// Inserts or updates a row using a pre-fetched `TableEntry` (avoids per-row catalog RwLock).
    pub(crate) fn put_row_i64_entry(
        &mut self,
        table_id: TableId,
        entry: &TableEntry,
        has_indexes: bool,
        pk: i64,
        values: &[Value],
    ) -> Result<()> {
        self.write_row_i64_entry(table_id, entry, has_indexes, pk, values, true)
    }

    /// Strict INSERT inside this transaction: rejects live duplicate PK with `DovetailError::DuplicateKey`.
    pub(crate) fn insert_row_i64_strict(
        &mut self,
        table_id: TableId,
        pk: i64,
        values: &[Value],
    ) -> Result<()> {
        let _op = self.db.ops.enter();
        let entry = self.db.get_table(table_id)?;
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        self.write_row_i64_entry(table_id, &entry, has_indexes, pk, values, false)
    }

    /// Releases the locks taken since the transaction held `count` of them.
    fn unlock_since(&mut self, count: usize) {
        for (table_id, key) in self.locked_keys.drain(count..) {
            self.db.lock_mgr.unlock_one_8(table_id, key, self.snapshot.txn_id);
        }
    }

    /// `Database::lock_unique_keys` for a change of this transaction.
    fn lock_unique_keys(
        &mut self,
        entry: &TableEntry,
        key: &[u8; 8],
        old_row: Option<&[u8]>,
        new_row: Option<&[u8]>,
    ) -> Result<()> {
        let txn_id = self.snapshot.txn_id;
        self.db.lock_unique_keys(entry, key, old_row, new_row, txn_id, |lock, shard| {
            self.locked_keys.push(lock);
            self.locked_shard_mask |= 1u64 << shard;
        })
    }

    fn write_row_i64_entry(
        &mut self,
        table_id: TableId,
        entry: &TableEntry,
        has_indexes: bool,
        pk: i64,
        values: &[Value],
        allow_overwrite: bool,
    ) -> Result<()> {
        self.ensure_active()?;
        self.db.ensure_writable()?;
        let key = encode_i64_key(pk);

        // Acquire fine-grained exclusive row lock (fails fast on conflict with another active writer).
        let locks_before = self.locked_keys.len();
        if !self.has_written {
            self.db.wait_for_checkpoint();
        }
        let newly_locked = self
            .db
            .lock_mgr
            .try_lock_8(table_id, key, self.snapshot.txn_id)?;
        if let Some(shard) = newly_locked {
            self.locked_keys.push((table_id, key));
            self.locked_shard_mask |= 1u64 << shard;
        }

        // Encode new version into reusable scratch buffer (ZERO per-row heap allocation!).
        if let Err(e) = encode_row(
            &entry.schema,
            self.snapshot.txn_id,
            0,
            values,
            &mut self.scratch_row_buf,
        ) {
            self.unlock_since(locks_before);
            return Err(e);
        }

        if !self.has_written {
            self.has_written = true;
            self.db.begin_write_txn();
        }

        if has_indexes && entry.has_unique_index() {
            let new_row = std::mem::take(&mut self.scratch_row_buf);
            let locked = entry.tree.get(&key).and_then(|old_row| {
                self.lock_unique_keys(entry, &key, old_row.as_deref(), Some(&new_row))
            });
            self.scratch_row_buf = new_row;
            if let Err(e) = locked {
                self.unlock_since(locks_before);
                return Err(e);
            }
        }

        let cur_lsn = self.db.wal.current_lsn();
        let snap = self.snapshot;
        let db = self.db;
        let mut kept: Option<Arc<[u8]>> = None;
        let vis = db.txn_mgr.visibility_guard();
        let prev_res = entry
            .tree
            .upsert_checked(&key, &self.scratch_row_buf, cur_lsn, |prev_bytes| {
                if let Some((prev_xmin, prev_xmax)) = row_xmin_xmax(prev_bytes) {
                    if !allow_overwrite
                        && vis.is_live_for_insert(prev_xmin, prev_xmax, snap.txn_id)
                    {
                        return Err(DovetailError::DuplicateKey);
                    }
                    if vis.has_write_conflict(prev_xmin, &snap)
                        || (prev_xmax != 0 && vis.has_write_conflict(prev_xmax, &snap))
                    {
                        return Err(DovetailError::TxnAborted(
                            "Snapshot Isolation write-write conflict (First-Committer-Wins)".into(),
                        ));
                    }
                    if kept.is_none() && prev_xmin != snap.txn_id {
                        if prev_xmax == 0 {
                            let old_row: Arc<[u8]> = prev_bytes.into();
                            db.version_store.push_old_version(
                                table_id,
                                &key,
                                prev_xmin,
                                snap.txn_id,
                                old_row.clone(),
                            );
                            kept = Some(old_row);
                        } else if prev_xmax != snap.txn_id && db.txn_mgr.active_txn_count() > 1 {
                            db.version_store.push_old_version(
                                table_id,
                                &key,
                                prev_xmin,
                                prev_xmax,
                                prev_bytes,
                            );
                        }
                    }
                } else if !allow_overwrite {
                    return Err(DovetailError::DuplicateKey);
                }
                Ok(kept.clone().unwrap_or_else(|| prev_bytes.into()))
            });
        drop(vis);

        let prev_opt = match prev_res {
            Ok(p) => p,
            Err(e) => {
                self.unlock_since(locks_before);
                return Err(e);
            }
        };

        // Maintain secondary indexes live (restored on rollback!); skip unindexing dead tombstones.
        if has_indexes {
            let prev_is_live_indexed = prev_opt
                .as_deref()
                .and_then(row_xmin_xmax)
                .map_or(prev_opt.is_some(), |(_, xmax)| xmax == 0);
            let idxs = entry
                .json_indexes
                .read()
                .unwrap()
                .values()
                .cloned()
                .collect::<Vec<_>>();
            for idx in idxs {
                let old_row = prev_opt.as_deref().filter(|_| prev_is_live_indexed);
                idx.replace_row(&entry.schema, &key, old_row, &self.scratch_row_buf, cur_lsn)?;
            }
        }

        if let Some(prev_bytes) = prev_opt {
            self.undo_log.push(UndoEntry::RestorePrevious {
                table_id,
                key,
                pushed_to_version_store: kept.is_some(),
                prev_bytes,
            });
        } else {
            self.undo_log
                .push(UndoEntry::DeleteInserted { table_id, key });
        }

        let start = self.wal_arena.len();
        self.wal_arena.extend_from_slice(&self.scratch_row_buf);
        let end = self.wal_arena.len();
        self.wal_entries.push(TxnWalEntry {
            table_id,
            key,
            start,
            end,
            is_delete: false,
        });
        Ok(())
    }

    /// Logically deletes a row inside this transaction (marks xmax = txn_id so older snapshots still see it).
    pub fn delete_row_i64(&mut self, table_id: TableId, pk: i64) -> Result<bool> {
        let _op = self.db.ops.enter();
        let entry = self.db.get_table(table_id)?;
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        self.delete_row_i64_entry(table_id, &entry, has_indexes, pk)
    }

    pub(crate) fn delete_row_i64_entry(
        &mut self,
        table_id: TableId,
        entry: &TableEntry,
        has_indexes: bool,
        pk: i64,
    ) -> Result<bool> {
        self.ensure_active()?;
        self.db.ensure_writable()?;
        let key = encode_i64_key(pk);

        let locks_before = self.locked_keys.len();
        if !self.has_written {
            self.db.wait_for_checkpoint();
        }
        let newly_locked = self
            .db
            .lock_mgr
            .try_lock_8(table_id, key, self.snapshot.txn_id)?;
        if let Some(shard) = newly_locked {
            self.locked_keys.push((table_id, key));
            self.locked_shard_mask |= 1u64 << shard;
        }

        let existing = match entry.tree.get_with(&key, |row| Arc::<[u8]>::from(row))? {
            Some(b) => b,
            None => {
                if newly_locked.is_some() {
                    self.db
                        .lock_mgr
                        .unlock_one_8(table_id, key, self.snapshot.txn_id);
                    self.locked_keys.pop();
                }
                return Ok(false);
            }
        };
        let Some((prev_xmin, prev_xmax)) = row_xmin_xmax(&existing) else {
            if newly_locked.is_some() {
                self.db
                    .lock_mgr
                    .unlock_one_8(table_id, key, self.snapshot.txn_id);
                self.locked_keys.pop();
            }
            return Ok(false);
        };
        {
            let vis = self.db.txn_mgr.visibility_guard();
            if vis.has_write_conflict(prev_xmin, &self.snapshot)
                || (prev_xmax != 0 && vis.has_write_conflict(prev_xmax, &self.snapshot))
            {
                drop(vis);
                if newly_locked.is_some() {
                    self.db
                        .lock_mgr
                        .unlock_one_8(table_id, key, self.snapshot.txn_id);
                    self.locked_keys.pop();
                }
                return Err(DovetailError::TxnAborted(
                    "Snapshot Isolation write-write conflict on DELETE".into(),
                ));
            }
            // If already invisibly deleted before our snapshot, nothing to delete.
            if !vis.is_visible(prev_xmin, prev_xmax, &self.snapshot) {
                drop(vis);
                if newly_locked.is_some() {
                    self.db
                        .lock_mgr
                        .unlock_one_8(table_id, key, self.snapshot.txn_id);
                    self.locked_keys.pop();
                }
                return Ok(false);
            }
        }

        if has_indexes && entry.has_unique_index() {
            if let Err(e) = self.lock_unique_keys(entry, &key, Some(&existing), None) {
                self.unlock_since(locks_before);
                return Err(e);
            }
        }

        // Mark tombstone by stamping xmax = self.snapshot.txn_id (older snapshots still see it!)
        let tombstoned = tombstone_row_bytes(&existing, self.snapshot.txn_id);

        if !self.has_written {
            self.has_written = true;
            self.db.begin_write_txn();
        }
        let cur_lsn = self.db.wal.current_lsn();
        // Indexes no longer return the row, and a later insert of the same key replaces it.
        let keep_old_version = prev_xmin != self.snapshot.txn_id;
        if keep_old_version {
            self.db.version_store.push_old_version(
                table_id,
                &key,
                prev_xmin,
                self.snapshot.txn_id,
                existing.clone(),
            );
        }
        entry.tree.insert(&key, &tombstoned, cur_lsn, true)?;
        if has_indexes {
            let idxs = entry
                .json_indexes
                .read()
                .unwrap()
                .values()
                .cloned()
                .collect::<Vec<_>>();
            for idx in idxs {
                idx.unindex_row(&entry.schema, &key, &existing, cur_lsn)?;
            }
        }
        self.undo_log.push(UndoEntry::RestorePrevious {
            table_id,
            key,
            prev_bytes: existing,
            pushed_to_version_store: keep_old_version,
        });
        self.wal_entries.push(TxnWalEntry {
            table_id,
            key,
            start: 0,
            end: 0,
            is_delete: true,
        });
        Ok(true)
    }

    /// Snapshot-consistent point lookup returning decoded values.
    pub fn get_row_i64(&self, table_id: TableId, pk: i64) -> Result<Option<Vec<Value>>> {
        let _op = self.db.ops.enter();
        self.ensure_active()?;
        self.db
            .get_row_i64_at_snapshot(table_id, pk, &self.snapshot)
    }

    /// Snapshot-consistent zero-copy OLTP Fast-Path lookup for a single i64 column.
    pub fn fast_get_i64_col(
        &self,
        table_id: TableId,
        pk: i64,
        col_idx: usize,
    ) -> Result<Option<i64>> {
        let _op = self.db.ops.enter();
        self.ensure_active()?;
        self.db
            .fast_get_i64_col_at_snapshot(table_id, pk, col_idx, &self.snapshot)
    }

    /// Snapshot-consistent full table scan with filter + sum aggregation.
    pub fn scan_filter_sum_i64(
        &self,
        table_id: TableId,
        filter_col: usize,
        min_exclusive: i64,
        sum_col: usize,
    ) -> Result<(u64, i64)> {
        let _op = self.db.ops.enter();
        self.ensure_active()?;
        self.db.scan_filter_sum_i64_at_snapshot(
            table_id,
            filter_col,
            min_exclusive,
            sum_col,
            &self.snapshot,
        )
    }

    /// Atomically commits this transaction via Group Commit WAL, assigns CommitTS, and releases row locks.
    pub fn commit(mut self) -> Result<()> {
        let _op = self.db.ops.enter();
        self.ensure_active()?;
        if !self.wal_entries.is_empty() {
            if let Err(e) = self.db.flush_json_dict_if_dirty() {
                self.rollback_inner();
                return Err(e);
            }
            let _ckpt_guard = self.db.checkpoint_gate.read().unwrap();
            let txn_id = self.snapshot.txn_id;
            let entries = &self.wal_entries;
            let arena = &self.wal_arena;
            let record_count = if entries.len() > 1 {
                (entries.len() + TXN_WAL_BATCH_CHUNK - 1) / TXN_WAL_BATCH_CHUNK
            } else {
                1
            };
            let wal_res = self
                .db
                .wal
                .commit_streaming_batch(txn_id, record_count, |first_lsn, out| {
                    if entries.len() > 1 {
                        out.reserve(arena.len() + entries.len() * 14 + record_count * 48);
                        let mut cur_lsn = first_lsn;
                        let mut prev_lsn = 0u64;
                        for chunk in entries.chunks(TXN_WAL_BATCH_CHUNK) {
                            WalRecord::encode_batch_ops_into(
                                cur_lsn,
                                txn_id,
                                prev_lsn,
                                out,
                                |w| {
                                    for e in chunk {
                                        if e.is_delete {
                                            w.delete_row(e.table_id, &e.key);
                                        } else {
                                            w.put_row(
                                                e.table_id,
                                                &e.key,
                                                &arena[e.start..e.end],
                                            );
                                        }
                                    }
                                },
                            );
                            prev_lsn = cur_lsn;
                            cur_lsn += 1;
                        }
                    } else {
                        out.reserve(arena.len() + 128);
                        let e = &entries[0];
                        if e.is_delete {
                            WalRecord::encode_delete_row_into(
                                first_lsn, txn_id, 0, e.table_id, &e.key, out,
                            );
                        } else {
                            WalRecord::encode_put_row_into(
                                first_lsn,
                                txn_id,
                                0,
                                e.table_id,
                                &e.key,
                                &arena[e.start..e.end],
                                out,
                            );
                        }
                    }
                    Ok(())
                });
            if let Err(e) = wal_res {
                drop(_ckpt_guard);
                self.rollback_inner();
                return Err(e);
            }
            self.db.txn_mgr.commit(self.snapshot.txn_id);
            if self.has_written {
                self.has_written = false;
                self.db.pool.end_write_txn();
            }
        } else {
            if self.has_written {
                self.db.txn_mgr.commit(self.snapshot.txn_id);
                self.has_written = false;
                self.db.pool.end_write_txn();
            } else {
                self.db.txn_mgr.end_read_only(self.snapshot.txn_id);
            }
        }
        self.db.lock_mgr.release_all_8(
            self.snapshot.txn_id,
            &self.locked_keys,
            self.locked_shard_mask,
        );
        self.finished = true;

        // Opportunistic lightweight GC when versions accumulate or no other txn is active
        if !self.undo_log.is_empty() {
            self.db.collect_old_versions();
        }
        self.db.maybe_auto_checkpoint();
        Ok(())
    }

    /// Rolls back all mutations made by this transaction, restores prior B+Tree state, and releases row locks.
    pub fn rollback(mut self) -> Result<()> {
        if self.finished {
            return Ok(());
        }
        self.rollback_inner();
        Ok(())
    }

    fn rollback_inner(&mut self) {
        if self.finished {
            return;
        }
        let _op = self.db.ops.enter();
        let had_undo = !self.undo_log.is_empty();
        let cur_lsn = self.db.wal.current_lsn();
        while let Some(entry) = self.undo_log.pop() {
            match entry {
                UndoEntry::DeleteInserted { table_id, key } => {
                    if let Ok(tbl) = self.db.get_table(table_id) {
                        // A deleted row is in no index anymore.
                        let cur_row = tbl.tree.get(&key).ok().flatten().filter(|b| {
                            row_xmin_xmax(b).map_or(true, |(_, xmax)| xmax == 0)
                        });
                        let _ = tbl.tree.delete(&key, cur_lsn);
                        if let Some(ref cb) = cur_row {
                            let idxs = tbl
                                .json_indexes
                                .read()
                                .unwrap()
                                .values()
                                .cloned()
                                .collect::<Vec<_>>();
                            for idx in idxs {
                                let _ = idx.unindex_row(&tbl.schema, &key, cb, cur_lsn);
                            }
                        }
                    }
                }
                UndoEntry::RestorePrevious {
                    table_id,
                    key,
                    prev_bytes,
                    pushed_to_version_store,
                } => {
                    // Restore previous version into B+Tree FIRST, then pop from VersionStore.
                    if let Ok(tbl) = self.db.get_table(table_id) {
                        // A deleted row is in no index anymore.
                        let cur_row = tbl.tree.get(&key).ok().flatten().filter(|b| {
                            row_xmin_xmax(b).map_or(true, |(_, xmax)| xmax == 0)
                        });
                        let _ = tbl.tree.insert(&key, &prev_bytes, cur_lsn, true);
                        let idxs = tbl
                            .json_indexes
                            .read()
                            .unwrap()
                            .values()
                            .cloned()
                            .collect::<Vec<_>>();
                        for idx in idxs {
                            let prev_is_tombstone = row_xmin_xmax(&prev_bytes)
                                .map_or(false, |(_, xmax)| xmax != 0);
                            let cur = cur_row.as_deref();
                            if !prev_is_tombstone {
                                let _ = idx.replace_row(&tbl.schema, &key, cur, &prev_bytes, cur_lsn);
                            } else if let Some(cb) = cur {
                                let _ = idx.unindex_row(&tbl.schema, &key, cb, cur_lsn);
                            }
                        }
                    }
                    if pushed_to_version_store {
                        let _ = self.db.version_store.pop_version_by_xmax(
                            table_id,
                            &key,
                            self.snapshot.txn_id,
                        );
                    }
                }
            }
        }
        if had_undo {
            self.db.txn_mgr.abort(self.snapshot.txn_id);
        } else {
            self.db.txn_mgr.end_read_only(self.snapshot.txn_id);
        }
        self.db.lock_mgr.release_all_8(
            self.snapshot.txn_id,
            &self.locked_keys,
            self.locked_shard_mask,
        );
        if self.has_written {
            self.has_written = false;
            self.db.pool.end_write_txn();
        }
        self.finished = true;
    }
}

impl<'a> Drop for Transaction<'a> {
    fn drop(&mut self) {
        if !self.finished {
            self.rollback_inner();
        }
    }
}

#[allow(dead_code)]
fn _assert_row_view_used(_: RowView<'_>) {}
