use dovetail_common::{DovetailError, Result, TableId, TxnId, Value};
use dovetail_storage::{
    encode_i64_key, encode_row, row_xmin_xmax, tombstone_row_bytes, RowView,
};
use dovetail_txn::Snapshot;
use dovetail_wal::WalPayload;

use crate::Database;

enum UndoEntry {
    /// Key did not exist in B+Tree before this transaction; rollback deletes it.
    DeleteInserted { table_id: TableId, key: Vec<u8> },
    /// Key existed in B+Tree before this transaction; rollback restores `prev_bytes` and pops VersionStore entry.
    RestorePrevious {
        table_id: TableId,
        key: Vec<u8>,
        prev_bytes: Vec<u8>,
        pushed_to_version_store: bool,
    },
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
    locked_keys: Vec<(TableId, Vec<u8>)>,
    undo_log: Vec<UndoEntry>,
    wal_ops: Vec<WalPayload>,
    has_written: bool,
    finished: bool,
}

impl<'a> Transaction<'a> {
    pub(crate) fn new(db: &'a Database, snapshot: Snapshot) -> Self {
        Self {
            db,
            snapshot,
            locked_keys: Vec::new(),
            undo_log: Vec::new(),
            wal_ops: Vec::new(),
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
        self.write_row_i64_inner(table_id, pk, values, true)
    }

    /// Strict INSERT inside this transaction: rejects live duplicate PK with `DovetailError::DuplicateKey`.
    pub(crate) fn insert_row_i64_strict(
        &mut self,
        table_id: TableId,
        pk: i64,
        values: &[Value],
    ) -> Result<()> {
        self.write_row_i64_inner(table_id, pk, values, false)
    }

    fn write_row_i64_inner(
        &mut self,
        table_id: TableId,
        pk: i64,
        values: &[Value],
        allow_overwrite: bool,
    ) -> Result<()> {
        self.ensure_active()?;
        self.db.ensure_writable()?;
        let entry = self.db.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let key_vec = key.to_vec();

        // Acquire fine-grained exclusive row lock (fails fast on conflict with another active writer).
        let newly_locked = self
            .db
            .lock_mgr
            .try_lock_8(table_id, key, self.snapshot.txn_id)?;
        if newly_locked.is_some() {
            self.locked_keys.push((table_id, key_vec.clone()));
        }

        // Encode new version with xmin = this txn, xmax = 0.
        let mut row_buf = Vec::with_capacity(entry.schema.payload_arena_offset + 64);
        if let Err(e) = encode_row(&entry.schema, self.snapshot.txn_id, 0, values, &mut row_buf) {
            if newly_locked.is_some() {
                self.db
                    .lock_mgr
                    .unlock_one_8(table_id, key, self.snapshot.txn_id);
                self.locked_keys.pop();
            }
            return Err(e);
        }

        if !self.has_written {
            self.has_written = true;
            self.db.pool.begin_write_txn();
        }

        let old_root = entry.tree.root_page_id();
        let cur_lsn = self.db.wal.current_lsn();
        let snap = self.snapshot;
        let db = self.db;
        let mut pushed_vs = false;
        let vis = db.txn_mgr.visibility_guard();
        let prev_res = entry
            .tree
            .upsert_checked(&key, &row_buf, cur_lsn, |prev_bytes| {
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
                    if !pushed_vs && prev_xmin != snap.txn_id {
                        if prev_xmax == 0 {
                            db.version_store.push_old_version(
                                table_id,
                                &key,
                                prev_xmin,
                                snap.txn_id,
                                prev_bytes.to_vec(),
                            );
                            pushed_vs = true;
                        } else if prev_xmax != snap.txn_id && db.txn_mgr.active_txn_count() > 1 {
                            db.version_store.push_old_version(
                                table_id,
                                &key,
                                prev_xmin,
                                prev_xmax,
                                prev_bytes.to_vec(),
                            );
                        }
                    }
                } else if !allow_overwrite {
                    return Err(DovetailError::DuplicateKey);
                }
                Ok(())
            });
        drop(vis);

        let prev_opt = match prev_res {
            Ok(p) => p,
            Err(e) => {
                if newly_locked.is_some() {
                    self.db
                        .lock_mgr
                        .unlock_one_8(table_id, key, self.snapshot.txn_id);
                    self.locked_keys.pop();
                }
                return Err(e);
            }
        };

        let new_root = entry.tree.root_page_id();
        if new_root != old_root {
            self.db.persist_table_root(&entry, new_root, cur_lsn)?;
        }

        // Maintain secondary indexes live (restored on rollback!); skip unindexing dead tombstones.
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
            if prev_is_live_indexed {
                if let Some(ref prev_bytes) = prev_opt {
                    idx.unindex_row(&entry.schema, &key, prev_bytes, cur_lsn)?;
                }
            }
            idx.index_row(&entry.schema, &key, &row_buf, cur_lsn)?;
        }

        if let Some(prev_bytes) = prev_opt {
            self.undo_log.push(UndoEntry::RestorePrevious {
                table_id,
                key: key_vec.clone(),
                prev_bytes,
                pushed_to_version_store: pushed_vs,
            });
        } else {
            self.undo_log.push(UndoEntry::DeleteInserted {
                table_id,
                key: key_vec.clone(),
            });
        }

        self.wal_ops.push(WalPayload::PutRow {
            table_id,
            key: key_vec,
            value: row_buf,
        });
        Ok(())
    }

    /// Logically deletes a row inside this transaction (marks xmax = txn_id so older snapshots still see it).
    pub fn delete_row_i64(&mut self, table_id: TableId, pk: i64) -> Result<bool> {
        self.ensure_active()?;
        self.db.ensure_writable()?;
        let entry = self.db.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let key_vec = key.to_vec();

        let newly_locked = self
            .db
            .lock_mgr
            .try_lock_8(table_id, key, self.snapshot.txn_id)?;
        if newly_locked.is_some() {
            self.locked_keys.push((table_id, key_vec.clone()));
        }

        let existing = match entry.tree.get(&key)? {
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

        // Mark tombstone by stamping xmax = self.snapshot.txn_id (older snapshots still see it!)
        let tombstoned = tombstone_row_bytes(&existing, self.snapshot.txn_id);

        if !self.has_written {
            self.has_written = true;
            self.db.pool.begin_write_txn();
        }
        let cur_lsn = self.db.wal.current_lsn();
        entry.tree.insert(&key, &tombstoned, cur_lsn, true)?;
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
        self.undo_log.push(UndoEntry::RestorePrevious {
            table_id,
            key: key_vec.clone(),
            prev_bytes: existing,
            pushed_to_version_store: false,
        });
        self.wal_ops.push(WalPayload::DeleteRow {
            table_id,
            key: key_vec,
        });
        Ok(true)
    }

    /// Snapshot-consistent point lookup returning decoded values.
    pub fn get_row_i64(&self, table_id: TableId, pk: i64) -> Result<Option<Vec<Value>>> {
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
        self.ensure_active()?;
        if !self.wal_ops.is_empty() {
            if let Err(e) = self.db.flush_json_dict_if_dirty() {
                self.rollback_inner();
                return Err(e);
            }
            let _ckpt_guard = self.db.checkpoint_gate.read().unwrap();
            let wal_res = self
                .db
                .wal
                .append_batch_and_commit(self.snapshot.txn_id, &self.wal_ops);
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
        self.db
            .lock_mgr
            .release_all(self.snapshot.txn_id, &self.locked_keys);
        self.finished = true;

        // Opportunistic lightweight GC when versions accumulate or no other txn is active
        if !self.undo_log.is_empty()
            && (self.db.version_store.len() >= 256 || !self.db.txn_mgr.has_active_txns())
        {
            let watermark = self.db.txn_mgr.oldest_active_read_ts();
            let _ = self.db.version_store.gc(watermark, &self.db.txn_mgr);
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
        let had_undo = !self.undo_log.is_empty();
        let cur_lsn = self.db.wal.current_lsn();
        while let Some(entry) = self.undo_log.pop() {
            match entry {
                UndoEntry::DeleteInserted { table_id, key } => {
                    if let Ok(tbl) = self.db.get_table(table_id) {
                        let cur_row = tbl.tree.get(&key).ok().flatten();
                        let _ = tbl.tree.delete(&key, cur_lsn);
                        if key.len() == 8 {
                            if let Some(ref cb) = cur_row {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(&key);
                                let idxs = tbl
                                    .json_indexes
                                    .read()
                                    .unwrap()
                                    .values()
                                    .cloned()
                                    .collect::<Vec<_>>();
                                for idx in idxs {
                                    let _ = idx.unindex_row(&tbl.schema, &pk_be, cb, cur_lsn);
                                }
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
                        let cur_row = tbl.tree.get(&key).ok().flatten();
                        let _ = tbl.tree.insert(&key, &prev_bytes, cur_lsn, true);
                        if key.len() == 8 {
                            let mut pk_be = [0u8; 8];
                            pk_be.copy_from_slice(&key);
                            let idxs = tbl
                                .json_indexes
                                .read()
                                .unwrap()
                                .values()
                                .cloned()
                                .collect::<Vec<_>>();
                            for idx in idxs {
                                if let Some(ref cb) = cur_row {
                                    let _ = idx.unindex_row(&tbl.schema, &pk_be, cb, cur_lsn);
                                }
                                let prev_is_tombstone = row_xmin_xmax(&prev_bytes)
                                    .map_or(false, |(_, xmax)| xmax != 0);
                                if !prev_is_tombstone {
                                    let _ = idx.index_row(&tbl.schema, &pk_be, &prev_bytes, cur_lsn);
                                }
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
        self.db
            .lock_mgr
            .release_all(self.snapshot.txn_id, &self.locked_keys);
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
