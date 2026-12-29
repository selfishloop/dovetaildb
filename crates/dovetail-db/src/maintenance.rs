//! Checkpoints, `VACUUM`, backups and `PRAGMA integrity_check`.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dovetail_common::sync::Turn;
use dovetail_common::{DovetailError, Lsn, PageId, Result};
use dovetail_storage::{rewrite_row_mvcc, row_xmin_xmax, BTree, FileLock, Pager, PendingFlush, RowView};
use dovetail_txn::Snapshot;
use dovetail_wal::{SyncMode, WalCut, WalManager, WalPayload, WalStats};

use crate::catalog::{self, Catalog, Change, TableEntry, TableState, CATALOG_TABLE, DICT_KEY};
use crate::json_index::{EntrySet, JsonIndex, JsonIndexKind};
use crate::{
    vacuum_ready_path_for, vacuum_stage_path_for, wal_path_for, write_vacuum_ready_marker, Database, DatabaseOptions,
    CHECKPOINT_RETRY, WRITER_PAUSE,
};

#[derive(Default)]
pub(crate) struct CheckpointStats {
    pub completed: AtomicU64,
    pub last_us: AtomicU64,
}

/// A checkpoint that still has to wait for the disk. Commits go on meanwhile.
struct PendingCheckpoint {
    /// Nothing if everything is in the file already.
    work: Option<(PendingFlush, WalCut)>,
    wal: Arc<WalManager>,
    stats: Arc<CheckpointStats>,
    started: Instant,
}

impl PendingCheckpoint {
    fn finish(self) -> Result<()> {
        self.finish_with(&mut |_| ())
    }

    fn finish_with(self, pace: &mut dyn FnMut(f64)) -> Result<()> {
        if let Some((flush, cut)) = self.work {
            flush.finish_with(pace)?;
            dovetail_common::failpoint::check("ckpt_after_data_before_wal_reset");
            self.wal.finish_checkpoint(cut)?;
        }
        self.stats.last_us.store(self.started.elapsed().as_micros() as u64, Ordering::Release);
        self.stats.completed.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }
}

/// Spreads a checkpoint over the time in which others commit, because they wait for the same disk.
struct Pace {
    wal: Arc<WalManager>,
    turn: Arc<Turn>,
    /// Size of the log at the start, and how much it may grow until the end.
    start: u64,
    room: u64,
    /// Size of the log at the last look.
    seen: u64,
    /// Whether it had grown lately.
    is_busy: bool,
    /// When the last part of the work began.
    last: Instant,
}

impl Pace {
    /// So many times as long as the work before it is the longest pause.
    const REST: u32 = 4;
    const MAX_REST: Duration = Duration::from_millis(250);
    const SLICE: Duration = Duration::from_millis(5);
    /// A commit that waits behind our own work gets so much time before nobody seems to be there.
    const PATIENCE: Duration = Duration::from_millis(20);

    fn new(db: &Database) -> Self {
        let start = db.wal.wal_bytes();
        let room = db.auto_checkpoint_threshold.max(1);
        Self { wal: db.wal.clone(), turn: db.checkpoint_turn.clone(), start, room, seen: start, is_busy: true, last: Instant::now() }
    }

    /// `done` is the share of the work that is finished.
    fn rest(&mut self, done: f64) {
        let begun = Instant::now();
        let limit = (Self::REST * (begun - self.last)).min(Self::MAX_REST);
        let mut changed = begun;
        loop {
            let size = self.wal.wal_bytes();
            if size != self.seen {
                (self.seen, self.is_busy, changed) = (size, true, Instant::now());
            } else if changed.elapsed() >= Self::PATIENCE {
                self.is_busy = false;
            }
            let grown = size.saturating_sub(self.start) as f64 / self.room as f64;
            if !self.is_busy || grown >= done || begun.elapsed() >= limit || self.turn.is_awaited() {
                break;
            }
            std::thread::sleep(Self::SLICE);
        }
        self.last = Instant::now();
    }
}

impl Database {
    /// Writes the names of new JSON keys to the log. Must come before the commit of rows that use them,
    /// and without `checkpoint_gate`.
    pub(crate) fn log_json_keys(&self) -> Result<()> {
        if self.json_dict.len() <= self.logged_keys.load(Ordering::Acquire) {
            return Ok(());
        }
        let _gate = self.checkpoint_gate.read().unwrap();
        let _order = self.logging_keys.lock().unwrap();
        let (first, len) = (self.logged_keys.load(Ordering::Acquire), self.json_dict.len());
        if first < len {
            let names = (first..len).filter_map(|id| self.json_dict.resolve(id as u32)).collect();
            self.log_change(&Change::Keys { first, names })?;
            self.logged_keys.store(len, Ordering::Release);
        }
        Ok(())
    }

    /// Writes a change that does not belong to a transaction. The caller holds `checkpoint_gate`.
    pub(crate) fn log_change(&self, change: &Change) -> Result<()> {
        let value = change.encode();
        let row = WalPayload::PutRow { table_id: CATALOG_TABLE, key: vec![0; 8], value };
        self.wal.append_batch_and_commit(self.txn_mgr.reserve_txn_id(), &[row])?;
        Ok(())
    }

    /// Brings the stored catalog up to date.
    fn store_catalog(&self, lsn: Lsn) -> Result<()> {
        // Names that are added while the others are written go to the log.
        self.logged_keys.store(self.json_dict.len(), Ordering::Release);
        let mut entries = self.catalog().encode();
        entries.insert(DICT_KEY.to_vec(), self.json_dict.encode());
        let mut gone = vec![];
        self.catalog_tree.scan_range(None, None, |key, value| {
            match entries.get(key) {
                Some(new) if new == value => {
                    entries.remove(key);
                }
                Some(_) => {}
                None => gone.push(key.to_vec()),
            }
            true
        })?;
        for key in gone {
            self.catalog_tree.delete(&key, lsn)?;
        }
        for (key, value) in entries {
            self.catalog_tree.insert(&key, &value, lsn, true)?;
        }
        Ok(())
    }

    /// Gives back the pages of dropped trees that nobody reads anymore, after the next flush.
    fn free_dropped_trees(&self) -> Result<()> {
        let unused = |tree: &mut Arc<BTree>| Arc::strong_count(tree) == 1;
        let trees: Vec<Arc<BTree>> = self.dropped.lock().unwrap().extract_if(.., unused).collect();
        for tree in trees {
            for page in tree.all_pages()? {
                self.pool.defer_free_page(page);
            }
        }
        Ok(())
    }

    /// Drops old row versions that no snapshot needs, if enough of them have piled up.
    pub(crate) fn collect_old_versions(&self) {
        const MIN_VERSIONS: usize = 64;
        let versions = self.version_store.len();
        if versions >= MIN_VERSIONS || (versions > 0 && !self.txn_mgr.has_active_txns()) {
            let oldest = self.txn_mgr.oldest_needed_ts();
            let _ = self.version_store.gc(oldest, &self.txn_mgr);
            self.version_store.move_to_disk(&self.txn_mgr);
            if self.version_store.is_empty() {
                self.clear_old_index_keys();
            }
        }
    }

    /// Skips what is locked: a later call or lookup clears it.
    fn clear_old_index_keys(&self) {
        let Ok(catalog) = self.catalog.try_read() else {
            return;
        };
        for index in catalog.tables.values().flat_map(|t| &t.indexes) {
            index.old_keys.clear();
        }
    }

    /// Opportunistically triggers an automatic checkpoint when WAL bytes exceed `wal_checkpoint_threshold_bytes`.
    pub(crate) fn maybe_auto_checkpoint(&self) {
        let due = || self.wal.wal_bytes() >= self.auto_checkpoint_threshold;
        if self.auto_checkpoint_threshold == 0 || !due() {
            return;
        }
        let Some(turn) = self.checkpoint_turn.try_take() else {
            return;
        };
        let mut next = self.next_auto_checkpoint.lock().unwrap();
        let too_early = next.is_some_and(|t| Instant::now() < t);
        if !due() || (too_early && self.pool.has_active_write_txns()) {
            return;
        }
        // Waiting for the disk is left to another thread, as this one belongs to somebody who commits.
        match self.begin_between_writers() {
            Ok(Some(pending)) => {
                *next = None;
                let mut pace = (self.wal.sync_mode() == SyncMode::Full).then(|| Pace::new(self));
                let finish = move || {
                    // If it fails, the log has everything, and the next commit tries again.
                    let _ = pending.finish_with(&mut |done| {
                        if let Some(pace) = &mut pace {
                            pace.rest(done)
                        }
                    });
                    drop(turn);
                };
                let thread = std::thread::Builder::new().name("dovetail-checkpoint".into()).spawn(finish).ok();
                *self.checkpoint_thread.lock().unwrap() = thread;
            }
            _ => *next = Some(Instant::now() + CHECKPOINT_RETRY),
        }
    }

    /// Begins a checkpoint as soon as no transaction has written anything uncommitted. With several clients
    /// such a moment may never come by itself, so new write transactions wait for a short time.
    ///
    /// Returns `None` if a transaction stays open for longer. The caller has the `checkpoint_turn`.
    fn begin_between_writers(&self) -> Result<Option<PendingCheckpoint>> {
        struct Pause<'a>(&'a Database);
        impl Drop for Pause<'_> {
            fn drop(&mut self) {
                let _lock = self.0.pause_lock.lock().unwrap_or_else(|e| e.into_inner());
                self.0.writers_paused.store(false, Ordering::SeqCst);
                self.0.pause_ended.notify_all();
            }
        }
        if !self.pool.has_active_write_txns() {
            if let Some(pending) = self.begin_checkpoint()? {
                return Ok(Some(pending));
            }
        }
        self.writers_paused.store(true, Ordering::SeqCst);
        let _pause = Pause(self);
        let end = Instant::now() + WRITER_PAUSE;
        loop {
            if !self.pool.has_active_write_txns() {
                // A transaction that did not see the pause may still begin before the checkpoint.
                if let Some(pending) = self.begin_checkpoint()? {
                    return Ok(Some(pending));
                }
            }
            if Instant::now() >= end {
                return Ok(None);
            }
            std::thread::sleep(std::time::Duration::from_micros(100));
        }
    }

    /// Reclaims empty B+Tree leaf pages across all tables and secondary indexes back to the free list (`VACUUM`),
    /// then checkpoints the compacted state. Returns total pages reclaimed.
    /// Reclaims fragmented space across all tables & indexes and physically compacts + shrinks
    /// both `.dtdb` and `.dtwal` on disk (matching SQLite `VACUUM` semantics!).
    ///
    /// Waits for running statements and blocks new ones until it is done: the file is replaced by a
    /// compacted copy, which would miss anything written in the meantime.
    pub fn vacuum(&self) -> Result<usize> {
        self.ensure_writable()?;
        let _exclusive = self.ops.exclusive()?;
        let _turn = self.checkpoint_turn.take();

        // Transactions and temporary tables need their pages where they are.
        if self.txn_mgr.has_active_txns() || self.catalog().has_temporary() {
            let mut total_reclaimed = 0usize;
            for tree in self.catalog().trees() {
                total_reclaimed += tree.vacuum_empty_leaves()?;
            }
            if let Some(pending) = self.begin_checkpoint()? {
                pending.finish()?;
            }
            return Ok(total_reclaimed);
        }

        // Full physical compaction: rebuild cleanly into a deterministic sibling file `<db>.dtvacuum`,
        // fsync it, write CRC-verified `<db>.dtvacuum.ready` marker BEFORE touching live `.dtdb`,
        // then replace `.dtdb` in-place, truncate `.dtwal`, and remove the marker + staging file!
        let old_pages = self.pager.meta_snapshot().page_count as usize;
        let tmp_path = vacuum_stage_path_for(self.pager.path());
        let ready_path = vacuum_ready_path_for(self.pager.path());
        let _ = std::fs::remove_file(&ready_path);
        for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill", ".dtspill2"] {
            let _ = std::fs::remove_file(format!("{}{}", tmp_path.display(), s));
        }

        let compacted = match self.vacuum_into_inner(&tmp_path, true) {
            Ok((_, file)) => file,
            Err(e) => {
                let _ = std::fs::remove_file(&ready_path);
                for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill", ".dtspill2"] {
                    let _ = std::fs::remove_file(format!("{}{}", tmp_path.display(), s));
                }
                return Err(e);
            }
        };
        // Durable commit marker for the compacted image: if the process crashes anytime during
        // `replace_with_compacted_file` or before `wal.reset_and_truncate`, `Database::open` replays
        // `<db>.dtvacuum` cleanly into `<db>` with zero corruption or data loss!
        write_vacuum_ready_marker(&tmp_path, &ready_path)?;

        let new_pages = {
            let _ckpt_w = self.checkpoint_gate.write().unwrap();
            let new_meta = self.pager.replace_with_compacted_file(compacted)?;
            self.pool.invalidate_all_clean();
            self.catalog_tree.set_root_page_id(new_meta.catalog_root_page);

            let mut entries = BTreeMap::new();
            self.catalog_tree.scan_range(None, None, |key, value| {
                entries.insert(key.to_vec(), value.to_vec());
                true
            })?;
            let mut open = |_: &[u8], root: PageId| Ok(Arc::new(BTree::open(self.pool.clone(), root)));
            let loaded = catalog::load(&entries, &self.json_dict, &mut open)?;
            // Not through `set_catalog`: the pages of the old trees are gone with the old file.
            let old = std::mem::replace(&mut *self.catalog.write().unwrap(), Arc::new(loaded.catalog));
            for entry in old.tables.values() {
                entry.state.current.store(catalog::GONE, Ordering::SeqCst);
            }
            self.dropped.lock().unwrap().clear();
            self.wal.reset_and_truncate(new_meta.checkpoint_lsn)?;
            new_meta.page_count as usize
        };

        // Remove ready marker FIRST so a crash during cleanup never triggers a stale replay.
        let _ = std::fs::remove_file(&ready_path);
        for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill", ".dtspill2"] {
            let _ = std::fs::remove_file(format!("{}{}", tmp_path.display(), s));
        }

        Ok(old_pages.saturating_sub(new_pages))
    }

    /// Online hot snapshot backup (`VACUUM INTO '<target_path>'`): creates a consistent,
    /// compacted, self-contained single-file `.dtdb` backup at a point-in-time MVCC snapshot
    /// while the live database remains open and active (works even in read-only mode!).
    /// Preserves all tables, constraints, `SERIAL` counters, secondary/unique/partial/GIN/FTS indexes,
    /// views, triggers, JSON key dictionary, and AEAD encryption key. Returns total rows backed up.
    pub fn vacuum_into(&self, target_path: impl AsRef<Path>) -> Result<u64> {
        let _op = self.ops.enter();
        Ok(self.vacuum_into_inner(target_path.as_ref(), false)?.0)
    }

    /// Returns the number of rows and the new file, which is complete on disk.
    fn vacuum_into_inner(&self, target: &Path, is_internal_temp: bool) -> Result<(u64, std::fs::File)> {
        if target.as_os_str().is_empty() {
            return Err(DovetailError::InvalidArgument(
                "VACUUM INTO target path cannot be empty".into(),
            ));
        }
        if target.exists() {
            return Err(DovetailError::InvalidArgument(format!(
                "VACUUM INTO target '{}' already exists",
                target.display()
            )));
        }

        // Capture a single consistent MVCC snapshot across ALL tables!
        let snap = self.txn_mgr.read_snapshot();

        let backup_opts = DatabaseOptions {
            buffer_pool_pages: 256, // 4 MiB pool keeps VACUUM Peak RAM flat while streaming sequentially
            sync_mode: SyncMode::Normal,
            wal_prealloc_bytes: 0,
            wal_checkpoint_threshold_bytes: 0,
            file_locking: !is_internal_temp,
            read_only: false,
            encryption_key: self.encryption_key,
            lock_wait: self.lock_wait,
            old_versions_bytes: DatabaseOptions::default().old_versions_bytes,
        };
        let backup = Database::open(target, backup_opts)?;
        let backup_res: Result<(u64, std::fs::File)> = (|| {
            // In the same order, because rows refer to the names by number.
            for name in self.json_dict.all_keys_in_order() {
                backup.json_dict.intern(&name);
            }
            let source = self.catalog();
            let mut target = Catalog {
                views: source.views.clone(),
                triggers: source.triggers.clone(),
                schemas: source.schemas.clone(),
                comments: source.comments.clone(),
                extensions: source.extensions.clone(),
                types: source.types.clone(),
                ..Catalog::default()
            };
            for (name, sequence) in &source.sequences {
                let mut sequence = (**sequence).clone();
                let mut at = *sequence.state.lock().unwrap();
                at.logged = 0;
                sequence.state = Arc::new(Mutex::new(at));
                target.sequences.insert(name.clone(), Arc::new(sequence));
            }
            let mut total_rows = 0u64;
            for entry in source.by_id.values() {
                let mut copy = entry.copy();
                copy.tree = Arc::new(BTree::create(backup.pool.clone())?);
                let rows = self.copy_rows(entry, &snap, &copy.tree)?;
                total_rows += rows;
                let state = TableState::default();
                state.rows.store(rows as i64, Ordering::Relaxed);
                state.current.store(copy.definition, Ordering::Relaxed);
                copy.state = Arc::new(state);
                for index in &mut copy.indexes {
                    let built = index.rebuilt(Arc::new(BTree::create(backup.pool.clone())?));
                    built.backfill_streaming(&copy.tree, &copy.schema, |_, xmax| xmax == 0, false, 1)?;
                    *index = Arc::new(built);
                }
                target.put_table(copy);
            }
            *backup.catalog.write().unwrap() = Arc::new(target);
            backup.next_id.store(self.next_id.load(Ordering::SeqCst), Ordering::SeqCst);

            // 4. Flush directly into the brand-new `.dtdb` file (skipping redundant `.dtdwb` doublewrite).
            // `VACUUM` needs the sync as well: its ready marker makes recovery trust this file.
            backup.flush_fresh_compacted()?;
            Ok((total_rows, backup.pager.try_clone_file()?))
        })();

        // Always release file handles & lock before cleaning up auxiliary files
        drop(backup);
        let b_wal = wal_path_for(target);
        let b_lock = FileLock::lock_path_for(target);
        let b_dwb = Pager::doublewrite_path_for(target);
        let _ = std::fs::remove_file(&b_wal);
        let _ = std::fs::remove_file(&b_lock);
        let _ = std::fs::remove_file(&b_dwb);

        match backup_res {
            Ok(rows) => Ok(rows),
            Err(e) => {
                let _ = std::fs::remove_file(target);
                Err(e)
            }
        }
    }

    /// Copies the rows that `snapshot` sees, as if they had always been there. Returns how many.
    fn copy_rows(&self, entry: &TableEntry, snapshot: &Snapshot, target: &BTree) -> Result<u64> {
        const MAX_ROWS: usize = 4096;
        const MAX_BYTES: usize = 2 * 1024 * 1024;
        #[derive(Default)]
        struct Batch {
            bytes: Vec<u8>,
            rows: Vec<(Vec<u8>, usize, usize)>,
            row: Vec<u8>,
            count: u64,
        }
        impl Batch {
            fn push(&mut self, key: &[u8], row: &[u8], target: &BTree) -> Result<()> {
                rewrite_row_mvcc(row, 0, 0, &mut self.row);
                let start = self.bytes.len();
                self.bytes.extend_from_slice(&self.row);
                self.rows.push((key.to_vec(), start, self.bytes.len()));
                self.count += 1;
                if self.rows.len() >= MAX_ROWS || self.bytes.len() >= MAX_BYTES { self.write(target) } else { Ok(()) }
            }

            fn write(&mut self, target: &BTree) -> Result<()> {
                target.insert_batch(self.rows.iter().map(|(k, start, end)| (&k[..], &self.bytes[*start..*end])), 1, true)?;
                self.rows.clear();
                self.bytes.clear();
                Ok(())
            }
        }
        let mut batch = Batch::default();
        let mut older = vec![];
        let mut result = Ok(());
        {
            let vis = self.txn_mgr.visibility_guard();
            entry.tree.scan_range(None, None, |key, row| {
                let (xmin, xmax) = row_xmin_xmax(row).unwrap_or_default();
                if vis.is_visible(xmin, xmax, snapshot) {
                    result = batch.push(key, row, target);
                } else if vis.may_have_older_version(xmin, snapshot) {
                    older.push(key.to_vec());
                }
                result.is_ok()
            })?;
        }
        result?;
        batch.write(target)?;
        for key in older {
            if let Some(row) = self.find_older_version(entry, &key, snapshot)? {
                batch.push(&key, &row, target)?;
            }
        }
        batch.write(target)?;
        Ok(batch.count)
    }

    /// Registers an explicit write transaction before it dirties its first page.
    ///
    /// Waits for a running checkpoint: checkpoints check for active write transactions only once,
    /// after taking `checkpoint_gate`. Must not be called while holding `checkpoint_gate`.
    pub(crate) fn begin_write_txn(&self) {
        self.wait_while_writers_are_paused();
        let _gate = self.checkpoint_gate.read().unwrap();
        self.pool.begin_write_txn();
    }

    /// To be called before the first row lock: who waits for a checkpoint while holding one makes all
    /// others that need the row fail, for as long as the checkpoint takes.
    pub(crate) fn wait_for_checkpoint(&self) {
        self.wait_while_writers_are_paused();
        if self.checkpoint_in_progress.load(Ordering::Acquire) {
            drop(self.checkpoint_gate.read().unwrap());
        }
    }

    fn wait_while_writers_are_paused(&self) {
        if self.writers_paused.load(Ordering::SeqCst) {
            // The limit is for a thread that has another open transaction, which the checkpoint waits for.
            let lock = self.pause_lock.lock().unwrap();
            let paused = |_: &mut ()| self.writers_paused.load(Ordering::SeqCst);
            drop(self.pause_ended.wait_timeout_while(lock, 2 * WRITER_PAUSE, paused).unwrap());
        }
    }

    /// Checkpoints all dirty buffer pool pages to `.dtdb`, updates meta header & index catalog, and recycles the WAL.
    pub fn checkpoint(&self) -> Result<()> {
        self.ensure_writable()?;
        let _turn = self.checkpoint_turn.take();
        self.begin_between_writers()?.map_or(Ok(()), PendingCheckpoint::finish)
    }

    #[inline]
    fn is_clean_for_checkpoint(&self) -> bool {
        !self.pool.has_dirty_pages()
            && !self.pool.has_deferred_frees()
            && self.wal.wal_bytes() == 0
            && !self.dropped.lock().unwrap().iter().any(|t| Arc::strong_count(t) == 1)
            && self.pager.meta_snapshot().checkpoint_lsn >= self.wal.current_lsn()
    }

    /// The part of a checkpoint during which commits wait: it only notes which pages
    /// have changed. Returns `None` if a transaction has uncommitted changes in the pages.
    fn begin_checkpoint(&self) -> Result<Option<PendingCheckpoint>> {
        struct InProgress<'a>(&'a AtomicBool);
        impl Drop for InProgress<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let started = Instant::now();
        self.checkpoint_in_progress.store(true, Ordering::Release);
        let _in_progress = InProgress(&self.checkpoint_in_progress);

        // The log has rows and not pages. So the file must go from one state of all trees and the catalog to
        // another one at once, which is the state at a certain place in the log, without open transactions.
        let gate = self.checkpoint_gate.write().unwrap();
        let pending = |work| Some(PendingCheckpoint { work, wal: self.wal.clone(), stats: self.checkpoints.clone(), started });
        if self.is_clean_for_checkpoint() {
            return Ok(pending(None));
        }
        if self.pool.has_active_write_txns() {
            return Ok(None);
        }
        let cut = self.wal.cut()?;
        self.store_catalog(cut.lsn)?;
        self.free_dropped_trees()?;
        let cat_root = self.catalog_tree.root_page_id();
        let next_txn = self.txn_mgr.next_txn_id_hint();
        let next_id = self.next_id.load(Ordering::SeqCst);
        let flush = self.pool.begin_flush(|m| {
            m.catalog_root_page = cat_root;
            m.checkpoint_lsn = cut.lsn;
            m.next_txn_id = next_txn;
            m.next_table_id = next_id;
        })?;
        let flush = flush.with_deferred_frees();
        drop(gate);
        dovetail_common::failpoint::check("ckpt_begun");
        let _ = self.version_store.gc(self.txn_mgr.oldest_needed_ts(), &self.txn_mgr);
        let _ = self.txn_mgr.prune_committed();
        Ok(pending(Some((flush, cut))))
    }

    fn flush_fresh_compacted(&self) -> Result<()> {
        let ckpt_lsn = self.wal.current_lsn();
        self.store_catalog(ckpt_lsn)?;

        let cat_root = self.catalog_tree.root_page_id();
        let next_txn = self.txn_mgr.next_txn_id_hint();
        let next_id = self.next_id.load(Ordering::SeqCst);
        self.pool.flush_all_direct_with_meta(true, |m| {
            m.catalog_root_page = cat_root;
            m.checkpoint_lsn = ckpt_lsn;
            m.next_txn_id = next_txn;
            m.next_table_id = next_id;
        })?;
        Ok(())
    }

    pub fn wal_stats(&self) -> WalStats {
        self.wal.stats()
    }

    /// Returns the number of currently dirty (unflushed) pages in the BufferPool.
    pub fn dirty_page_count(&self) -> usize {
        self.pool.dirty_page_count()
    }

    /// Returns the currently active A/B meta slot offset (0 or 8192) inside Page 0.
    pub fn active_meta_slot_offset(&self) -> u64 {
        self.pager.active_meta_slot_offset()
    }

    /// Returns cumulative storage, WAL, and buffer pool I/O counters for WA/SA/RA telemetry.
    pub fn io_stats(
        &self,
    ) -> (
        dovetail_storage::PagerIoStats,
        WalStats,
        dovetail_storage::BufferPoolStats,
    ) {
        (
            self.pager.io_stats(),
            self.wal.stats(),
            self.pool.stats(),
        )
    }

    /// Runs a comprehensive structural, CRC32C/AEAD, key-ordering, leaf-chain, overflow-chain,
    /// cross-tree page ownership, free-list intersection, row-decoding, and secondary-index
    /// bidirectional consistency audit across Page 0, catalog, tables, and indexes
    /// (`PRAGMA integrity_check` / `PRAGMA quick_check`).
    /// Returns `vec!["ok".into()]` if zero errors are found, or a list of exact diagnostics.
    /// Other statements wait for the full check, because it compares the contents of indexes and tables.
    /// GIN and full-text indexes are not compared while a transaction has uncommitted writes.
    pub fn verify_integrity(&self, quick: bool) -> Vec<String> {
        let exclusive = if quick { None } else { self.ops.exclusive_unless_nested() };
        let _op = self.ops.enter();
        let _turn = self.checkpoint_turn.take();
        let mut errors = Vec::new();
        let mut global_owned: HashMap<PageId, String> = HashMap::new();

        // 1. Verify Page 0 A/B Meta Page on disk
        if let Err(e) = self.pager.verify_meta_on_disk() {
            errors.push(format!("meta page 0 corruption: {}", e));
        }

        // 2. Verify system catalog B+Tree (and register its live pages)
        errors.extend(self.catalog_tree.verify_integrity_with_owned(
            "catalog",
            !quick,
            &mut global_owned,
        ));

        // 3. Verify every persisted table B+Tree, row encoding, and secondary index B+Tree
        let catalog = self.catalog();

        let compare_indexes = exclusive.is_some() || self.ops.is_exclusive_here();
        // A connection adds its GIN and full-text entries only when it commits or needs them itself.
        let entries_pending = self.pool.has_active_write_txns();

        for entry in catalog.tables.values() {
            let tlabel = format!("table '{}'", entry.schema.name);
            let tree_errs =
                entry
                    .tree
                    .verify_integrity_with_owned(&tlabel, !quick, &mut global_owned);
            let tree_ok = tree_errs.is_empty();
            errors.extend(tree_errs);

            let idxs: &[Arc<JsonIndex>] = &entry.indexes;

            // Entries that each index should have. An index follows the newest version of each row, whether
            // or not it is committed.
            let mut expected: Vec<Option<EntrySet>> = Vec::with_capacity(idxs.len());
            for idx in idxs {
                let columns = entry.schema.columns.len();
                let in_range = idx.json_col_idx < columns
                    && match &idx.kind {
                        JsonIndexKind::CompositeBTree { col_indices } => {
                            col_indices.iter().all(|&c| c < columns || idx.expression(c).is_some())
                        }
                        _ => true,
                    };
                if !in_range {
                    errors.push(format!(
                        "index '{}.{}': refers to a column that does not exist",
                        entry.schema.name, idx.name
                    ));
                }
                let complete = !entries_pending
                    || !matches!(idx.kind, JsonIndexKind::Gin | JsonIndexKind::Fts);
                expected.push(
                    (compare_indexes && tree_ok && in_range && complete).then(EntrySet::default),
                );
            }

            if !quick && tree_ok {
                let mut row_err_count = 0usize;
                if let Err(e) = entry.tree.scan_range(None, None, |k, bytes| {
                    let checked = RowView::new(bytes, &entry.schema).and_then(|view| {
                        let Ok(pk) = <&[u8; 8]>::try_from(k) else {
                            return Ok(());
                        };
                        if view.xmax() == 0 {
                            for (idx, entries) in idxs.iter().zip(&mut expected) {
                                if let Some(entries) = entries {
                                    idx.add_expected_entries(&entry.schema, pk, bytes, entries)?;
                                }
                            }
                        }
                        Ok(())
                    });
                    if let Err(re) = checked {
                        errors.push(format!("{}: corrupt row encoding: {}", tlabel, re));
                        row_err_count += 1;
                        if row_err_count >= 16 {
                            return false;
                        }
                    }
                    true
                }) {
                    errors.push(format!("{}: row scan error: {}", tlabel, e));
                }
            }

            for (idx, expected) in idxs.iter().zip(expected) {
                let ilabel = format!("index '{}.{}'", entry.schema.name, idx.name);
                let idx_errs =
                    idx.tree
                        .verify_integrity_with_owned(&ilabel, !quick, &mut global_owned);
                let idx_ok = idx_errs.is_empty();
                errors.extend(idx_errs);
                let Some(expected) = expected.filter(|_| idx_ok) else {
                    continue;
                };
                match idx.find_duplicate(&entry.schema, &entry.tree) {
                    Ok(None) => {}
                    Ok(Some((a, b))) => errors.push(format!(
                        "{}: rows {} and {} have the same unique key",
                        ilabel, a, b
                    )),
                    Err(e) => errors.push(format!("{}: scan error: {}", ilabel, e)),
                }
                match idx.stored_entries() {
                    Ok(stored) if stored == expected => {}
                    Ok(stored) => errors.push(format!(
                        "{}: contents do not match the table ({} entries, {} expected); recreate the index",
                        ilabel, stored.count, expected.count
                    )),
                    Err(e) => errors.push(format!("{}: scan error: {}", ilabel, e)),
                }
            }
        }

        // 4. Verify on-disk free-list chain & ensure ZERO overlap with live owned pages
        if !quick {
            errors.extend(self.pager.verify_free_list(&global_owned));
        }

        if errors.is_empty() {
            vec!["ok".to_owned()]
        } else {
            errors
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_checkpoint_rests_only_while_others_commit_and_nobody_waits_for_it() {
        let dir = std::env::temp_dir().join(format!("dovetail_pace_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(&dir.join("t.dtdb"), DatabaseOptions::default()).unwrap();
        db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY)").unwrap();
        let work = Duration::from_millis(50);
        let rest = |pace: &mut Pace, done| {
            pace.last = Instant::now();
            std::thread::sleep(work);
            let begun = Instant::now();
            pace.rest(done);
            begun.elapsed()
        };
        let mut pace = Pace::new(&db);
        assert!(rest(&mut pace, 0.5) < work, "nobody commits");
        let stop = AtomicBool::new(false);
        struct Stop<'a>(&'a AtomicBool);
        impl Drop for Stop<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        std::thread::scope(|scope| {
            // Also if an assertion fails.
            let _stop = Stop(&stop);
            scope.spawn(|| {
                let mut id = 0;
                while !stop.load(Ordering::Relaxed) {
                    id += 1;
                    db.execute_sql(&format!("INSERT INTO t VALUES ({id})")).unwrap();
                }
            });
            // While other tests use the disk, a commit can take longer than the patience.
            assert!((0..100).any(|_| rest(&mut pace, 0.9) >= work), "commits have to wait for the disk");
            let mut longest = |done| (0..5).map(|_| rest(&mut pace, done)).max().unwrap();
            assert!(longest(0.0) < work, "the log grows faster than the work gets done");
            let turn = db.checkpoint_turn.take();
            scope.spawn(|| drop(db.checkpoint_turn.take()));
            while !db.checkpoint_turn.is_awaited() {
                std::thread::yield_now();
            }
            assert!(longest(0.9) < work, "somebody waits for the end");
            drop(turn);
        });
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
