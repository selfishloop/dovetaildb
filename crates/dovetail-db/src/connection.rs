use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;

use dovetail_common::{DovetailError, Result, TableId, TableSchema, Value};
use dovetail_sql::{
    parse_sql, parse_sql_batch, split_sql_statements, DeleteStmt, Expr, InsertSource, InsertStmt,
    Literal, Statement, TriggerEvent, TriggerTiming, UpdateStmt,
};
use dovetail_storage::{
    encode_i64_key, encode_row, rewrite_row_mvcc, row_xmin_xmax, tombstone_row_bytes,
    try_patch_fixed_i64_in_place, RowView,
};
use dovetail_txn::lock_manager::lock_block;
use dovetail_txn::Snapshot;

use crate::exec::expr::{bind_expr, cast_value, BoundExpr, eval_bound, RowLayout};
use crate::exec::hash_join::execute_join;
use crate::exec::trigger;
use crate::{Database, ForeignKeyDef, PreparedStatement, QueryResult, TableEntry};

enum SessionUndo {
    DeleteInserted {
        table_id: TableId,
        key: [u8; 8],
    },
    RestorePrevious {
        table_id: TableId,
        key: [u8; 8],
        prev_bytes: Arc<[u8]>,
        pushed_to_version_store: bool,
    },
    /// The row before is in a run of the version store.
    RestoreFromRun {
        table_id: TableId,
        key: [u8; 8],
    },
}

/// Rows, and bytes, that an UPDATE encodes before it writes them.
const UPDATE_BATCH: usize = 512;
const UPDATE_BATCH_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy)]
struct SessionWalEntry {
    table_id: TableId,
    key: [u8; 8],
    start: u64,
    end: u64,
    is_delete: bool,
}

/// The rows that a transaction has written, kept until they go to the WAL at commit. Up to this
/// size they stay in memory, larger transactions move them to a temporary file.
const WAL_ARENA_SPILL_THRESHOLD: usize = 2 * 1024 * 1024;
/// How much is collected before it is appended to the temporary file.
const WAL_ARENA_SPILL_CHUNK: usize = 256 * 1024;
static TXN_WAL_SPILL_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Creates the file for the rows of a large transaction. It has no name that could be left behind:
/// the system removes it when the handle is closed, also after a crash. It is opened only once,
/// because opening a file is slow on Windows, above all one that was just written.
fn create_spill_file() -> Result<std::fs::File> {
    let path = std::env::temp_dir().join(format!(
        "dovetail_txnwal_{}_{}.tmp",
        std::process::id(),
        TXN_WAL_SPILL_SEQ.fetch_add(1, AtomicOrdering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(true).read(true).write(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;
        const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
        const FILE_SHARE_READ_DELETE: u32 = 0x1 | 0x4;
        options
            .attributes(FILE_ATTRIBUTE_TEMPORARY)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .share_mode(FILE_SHARE_READ_DELETE);
    }
    let file = options.open(&path)?;
    #[cfg(not(windows))]
    std::fs::remove_file(&path)?;
    Ok(file)
}

#[derive(Default)]
struct SpillableWalArena {
    /// Everything, or what comes after the first `in_file` bytes.
    ram: Vec<u8>,
    in_file: u64,
    file: Option<std::fs::File>,
}

impl SpillableWalArena {
    #[inline]
    fn len(&self) -> u64 {
        self.in_file + self.ram.len() as u64
    }

    #[inline]
    fn push(&mut self, bytes: &[u8]) -> Result<(u64, u64)> {
        let limit = match self.file {
            Some(_) => WAL_ARENA_SPILL_CHUNK,
            None => WAL_ARENA_SPILL_THRESHOLD,
        };
        if self.ram.len() + bytes.len() > limit {
            self.spill()?;
        }
        let start = self.len();
        self.ram.extend_from_slice(bytes);
        Ok((start, self.len()))
    }

    /// Moves everything to the file. After an error nothing has changed.
    #[cold]
    fn spill(&mut self) -> Result<()> {
        use std::io::{Seek, SeekFrom, Write};
        if self.file.is_none() {
            self.file = Some(create_spill_file()?);
        }
        let file = self.file.as_mut().unwrap();
        file.seek(SeekFrom::Start(self.in_file))?;
        file.write_all(&self.ram)?;
        self.in_file += self.ram.len() as u64;
        if self.ram.capacity() > 2 * WAL_ARENA_SPILL_CHUNK {
            self.ram = Vec::new();
        }
        self.ram.clear();
        Ok(())
    }

    fn truncate(&mut self, new_len: u64) {
        self.ram.truncate(new_len.saturating_sub(self.in_file) as usize);
        self.in_file = self.in_file.min(new_len);
    }

    /// The file, positioned at its start, if the rows do not fit in memory.
    fn spilled(&mut self) -> Result<Option<&std::fs::File>> {
        use std::io::{Seek, SeekFrom};
        if self.file.is_none() {
            return Ok(None);
        }
        self.spill()?;
        let file = self.file.as_mut().unwrap();
        file.seek(SeekFrom::Start(0))?;
        Ok(Some(file))
    }
}

struct PendingGinFtsDelta {
    table_id: TableId,
    key: [u8; 8],
    old_bytes: Option<Vec<u8>>,
    new_bytes: Option<Vec<u8>>,
    undo_idx: usize,
}

struct ActiveSessionTxn {
    snapshot: Snapshot,
    locked_keys: Vec<(TableId, [u8; 8])>,
    locked_shard_mask: u64,
    undo_log: Vec<SessionUndo>,
    wal_entries: Vec<SessionWalEntry>,
    wal_arena: SpillableWalArena,
    /// (name, undo_log_len, wal_entries_len, wal_arena_len, `Database::ddl_epoch`)
    savepoints: Vec<(String, usize, usize, u64, u64)>,
    last_table: Option<(String, TableId, Arc<TableEntry>, bool)>, // (name, tid, entry, has_indexes)
    pending_gin_fts: Vec<PendingGinFtsDelta>,
    gin_fts_flushed_watermark: usize,
    /// `Database::ddl_epoch` up to which this transaction accounts for new indexes.
    seen_ddl_epoch: u64,
    has_written: bool,
}

/// Stateful SQL Session / Connection supporting explicit SQL `BEGIN`, `COMMIT`, `ROLLBACK`
/// with full ACID Snapshot Isolation MVCC, read-your-own-writes, and automatic rollback on `Drop`.
pub struct Connection {
    db: Arc<Database>,
    active: Option<ActiveSessionTxn>,
    scratch_row_buf: Vec<u8>,
    scratch_row_vals: Vec<Value>,
}

impl Connection {
    pub fn new(db: Arc<Database>) -> Self {
        Self {
            db,
            active: None,
            scratch_row_buf: Vec::with_capacity(256),
            scratch_row_vals: Vec::with_capacity(16),
        }
    }

    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    pub fn in_transaction(&self) -> bool {
        self.active.is_some()
    }

    /// Starts an explicit MVCC Snapshot Isolation transaction (`BEGIN`).
    pub fn begin(&mut self) -> Result<()> {
        if self.active.is_some() {
            return Err(DovetailError::TxnAborted(
                "Transaction already active on this connection".into(),
            ));
        }
        let _op = self.db.ops.enter();
        let snapshot = self.db.txn_mgr.begin();
        self.active = Some(ActiveSessionTxn {
            snapshot,
            locked_keys: Vec::new(),
            locked_shard_mask: 0,
            undo_log: Vec::new(),
            wal_entries: Vec::new(),
            wal_arena: SpillableWalArena::default(),
            savepoints: Vec::new(),
            last_table: None,
            pending_gin_fts: Vec::new(),
            gin_fts_flushed_watermark: 0,
            seen_ddl_epoch: self.db.ddl_epoch.load(AtomicOrdering::Acquire),
            has_written: false,
        });
        Ok(())
    }

    /// Creates a named savepoint inside the active transaction (`SAVEPOINT name`).
    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        let Some(ref mut tx) = self.active else {
            return Err(DovetailError::TxnAborted(
                "SAVEPOINT requires an active transaction".into(),
            ));
        };
        tx.savepoints
            .retain(|(n, ..)| !n.eq_ignore_ascii_case(name));
        tx.savepoints.push((
            name.to_owned(),
            tx.undo_log.len(),
            tx.wal_entries.len(),
            tx.wal_arena.len(),
            self.db.ddl_epoch.load(AtomicOrdering::Acquire),
        ));
        Ok(())
    }

    /// Releases a named savepoint (`RELEASE SAVEPOINT name`).
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let Some(ref mut tx) = self.active else {
            return Err(DovetailError::TxnAborted(
                "RELEASE SAVEPOINT requires an active transaction".into(),
            ));
        };
        let pos = tx
            .savepoints
            .iter()
            .rposition(|(n, ..)| n.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                DovetailError::InvalidArgument(format!("Savepoint '{}' does not exist", name))
            })?;
        tx.savepoints.truncate(pos);
        Ok(())
    }

    /// Rolls back uncommitted mutations back to `SAVEPOINT name` while keeping the outer transaction active!
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let db = self.db.clone();
        let _op = db.ops.enter();
        self.sync_active_txn()?;
        let (target_undo_len, target_wal_len, target_arena_len, sp_idx) = {
            let Some(ref tx) = self.active else {
                return Err(DovetailError::TxnAborted(
                    "ROLLBACK TO SAVEPOINT requires an active transaction".into(),
                ));
            };
            let pos = tx
                .savepoints
                .iter()
                .rposition(|(n, ..)| n.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    DovetailError::InvalidArgument(format!("Savepoint '{}' does not exist", name))
                })?;
            let (_, ulen, wlen, alen, epoch) = tx.savepoints[pos];
            // The transaction holds no locks on the unique keys that its rows had in between, so other
            // rows may have them by now.
            let restores_unlocked = tx.undo_log[ulen..].iter().any(|undo| match undo {
                SessionUndo::RestorePrevious { table_id, pushed_to_version_store: false, .. } => {
                    db.get_table(*table_id).is_ok_and(|table| {
                        let indexes = table.json_indexes.read().unwrap();
                        indexes.values().any(|idx| idx.unique && idx.created_epoch > epoch)
                    })
                }
                _ => false,
            });
            if restores_unlocked {
                return Err(DovetailError::TxnAborted(
                    "ROLLBACK TO SAVEPOINT cannot undo changes made before a unique index was created; \
                     roll back the whole transaction"
                        .into(),
                ));
            }
            (ulen, wlen, alen, pos)
        };
        let cur_lsn = self.db.wal.current_lsn();
        let tx = self.active.as_mut().unwrap();
        let txn_id = tx.snapshot.txn_id;
        tx.pending_gin_fts.retain(|d| d.undo_idx < target_undo_len);
        Self::apply_undo_entries(
            &self.db,
            &mut tx.undo_log,
            target_undo_len,
            txn_id,
            cur_lsn,
            tx.gin_fts_flushed_watermark,
        );
        tx.gin_fts_flushed_watermark = tx.gin_fts_flushed_watermark.min(target_undo_len);
        tx.wal_entries.truncate(target_wal_len);
        tx.wal_arena.truncate(target_arena_len);
        // Keep the named savepoint itself alive (PostgreSQL standard), discard nested savepoints after it
        tx.savepoints.truncate(sp_idx + 1);
        Ok(())
    }

    /// Accounts for indexes created since the transaction's last operation. They already contain all
    /// its changes so far, so the changes still pending for older GIN and FTS indexes are applied to
    /// those only. Must run before the transaction changes or undoes anything else.
    fn sync_new_indexes(db: &Database, tx: &mut ActiveSessionTxn) -> Result<()> {
        let epoch = db.ddl_epoch.load(AtomicOrdering::Acquire);
        if epoch == tx.seen_ddl_epoch {
            return Ok(());
        }
        tx.last_table = None;
        let flushed = Self::flush_pending_gin_fts_state(db, tx);
        tx.gin_fts_flushed_watermark = tx.undo_log.len();
        tx.seen_ddl_epoch = epoch;
        flushed
    }

    fn sync_active_txn(&mut self) -> Result<()> {
        match self.active {
            Some(ref mut tx) => Self::sync_new_indexes(&self.db, tx),
            None => Ok(()),
        }
    }

    fn flush_pending_gin_fts_state(db: &Database, tx: &mut ActiveSessionTxn) -> Result<()> {
        if tx.pending_gin_fts.is_empty() {
            return Ok(());
        }
        let deltas = std::mem::take(&mut tx.pending_gin_fts);
        // Mark watermark up to current undo_log len BEFORE applying so any mid-flush rollback
        // cleanly unindexes/reindexes all affected rows (both ops are idempotent).
        tx.gin_fts_flushed_watermark = tx.undo_log.len();

        let mut by_table: HashMap<
            TableId,
            crate::exec::hash_join::FxHashMap<[u8; 8], (Option<Vec<u8>>, Option<Vec<u8>>)>,
        > = HashMap::new();
        for d in deltas {
            let tbl_map = by_table.entry(d.table_id).or_default();
            match tbl_map.entry(d.key) {
                std::collections::hash_map::Entry::Vacant(v) => {
                    v.insert((d.old_bytes, d.new_bytes));
                }
                std::collections::hash_map::Entry::Occupied(mut o) => {
                    o.get_mut().1 = d.new_bytes;
                }
            }
        }

        let cur_lsn = db.wal.current_lsn();
        for (table_id, collapsed_map) in by_table {
            let Ok(entry) = db.get_table(table_id) else {
                continue;
            };
            let gin_fts_idxs: Vec<Arc<crate::json_index::JsonIndex>> = entry
                .json_indexes
                .read()
                .unwrap()
                .values()
                .filter(|idx| {
                    matches!(
                        idx.kind,
                        crate::json_index::JsonIndexKind::Gin
                            | crate::json_index::JsonIndexKind::Fts
                    ) && idx.created_epoch <= tx.seen_ddl_epoch
                })
                .cloned()
                .collect();
            if gin_fts_idxs.is_empty() {
                continue;
            }
            let mut collapsed: Vec<([u8; 8], Option<Vec<u8>>, Option<Vec<u8>>)> =
                Vec::with_capacity(collapsed_map.len());
            for (k, (old_b, new_b)) in collapsed_map {
                if old_b != new_b {
                    collapsed.push((k, old_b, new_b));
                }
            }
            if collapsed.is_empty() {
                continue;
            }
            for idx in gin_fts_idxs {
                idx.apply_gin_fts_deltas(&entry.schema, &collapsed, cur_lsn)?;
            }
        }
        Ok(())
    }

    #[inline]
    fn flush_pending_gin_fts(&mut self) -> Result<()> {
        if let Some(ref mut tx) = self.active {
            if !tx.pending_gin_fts.is_empty() {
                Self::flush_pending_gin_fts_state(&self.db, tx)?;
            }
        }
        Ok(())
    }

    /// Atomically commits the active transaction via streaming Group Commit WAL (`COMMIT`).
    pub fn commit(&mut self) -> Result<()> {
        let db = self.db.clone();
        let _op = db.ops.enter();
        let Some(mut tx) = self.active.take() else {
            return Err(DovetailError::TxnAborted("No active transaction to commit".into()));
        };
        if let Err(e) = Self::sync_new_indexes(&self.db, &mut tx)
            .and_then(|_| Self::flush_pending_gin_fts_state(&self.db, &mut tx))
        {
            self.rollback_state(&mut tx);
            return Err(e);
        }
        if !tx.wal_entries.is_empty() {
            if let Err(e) = self.db.flush_json_dict_if_dirty() {
                self.rollback_state(&mut tx);
                return Err(e);
            }
            let _ckpt_guard = self.db.checkpoint_gate.read().unwrap();
            let txn_id = tx.snapshot.txn_id;
            let entries = &tx.wal_entries;
            const WAL_BATCH_CHUNK: usize = 4096;
            let use_batch = entries.len() >= 2;
            let rec_count = if use_batch {
                (entries.len() + WAL_BATCH_CHUNK - 1) / WAL_BATCH_CHUNK
            } else {
                entries.len()
            };
            let spilled = match tx.wal_arena.spilled() {
                Ok(file) => file,
                Err(e) => {
                    drop(_ckpt_guard);
                    self.rollback_state(&mut tx);
                    return Err(e);
                }
            };
            let wal_res = if let Some(f) = spilled {
                // Bounded-RAM chunked WAL streaming: reads spilled arena sequentially in small chunks!
                const SPILL_CHUNK: usize = 1024;
                let spill_chunks = (entries.len() + SPILL_CHUNK - 1) / SPILL_CHUNK;
                let mut rdr = std::io::BufReader::with_capacity(64 * 1024, f);
                let mut row_scratch: Vec<u8> = Vec::with_capacity(2048);
                let mut cursor_pos = 0u64;
                self.db.wal.commit_chunked_batch(
                    txn_id,
                    spill_chunks,
                    |chunk_idx, cur_lsn, prev_lsn, out| {
                        use std::io::{Read, Seek, SeekFrom};
                        let start_i = chunk_idx * SPILL_CHUNK;
                        let end_i = (start_i + SPILL_CHUNK).min(entries.len());
                        let mut io_err: Option<std::io::Error> = None;
                        dovetail_wal::WalRecord::encode_batch_ops_into(
                            cur_lsn,
                            txn_id,
                            prev_lsn,
                            out,
                            |w| {
                                for e in &entries[start_i..end_i] {
                                    if e.is_delete {
                                        w.delete_row(e.table_id, &e.key);
                                    } else {
                                        let len = (e.end - e.start) as usize;
                                        if cursor_pos != e.start {
                                            if let Err(err) = rdr.seek(SeekFrom::Start(e.start)) {
                                                io_err = Some(err);
                                                return;
                                            }
                                            cursor_pos = e.start;
                                        }
                                        row_scratch.resize(len, 0);
                                        if let Err(err) = rdr.read_exact(&mut row_scratch) {
                                            io_err = Some(err);
                                            return;
                                        }
                                        cursor_pos += len as u64;
                                        w.put_row(e.table_id, &e.key, &row_scratch);
                                    }
                                }
                            },
                        );
                        if let Some(err) = io_err {
                            return Err(err.into());
                        }
                        Ok(())
                    },
                )
            } else {
                let arena = &tx.wal_arena.ram;
                self.db
                    .wal
                    .commit_streaming_batch(txn_id, rec_count, |first_lsn, out| {
                        if use_batch {
                            out.reserve(arena.len() + entries.len() * 14 + rec_count * 64 + 64);
                            let mut cur_lsn = first_lsn;
                            let mut prev_lsn = 0u64;
                            for chunk in entries.chunks(WAL_BATCH_CHUNK) {
                                dovetail_wal::WalRecord::encode_batch_ops_into(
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
                                                    &arena[e.start as usize..e.end as usize],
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
                                dovetail_wal::WalRecord::encode_delete_row_into(
                                    first_lsn, txn_id, 0, e.table_id, &e.key, out,
                                );
                            } else {
                                dovetail_wal::WalRecord::encode_put_row_into(
                                    first_lsn,
                                    txn_id,
                                    0,
                                    e.table_id,
                                    &e.key,
                                    &arena[e.start as usize..e.end as usize],
                                    out,
                                );
                            }
                        }
                        Ok(())
                    })
            };
            if let Err(e) = wal_res {
                drop(_ckpt_guard);
                self.rollback_state(&mut tx);
                return Err(e);
            }
            self.db.txn_mgr.commit(tx.snapshot.txn_id);
            if tx.has_written {
                tx.has_written = false;
                self.db.pool.end_write_txn();
            }
        } else {
            if tx.has_written {
                self.db.txn_mgr.commit(tx.snapshot.txn_id);
                tx.has_written = false;
                self.db.pool.end_write_txn();
            } else {
                self.db.txn_mgr.end_read_only(tx.snapshot.txn_id);
            }
        }
        self.db
            .lock_mgr
            .release_all_8(tx.snapshot.txn_id, &tx.locked_keys, tx.locked_shard_mask);

        if !tx.undo_log.is_empty() {
            self.db.collect_old_versions();
        }
        self.db.maybe_auto_checkpoint();
        Ok(())
    }

    /// Rolls back all uncommitted mutations and restores secondary indexes (`ROLLBACK`).
    pub fn rollback(&mut self) -> Result<()> {
        let Some(mut tx) = self.active.take() else {
            return Err(DovetailError::TxnAborted("No active transaction to rollback".into()));
        };
        self.rollback_state(&mut tx);
        Ok(())
    }

    fn apply_undo_entries(
        db: &Database,
        undo_log: &mut Vec<SessionUndo>,
        target_len: usize,
        txn_id: u64,
        cur_lsn: u64,
        gin_fts_flushed_watermark: usize,
    ) {
        let mut cached_tbl: Option<(TableId, Arc<TableEntry>, bool)> = None;
        let mut del_batch_tid: Option<TableId> = None;
        let mut del_batch_keys: Vec<[u8; 8]> = Vec::new();

        let flush_del_batch = |cached: &Option<(TableId, Arc<TableEntry>, bool)>,
                               batch_tid: &mut Option<TableId>,
                               batch_keys: &mut Vec<[u8; 8]>| {
            if batch_keys.is_empty() {
                return;
            }
            if let Some(tid) = batch_tid.take() {
                if let Some((ctid, ref tbl, _)) = cached {
                    if *ctid == tid {
                        let _ = tbl.tree.delete_batch_8(batch_keys, cur_lsn);
                    } else if let Ok(t) = db.get_table(tid) {
                        let _ = t.tree.delete_batch_8(batch_keys, cur_lsn);
                    }
                } else if let Ok(t) = db.get_table(tid) {
                    let _ = t.tree.delete_batch_8(batch_keys, cur_lsn);
                }
            }
            batch_keys.clear();
        };

        while undo_log.len() > target_len {
            let entry_idx = undo_log.len() - 1;
            let Some(entry) = undo_log.pop() else {
                break;
            };
            let undo_gin_fts = entry_idx < gin_fts_flushed_watermark;
            let mut in_run = false;
            let entry = match entry {
                SessionUndo::RestoreFromRun { table_id, key } => {
                    let Some(row) = db.version_store.row_in_run(table_id, &key, txn_id) else {
                        debug_assert!(false, "the version of an open transaction is missing");
                        continue;
                    };
                    in_run = true;
                    SessionUndo::RestorePrevious {
                        table_id,
                        key,
                        prev_bytes: row.into(),
                        pushed_to_version_store: true,
                    }
                }
                entry => entry,
            };
            let forget_version = |table_id, key: &[u8; 8]| {
                if in_run {
                    db.version_store.remove_from_run(table_id, key, txn_id);
                } else {
                    let _ = db.version_store.pop_version_by_xmax(table_id, key, txn_id);
                }
            };
            match entry {
                SessionUndo::RestoreFromRun { .. } => unreachable!("replaced above"),
                SessionUndo::DeleteInserted { table_id, key } => {
                    let need_load = cached_tbl
                        .as_ref()
                        .map_or(true, |(ctid, _, _)| *ctid != table_id);
                    if need_load {
                        flush_del_batch(&cached_tbl, &mut del_batch_tid, &mut del_batch_keys);
                        if let Ok(tbl) = db.get_table(table_id) {
                            let has_idxs = !tbl.json_indexes.read().unwrap().is_empty();
                            cached_tbl = Some((table_id, tbl, has_idxs));
                        } else {
                            cached_tbl = None;
                            continue;
                        }
                    }
                    let (_, ref tbl, has_idxs) = cached_tbl.as_ref().unwrap();
                    if !*has_idxs {
                        // Fast path: batch-delete consecutive keys on same leaf page without tree.get()!
                        if del_batch_tid != Some(table_id) {
                            flush_del_batch(&cached_tbl, &mut del_batch_tid, &mut del_batch_keys);
                            del_batch_tid = Some(table_id);
                        }
                        del_batch_keys.push(key);
                    } else {
                        flush_del_batch(&cached_tbl, &mut del_batch_tid, &mut del_batch_keys);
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
                                if !undo_gin_fts
                                    && matches!(
                                        idx.kind,
                                        crate::json_index::JsonIndexKind::Gin
                                            | crate::json_index::JsonIndexKind::Fts
                                    )
                                {
                                    continue;
                                }
                                let _ = idx.unindex_row(&tbl.schema, &key, cb, cur_lsn);
                            }
                        }
                    }
                }
                SessionUndo::RestorePrevious {
                    table_id,
                    key,
                    prev_bytes,
                    pushed_to_version_store,
                } => {
                    flush_del_batch(&cached_tbl, &mut del_batch_tid, &mut del_batch_keys);
                    let need_load = cached_tbl
                        .as_ref()
                        .map_or(true, |(ctid, _, _)| *ctid != table_id);
                    if need_load {
                        if let Ok(tbl) = db.get_table(table_id) {
                            let has_idxs = !tbl.json_indexes.read().unwrap().is_empty();
                            cached_tbl = Some((table_id, tbl, has_idxs));
                        } else {
                            cached_tbl = None;
                            if pushed_to_version_store {
                                forget_version(table_id, &key);
                            }
                            continue;
                        }
                    }
                    let (_, ref tbl, has_idxs) = cached_tbl.as_ref().unwrap();
                    // Restore previous version into B+Tree FIRST so concurrent readers always
                    // find it in either B+Tree or VersionStore (never a vanishing-row window!).
                    if !*has_idxs {
                        let _ = tbl.tree.insert(&key, &prev_bytes, cur_lsn, true);
                    } else {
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
                            if !undo_gin_fts
                                && matches!(
                                    idx.kind,
                                    crate::json_index::JsonIndexKind::Gin
                                        | crate::json_index::JsonIndexKind::Fts
                                )
                            {
                                continue;
                            }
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
                        forget_version(table_id, &key);
                    }
                }
            }
        }
        flush_del_batch(&cached_tbl, &mut del_batch_tid, &mut del_batch_keys);
    }

    /// Releases the locks taken since the transaction held `count` of them.
    fn unlock_since(&mut self, count: usize) {
        let tx = self.active.as_mut().unwrap();
        for (table_id, key) in tx.locked_keys.drain(count..) {
            self.db.lock_mgr.unlock_one_8(table_id, key, tx.snapshot.txn_id);
        }
    }

    /// `Database::lock_unique_keys` for a change of the active transaction.
    fn lock_unique_keys(
        &mut self,
        entry: &TableEntry,
        key: &[u8; 8],
        old_row: Option<&[u8]>,
        new_row: Option<&[u8]>,
    ) -> Result<()> {
        let tx = self.active.as_mut().unwrap();
        let txn_id = tx.snapshot.txn_id;
        self.db.lock_unique_keys(entry, key, old_row, new_row, txn_id, |lock, shard| {
            tx.locked_keys.push(lock);
            tx.locked_shard_mask |= 1u64 << shard;
        })
    }

    fn rollback_state(&self, tx: &mut ActiveSessionTxn) {
        let _op = self.db.ops.enter();
        let had_undo = !tx.undo_log.is_empty();
        let cur_lsn = self.db.wal.current_lsn();
        let txn_id = tx.snapshot.txn_id;
        let _ = Self::sync_new_indexes(&self.db, tx);
        tx.pending_gin_fts.clear();
        Self::apply_undo_entries(
            &self.db,
            &mut tx.undo_log,
            0,
            txn_id,
            cur_lsn,
            tx.gin_fts_flushed_watermark,
        );
        tx.gin_fts_flushed_watermark = 0;
        if had_undo {
            self.db.txn_mgr.abort(txn_id);
        } else {
            self.db.txn_mgr.end_read_only(txn_id);
        }
        self.db
            .lock_mgr
            .release_all_8(txn_id, &tx.locked_keys, tx.locked_shard_mask);
        if tx.has_written {
            tx.has_written = false;
            self.db.pool.end_write_txn();
        }
    }

    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        self.db.prepare(sql)
    }

    pub fn execute_sql(&mut self, sql: &str) -> Result<QueryResult> {
        self.execute_sql_params(sql, &[])
    }

    /// Executes a semicolon-separated SQL batch sequentially on this stateful connection
    /// (supporting `BEGIN; ...; SAVEPOINT ...; SELECT ...; COMMIT;`) and returns every `QueryResult`.
    pub fn execute_sql_batch(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let parsed = parse_sql_batch(sql)?;
        let mut results = Vec::with_capacity(parsed.len());
        for (stmt, raw) in parsed {
            results.push(self.execute_stmt_with_raw(&stmt, &[], Some(raw))?);
        }
        Ok(results)
    }

    pub fn execute_sql_params(&mut self, sql: &str, params: &[Value]) -> Result<QueryResult> {
        let slices = split_sql_statements(sql);
        match slices.len() {
            0 => Ok(QueryResult::empty(0)),
            1 => {
                let raw = slices[0];
                let stmt = parse_sql(raw)?;
                self.execute_stmt_with_raw(&stmt, params, Some(raw))
            }
            _ => {
                let mut results = Vec::with_capacity(slices.len());
                for raw in slices {
                    let stmt = parse_sql(raw)?;
                    results.push(self.execute_stmt_with_raw(&stmt, params, Some(raw))?);
                }
                Ok(crate::exec::merge_batch_results(results))
            }
        }
    }

    pub fn execute_prepared(
        &mut self,
        prepared: &PreparedStatement,
        params: &[Value],
    ) -> Result<QueryResult> {
        if prepared.extra_stmts.is_empty() {
            // Fast Path 1: Precompiled PK point-read (zero planner/layout/AST-clone/unused-col-decode!)
            if let Some(ref pk_plan) = prepared.fast_pk_select {
                let _op = self.db.ops.enter();
                let res = match &self.active {
                    Some(tx) => self.db.exec_fast_pk_select(pk_plan, params, &tx.snapshot)?,
                    None => self.db.read_one_row(
                        |snap| self.db.exec_fast_pk_select(pk_plan, params, snap),
                        |res| res.as_ref().is_some_and(|r| r.rows.is_empty()),
                    )?,
                };
                if let Some(res) = res {
                    return Ok(res);
                }
            }
            let db = self.db.clone();
            let _op = (prepared.fast_insert.is_some() || prepared.fast_pk_update.is_some())
                .then(|| db.ops.enter());
            if _op.is_some() {
                self.sync_active_txn()?;
            }
            // Fast Path 2: Precompiled 1:1 parameterized INSERT inside active explicit transaction
            if self.active.is_some() {
                if let Some(ref ins_plan) = prepared.fast_insert {
                    if self.db.ddl_epoch.load(AtomicOrdering::Acquire) == ins_plan.ddl_epoch
                        && !ins_plan.entry.0.has_triggers.load(AtomicOrdering::Acquire)
                        && params.len() == ins_plan.col_types.len()
                        && params.iter().zip(ins_plan.col_types.iter()).all(|(v, &dt)| {
                            matches!(v, Value::Null) || v.data_type() == Some(dt)
                        })
                    {
                        if let Value::Int64(pk) = params[ins_plan.pk_col_idx] {
                            self.write_row_in_active_txn_entry(
                                ins_plan.table_id,
                                &ins_plan.entry.0,
                                ins_plan.has_indexes,
                                pk,
                                params,
                                ins_plan.or_replace,
                            )?;
                            return Ok(QueryResult::empty(1));
                        }
                    }
                }
            }
            // Fast Path 3: Precompiled parameterized PK UPDATE (both explicit txn & atomic autocommit!)
            if let Some(ref upd_plan) = prepared.fast_pk_update {
                if self.db.ddl_epoch.load(AtomicOrdering::Acquire) == upd_plan.ddl_epoch
                    && !upd_plan.entry.0.has_triggers.load(AtomicOrdering::Acquire)
                    && !self.db.has_foreign_keys.load(AtomicOrdering::Acquire)
                {
                    if let Some(Value::Int64(pk)) = params.get(upd_plan.pk_param_idx) {
                        let fixed_ok = upd_plan.fixed_i64_patches.as_ref().map_or(false, |patches| {
                            patches.iter().all(|&(_, _, pidx)| {
                                matches!(
                                    params.get(pidx),
                                    Some(Value::Int64(_)) | Some(Value::Null)
                                )
                            })
                        });
                        let types_ok = fixed_ok
                            || upd_plan.assigns.iter().all(|&(_, dt, pidx)| {
                                params.get(pidx).map_or(false, |v| {
                                    matches!(v, Value::Null) || v.data_type() == Some(dt)
                                })
                            });
                        if types_ok {
                            let autocommit = self.active.is_none();
                            if autocommit {
                                self.begin()?;
                            }
                            let res = (|| -> Result<QueryResult> {
                                if fixed_ok {
                                    let patches = upd_plan.fixed_i64_patches.as_ref().unwrap();
                                    let updated = self.patch_fixed_i64_in_active_txn_entry(
                                        upd_plan.table_id,
                                        &upd_plan.entry.0,
                                        *pk,
                                        patches,
                                        params,
                                    )?;
                                    return Ok(QueryResult::empty(if updated { 1 } else { 0 }));
                                }
                                let snap = self.active.as_ref().unwrap().snapshot;
                                if let Some(mut row) = self.db.get_row_i64_at_snapshot(
                                    upd_plan.table_id,
                                    *pk,
                                    &snap,
                                )? {
                                    for &(ci, _, pidx) in &upd_plan.assigns {
                                        row[ci] = params[pidx].clone();
                                    }
                                    self.put_row_in_active_txn_entry(
                                        upd_plan.table_id,
                                        &upd_plan.entry.0,
                                        false,
                                        *pk,
                                        &row,
                                    )?;
                                    Ok(QueryResult::empty(1))
                                } else {
                                    Ok(QueryResult::empty(0))
                                }
                            })();
                            if autocommit {
                                match res {
                                    Ok(qr) => {
                                        self.commit()?;
                                        return Ok(qr);
                                    }
                                    Err(e) => {
                                        let _ = self.rollback();
                                        return Err(e);
                                    }
                                }
                            }
                            return res;
                        }
                    }
                }
            }
            return self.execute_stmt_with_raw(&prepared.stmt, params, Some(&prepared.sql));
        }
        let mut results = Vec::with_capacity(1 + prepared.extra_stmts.len());
        results.push(self.execute_stmt_with_raw(
            &prepared.stmt,
            params,
            Some(&prepared.sql),
        )?);
        for (stmt, raw) in &prepared.extra_stmts {
            results.push(self.execute_stmt_with_raw(stmt, params, Some(raw))?);
        }
        Ok(crate::exec::merge_batch_results(results))
    }

    /// Opens a pull-based `SqlRowCursor` that streams single-table scans leaf-by-leaf in bounded O(1)
    /// memory (preserving this connection's active MVCC snapshot when inside `BEGIN ... COMMIT`).
    pub fn open_prepared_cursor(
        &mut self,
        prepared: &PreparedStatement,
        params: &[Value],
    ) -> Result<crate::SqlRowCursor> {
        {
            let db = self.db.clone();
            let _op = db.ops.enter();
            self.sync_active_txn()?;
            self.flush_pending_gin_fts()?;
        }
        if prepared.extra_stmts.is_empty() && prepared.fast_pk_select.is_none() {
            if let Statement::Select(ref sel) = prepared.stmt {
                let db = self.db.clone();
                let _op = db.ops.enter();
                let (snap, owned_reader_txn) = match &self.active {
                    Some(tx) => (tx.snapshot, None),
                    None => {
                        let s = self.db.txn_mgr.begin();
                        (s, Some(s.txn_id))
                    }
                };
                match crate::exec::stream::BTreeStreamState::try_prepare(
                    &self.db,
                    sel,
                    params,
                    &snap,
                ) {
                    Ok(Some((cols, state))) => {
                        return Ok(crate::SqlRowCursor::from_stream(
                            self.db.clone(),
                            cols,
                            state,
                            owned_reader_txn,
                        ));
                    }
                    Ok(None) => {
                        if let Some(tid) = owned_reader_txn {
                            self.db.txn_mgr.end_read_only(tid);
                        }
                    }
                    Err(e) => {
                        if let Some(tid) = owned_reader_txn {
                            self.db.txn_mgr.end_read_only(tid);
                        }
                        return Err(e);
                    }
                }
            }
        }
        let res = self.execute_prepared(prepared, params)?;
        Ok(crate::SqlRowCursor::from_result(res))
    }

    /// Parses and opens a pull-based streaming `SqlRowCursor` on this connection.
    pub fn open_cursor(&mut self, sql: &str, params: &[Value]) -> Result<crate::SqlRowCursor> {
        let prepared = self.db.prepare(sql)?;
        self.open_prepared_cursor(&prepared, params)
    }

    fn execute_stmt_with_raw(
        &mut self,
        stmt: &Statement,
        params: &[Value],
        raw_sql: Option<&str>,
    ) -> Result<QueryResult> {
        let db = self.db.clone();
        let _op = (!crate::exec::runs_exclusively(stmt)).then(|| db.ops.enter());
        if let Statement::CreateView {
            ref name,
            or_replace,
            ref query,
        } = stmt
        {
            self.db
                .create_view(name, *or_replace, (**query).clone(), raw_sql)?;
            return Ok(QueryResult::empty(0));
        }
        if let Statement::CreateTrigger(ref ct) = stmt {
            self.db.create_trigger(ct, raw_sql)?;
            return Ok(QueryResult::empty(0));
        }
        self.execute_stmt(stmt, params)
    }

    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        let db = self.db.clone();
        let _op = (!crate::exec::runs_exclusively(stmt)).then(|| db.ops.enter());
        {
            // Statements that run exclusively enter only for this step.
            let _op = db.ops.enter();
            self.sync_active_txn()?;
        }
        match stmt {
            Statement::Begin => {
                self.begin()?;
                return Ok(QueryResult::empty(0));
            }
            Statement::Commit => {
                self.commit()?;
                return Ok(QueryResult::empty(0));
            }
            Statement::Rollback => {
                self.rollback()?;
                return Ok(QueryResult::empty(0));
            }
            Statement::Savepoint(name) => {
                self.savepoint(name)?;
                return Ok(QueryResult::empty(0));
            }
            Statement::RollbackToSavepoint(name) => {
                self.rollback_to_savepoint(name)?;
                return Ok(QueryResult::empty(0));
            }
            Statement::ReleaseSavepoint(name) => {
                self.release_savepoint(name)?;
                return Ok(QueryResult::empty(0));
            }
            _ => {}
        }

        // If no explicit transaction is active:
        // - Autocommit read-modify-write DML (UPDATE, DELETE, UPSERT / INSERT OR REPLACE) MUST execute
        //   inside an atomic Snapshot Isolation transaction so reads, per-row locks, First-Committer-Wins
        //   checks, and WAL commit happen atomically with ZERO lost updates!
        // - Pure SELECT, DDL, and plain strict INSERT (which already acquires row locks before PK check)
        //   continue on the direct fast path on Database.
        if self.active.is_none() {
            let needs_atomic_txn = match stmt {
                Statement::Update(_) | Statement::Delete(_) => true,
                Statement::Insert(ins) => ins.on_conflict.is_some() || ins.or_replace,
                _ => false,
            };
            if !needs_atomic_txn {
                return self.db.execute_stmt(stmt, params);
            }
            self.begin()?;
            let res = match stmt {
                Statement::Update(upd) => self.exec_update_in_txn(upd, params),
                Statement::Delete(del) => self.exec_delete_in_txn(del, params),
                Statement::Insert(ins) => self.exec_insert_in_txn(ins, params),
                _ => unreachable!(),
            };
            return match res {
                Ok(qr) => {
                    self.commit()?;
                    Ok(qr)
                }
                Err(e) => {
                    let _ = self.rollback();
                    Err(e)
                }
            };
        }

        // Inside an active MVCC transaction!
        match stmt {
            Statement::Select(sel) => {
                self.flush_pending_gin_fts()?;
                let snap = self.active.as_ref().unwrap().snapshot;
                self.db.exec_select_at_snapshot(sel, params, &snap)
            }
            Statement::Insert(ins) => {
                if matches!(ins.source, InsertSource::Query(_)) {
                    self.flush_pending_gin_fts()?;
                }
                self.exec_insert_in_txn(ins, params)
            }
            Statement::Update(upd) => {
                if upd.from.is_some() {
                    self.flush_pending_gin_fts()?;
                }
                self.exec_update_in_txn(upd, params)
            }
            Statement::Delete(del) => {
                if del.using.is_some() {
                    self.flush_pending_gin_fts()?;
                }
                self.exec_delete_in_txn(del, params)
            }
            Statement::VacuumInto(_) => Err(DovetailError::TxnAborted(
                "VACUUM INTO cannot run inside an active transaction".into(),
            )),
            other => {
                self.flush_pending_gin_fts()?;
                if let Some(ref mut tx) = self.active {
                    tx.last_table = None;
                }
                self.db.execute_stmt(other, params)
            }
        }
    }

    /// Zero-decode in-place fixed-Int64 column UPDATE inside an active explicit transaction:
    /// copies raw row bytes into `scratch_row_buf`, patches `xmin` + null bitmap + 8-byte fixed offset(s)
    /// without decoding any untouched TEXT/JSONB columns, and writes back in a single `upsert_checked`!
    fn patch_fixed_i64_in_active_txn_entry(
        &mut self,
        table_id: TableId,
        entry: &TableEntry,
        pk: i64,
        patches: &[(usize, usize, usize)], // (col_idx, fixed_offset, param_idx)
        params: &[Value],
    ) -> Result<bool> {
        self.db.ensure_writable()?;
        let key = encode_i64_key(pk);
        let snap = self.active.as_ref().unwrap().snapshot;
        let schema = &entry.schema;

        // Validate NOT NULL upfront before latching/modifying any page.
        for &(ci, _, pidx) in patches {
            if matches!(params[pidx], Value::Null) && !schema.layouts[ci].nullable {
                return Err(DovetailError::InvalidArgument(format!(
                    "NULL value not allowed in NOT NULL column '{}'",
                    schema.columns[ci].name
                )));
            }
        }

        if !self.active.as_ref().unwrap().has_written {
            self.db.wait_for_checkpoint();
        }
        let newly_locked = self.db.lock_mgr.try_lock_8(table_id, key, snap.txn_id)?;
        if let Some(shard) = newly_locked {
            let tx = self.active.as_mut().unwrap();
            tx.locked_keys.push((table_id, key));
            tx.locked_shard_mask |= 1u64 << shard;
        }
        {
            let tx = self.active.as_mut().unwrap();
            if !tx.has_written {
                tx.has_written = true;
                self.db.begin_write_txn();
            }
        }

        let mut stack_patches = [(0usize, 0usize, None); 8];
        let mut heap_patches: Vec<(usize, usize, Option<i64>)> = Vec::new();
        let patch_vals: &[(usize, usize, Option<i64>)] = if patches.len() <= stack_patches.len() {
            for (slot, &(ci, rel_off, pidx)) in stack_patches.iter_mut().zip(patches.iter()) {
                *slot = match &params[pidx] {
                    Value::Int64(v) => (ci, rel_off, Some(*v)),
                    Value::Null => (ci, rel_off, None),
                    _ => unreachable!(),
                };
            }
            &stack_patches[..patches.len()]
        } else {
            heap_patches.reserve(patches.len());
            for &(ci, rel_off, pidx) in patches {
                match &params[pidx] {
                    Value::Int64(v) => heap_patches.push((ci, rel_off, Some(*v))),
                    Value::Null => heap_patches.push((ci, rel_off, None)),
                    _ => unreachable!(),
                }
            }
            &heap_patches
        };

        // Ultra-fast single-traversal in-place leaf patch (ZERO second traversal, ZERO cell reallocation!)
        let cur_lsn = self.db.wal.current_lsn();
        {
            let db = &self.db;
            let vis = db.txn_mgr.visibility_guard();
            let mut pushed_vs = false;
            let scratch = &mut self.scratch_row_buf;
            let in_place_res = entry.tree.update_inline_in_place(&key, cur_lsn, |row_bytes| {
                let Some((prev_xmin, prev_xmax)) = row_xmin_xmax(row_bytes) else {
                    return Ok(None);
                };
                if vis.has_write_conflict(prev_xmin, &snap)
                    || (prev_xmax != 0 && vis.has_write_conflict(prev_xmax, &snap))
                {
                    return Err(DovetailError::TxnAborted(
                        "Snapshot Isolation write-write conflict (First-Committer-Wins)".into(),
                    ));
                }
                if !vis.is_visible(prev_xmin, prev_xmax, &snap) {
                    return Ok(None);
                }
                let old_row: Arc<[u8]> = Arc::from(&*row_bytes);
                if !try_patch_fixed_i64_in_place(row_bytes, schema, snap.txn_id, &patch_vals) {
                    return Ok(None);
                }
                if prev_xmin != snap.txn_id && prev_xmax == 0 {
                    db.version_store.push_old_version(
                        table_id,
                        &key,
                        prev_xmin,
                        snap.txn_id,
                        old_row.clone(),
                    );
                    pushed_vs = true;
                }
                scratch.clear();
                scratch.extend_from_slice(row_bytes);
                Ok(Some(old_row))
            });
            drop(vis);
            let in_place = match in_place_res {
                Ok(v) => v,
                Err(e) => {
                    if newly_locked.is_some() {
                        self.db.lock_mgr.unlock_one_8(table_id, key, snap.txn_id);
                        self.active.as_mut().unwrap().locked_keys.pop();
                    }
                    return Err(e);
                }
            };
            if let Some(prev_bytes) = in_place {
                let tx = self.active.as_mut().unwrap();
                tx.undo_log.push(SessionUndo::RestorePrevious {
                    table_id,
                    key,
                    prev_bytes,
                    pushed_to_version_store: pushed_vs,
                });
                let (start, end) = tx.wal_arena.push(&self.scratch_row_buf)?;
                tx.wal_entries.push(SessionWalEntry {
                    table_id,
                    key,
                    start,
                    end,
                    is_delete: false,
                });
                return Ok(true);
            }
        }

        // Fallback path for compressed/overflow rows, header growth (e.g. NULL added), or VersionStore rows
        let found = {
            let vis = self.db.txn_mgr.visibility_guard();
            let mut copied = false;
            let in_tree = entry.tree.get_with(&key, |bytes| {
                if let Ok(view) = RowView::new(bytes, schema) {
                    if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                        self.scratch_row_buf.clear();
                        self.scratch_row_buf.extend_from_slice(bytes);
                        copied = true;
                        return true;
                    }
                }
                false
            })?;
            drop(vis);
            if in_tree == Some(true) && copied {
                true
            } else if let Some(old_b) = self.db.find_older_version(&entry, &key, &snap)? {
                self.scratch_row_buf.clear();
                self.scratch_row_buf.extend_from_slice(&old_b);
                true
            } else {
                false
            }
        };
        if !found {
            return Ok(false);
        }

        if !try_patch_fixed_i64_in_place(&mut self.scratch_row_buf, schema, snap.txn_id, &patch_vals)
        {
            let mut vals = RowView::new(&self.scratch_row_buf, schema)?.decode_all();
            for &(ci, _, pidx) in patches {
                vals[ci] = params[pidx].clone();
            }
            encode_row(schema, snap.txn_id, 0, &vals, &mut self.scratch_row_buf)?;
        }

        let db = &self.db;
        let vis = db.txn_mgr.visibility_guard();
        let mut kept: Option<Arc<[u8]>> = None;
        let prev_opt = entry
            .tree
            .upsert_checked(&key, &self.scratch_row_buf, cur_lsn, |prev_bytes| {
                if let Some((prev_xmin, prev_xmax)) = row_xmin_xmax(prev_bytes) {
                    if vis.has_write_conflict(prev_xmin, &snap)
                        || (prev_xmax != 0 && vis.has_write_conflict(prev_xmax, &snap))
                    {
                        return Err(DovetailError::TxnAborted(
                            "Snapshot Isolation write-write conflict (First-Committer-Wins)".into(),
                        ));
                    }
                    if kept.is_none() && prev_xmin != snap.txn_id && prev_xmax == 0 {
                        let old_row: Arc<[u8]> = prev_bytes.into();
                        db.version_store.push_old_version(
                            table_id,
                            &key,
                            prev_xmin,
                            snap.txn_id,
                            old_row.clone(),
                        );
                        kept = Some(old_row);
                    }
                }
                Ok(kept.clone().unwrap_or_else(|| prev_bytes.into()))
            })?;
        drop(vis);

        let tx = self.active.as_mut().unwrap();
        match prev_opt {
            Some(prev_bytes) => {
                tx.undo_log.push(SessionUndo::RestorePrevious {
                    table_id,
                    key,
                    pushed_to_version_store: kept.is_some(),
                    prev_bytes,
                });
            }
            None => {
                tx.undo_log.push(SessionUndo::DeleteInserted { table_id, key });
            }
        }
        let (start, end) = tx.wal_arena.push(&self.scratch_row_buf)?;
        tx.wal_entries.push(SessionWalEntry {
            table_id,
            key,
            start,
            end,
            is_delete: false,
        });
        Ok(true)
    }

    fn put_row_in_active_txn(&mut self, table_id: TableId, pk: i64, values: &[Value]) -> Result<()> {
        let entry = self.db.get_table(table_id)?;
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        self.write_row_in_active_txn_entry(table_id, &entry, has_indexes, pk, values, true)
    }

    fn insert_row_in_active_txn(
        &mut self,
        table_id: TableId,
        pk: i64,
        values: &[Value],
        allow_overwrite: bool,
    ) -> Result<()> {
        let entry = self.db.get_table(table_id)?;
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        self.write_row_in_active_txn_entry(table_id, &entry, has_indexes, pk, values, allow_overwrite)
    }

    fn put_row_in_active_txn_entry(
        &mut self,
        table_id: TableId,
        entry: &TableEntry,
        has_indexes: bool,
        pk: i64,
        values: &[Value],
    ) -> Result<()> {
        self.write_row_in_active_txn_entry(table_id, entry, has_indexes, pk, values, true)
    }

    fn write_row_in_active_txn_entry(
        &mut self,
        table_id: TableId,
        entry: &TableEntry,
        has_indexes: bool,
        pk: i64,
        values: &[Value],
        allow_overwrite: bool,
    ) -> Result<()> {
        self.db.ensure_writable()?;
        let key = encode_i64_key(pk);
        let snap = self.active.as_ref().unwrap().snapshot;

        let locks_before = self.active.as_ref().unwrap().locked_keys.len();
        if !self.active.as_ref().unwrap().has_written {
            self.db.wait_for_checkpoint();
        }
        let newly_locked = self.db.lock_mgr.try_lock_8(table_id, key, snap.txn_id)?;
        if let Some(shard) = newly_locked {
            let tx = self.active.as_mut().unwrap();
            tx.locked_keys.push((table_id, key));
            tx.locked_shard_mask |= 1u64 << shard;
        }

        // Enable NO-STEAL protection before dirtying any B+Tree page in this explicit txn.
        {
            let tx = self.active.as_mut().unwrap();
            if !tx.has_written {
                tx.has_written = true;
                self.db.begin_write_txn();
            }
        }

        // Encode into reusable scratch buffer (ZERO per-row heap allocation!)
        if let Err(e) = encode_row(&entry.schema, snap.txn_id, 0, values, &mut self.scratch_row_buf) {
            self.unlock_since(locks_before);
            return Err(e);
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
        // Fast-path A: O(1) rightmost-leaf append for strict INSERTs (key guaranteed strictly > max key).
        let mut kept: Option<Arc<[u8]>> = None;
        let prev_res = if !allow_overwrite
            && entry
                .tree
                .try_append_rightmost(&key, &self.scratch_row_buf, cur_lsn)?
        {
            Ok(None)
        } else {
            let db = &self.db;
            let vis = db.txn_mgr.visibility_guard();
            let prev = entry
                .tree
                .upsert_checked(&key, &self.scratch_row_buf, cur_lsn, |prev_bytes| {
                    if let Some((prev_xmin, prev_xmax)) = row_xmin_xmax(prev_bytes) {
                        if !allow_overwrite && vis.is_live_for_insert(prev_xmin, prev_xmax, snap.txn_id) {
                            return Err(DovetailError::DuplicateKey);
                        }
                        if vis.has_write_conflict(prev_xmin, &snap)
                            || (prev_xmax != 0 && vis.has_write_conflict(prev_xmax, &snap))
                        {
                            return Err(DovetailError::TxnAborted(
                                "Snapshot Isolation write-write conflict (First-Committer-Wins)"
                                    .into(),
                            ));
                        }
                        // Publish old version into VersionStore BEFORE overwriting B+Tree leaf so
                        // concurrent snapshot readers NEVER observe a gap between B+Tree and VersionStore!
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
            prev
        };
        let prev_opt = match prev_res {
            Ok(p) => p,
            Err(e) => {
                self.unlock_since(locks_before);
                return Err(e);
            }
        };

        // A committed tombstone (`xmax != 0`) was already unindexed at DELETE time;
        // do NOT treat it as an indexed prior row (otherwise GIN/FTS set-diff skips shared tokens!).
        let prev_is_live_indexed = prev_opt
            .as_deref()
            .and_then(row_xmin_xmax)
            .map_or(prev_opt.is_some(), |(_, xmax)| xmax == 0);

        let mut has_gin_fts = false;
        if has_indexes {
            let idxs_guard = entry.json_indexes.read().unwrap();
            for idx in idxs_guard.values() {
                if matches!(
                    idx.kind,
                    crate::json_index::JsonIndexKind::Gin | crate::json_index::JsonIndexKind::Fts
                ) {
                    has_gin_fts = true;
                    continue;
                }
                let old_row = prev_opt.as_deref().filter(|_| prev_is_live_indexed);
                idx.replace_row(&entry.schema, &key, old_row, &self.scratch_row_buf, cur_lsn)?;
            }
        }

        let tx = self.active.as_mut().unwrap();
        let undo_idx = tx.undo_log.len();
        if has_gin_fts {
            tx.pending_gin_fts.push(PendingGinFtsDelta {
                table_id,
                key,
                old_bytes: if prev_is_live_indexed {
                    prev_opt.as_deref().map(<[u8]>::to_vec)
                } else {
                    None
                },
                new_bytes: Some(self.scratch_row_buf.clone()),
                undo_idx,
            });
        }
        if let Some(prev_bytes) = prev_opt {
            if !prev_bytes.is_empty() {
                tx.undo_log.push(SessionUndo::RestorePrevious {
                    table_id,
                    key,
                    pushed_to_version_store: kept.is_some(),
                    prev_bytes,
                });
            }
        } else {
            tx.undo_log.push(SessionUndo::DeleteInserted { table_id, key });
        }

        let (start, end) = tx.wal_arena.push(&self.scratch_row_buf)?;
        tx.wal_entries.push(SessionWalEntry {
            table_id,
            key,
            start,
            end,
            is_delete: false,
        });
        Ok(())
    }

    /// Deletes rows of a table without indexes, or replaces them by `new_rows`: their encoded bytes and the
    /// end of each. Returns the number of rows changed. Keys in order are fastest. After an error the caller
    /// must undo the statement.
    fn write_rows_in_active_txn(
        &mut self,
        table_id: TableId,
        entry: &TableEntry,
        keys: &[[u8; 8]],
        new_rows: Option<(&[u8], &[usize])>,
    ) -> Result<u64> {
        self.db.ensure_writable()?;
        if keys.is_empty() {
            return Ok(0);
        }
        let db = &self.db;
        let tx = self.active.as_mut().unwrap();
        let snap = tx.snapshot;
        // As in `write_row_in_active_txn_entry`.
        if !tx.has_written {
            tx.has_written = true;
            db.begin_write_txn();
        }
        let vis = db.txn_mgr.visibility_guard();
        let conflicts = |xmin, xmax| {
            vis.has_write_conflict(xmin, &snap) || (xmax != 0 && vis.has_write_conflict(xmax, &snap))
        };
        const MIN_RUN: usize = 64;
        let mut in_run = keys.len() >= MIN_RUN && keys.is_sorted();
        let mut changed = 0;
        let mut recorded = None;
        // Locks are taken for all following keys of a block. `ahead` are the new ones of keys not reached yet.
        let (mut locked_to, mut block, mut ahead) = (0, 0, 0u64);
        // The last versions without a conflict, and whether they are visible. Neighbours often have the same.
        let mut checked = None;
        let result = entry.tree.update_many(keys, db.wal.current_lsn(), |i, old, out| {
            let key = keys[i];
            if i >= locked_to {
                let mut wanted = 0;
                block = lock_block(key).0;
                for &next in &keys[i..] {
                    let (next_block, bit) = lock_block(next);
                    if next_block != block {
                        break;
                    }
                    wanted |= bit;
                    locked_to += 1;
                }
                let (new, shard) = db.lock_mgr.try_lock_block(table_id, block, wanted, snap.txn_id)?;
                ahead = new;
                tx.locked_shard_mask |= 1u64 << shard;
            }
            let bit = lock_block(key).1;
            let newly_locked = ahead & bit != 0;
            if newly_locked {
                ahead &= !bit;
                tx.locked_keys.push((table_id, key));
            }
            let versions = old.and_then(row_xmin_xmax);
            let visible = match (versions, checked) {
                (None, _) => false,
                (Some(versions), Some((last, visible))) if versions == last => visible,
                (Some((xmin, xmax)), _) => {
                    if conflicts(xmin, xmax) {
                        return Err(DovetailError::TxnAborted(
                            "Snapshot Isolation write-write conflict (First-Committer-Wins)".into(),
                        ));
                    }
                    let visible = vis.is_visible(xmin, xmax, &snap);
                    checked = Some(((xmin, xmax), visible));
                    visible
                }
            };
            match new_rows {
                Some((bytes, ends)) => {
                    let start = i.checked_sub(1).map_or(0, |previous| ends[previous]);
                    out.extend_from_slice(&bytes[start..ends[i]]);
                }
                None => match (old, versions) {
                    (Some(old), Some((xmin, _))) if visible => {
                        rewrite_row_mvcc(old, xmin, snap.txn_id, out);
                    }
                    _ => {
                        if newly_locked {
                            db.lock_mgr.unlock_one_8(table_id, key, snap.txn_id);
                            tx.locked_keys.pop();
                        }
                        return Ok(false);
                    }
                },
            }
            if recorded == Some(i) {
                return Ok(true);
            }
            let (start, end) = match new_rows {
                Some(_) => tx.wal_arena.push(out)?,
                None => (0, 0),
            };
            // Snapshot readers must find the old version before it leaves the tree.
            tx.undo_log.push(match old {
                Some(old) => {
                    let (xmin, _) = versions.unwrap_or((snap.txn_id, 0));
                    let keep = xmin != snap.txn_id;
                    in_run = in_run
                        && (!keep || db.version_store.push_to_run(table_id, key, xmin, snap.txn_id, old));
                    if keep && in_run {
                        SessionUndo::RestoreFromRun { table_id, key }
                    } else {
                        let prev_bytes: Arc<[u8]> = old.into();
                        if keep {
                            let old_row = prev_bytes.clone();
                            db.version_store.push_old_version(table_id, &key, xmin, snap.txn_id, old_row);
                        }
                        SessionUndo::RestorePrevious {
                            table_id,
                            key,
                            prev_bytes,
                            pushed_to_version_store: keep,
                        }
                    }
                }
                None => SessionUndo::DeleteInserted { table_id, key },
            });
            tx.wal_entries.push(SessionWalEntry {
                table_id,
                key,
                start,
                end,
                is_delete: new_rows.is_none(),
            });
            changed += 1;
            recorded = Some(i);
            Ok(true)
        });
        if ahead != 0 {
            db.lock_mgr.unlock_block(table_id, block, ahead, snap.txn_id);
        }
        result?;
        Ok(changed)
    }

    fn delete_row_in_active_txn(&mut self, table_id: TableId, pk: i64) -> Result<bool> {
        self.db.ensure_writable()?;
        let entry = self.db.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let snap = self.active.as_ref().unwrap().snapshot;

        let locks_before = self.active.as_ref().unwrap().locked_keys.len();
        if !self.active.as_ref().unwrap().has_written {
            self.db.wait_for_checkpoint();
        }
        let newly_locked = self.db.lock_mgr.try_lock_8(table_id, key, snap.txn_id)?;
        if let Some(shard) = newly_locked {
            let tx = self.active.as_mut().unwrap();
            tx.locked_keys.push((table_id, key));
            tx.locked_shard_mask |= 1u64 << shard;
        }

        let Some(existing) = entry.tree.get_with(&key, |row| Arc::<[u8]>::from(row))? else {
            if newly_locked.is_some() {
                self.db.lock_mgr.unlock_one_8(table_id, key, snap.txn_id);
                self.active.as_mut().unwrap().locked_keys.pop();
            }
            return Ok(false);
        };
        let Some((prev_xmin, prev_xmax)) = row_xmin_xmax(&existing) else {
            if newly_locked.is_some() {
                self.db.lock_mgr.unlock_one_8(table_id, key, snap.txn_id);
                self.active.as_mut().unwrap().locked_keys.pop();
            }
            return Ok(false);
        };
        {
            let vis = self.db.txn_mgr.visibility_guard();
            if vis.has_write_conflict(prev_xmin, &snap)
                || (prev_xmax != 0 && vis.has_write_conflict(prev_xmax, &snap))
            {
                drop(vis);
                if newly_locked.is_some() {
                    self.db.lock_mgr.unlock_one_8(table_id, key, snap.txn_id);
                    self.active.as_mut().unwrap().locked_keys.pop();
                }
                return Err(DovetailError::TxnAborted(
                    "Snapshot Isolation write-write conflict on DELETE".into(),
                ));
            }
            if !vis.is_visible(prev_xmin, prev_xmax, &snap) {
                drop(vis);
                if newly_locked.is_some() {
                    self.db.lock_mgr.unlock_one_8(table_id, key, snap.txn_id);
                    self.active.as_mut().unwrap().locked_keys.pop();
                }
                return Ok(false);
            }
        }

        if entry.has_unique_index() {
            if let Err(e) = self.lock_unique_keys(&entry, &key, Some(&existing), None) {
                self.unlock_since(locks_before);
                return Err(e);
            }
        }

        let tombstoned = tombstone_row_bytes(&existing, snap.txn_id);

        // Enable NO-STEAL protection before dirtying any B+Tree page in this explicit txn.
        {
            let tx = self.active.as_mut().unwrap();
            if !tx.has_written {
                tx.has_written = true;
                self.db.begin_write_txn();
            }
        }

        let cur_lsn = self.db.wal.current_lsn();
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        // Indexes no longer return the row, and a later insert of the same key replaces it.
        let keep_old_version = prev_xmin != snap.txn_id;
        if keep_old_version {
            self.db.version_store.push_old_version(
                table_id,
                &key,
                prev_xmin,
                snap.txn_id,
                existing.clone(),
            );
        }
        entry.tree.insert(&key, &tombstoned, cur_lsn, true)?;
        let mut has_gin_fts = false;
        if has_indexes {
            let idxs_guard = entry.json_indexes.read().unwrap();
            for idx in idxs_guard.values() {
                if matches!(
                    idx.kind,
                    crate::json_index::JsonIndexKind::Gin | crate::json_index::JsonIndexKind::Fts
                ) {
                    has_gin_fts = true;
                    continue;
                }
                idx.unindex_row(&entry.schema, &key, &existing, cur_lsn)?;
            }
        }
        let tx = self.active.as_mut().unwrap();
        let undo_idx = tx.undo_log.len();
        if has_gin_fts {
            tx.pending_gin_fts.push(PendingGinFtsDelta {
                table_id,
                key,
                old_bytes: Some(existing.to_vec()),
                new_bytes: None,
                undo_idx,
            });
        }
        tx.undo_log.push(SessionUndo::RestorePrevious {
            table_id,
            key,
            prev_bytes: existing,
            pushed_to_version_store: keep_old_version,
        });
        tx.wal_entries.push(SessionWalEntry {
            table_id,
            key,
            start: 0,
            end: 0,
            is_delete: true,
        });
        Ok(true)
    }

    fn exec_insert_in_txn(&mut self, ins: &InsertStmt, params: &[Value]) -> Result<QueryResult> {
        let (tid, entry, has_indexes) = {
            let cached = self
                .active
                .as_ref()
                .and_then(|tx| tx.last_table.as_ref())
                .filter(|(n, _, _, _)| n == &ins.table_name)
                .map(|(_, tid, e, hi)| (*tid, e.clone(), *hi));
            if let Some(hit) = cached {
                hit
            } else {
                let tid = self.db.table_id(&ins.table_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Table '{}' not found", ins.table_name))
                })?;
                let entry = self.db.get_table(tid)?;
                let hi = !entry.json_indexes.read().unwrap().is_empty();
                if let Some(ref mut tx) = self.active {
                    tx.last_table = Some((ins.table_name.clone(), tid, entry.clone(), hi));
                }
                (tid, entry, hi)
            }
        };
        let schema = &entry.schema;

        // Ultra-fast zero-allocation path for simple single-row `INSERT INTO tbl VALUES ($1, $2, ...)`!
        if !has_indexes
            && ins.columns.is_none()
            && ins.on_conflict.is_none()
            && ins.returning.is_none()
            && !entry.constraints.synthetic_pk
            && entry.constraints.auto_inc_col.is_none()
            && entry.constraints.check_exprs.is_empty()
            && entry.constraints.foreign_keys.is_empty()
            && entry.constraints.unique_cols.is_empty()
            && entry.constraints.unique_groups.is_empty()
            && self.db.trigger_count.load(AtomicOrdering::Acquire) == 0
        {
            if let InsertSource::Values(expr_rows) = &ins.source {
                if expr_rows.len() == 1 && expr_rows[0].len() == schema.columns.len() {
                    let row_exprs = &expr_rows[0];
                    // Fast-path 1: direct 1:1 `VALUES ($1, $2, ..., $N)` with exact parameter types
                    // -> ZERO Value::Text String cloning and ZERO Vec<Value> copying!
                    if params.len() >= row_exprs.len()
                        && row_exprs.iter().enumerate().all(|(ci, e)| {
                            matches!(e, Expr::Param(p) if *p == ci + 1)
                                && (matches!(params[ci], Value::Null)
                                    || params[ci].data_type()
                                        == Some(schema.columns[ci].data_type))
                        })
                    {
                        let pk = match params[schema.primary_key_col] {
                            Value::Int64(id) => id,
                            _ => {
                                return Err(DovetailError::InvalidArgument(
                                    "Primary key must be an integer".into(),
                                ));
                            }
                        };
                        self.write_row_in_active_txn_entry(
                            tid,
                            &entry,
                            false,
                            pk,
                            &params[..row_exprs.len()],
                            ins.or_replace,
                        )?;
                        return Ok(QueryResult::empty(1));
                    }

                    // Fast-path 2: mix of Params & Literals (reuses scratch_row_vals)
                    let mut fast_ok = true;
                    let mut vals = std::mem::take(&mut self.scratch_row_vals);
                    vals.clear();
                    for (ci, e) in row_exprs.iter().enumerate() {
                        let target_dt = schema.columns[ci].data_type;
                        let raw_val = match e {
                            Expr::Param(idx) if *idx >= 1 && *idx <= params.len() => {
                                params[*idx - 1].clone()
                            }
                            Expr::Literal(Literal::Null) => Value::Null,
                            Expr::Literal(Literal::Bool(b)) => Value::Bool(*b),
                            Expr::Literal(Literal::Int(n)) => Value::Int64(*n),
                            Expr::Literal(Literal::Float(f)) => Value::Float64(*f),
                            Expr::Literal(Literal::String(s)) => Value::Text(s.clone()),
                            _ => {
                                fast_ok = false;
                                break;
                            }
                        };
                        let coerced = if matches!(raw_val, Value::Null) {
                            Value::Null
                        } else if raw_val.data_type() == Some(target_dt) {
                            raw_val
                        } else {
                            cast_value(raw_val, target_dt, self.db.json_dict())?
                        };
                        vals.push(coerced);
                    }
                    if fast_ok {
                        let pk = match vals[schema.primary_key_col] {
                            Value::Int64(id) => id,
                            _ => {
                                self.scratch_row_vals = vals;
                                return Err(DovetailError::InvalidArgument(
                                    "Primary key must be an integer".into(),
                                ));
                            }
                        };
                        let res = self.write_row_in_active_txn_entry(
                            tid,
                            &entry,
                            false,
                            pk,
                            &vals,
                            ins.or_replace,
                        );
                        self.scratch_row_vals = vals;
                        res?;
                        return Ok(QueryResult::empty(1));
                    }
                    self.scratch_row_vals = vals;
                }
            }
        }

        let empty_layout = RowLayout {
            columns: Vec::new(),
        };

        let col_map: Option<Vec<usize>> = match &ins.columns {
            Some(names) => {
                let mut m = Vec::with_capacity(names.len());
                for n in names {
                    let idx = schema.column_index(n).ok_or_else(|| {
                        DovetailError::InvalidSchema(format!("Column '{}' not found", n))
                    })?;
                    m.push(idx);
                }
                Some(m)
            }
            None => None,
        };

        let snap = self.active.as_ref().unwrap().snapshot;
        let raw_rows: Vec<Vec<Value>> = match &ins.source {
            InsertSource::Values(expr_rows) => {
                let mut out = Vec::with_capacity(expr_rows.len());
                for row_exprs in expr_rows {
                    let mut vals = Vec::with_capacity(row_exprs.len());
                    for e in row_exprs {
                        let bound = bind_expr(e, &empty_layout, params)?;
                        vals.push(eval_bound(&bound, &[], self.db.json_dict())?);
                    }
                    out.push(vals);
                }
                out
            }
            InsertSource::Query(q) => self.db.exec_select_at_snapshot(q, params, &snap)?.rows,
        };

        // Snapshot statement-level undo boundary so multi-row INSERT rolls back atomically on ANY error!
        let (stmt_undo_len, stmt_wal_len, stmt_arena_len, stmt_locked_len) = {
            let tx = self.active.as_ref().unwrap();
            (
                tx.undo_log.len(),
                tx.wal_entries.len(),
                tx.wal_arena.len(),
                tx.locked_keys.len(),
            )
        };

        let stmt_res: Result<Vec<Vec<Value>>> = (|| {
            let mut affected_rows: Vec<Vec<Value>> = Vec::new();
            for src_vals in raw_rows {
                let mut row_vals: Vec<Value> = entry
                    .constraints
                    .defaults
                    .iter()
                    .map(|d| d.clone().unwrap_or(Value::Null))
                    .collect();
                for (pos, raw_val) in src_vals.into_iter().enumerate() {
                    let target_col = match &col_map {
                        Some(m) => *m.get(pos).ok_or_else(|| {
                            DovetailError::InvalidArgument("Too many VALUES in INSERT".into())
                        })?,
                        None => pos,
                    };
                    if target_col >= schema.columns.len() {
                        return Err(DovetailError::InvalidArgument(
                            "Too many VALUES in INSERT".into(),
                        ));
                    }
                    let target_dt = schema.columns[target_col].data_type;
                    row_vals[target_col] = if matches!(raw_val, Value::Null) {
                        Value::Null
                    } else if raw_val.data_type() == Some(target_dt) {
                        raw_val
                    } else {
                        cast_value(raw_val, target_dt, self.db.json_dict())?
                    };
                }
                if let Some(ai_col) = entry.constraints.auto_inc_col {
                    if matches!(row_vals[ai_col], Value::Null) {
                        let next_id = entry
                            .constraints
                            .next_auto_inc
                            .fetch_add(1, AtomicOrdering::AcqRel) as i64;
                        row_vals[ai_col] = Value::Int64(next_id);
                    } else if let Value::Int64(explicit_id) = row_vals[ai_col] {
                        if explicit_id >= 0 {
                            let next_needed = (explicit_id as u64) + 1;
                            entry
                                .constraints
                                .next_auto_inc
                                .fetch_max(next_needed, AtomicOrdering::AcqRel);
                        }
                    }
                }
                let pk = if entry.constraints.synthetic_pk {
                    entry
                        .constraints
                        .next_auto_inc
                        .fetch_add(1, AtomicOrdering::AcqRel) as i64
                } else {
                    match row_vals[schema.primary_key_col] {
                        Value::Int64(id) => id,
                        _ => {
                            return Err(DovetailError::InvalidArgument(
                                "Primary key must be an integer".into(),
                            ));
                        }
                    }
                };
                if let Some(ref conflict) = ins.on_conflict {
                    if let Some((conflict_pk, existing_row)) =
                        self.db.find_insert_conflict(&entry, tid, pk, &row_vals, &snap)?
                    {
                        match &conflict.action {
                            dovetail_sql::OnConflictAction::DoNothing => continue,
                            dovetail_sql::OnConflictAction::DoUpdate(assigns) => {
                                let updated = self.db.eval_on_conflict_update(
                                    &entry,
                                    &ins.table_name,
                                    existing_row.clone(),
                                    &row_vals,
                                    assigns,
                                    params,
                                )?;
                                self.db.enforce_check_constraints(&entry, &updated)?;
                                self.db
                                    .enforce_unique_constraints(&entry, conflict_pk, &updated)?;
                                self.db
                                    .enforce_foreign_keys_on_write(&entry, &updated, &snap)?;
                                trigger::fire_triggers_in_conn(
                                    self,
                                    &ins.table_name,
                                    schema,
                                    TriggerTiming::Before,
                                    TriggerEvent::Update,
                                    Some(&existing_row),
                                    Some(&updated),
                                )?;
                                self.enforce_foreign_keys_on_update_in_txn(
                                    &ins.table_name,
                                    schema,
                                    &existing_row,
                                    &updated,
                                    &snap,
                                )?;
                                self.put_row_in_active_txn(tid, conflict_pk, &updated)?;
                                trigger::fire_triggers_in_conn(
                                    self,
                                    &ins.table_name,
                                    schema,
                                    TriggerTiming::After,
                                    TriggerEvent::Update,
                                    Some(&existing_row),
                                    Some(&updated),
                                )?;
                                affected_rows.push(updated);
                                continue;
                            }
                        }
                    }
                }
                self.db.enforce_check_constraints(&entry, &row_vals)?;
                self.db.enforce_unique_constraints(&entry, pk, &row_vals)?;
                self.db
                    .enforce_foreign_keys_on_write(&entry, &row_vals, &snap)?;
                trigger::fire_triggers_in_conn(
                    self,
                    &ins.table_name,
                    schema,
                    TriggerTiming::Before,
                    TriggerEvent::Insert,
                    None,
                    Some(&row_vals),
                )?;
                match self.insert_row_in_active_txn(tid, pk, &row_vals, ins.or_replace) {
                    Ok(()) => {}
                    Err(DovetailError::DuplicateKey)
                        if matches!(
                            ins.on_conflict.as_ref().map(|c| &c.action),
                            Some(dovetail_sql::OnConflictAction::DoNothing)
                        ) =>
                    {
                        continue;
                    }
                    Err(DovetailError::DuplicateKey)
                        if matches!(
                            ins.on_conflict.as_ref().map(|c| &c.action),
                            Some(dovetail_sql::OnConflictAction::DoUpdate(_))
                        ) =>
                    {
                        return Err(DovetailError::TxnAborted(
                            "Snapshot Isolation write-write conflict on UPSERT".into(),
                        ));
                    }
                    Err(e) => return Err(e),
                }
                trigger::fire_triggers_in_conn(
                    self,
                    &ins.table_name,
                    schema,
                    TriggerTiming::After,
                    TriggerEvent::Insert,
                    None,
                    Some(&row_vals),
                )?;
                affected_rows.push(row_vals);
            }
            Ok(affected_rows)
        })();

        let affected_rows = match stmt_res {
            Ok(rows) => rows,
            Err(e) => {
                // Atomic statement-level rollback inside explicit transaction!
                let cur_lsn = self.db.wal.current_lsn();
                let tx = self.active.as_mut().unwrap();
                let txn_id = tx.snapshot.txn_id;
                tx.pending_gin_fts.retain(|d| d.undo_idx < stmt_undo_len);
                Self::apply_undo_entries(
                    &self.db,
                    &mut tx.undo_log,
                    stmt_undo_len,
                    txn_id,
                    cur_lsn,
                    tx.gin_fts_flushed_watermark,
                );
                tx.gin_fts_flushed_watermark = tx.gin_fts_flushed_watermark.min(stmt_undo_len);
                tx.wal_entries.truncate(stmt_wal_len);
                tx.wal_arena.truncate(stmt_arena_len);
                for &(t, k) in &tx.locked_keys[stmt_locked_len..] {
                    self.db.lock_mgr.unlock_one_8(t, k, txn_id);
                }
                tx.locked_keys.truncate(stmt_locked_len);
                return Err(e);
            }
        };
        self.db.build_dml_result(
            &ins.table_name,
            &entry.schema,
            &affected_rows,
            ins.returning.as_deref(),
            params,
        )
    }

    fn enforce_foreign_keys_on_update_in_txn(
        &mut self,
        parent_table_name: &str,
        parent_schema: &TableSchema,
        old_row: &[Value],
        new_row: &[Value],
        snap: &Snapshot,
    ) -> Result<()> {
        if !self.db.has_foreign_keys.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        let all_tables = self.db.all_tables();
        let mut actions: Vec<(Arc<TableEntry>, ForeignKeyDef, Value, Vec<(i64, Vec<Value>)>)> =
            Vec::new();

        for child in &all_tables {
            if child.constraints.foreign_keys.is_empty() {
                continue;
            }
            for fk in &child.constraints.foreign_keys {
                if !fk.ref_table.eq_ignore_ascii_case(parent_table_name) {
                    continue;
                }
                let Some(pcol) = parent_schema.column_index(&fk.ref_col) else {
                    continue;
                };
                let old_val = &old_row[pcol];
                let new_val = &new_row[pcol];
                if matches!(old_val, Value::Null)
                    || crate::exec::expr::compare_values(old_val, new_val)
                        == Some(std::cmp::Ordering::Equal)
                {
                    continue;
                }

                let matching_children =
                    self.db.find_matching_fk_child_rows(child, fk.col_idx, old_val, snap)?;

                if matching_children.is_empty() {
                    continue;
                }
                if fk.on_update == dovetail_sql::ForeignKeyAction::Restrict {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Foreign key ON UPDATE RESTRICT violation: '{}.{}' still references '{}'",
                        child.schema.name,
                        child.schema.columns[fk.col_idx].name,
                        parent_table_name
                    )));
                }
                actions.push((
                    child.clone(),
                    fk.clone(),
                    new_val.clone(),
                    matching_children,
                ));
            }
        }

        for (child, fk, new_val, matching_children) in actions {
            let ctid = child.schema.table_id;
            for (cpk, old_crow) in matching_children {
                let mut new_crow = old_crow.clone();
                new_crow[fk.col_idx] = match fk.on_update {
                    dovetail_sql::ForeignKeyAction::Cascade => new_val.clone(),
                    dovetail_sql::ForeignKeyAction::SetNull => Value::Null,
                    dovetail_sql::ForeignKeyAction::Restrict => unreachable!(),
                };
                self.enforce_foreign_keys_on_update_in_txn(
                    &child.schema.name,
                    &child.schema,
                    &old_crow,
                    &new_crow,
                    snap,
                )?;
                self.put_row_in_active_txn(ctid, cpk, &new_crow)?;
            }
        }
        Ok(())
    }

    fn enforce_foreign_keys_on_delete_in_txn(
        &mut self,
        parent_table_name: &str,
        parent_schema: &TableSchema,
        deleted_row: &[Value],
        snap: &Snapshot,
    ) -> Result<()> {
        if !self.db.has_foreign_keys.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        let all_tables = self.db.all_tables();
        let mut actions: Vec<(Arc<TableEntry>, ForeignKeyDef, Vec<(i64, Vec<Value>)>)> = Vec::new();

        for child in &all_tables {
            if child.constraints.foreign_keys.is_empty() {
                continue;
            }
            for fk in &child.constraints.foreign_keys {
                if !fk.ref_table.eq_ignore_ascii_case(parent_table_name) {
                    continue;
                }
                let Some(pcol) = parent_schema.column_index(&fk.ref_col) else {
                    continue;
                };
                let target_val = &deleted_row[pcol];
                if matches!(target_val, Value::Null) {
                    continue;
                }

                let matching_children =
                    self.db
                        .find_matching_fk_child_rows(child, fk.col_idx, target_val, snap)?;

                if matching_children.is_empty() {
                    continue;
                }
                if fk.on_delete == dovetail_sql::ForeignKeyAction::Restrict {
                    return Err(DovetailError::InvalidArgument(format!(
                        "Foreign key RESTRICT violation: '{}.{}' still references '{}'",
                        child.schema.name,
                        child.schema.columns[fk.col_idx].name,
                        parent_table_name
                    )));
                }
                actions.push((child.clone(), fk.clone(), matching_children));
            }
        }

        for (child, fk, matching_children) in &actions {
            if fk.on_delete == dovetail_sql::ForeignKeyAction::Cascade {
                for (_, crow) in matching_children {
                    self.db.check_fk_restrict_recursive(
                        &all_tables,
                        &child.schema.name,
                        &child.schema,
                        crow,
                        snap,
                    )?;
                }
            }
        }

        for (child, fk, matching_children) in actions {
            let ctid = child.schema.table_id;
            match fk.on_delete {
                dovetail_sql::ForeignKeyAction::Restrict => unreachable!(),
                dovetail_sql::ForeignKeyAction::Cascade => {
                    for (cpk, crow) in matching_children {
                        self.enforce_foreign_keys_on_delete_in_txn(
                            &child.schema.name,
                            &child.schema,
                            &crow,
                            snap,
                        )?;
                        self.delete_row_in_active_txn(ctid, cpk)?;
                    }
                }
                dovetail_sql::ForeignKeyAction::SetNull => {
                    for (cpk, mut crow) in matching_children {
                        crow[fk.col_idx] = Value::Null;
                        self.put_row_in_active_txn(ctid, cpk, &crow)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn exec_update_in_txn(&mut self, upd: &UpdateStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.db.table_id(&upd.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", upd.table_name))
        })?;
        let entry = self.db.get_table(tid)?;
        let target_alias = upd.alias.as_deref().unwrap_or(&upd.table_name);
        let target_width = entry.schema.columns.len();
        let snap = self.active.as_ref().unwrap().snapshot;

        let has_triggers = self.db.trigger_count.load(AtomicOrdering::Acquire) > 0;
        let has_fks = self.db.has_foreign_keys.load(AtomicOrdering::Acquire);
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        let need_returning = upd.returning.is_some();

        // Snapshot statement-level undo boundary so multi-row UPDATE rolls back atomically on ANY error!
        let (stmt_undo_len, stmt_wal_len, stmt_arena_len, stmt_locked_len) = {
            let tx = self.active.as_ref().unwrap();
            (
                tx.undo_log.len(),
                tx.wal_entries.len(),
                tx.wal_arena.len(),
                tx.locked_keys.len(),
            )
        };

        let stmt_res: Result<(u64, Vec<Vec<Value>>)> = if upd.from.is_none() {
            let layout = RowLayout::from_schema(target_alias, &entry.schema);
            let mut matched = self.db.find_matching_rows(
                tid,
                &entry,
                &layout,
                upd.where_clause.as_ref(),
                params,
                &snap,
            )?;
            let mut bound_assigns = Vec::with_capacity(upd.assignments.len());
            for (col_name, expr) in &upd.assignments {
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                let be = bind_expr(expr, &layout, params)?;
                bound_assigns.push((col_idx, entry.schema.columns[col_idx].data_type, be));
            }
            let need_old_row = has_triggers || has_fks;
            let constraints = &entry.constraints;
            // Nothing but the row itself has to be read or changed.
            let in_batches = matched.len() > 1
                && !need_old_row
                && !has_indexes
                && constraints.foreign_keys.is_empty()
                && constraints.unique_cols.is_empty()
                && constraints.unique_groups.is_empty()
                && !bound_assigns.iter().any(|(col, _, _)| *col == entry.schema.primary_key_col);
            (|| {
                let mut updated_rows = if need_returning {
                    Vec::with_capacity(matched.len())
                } else {
                    Vec::new()
                };
                let mut updated_count = 0u64;
                let mut eval_vals: Vec<Value> = Vec::with_capacity(bound_assigns.len());
                if in_batches {
                    // One row is used for all, so that values are neither allocated nor copied again.
                    let read = |col: usize| bound_assigns.iter().any(|(_, _, be)| be.reads(col));
                    let assigned = |col: usize| bound_assigns.iter().filter(|(c, _, _)| *c == col).count();
                    let keep: Vec<bool> = (0..target_width).map(|c| assigned(c) > 0 && !read(c)).collect();
                    let same_for_all: Vec<bool> = bound_assigns
                        .iter()
                        .map(|(c, _, be)| matches!(be, BoundExpr::Literal(_)) && keep[*c] && assigned(*c) == 1)
                        .collect();
                    let mut keys: Vec<[u8; 8]> = Vec::new();
                    let (mut new_rows, mut ends) = (Vec::new(), Vec::new());
                    let mut row = Vec::new();
                    let mut first = true;
                    while let Some(pk) = matched.next_into(&mut row, &keep) {
                        let changing = || {
                            let all = bound_assigns.iter().zip(&same_for_all);
                            all.filter(|(_, same)| first || !**same).map(|(assign, _)| assign)
                        };
                        for (_, dt, be) in changing() {
                            let raw = eval_bound(be, &row, self.db.json_dict())?;
                            eval_vals.push(if matches!(raw, Value::Null) || raw.data_type() == Some(*dt) {
                                raw
                            } else {
                                cast_value(raw, *dt, self.db.json_dict())?
                            });
                        }
                        for ((col, _, _), val) in changing().zip(eval_vals.drain(..)) {
                            row[*col] = val;
                        }
                        first = false;
                        self.db.enforce_check_constraints(&entry, &row)?;
                        encode_row(&entry.schema, snap.txn_id, 0, &row, &mut self.scratch_row_buf)?;
                        keys.push(encode_i64_key(pk));
                        new_rows.extend_from_slice(&self.scratch_row_buf);
                        ends.push(new_rows.len());
                        if need_returning {
                            updated_rows.push(row.clone());
                        }
                        if matched.len() == 0 || keys.len() == UPDATE_BATCH || new_rows.len() >= UPDATE_BATCH_BYTES {
                            let batch = Some((&new_rows[..], &ends[..]));
                            updated_count += self.write_rows_in_active_txn(tid, &entry, &keys, batch)?;
                            keys.clear();
                            new_rows.clear();
                            ends.clear();
                        }
                    }
                    return Ok((updated_count, updated_rows));
                }
                for (old_pk, mut row) in matched {
                    eval_vals.clear();
                    for &(_, dt, ref be) in &bound_assigns {
                        let raw = eval_bound(be, &row, self.db.json_dict())?;
                        let coerced = if matches!(raw, Value::Null) {
                            Value::Null
                        } else if raw.data_type() == Some(dt) {
                            raw
                        } else {
                            cast_value(raw, dt, self.db.json_dict())?
                        };
                        eval_vals.push(coerced);
                    }
                    let old_row_opt = if need_old_row {
                        Some(row.clone())
                    } else {
                        None
                    };
                    for ((col_idx, _, _), val) in bound_assigns.iter().zip(eval_vals.drain(..)) {
                        row[*col_idx] = val;
                    }
                    let new_pk = if entry.constraints.synthetic_pk {
                        old_pk
                    } else {
                        match row[entry.schema.primary_key_col] {
                            Value::Int64(id) => id,
                            _ => continue,
                        }
                    };
                    self.db.enforce_check_constraints(&entry, &row)?;
                    self.db.enforce_unique_constraints(&entry, old_pk, &row)?;
                    if new_pk != old_pk {
                        if self
                            .db
                            .get_row_i64_at_snapshot(tid, new_pk, &snap)?
                            .is_some()
                        {
                            return Err(DovetailError::DuplicateKey);
                        }
                    }
                    if has_fks || !entry.constraints.foreign_keys.is_empty() {
                        self.db.enforce_foreign_keys_on_write(&entry, &row, &snap)?;
                    }
                    if has_triggers {
                        trigger::fire_triggers_in_conn(
                            self,
                            &upd.table_name,
                            &entry.schema,
                            TriggerTiming::Before,
                            TriggerEvent::Update,
                            old_row_opt.as_deref(),
                            Some(&row),
                        )?;
                    }
                    if has_fks {
                        self.enforce_foreign_keys_on_update_in_txn(
                            &upd.table_name,
                            &entry.schema,
                            old_row_opt.as_ref().unwrap(),
                            &row,
                            &snap,
                        )?;
                    }
                    if new_pk != old_pk {
                        self.delete_row_in_active_txn(tid, old_pk)?;
                    }
                    self.put_row_in_active_txn_entry(tid, &entry, has_indexes, new_pk, &row)?;
                    if has_triggers {
                        trigger::fire_triggers_in_conn(
                            self,
                            &upd.table_name,
                            &entry.schema,
                            TriggerTiming::After,
                            TriggerEvent::Update,
                            old_row_opt.as_deref(),
                            Some(&row),
                        )?;
                    }
                    if need_returning {
                        updated_rows.push(row);
                    }
                    updated_count += 1;
                }
                Ok((updated_count, updated_rows))
            })()
        } else {
            let from_factor = upd.from.as_ref().unwrap();
            let target_layout = RowLayout::from_schema(target_alias, &entry.schema);
            let all_target = self.db.scan_table_rows_with_pk_and_filter(
                tid,
                &entry,
                &target_layout,
                None,
                params,
                &snap,
            )?;
            let mut cur_layout = RowLayout {
                columns: Vec::with_capacity(1 + target_width),
            };
            cur_layout
                .columns
                .push(("\0__upd_pk".to_string(), "__pk".to_string()));
            cur_layout.columns.extend(target_layout.columns.clone());
            let mut cur_rows: Vec<Vec<Value>> = all_target
                .into_iter()
                .map(|(pk, row)| {
                    let mut v = Vec::with_capacity(1 + target_width);
                    v.push(Value::Int64(pk));
                    v.extend(row);
                    v
                })
                .collect();

            let empty_ctes = HashMap::new();
            let (f_layout, f_rows, _) = self.db.load_table_factor(
                from_factor,
                Vec::new(),
                params,
                &snap,
                &empty_ctes,
            )?;
            let (next_l, next_r) = execute_join(
                dovetail_sql::JoinType::Cross,
                &cur_layout,
                cur_rows,
                &f_layout,
                f_rows,
                None,
                params,
                self.db.json_dict(),
            )?;
            cur_layout = next_l;
            cur_rows = next_r;
            for join in &upd.joins {
                let (r_layout, r_rows, _) = self.db.load_table_factor(
                    &join.right,
                    Vec::new(),
                    params,
                    &snap,
                    &empty_ctes,
                )?;
                let (nl, nr) = self.db.apply_join_clause(
                    join,
                    cur_layout,
                    cur_rows,
                    r_layout,
                    r_rows,
                    params,
                )?;
                cur_layout = nl;
                cur_rows = nr;
            }
            if let Some(ref w) = upd.where_clause {
                let bw = bind_expr(w, &cur_layout, params)?;
                crate::exec::expr::retain_matching(&mut cur_rows, &bw, self.db.json_dict())?;
            }
            let mut seen_pks = HashSet::new();
            let mut eval_rows = Vec::new();
            for full_row in cur_rows {
                let Value::Int64(pk) = full_row[0] else {
                    continue;
                };
                if seen_pks.insert(pk) {
                    let old_target = full_row[1..=target_width].to_vec();
                    eval_rows.push((pk, old_target, full_row));
                }
            }
            let mut bound_assigns = Vec::with_capacity(upd.assignments.len());
            for (col_name, expr) in &upd.assignments {
                let col_idx = entry.schema.column_index(col_name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Column '{}' not found", col_name))
                })?;
                let be = bind_expr(expr, &cur_layout, params)?;
                bound_assigns.push((col_idx, entry.schema.columns[col_idx].data_type, be));
            }
            (|| {
                let mut updated_rows = if need_returning {
                    Vec::with_capacity(eval_rows.len())
                } else {
                    Vec::new()
                };
                let mut updated_count = 0u64;
                for (old_pk, old_row, eval_row) in eval_rows {
                    let mut new_row = old_row.clone();
                    for (col_idx, dt, be) in &bound_assigns {
                        let raw = eval_bound(be, &eval_row, self.db.json_dict())?;
                        new_row[*col_idx] = if matches!(raw, Value::Null) {
                            Value::Null
                        } else if raw.data_type() == Some(*dt) {
                            raw
                        } else {
                            cast_value(raw, *dt, self.db.json_dict())?
                        };
                    }
                    let new_pk = if entry.constraints.synthetic_pk {
                        old_pk
                    } else {
                        match new_row[entry.schema.primary_key_col] {
                            Value::Int64(id) => id,
                            _ => continue,
                        }
                    };
                    self.db.enforce_check_constraints(&entry, &new_row)?;
                    self.db
                        .enforce_unique_constraints(&entry, old_pk, &new_row)?;
                    if new_pk != old_pk {
                        if self
                            .db
                            .get_row_i64_at_snapshot(tid, new_pk, &snap)?
                            .is_some()
                        {
                            return Err(DovetailError::DuplicateKey);
                        }
                    }
                    self.db
                        .enforce_foreign_keys_on_write(&entry, &new_row, &snap)?;
                    if has_triggers {
                        trigger::fire_triggers_in_conn(
                            self,
                            &upd.table_name,
                            &entry.schema,
                            TriggerTiming::Before,
                            TriggerEvent::Update,
                            Some(&old_row),
                            Some(&new_row),
                        )?;
                    }
                    if has_fks {
                        self.enforce_foreign_keys_on_update_in_txn(
                            &upd.table_name,
                            &entry.schema,
                            &old_row,
                            &new_row,
                            &snap,
                        )?;
                    }
                    if new_pk != old_pk {
                        self.delete_row_in_active_txn(tid, old_pk)?;
                    }
                    self.put_row_in_active_txn_entry(tid, &entry, has_indexes, new_pk, &new_row)?;
                    if has_triggers {
                        trigger::fire_triggers_in_conn(
                            self,
                            &upd.table_name,
                            &entry.schema,
                            TriggerTiming::After,
                            TriggerEvent::Update,
                            Some(&old_row),
                            Some(&new_row),
                        )?;
                    }
                    if need_returning {
                        updated_rows.push(new_row);
                    }
                    updated_count += 1;
                }
                Ok((updated_count, updated_rows))
            })()
        };

        let (updated_count, updated_rows) = match stmt_res {
            Ok(pair) => pair,
            Err(e) => {
                let cur_lsn = self.db.wal.current_lsn();
                let tx = self.active.as_mut().unwrap();
                let txn_id = tx.snapshot.txn_id;
                tx.pending_gin_fts.retain(|d| d.undo_idx < stmt_undo_len);
                Self::apply_undo_entries(
                    &self.db,
                    &mut tx.undo_log,
                    stmt_undo_len,
                    txn_id,
                    cur_lsn,
                    tx.gin_fts_flushed_watermark,
                );
                tx.gin_fts_flushed_watermark = tx.gin_fts_flushed_watermark.min(stmt_undo_len);
                tx.wal_entries.truncate(stmt_wal_len);
                tx.wal_arena.truncate(stmt_arena_len);
                for &(t, k) in &tx.locked_keys[stmt_locked_len..] {
                    self.db.lock_mgr.unlock_one_8(t, k, txn_id);
                }
                tx.locked_keys.truncate(stmt_locked_len);
                return Err(e);
            }
        };
        if !need_returning {
            return Ok(QueryResult::empty(updated_count));
        }
        self.db.build_dml_result(
            &upd.table_name,
            &entry.schema,
            &updated_rows,
            upd.returning.as_deref(),
            params,
        )
    }

    fn exec_delete_in_txn(&mut self, del: &DeleteStmt, params: &[Value]) -> Result<QueryResult> {
        let tid = self.db.table_id(&del.table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", del.table_name))
        })?;
        let entry = self.db.get_table(tid)?;
        let target_alias = del.alias.as_deref().unwrap_or(&del.table_name);
        let target_width = entry.schema.columns.len();
        let snap = self.active.as_ref().unwrap().snapshot;

        let has_triggers = self.db.trigger_count.load(AtomicOrdering::Acquire) > 0;
        let has_fks = self.db.has_foreign_keys.load(AtomicOrdering::Acquire);
        let has_indexes = !entry.json_indexes.read().unwrap().is_empty();
        let need_returning = del.returning.is_some();

        // Snapshot statement-level undo boundary so multi-row DELETE rolls back atomically on ANY error!
        let (stmt_undo_len, stmt_wal_len, stmt_arena_len, stmt_locked_len) = {
            let tx = self.active.as_ref().unwrap();
            (
                tx.undo_log.len(),
                tx.wal_entries.len(),
                tx.wal_arena.len(),
                tx.locked_keys.len(),
            )
        };

        // Zero-decode fast path for single-table PK-range DELETE inside an explicit txn when no triggers/FKs/RETURNING!
        if del.using.is_none()
            && !need_returning
            && !has_triggers
            && !has_fks
            && entry.constraints.foreign_keys.is_empty()
        {
            if let Some(w) = del.where_clause.as_ref() {
                if let Some((start_k, end_k, exact_match)) =
                    crate::exec::try_extract_pk_range(w, &entry, target_alias, params)
                {
                    if exact_match {
                        let vis = self.db.txn_mgr.visibility_guard();
                        let schema = &entry.schema;
                        let mut pks: Vec<[u8; 8]> = Vec::new();
                        let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
                        entry.tree.scan_range(
                            start_k.as_ref().map(|k| k.as_slice()),
                            end_k.as_ref().map(|k| k.as_slice()),
                            |k, bytes| {
                                if k.len() == 8 {
                                    if let Ok(view) = dovetail_storage::RowView::new(bytes, schema) {
                                        if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                                            let mut pk_be = [0u8; 8];
                                            pk_be.copy_from_slice(k);
                                            pks.push(pk_be);
                                        } else if vis.may_have_older_version(view.xmin(), &snap) {
                                            fallback_keys.push(k.to_vec());
                                        }
                                    }
                                }
                                true
                            },
                        )?;
                        drop(vis);
                        for k in fallback_keys {
                            if k.len() == 8
                                && self.db.find_older_version(&entry, &k, &snap)?
                                    .is_some()
                            {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(&k);
                                pks.push(pk_be);
                            }
                        }
                        let del_res: Result<u64> = (|| {
                            if !has_indexes {
                                return self.write_rows_in_active_txn(tid, &entry, &pks, None);
                            }
                            let mut deleted = 0u64;
                            for pk in pks {
                                let pk = dovetail_storage::decode_i64_key(&pk);
                                if self.delete_row_in_active_txn(tid, pk)? {
                                    deleted += 1;
                                }
                            }
                            Ok(deleted)
                        })();
                        match del_res {
                            Ok(deleted) => return Ok(QueryResult::empty(deleted)),
                            Err(e) => {
                                let cur_lsn = self.db.wal.current_lsn();
                                let tx = self.active.as_mut().unwrap();
                                let txn_id = tx.snapshot.txn_id;
                                tx.pending_gin_fts.retain(|d| d.undo_idx < stmt_undo_len);
                                Self::apply_undo_entries(
                                    &self.db,
                                    &mut tx.undo_log,
                                    stmt_undo_len,
                                    txn_id,
                                    cur_lsn,
                                    tx.gin_fts_flushed_watermark,
                                );
                                tx.gin_fts_flushed_watermark =
                                    tx.gin_fts_flushed_watermark.min(stmt_undo_len);
                                tx.wal_entries.truncate(stmt_wal_len);
                                tx.wal_arena.truncate(stmt_arena_len);
                                for &(t, k) in &tx.locked_keys[stmt_locked_len..] {
                                    self.db.lock_mgr.unlock_one_8(t, k, txn_id);
                                }
                                tx.locked_keys.truncate(stmt_locked_len);
                                return Err(e);
                            }
                        }
                    }
                }
            }
        }

        let matched: crate::exec::MatchedRows = if let Some(ref using_factor) = del.using {
            let target_layout = RowLayout::from_schema(target_alias, &entry.schema);
            let all_target = self.db.scan_table_rows_with_pk_and_filter(
                tid,
                &entry,
                &target_layout,
                None,
                params,
                &snap,
            )?;
            let mut cur_layout = RowLayout {
                columns: Vec::with_capacity(1 + target_width),
            };
            cur_layout
                .columns
                .push(("\0__del_pk".to_string(), "__pk".to_string()));
            cur_layout.columns.extend(target_layout.columns.clone());
            let mut cur_rows: Vec<Vec<Value>> = all_target
                .into_iter()
                .map(|(pk, row)| {
                    let mut v = Vec::with_capacity(1 + target_width);
                    v.push(Value::Int64(pk));
                    v.extend(row);
                    v
                })
                .collect();

            let empty_ctes = HashMap::new();
            let (u_layout, u_rows, _) = self.db.load_table_factor(
                using_factor,
                Vec::new(),
                params,
                &snap,
                &empty_ctes,
            )?;
            let (next_l, next_r) = execute_join(
                dovetail_sql::JoinType::Cross,
                &cur_layout,
                cur_rows,
                &u_layout,
                u_rows,
                None,
                params,
                self.db.json_dict(),
            )?;
            cur_layout = next_l;
            cur_rows = next_r;
            for join in &del.joins {
                let (r_layout, r_rows, _) = self.db.load_table_factor(
                    &join.right,
                    Vec::new(),
                    params,
                    &snap,
                    &empty_ctes,
                )?;
                let (nl, nr) = self.db.apply_join_clause(
                    join,
                    cur_layout,
                    cur_rows,
                    r_layout,
                    r_rows,
                    params,
                )?;
                cur_layout = nl;
                cur_rows = nr;
            }
            if let Some(ref w) = del.where_clause {
                let bw = bind_expr(w, &cur_layout, params)?;
                crate::exec::expr::retain_matching(&mut cur_rows, &bw, self.db.json_dict())?;
            }
            let mut seen_pks = HashSet::new();
            let mut out = Vec::new();
            for full_row in cur_rows {
                if let Value::Int64(pk) = full_row[0] {
                    if seen_pks.insert(pk) {
                        out.push((pk, full_row[1..=target_width].to_vec()));
                    }
                }
            }
            out.into()
        } else {
            let layout = RowLayout::from_schema(target_alias, &entry.schema);
            self.db.find_matching_rows(
                tid,
                &entry,
                &layout,
                del.where_clause.as_ref(),
                params,
                &snap,
            )?
        };

        let stmt_res: Result<(u64, Vec<Vec<Value>>)> = (|| {
            if !has_fks && !has_triggers && !need_returning && !has_indexes {
                let keys = matched.into_keys();
                return Ok((self.write_rows_in_active_txn(tid, &entry, &keys, None)?, Vec::new()));
            }
            let mut deleted_rows = if need_returning {
                Vec::with_capacity(matched.len())
            } else {
                Vec::new()
            };
            let mut deleted_count = 0u64;
            for (pk, row) in matched {
                if has_fks {
                    self.enforce_foreign_keys_on_delete_in_txn(
                        &del.table_name,
                        &entry.schema,
                        &row,
                        &snap,
                    )?;
                }
                if has_triggers {
                    trigger::fire_triggers_in_conn(
                        self,
                        &del.table_name,
                        &entry.schema,
                        TriggerTiming::Before,
                        TriggerEvent::Delete,
                        Some(&row),
                        None,
                    )?;
                }
                if self.delete_row_in_active_txn(tid, pk)? {
                    if has_triggers {
                        trigger::fire_triggers_in_conn(
                            self,
                            &del.table_name,
                            &entry.schema,
                            TriggerTiming::After,
                            TriggerEvent::Delete,
                            Some(&row),
                            None,
                        )?;
                    }
                    if need_returning {
                        deleted_rows.push(row);
                    }
                    deleted_count += 1;
                }
            }
            Ok((deleted_count, deleted_rows))
        })();

        let (deleted_count, deleted_rows) = match stmt_res {
            Ok(pair) => pair,
            Err(e) => {
                let cur_lsn = self.db.wal.current_lsn();
                let tx = self.active.as_mut().unwrap();
                let txn_id = tx.snapshot.txn_id;
                tx.pending_gin_fts.retain(|d| d.undo_idx < stmt_undo_len);
                Self::apply_undo_entries(
                    &self.db,
                    &mut tx.undo_log,
                    stmt_undo_len,
                    txn_id,
                    cur_lsn,
                    tx.gin_fts_flushed_watermark,
                );
                tx.gin_fts_flushed_watermark = tx.gin_fts_flushed_watermark.min(stmt_undo_len);
                tx.wal_entries.truncate(stmt_wal_len);
                tx.wal_arena.truncate(stmt_arena_len);
                for &(t, k) in &tx.locked_keys[stmt_locked_len..] {
                    self.db.lock_mgr.unlock_one_8(t, k, txn_id);
                }
                tx.locked_keys.truncate(stmt_locked_len);
                return Err(e);
            }
        };
        if !need_returning {
            return Ok(QueryResult::empty(deleted_count));
        }
        self.db.build_dml_result(
            &del.table_name,
            &entry.schema,
            &deleted_rows,
            del.returning.as_deref(),
            params,
        )
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        if let Some(mut tx) = self.active.take() {
            self.rollback_state(&mut tx);
        }
    }
}
