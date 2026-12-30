//! DovetailDB: an embedded SQL database.

mod arena;
mod catalog;
pub mod connection;
mod copy;
mod cursor;
mod ddl;
mod deferred;
mod definitions;
mod direct;
pub mod fts;
mod fx;
mod key_list;
pub mod json_index;
mod lookup;
mod maintenance;
mod activity;
mod notify;
mod op_gate;
mod read;
mod recovery;
mod repeat;
mod rows;
mod rules;
mod session;
mod sql_cursor;
mod system;
mod timeout;
mod tx;
pub mod txn;
mod utility;
mod waits;
mod write;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Instant;

use dovetail_common::sync::Turn;
use dovetail_common::{DovetailError, Result, TableId, TableSchema, Value, INVALID_PAGE_ID};
use dovetail_json::{parse_json_to_djb, JsonKeyDict};
use dovetail_storage::{BTree, BufferPool, FileLock, Pager};
use dovetail_txn::{RowLockManager, TxnManager, VersionStore};
use dovetail_wal::{replay_wal_batches_with_key, SyncMode, WalManager, DEFAULT_PREALLOC_BYTES};

use catalog::{Catalog, TableEntry};
pub use connection::{Args, Connection, Description, Inbox, Notice, PreparedStatement, QueryResult, Sink, SqlRowCursor};
pub use json_index::{JsonIndex, JsonIndexKind, SecondaryIndex};
use recovery::Recovery;
pub use activity::Activity;
pub use notify::{Notification, Wake};
pub use txn::Transaction;

#[derive(Debug, Clone)]
pub struct DatabaseOptions {
    /// Number of 16KB frames in the S3-FIFO buffer pool (default: 4096 = 64 MiB).
    pub buffer_pool_pages: usize,
    /// WAL durability mode (Full = fsync per Group Commit, Normal = fsync on checkpoint).
    pub sync_mode: SyncMode,
    /// Pre-allocated WAL file size in bytes (default: 16 MiB).
    pub wal_prealloc_bytes: u64,
    /// Automatic checkpoint threshold in WAL bytes (default: 32 MiB; 0 = disabled).
    pub wal_checkpoint_threshold_bytes: u64,
    /// Acquire an exclusive OS file lock on `<db>.lock` to prevent multi-process corruption (default: true).
    pub file_locking: bool,
    /// Open in read-only mode using a shared OS file lock (allows multiple concurrent reader processes).
    pub read_only: bool,
    /// Optional 32-byte RFC 8439 ChaCha20-Poly1305 AEAD encryption key for pages & WAL at rest.
    pub encryption_key: Option<[u8; 32]>,
    /// How long a statement waits for the locks of other transactions, unless its session has set
    /// `lock_timeout` (default: 5 seconds). `Duration::MAX` waits without an end, as the server does. Only
    /// use it if no thread has two connections, because it could wait for itself then.
    pub lock_wait: std::time::Duration,
    /// Memory for old versions of rows, which others have changed while a transaction that still sees them is
    /// open (default: 64 MiB). More of them go to temporary files next to the database.
    pub old_versions_bytes: usize,
}

/// How long a checkpoint keeps new write transactions waiting for the running ones.
const WRITER_PAUSE: std::time::Duration = std::time::Duration::from_millis(100);
/// After a write transaction was open for longer than that.
const CHECKPOINT_RETRY: std::time::Duration = std::time::Duration::from_secs(5);

impl Default for DatabaseOptions {
    fn default() -> Self {
        Self {
            buffer_pool_pages: 4096,
            sync_mode: SyncMode::Full,
            wal_prealloc_bytes: DEFAULT_PREALLOC_BYTES,
            wal_checkpoint_threshold_bytes: 32 * 1024 * 1024,
            file_locking: true,
            read_only: false,
            encryption_key: None,
            lock_wait: std::time::Duration::from_secs(5),
            old_versions_bytes: 64 << 20,
        }
    }
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push(".dtwal");
    PathBuf::from(s)
}

fn vacuum_stage_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push(".dtvacuum");
    PathBuf::from(s)
}

fn vacuum_ready_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push(".dtvacuum.ready");
    PathBuf::from(s)
}

const VACUUM_READY_MAGIC: &[u8; 8] = b"DTVACRDY";

fn write_vacuum_ready_marker(stage_path: &Path, ready_path: &Path) -> Result<()> {
    use std::io::Write;
    let stage_len = std::fs::metadata(stage_path)?.len();
    let mut buf = [0u8; 20];
    buf[0..8].copy_from_slice(VACUUM_READY_MAGIC);
    buf[8..16].copy_from_slice(&stage_len.to_le_bytes());
    let crc = dovetail_common::crc32c(&buf[0..16]);
    buf[16..20].copy_from_slice(&crc.to_le_bytes());
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(ready_path)?;
    f.write_all(&buf)?;
    f.sync_data()?;
    Ok(())
}

/// Completes or cleans up an interrupted `VACUUM` atomically before opening `Pager`/`WalManager`.
/// - If `<db>.dtvacuum.ready` has a valid CRC32C + matching `<db>.dtvacuum` size, the compacted
///   image was completely written and synced before a crash during live `.dtdb` replacement; we
///   idempotently copy `<db>.dtvacuum` -> `<db>`, fsync, remove stale `.dtwal`/`.dtdwb`, then clean up.
/// - Otherwise `<db>` was never touched by replacement, so any leftover staging files are removed.
fn recover_interrupted_vacuum(db_path: &Path, wal_path: &Path) -> Result<()> {
    use std::io::{Read, Write};
    let stage_path = vacuum_stage_path_for(db_path);
    let ready_path = vacuum_ready_path_for(db_path);
    if !ready_path.exists() && !stage_path.exists() {
        return Ok(());
    }

    let valid_ready = if ready_path.exists() && stage_path.exists() {
        if let Ok(bytes) = std::fs::read(&ready_path) {
            if bytes.len() == 20 && &bytes[0..8] == VACUUM_READY_MAGIC {
                let expected_len = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                let stored_crc = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
                let actual_crc = dovetail_common::crc32c(&bytes[0..16]);
                let actual_len = std::fs::metadata(&stage_path).map(|m| m.len()).unwrap_or(0);
                stored_crc == actual_crc && actual_len == expected_len && actual_len >= 16384
            } else {
                false
            }
        } else {
            false
        }
    } else {
        false
    };

    if valid_ready {
        let mut src = std::fs::OpenOptions::new().read(true).open(&stage_path)?;
        let expected_len = src.metadata()?.len();
        let mut dst = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(db_path)?;
        let mut buf = vec![0u8; 256 * 1024];
        let mut copied = 0u64;
        loop {
            let n = src.read(&mut buf)?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n])?;
            copied += n as u64;
        }
        if copied != expected_len {
            return Err(DovetailError::Corruption(
                "Interrupted VACUUM recovery read truncated staging image".into(),
            ));
        }
        dst.set_len(expected_len)?;
        dst.sync_data()?;
        drop(dst);
        drop(src);
        // Compacted image already contains 100% of committed state; remove stale pre-vacuum WAL/DWB.
        let _ = std::fs::remove_file(wal_path);
        let mut dwb_s = db_path.as_os_str().to_os_string();
        dwb_s.push(".dtdwb");
        let _ = std::fs::remove_file(PathBuf::from(dwb_s));
    }

    let _ = std::fs::remove_file(&ready_path);
    for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill", ".dtspill2"] {
        let _ = std::fs::remove_file(format!("{}{}", stage_path.display(), s));
    }
    Ok(())
}
/// An open database. All connections share it.
pub struct Database {
    path: PathBuf,
    options: DatabaseOptions,
    _file_lock: Option<FileLock>,
    read_only: bool,
    encryption_key: Option<[u8; 32]>,
    pager: Arc<Pager>,
    pub(crate) pool: Arc<BufferPool>,
    pub(crate) wal: Arc<WalManager>,
    /// The catalog of the last checkpoint. Only checkpoints change it.
    catalog_tree: Arc<BTree>,
    /// The committed catalog.
    catalog: RwLock<Arc<Catalog>>,
    /// The number of the next table, index and so on. Numbers are never used again.
    next_id: AtomicU32,
    /// The transaction that is changing the schema, or 0.
    schema_lock: AtomicU64,
    /// Trees that are in no table anymore, whose pages a checkpoint can give back.
    dropped: Mutex<Vec<Arc<BTree>>>,
    pub(crate) txn_mgr: TxnManager,
    pub(crate) lock_mgr: RowLockManager,
    pub(crate) lock_wait: std::time::Duration,
    pub(crate) shares: tx::Shares,
    /// Rows locked by `FOR UPDATE`, which nobody may refer to for the first time.
    pub(crate) exclusive: tx::Shares,
    pub(crate) waits: waits::Waits,
    /// Held by a serializable transaction while it checks what it has read, and commits.
    pub(crate) serializable: Mutex<()>,
    pub(crate) advisory: system::AdvisoryLocks,
    pub(crate) channels: notify::Channels,
    pub(crate) activities: activity::Activities,
    /// For statements without a connection.
    pub(crate) idle_clients: Mutex<Vec<connection::Client>>,
    pub(crate) opened_at: i64,
    pub(crate) version_store: VersionStore,
    json_dict: Arc<JsonKeyDict>,
    /// How many names of `json_dict` are in the file or in the log.
    logged_keys: AtomicUsize,
    logging_keys: Mutex<()>,
    auto_checkpoint_threshold: u64,
    /// Shared by all statements; exclusive for `VACUUM` and the integrity check.
    pub(crate) ops: op_gate::OpGate,
    /// Held by checkpoints.
    checkpoint_turn: Arc<Turn>,
    /// Finishes the last automatic checkpoint.
    checkpoint_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Set while a checkpoint waits for the running write transactions; new ones wait for it.
    writers_paused: AtomicBool,
    pause_lock: Mutex<()>,
    pause_ended: Condvar,
    /// When to try again after a transaction has stayed open for too long.
    next_auto_checkpoint: Mutex<Option<Instant>>,
    /// Commits hold it shared and checkpoints exclusively, so that every commit is either in the pages
    /// that a checkpoint writes or in the log after it.
    pub(crate) checkpoint_gate: RwLock<()>,
    /// Set while a checkpoint keeps commits waiting.
    pub(crate) checkpoint_in_progress: AtomicBool,
    pub(crate) checkpoints: Arc<maintenance::CheckpointStats>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>, opts: DatabaseOptions) -> Result<Self> {
        let db_path = path.as_ref();
        let file_lock = match (opts.file_locking, opts.read_only) {
            (false, _) => None,
            (true, true) => Some(FileLock::acquire_shared(FileLock::lock_path_for(db_path))?),
            (true, false) => Some(FileLock::acquire_exclusive(FileLock::lock_path_for(db_path))?),
        };
        let wal_path = wal_path_for(db_path);
        if !opts.read_only {
            recover_interrupted_vacuum(db_path, &wal_path)?;
        }
        let pager = Arc::new(Pager::open_with_options(db_path, opts.encryption_key, opts.read_only)?);
        // The key is right.
        if let Some(key) = &opts.encryption_key {
            dovetail_common::spill::encrypt_with(key);
        }
        let pool = Arc::new(BufferPool::new(pager.clone(), opts.buffer_pool_pages));
        let meta = pager.meta_snapshot();
        let catalog_tree = if meta.catalog_root_page == INVALID_PAGE_ID {
            if opts.read_only {
                return Err(DovetailError::Corruption("Database catalog is uninitialized in read-only mode".into()));
            }
            let tree = BTree::create(pool.clone())?;
            let root = tree.root_page_id();
            pager.update_meta(|m| m.catalog_root_page = root)?;
            pool.flush_all()?;
            tree
        } else {
            BTree::open(pool.clone(), meta.catalog_root_page)
        };

        let mut recovery = Recovery::new(pool.clone(), &catalog_tree)?;
        let mut next_txn = meta.next_txn_id;
        let key = opts.encryption_key.as_ref();
        let summary = replay_wal_batches_with_key(&wal_path, meta.checkpoint_lsn, key, |lsn, txn_id, ops| {
            dovetail_common::failpoint::check("recovery_second_crash");
            next_txn = next_txn.max(txn_id + 1);
            recovery.apply(lsn, ops)
        })?;
        next_txn = next_txn.max(summary.max_txn_id + 1);
        recovery.finish(summary.max_lsn)?;

        // The log stays until the next checkpoint. If there is a crash before it, all this happens again.
        let first_lsn = summary.max_lsn.saturating_add(1).max(1);
        let wal = if opts.read_only {
            WalManager::open_read_only(&wal_path, first_lsn)
        } else {
            let tail = wal_path.exists().then_some((summary.valid_end_offset, summary.max_lsn));
            WalManager::open_with_key_and_tail(
                &wal_path,
                opts.sync_mode,
                first_lsn,
                opts.wal_prealloc_bytes,
                opts.encryption_key,
                tail,
            )?
        };
        let Recovery { dict, catalog, dropped, is_old, .. } = recovery;
        let next_id = catalog.next_id().max(meta.next_table_id);
        let db = Self {
            path: db_path.to_owned(),
            options: opts.clone(),
            _file_lock: file_lock,
            read_only: opts.read_only,
            encryption_key: opts.encryption_key,
            pager,
            pool,
            wal: Arc::new(wal),
            catalog_tree: Arc::new(catalog_tree),
            catalog: RwLock::new(Arc::new(catalog)),
            next_id: AtomicU32::new(next_id),
            schema_lock: AtomicU64::new(0),
            dropped: Mutex::new(dropped),
            txn_mgr: TxnManager::new(next_txn.max(1)),
            lock_mgr: RowLockManager::new(),
            lock_wait: opts.lock_wait,
            shares: Default::default(),
            exclusive: Default::default(),
            waits: Default::default(),
            serializable: Mutex::new(()),
            advisory: Default::default(),
            channels: Default::default(),
            activities: Default::default(),
            idle_clients: Mutex::default(),
            opened_at: dovetail_common::datetime::now_micros(),
            version_store: VersionStore::with_limit(opts.old_versions_bytes, db_path.parent().map(Path::to_owned).unwrap_or_default()),
            logged_keys: AtomicUsize::new(dict.len()),
            json_dict: dict,
            logging_keys: Mutex::new(()),
            auto_checkpoint_threshold: opts.wal_checkpoint_threshold_bytes,
            ops: op_gate::OpGate::default(),
            checkpoint_turn: Arc::default(),
            checkpoint_thread: Mutex::default(),
            writers_paused: AtomicBool::new(false),
            pause_lock: Mutex::new(()),
            pause_ended: Condvar::new(),
            next_auto_checkpoint: Mutex::new(None),
            checkpoint_gate: RwLock::new(()),
            checkpoint_in_progress: AtomicBool::new(false),
            checkpoints: Arc::default(),
        };
        if is_old && !db.read_only {
            // New entries in the log refer to the catalog in the format of this version.
            db.checkpoint()?;
        }
        Ok(db)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// How the database was opened, also with which key.
    pub fn options(&self) -> &DatabaseOptions {
        &self.options
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub(crate) fn ensure_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(DovetailError::sql("25006", "Database is opened in read-only mode"));
        }
        Ok(())
    }

    pub fn json_dict(&self) -> &Arc<JsonKeyDict> {
        &self.json_dict
    }

    /// Parses a JSON text into the form in which documents are stored.
    pub fn parse_json(&self, json_text: &str) -> Result<Value> {
        Ok(Value::Jsonb(parse_json_to_djb(json_text, &self.json_dict)?))
    }

    /// Starts a transaction without SQL.
    pub fn begin_txn(&self) -> Transaction<'_> {
        let _op = self.ops.enter();
        Transaction::new(self)
    }

    pub(crate) fn get_table(&self, table_id: TableId) -> Result<Arc<TableEntry>> {
        let found = self.catalog.read().unwrap().by_id.get(&table_id).cloned();
        found.ok_or_else(|| DovetailError::InvalidSchema(format!("Table {table_id} not found")))
    }

    /// The number of a table for the functions that take rows without SQL.
    pub fn table_id(&self, name: &str) -> Option<TableId> {
        let catalog = self.catalog();
        let entry = catalog.tables.get(name).or_else(|| catalog.tables.get(&name.to_ascii_lowercase()))?;
        Some(entry.table_id())
    }

    pub fn has_view(&self, name: &str) -> bool {
        self.catalog().views.contains_key(name)
    }

    pub fn list_tables(&self) -> Vec<String> {
        self.catalog().tables.keys().cloned().collect()
    }

    pub fn table_schema(&self, name: &str) -> Option<Arc<TableSchema>> {
        Some(self.get_table(self.table_id(name)?).ok()?.schema.clone())
    }

    pub(crate) fn new_id(&self) -> u32 {
        self.next_id.fetch_add(1, Ordering::SeqCst)
    }
}

impl Drop for Database {
    /// Sequences go on where they are, and not after the values that the log covers in advance. A long log
    /// is not left for the next start.
    fn drop(&mut self) {
        /// A shorter log costs the next start less than a checkpoint costs now.
        const LONG_LOG: u64 = 1024 * 1024;
        if self.ensure_writable().is_err() {
            return;
        }
        // Who waits for the turn makes a running checkpoint hurry.
        drop(self.checkpoint_turn.take());
        if let Some(thread) = self.checkpoint_thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = thread.join();
        }
        for sequence in self.catalog().sequences.values().filter(|s| !session::is_temporary(&s.name)) {
            let Ok(mut at) = sequence.state.lock() else { continue };
            if at.logged > 0 && self.log_change(&catalog::Change::Sequence { id: sequence.id, last: at.last, is_called: at.is_called }).is_ok() {
                at.logged = 0;
            }
        }
        if self.auto_checkpoint_threshold != 0 && self.wal.wal_bytes() > LONG_LOG && !std::thread::panicking() {
            // If it fails, the log has everything.
            let _ = self.checkpoint();
        }
    }
}
