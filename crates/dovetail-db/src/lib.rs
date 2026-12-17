pub mod connection;
pub mod exec;
pub mod fts;
pub mod json_index;
pub mod txn;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use dovetail_common::{
    ColumnDef, DataType, DovetailError, PageId, Result, TableId, TableSchema, Value,
    INVALID_PAGE_ID,
};
use dovetail_json::{
    compile_json_path, op_contains, parse_json_to_djb, DjbRef, JsonKeyDict,
};
use dovetail_storage::{encode_i64_key, encode_row, BTree, BufferPool, FileLock, Pager, RowView};
use dovetail_txn::{RowLockManager, Snapshot, TxnManager, VersionStore};
use dovetail_wal::{
    analyze_wal_for_recovery_with_key, SyncMode, WalManager, WalPayload, WalStats,
    DEFAULT_PREALLOC_BYTES,
};

pub use connection::Connection;
pub use exec::{PreparedStatement, QueryResult};
pub use json_index::{JsonIndex, JsonIndexKind, SecondaryIndex};
pub use txn::Transaction;

const JSON_DICT_CATALOG_KEY: [u8; 4] = u32::MAX.to_be_bytes();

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
}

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
        }
    }
}

pub(crate) struct TableConstraints {
    pub(crate) auto_inc_col: Option<usize>,
    pub(crate) next_auto_inc: AtomicU64,
    pub(crate) defaults: Vec<Option<Value>>,
    pub(crate) unique_cols: Vec<usize>,
    pub(crate) stats_row_count: AtomicU64,
}

impl TableConstraints {
    pub(crate) fn empty(num_cols: usize) -> Self {
        Self {
            auto_inc_col: None,
            next_auto_inc: AtomicU64::new(1),
            defaults: vec![None; num_cols],
            unique_cols: Vec::new(),
            stats_row_count: AtomicU64::new(0),
        }
    }
}

pub(crate) struct TableEntry {
    pub(crate) schema: Arc<TableSchema>,
    pub(crate) tree: Arc<BTree>,
    pub(crate) json_indexes: RwLock<HashMap<String, Arc<JsonIndex>>>,
    pub(crate) constraints: TableConstraints,
}

const CATALOG_CONSTRAINTS_MAGIC: u8 = 0xC0;

fn encode_default_val(val: &Option<Value>, out: &mut Vec<u8>) {
    match val {
        None => out.push(0),
        Some(Value::Null) => out.push(1),
        Some(Value::Bool(b)) => {
            out.push(2);
            out.push(*b as u8);
        }
        Some(Value::Int64(n)) => {
            out.push(3);
            out.extend_from_slice(&n.to_le_bytes());
        }
        Some(Value::Float64(f)) => {
            out.push(4);
            out.extend_from_slice(&f.to_le_bytes());
        }
        Some(Value::Timestamp(t)) => {
            out.push(5);
            out.extend_from_slice(&t.to_le_bytes());
        }
        Some(Value::Text(s)) => {
            out.push(6);
            let b = s.as_bytes();
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        Some(Value::Blob(b)) => {
            out.push(7);
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
        Some(Value::Jsonb(b)) => {
            out.push(8);
            out.extend_from_slice(&(b.len() as u32).to_le_bytes());
            out.extend_from_slice(b);
        }
    }
}

fn decode_default_val(buf: &[u8], pos: &mut usize) -> Result<Option<Value>> {
    if *pos >= buf.len() {
        return Err(DovetailError::Corruption("Truncated default value tag".into()));
    }
    let tag = buf[*pos];
    *pos += 1;
    match tag {
        0 => Ok(None),
        1 => Ok(Some(Value::Null)),
        2 => {
            if *pos >= buf.len() {
                return Err(DovetailError::Corruption("Truncated bool default".into()));
            }
            let b = buf[*pos] != 0;
            *pos += 1;
            Ok(Some(Value::Bool(b)))
        }
        3 => {
            if *pos + 8 > buf.len() {
                return Err(DovetailError::Corruption("Truncated i64 default".into()));
            }
            let n = i64::from_le_bytes(buf[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(Some(Value::Int64(n)))
        }
        4 => {
            if *pos + 8 > buf.len() {
                return Err(DovetailError::Corruption("Truncated f64 default".into()));
            }
            let f = f64::from_le_bytes(buf[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(Some(Value::Float64(f)))
        }
        5 => {
            if *pos + 8 > buf.len() {
                return Err(DovetailError::Corruption("Truncated ts default".into()));
            }
            let t = i64::from_le_bytes(buf[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(Some(Value::Timestamp(t)))
        }
        6 | 7 | 8 => {
            if *pos + 4 > buf.len() {
                return Err(DovetailError::Corruption("Truncated varlen default".into()));
            }
            let len = u32::from_le_bytes(buf[*pos..*pos + 4].try_into().unwrap()) as usize;
            *pos += 4;
            if *pos + len > buf.len() {
                return Err(DovetailError::Corruption("Truncated varlen default body".into()));
            }
            let bytes = buf[*pos..*pos + len].to_vec();
            *pos += len;
            match tag {
                6 => {
                    let s = String::from_utf8(bytes)
                        .map_err(|_| DovetailError::Corruption("Invalid UTF-8 default".into()))?;
                    Ok(Some(Value::Text(s)))
                }
                7 => Ok(Some(Value::Blob(bytes))),
                _ => Ok(Some(Value::Jsonb(bytes))),
            }
        }
        _ => Err(DovetailError::Corruption("Unknown default value tag".into())),
    }
}

/// Persists TableSchema + root_page_id + TableConstraints (`SERIAL`/`DEFAULT`/`UNIQUE`/stats)
/// into the on-disk catalog B+Tree (backward-compatible format).
fn encode_catalog_entry(
    schema: &TableSchema,
    root_page_id: PageId,
    constraints: &TableConstraints,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(96 + schema.columns.len() * 28);
    out.extend_from_slice(&schema.table_id.to_le_bytes());
    out.extend_from_slice(&root_page_id.to_le_bytes());
    out.extend_from_slice(&(schema.primary_key_col as u32).to_le_bytes());
    let name_bytes = schema.name.as_bytes();
    out.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    out.extend_from_slice(name_bytes);
    out.extend_from_slice(&(schema.columns.len() as u16).to_le_bytes());
    for col in &schema.columns {
        let cb = col.name.as_bytes();
        out.extend_from_slice(&(cb.len() as u16).to_le_bytes());
        out.extend_from_slice(cb);
        out.push(col.data_type as u8);
        out.push(col.nullable as u8);
    }

    // Trailing TableConstraints extension block
    out.push(CATALOG_CONSTRAINTS_MAGIC);
    let ai_raw = constraints.auto_inc_col.map(|c| c as u32).unwrap_or(u32::MAX);
    out.extend_from_slice(&ai_raw.to_le_bytes());
    out.extend_from_slice(&constraints.next_auto_inc.load(Ordering::Acquire).to_le_bytes());
    out.extend_from_slice(&constraints.stats_row_count.load(Ordering::Acquire).to_le_bytes());
    out.extend_from_slice(&(constraints.unique_cols.len() as u16).to_le_bytes());
    for &uc in &constraints.unique_cols {
        out.extend_from_slice(&(uc as u16).to_le_bytes());
    }
    out.extend_from_slice(&(constraints.defaults.len() as u16).to_le_bytes());
    for d in &constraints.defaults {
        encode_default_val(d, &mut out);
    }
    out
}

fn decode_catalog_entry(buf: &[u8]) -> Result<(TableSchema, PageId, TableConstraints)> {
    let mut pos = 0usize;
    let need = |pos: usize, n: usize| -> Result<()> {
        if pos + n > buf.len() {
            Err(DovetailError::Corruption("Truncated catalog entry".into()))
        } else {
            Ok(())
        }
    };

    need(pos, 14)?;
    let table_id = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
    pos += 4;
    let root_page_id = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
    pos += 4;
    let pk_col = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap()) as usize;
    pos += 4;
    let name_len = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
    pos += 2;

    need(pos, name_len + 2)?;
    let name = std::str::from_utf8(&buf[pos..pos + name_len])
        .map_err(|_| DovetailError::Corruption("Invalid UTF-8 table name".into()))?
        .to_owned();
    pos += name_len;

    let col_count = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
    pos += 2;

    let mut columns = Vec::with_capacity(col_count);
    for _ in 0..col_count {
        need(pos, 2)?;
        let clen = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        need(pos, clen + 2)?;
        let cname = std::str::from_utf8(&buf[pos..pos + clen])
            .map_err(|_| DovetailError::Corruption("Invalid UTF-8 column name".into()))?
            .to_owned();
        pos += clen;
        let dtype = DataType::from_u8(buf[pos])
            .ok_or_else(|| DovetailError::Corruption("Invalid column DataType".into()))?;
        let nullable = buf[pos + 1] != 0;
        pos += 2;
        columns.push(ColumnDef::new(cname, dtype, nullable));
    }

    let schema = TableSchema::new(table_id, name, columns, pk_col)?;

    let constraints = if pos < buf.len() && buf[pos] == CATALOG_CONSTRAINTS_MAGIC {
        pos += 1;
        need(pos, 22)?;
        let ai_raw = u32::from_le_bytes(buf[pos..pos + 4].try_into().unwrap());
        pos += 4;
        let auto_inc_col = if ai_raw == u32::MAX {
            None
        } else {
            Some(ai_raw as usize)
        };
        let next_auto_inc = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap()).max(1);
        pos += 8;
        let stats_row_count = u64::from_le_bytes(buf[pos..pos + 8].try_into().unwrap());
        pos += 8;
        let ucount = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        need(pos, ucount * 2 + 2)?;
        let mut unique_cols = Vec::with_capacity(ucount);
        for _ in 0..ucount {
            unique_cols.push(u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize);
            pos += 2;
        }
        let dcount = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
        pos += 2;
        let mut defaults = Vec::with_capacity(col_count);
        for _ in 0..dcount {
            defaults.push(decode_default_val(buf, &mut pos)?);
        }
        defaults.resize(col_count, None);
        TableConstraints {
            auto_inc_col,
            next_auto_inc: AtomicU64::new(next_auto_inc),
            defaults,
            unique_cols,
            stats_row_count: AtomicU64::new(stats_row_count),
        }
    } else {
        TableConstraints::empty(col_count)
    };

    Ok((schema, root_page_id, constraints))
}

fn wal_path_for(db_path: &Path) -> PathBuf {
    let mut s = db_path.as_os_str().to_os_string();
    s.push(".dtwal");
    PathBuf::from(s)
}

/// DovetailDB Embedded Storage & MVCC Transaction Engine.
pub struct Database {
    _file_lock: Option<FileLock>,
    read_only: bool,
    pager: Arc<Pager>,
    pool: Arc<BufferPool>,
    pub(crate) wal: Arc<WalManager>,
    catalog_tree: Arc<BTree>,
    tables_by_id: RwLock<HashMap<TableId, Arc<TableEntry>>>,
    table_ids_by_name: RwLock<HashMap<String, TableId>>,
    pub(crate) txn_mgr: TxnManager,
    pub(crate) lock_mgr: RowLockManager,
    pub(crate) version_store: VersionStore,
    json_dict: Arc<JsonKeyDict>,
    persisted_dict_len: AtomicUsize,
    auto_checkpoint_threshold: u64,
    checkpoint_lock: std::sync::Mutex<()>,
}

impl Database {
    pub fn open(path: impl AsRef<Path>, opts: DatabaseOptions) -> Result<Self> {
        let db_path = path.as_ref();
        let file_lock = if opts.file_locking {
            let lpath = FileLock::lock_path_for(db_path);
            if opts.read_only {
                Some(FileLock::acquire_shared(lpath)?)
            } else {
                Some(FileLock::acquire_exclusive(lpath)?)
            }
        } else {
            None
        };
        let wal_path = wal_path_for(db_path);

        let pager = Arc::new(Pager::open_with_options(
            db_path,
            opts.encryption_key,
            opts.read_only,
        )?);
        let pool = Arc::new(BufferPool::new(pager.clone(), opts.buffer_pool_pages));
        let meta = pager.meta_snapshot();

        // Load or create system catalog B+Tree
        let catalog_tree = if meta.catalog_root_page == INVALID_PAGE_ID {
            if opts.read_only {
                return Err(DovetailError::Corruption(
                    "Database catalog is uninitialized in read-only mode".into(),
                ));
            }
            let tree = BTree::create(pool.clone())?;
            let root_id = tree.root_page_id();
            pager.update_meta(|m| m.catalog_root_page = root_id)?;
            pool.flush_all()?;
            Arc::new(tree)
        } else {
            Arc::new(BTree::open(pool.clone(), meta.catalog_root_page))
        };

        // Load persisted tables, JSON key dictionary, and secondary index definitions from catalog B+Tree
        let mut tables_by_id = HashMap::new();
        let mut table_ids_by_name = HashMap::new();
        let mut loaded_dict: Option<JsonKeyDict> = None;
        let mut persisted_indexes: Vec<json_index::PersistedIndexMeta> = Vec::new();
        catalog_tree.scan_range(None, None, |k, v| {
            if k == JSON_DICT_CATALOG_KEY {
                if let Ok(d) = JsonKeyDict::decode(v) {
                    loaded_dict = Some(d);
                }
                return true;
            }
            if k.starts_with(&json_index::INDEX_CATALOG_PREFIX) {
                if let Ok(meta) = json_index::decode_index_catalog_entry(v) {
                    persisted_indexes.push(meta);
                }
                return true;
            }
            if let Ok((schema, root_id, constraints)) = decode_catalog_entry(v) {
                let tid = schema.table_id;
                let tname = schema.name.clone();
                let tree = Arc::new(BTree::open(pool.clone(), root_id));
                let entry = Arc::new(TableEntry {
                    schema: Arc::new(schema),
                    tree,
                    json_indexes: RwLock::new(HashMap::new()),
                    constraints,
                });
                tables_by_id.insert(tid, entry);
                table_ids_by_name.insert(tname, tid);
            }
            true
        })?;
        let json_dict = Arc::new(loaded_dict.unwrap_or_default());

        // Restore all persisted secondary indexes (ScalarBTree, PathExpression, GIN) onto their tables!
        for imeta in persisted_indexes {
            if let Some(entry) = tables_by_id.get(&imeta.table_id) {
                let kind = match imeta.kind_tag {
                    1 => JsonIndexKind::ScalarBTree,
                    2 => {
                        let compiled_path =
                            json_index::compile_or_intern_json_path(&imeta.path_str, &json_dict);
                        JsonIndexKind::PathExpression {
                            path_str: imeta.path_str,
                            compiled_path,
                        }
                    }
                    3 => JsonIndexKind::Gin,
                    4 => JsonIndexKind::Fts,
                    _ => continue,
                };
                let idx = Arc::new(JsonIndex {
                    name: imeta.name.clone(),
                    json_col_idx: imeta.col_idx,
                    kind,
                    tree: Arc::new(BTree::open(pool.clone(), imeta.root_page_id)),
                });
                entry.json_indexes.write().unwrap().insert(imeta.name, idx);
            }
        }

        // ARIES-lite Crash Recovery: replay all committed WAL records since last checkpoint!
        let plan = analyze_wal_for_recovery_with_key(
            &wal_path,
            meta.checkpoint_lsn,
            opts.encryption_key.as_ref(),
        )?;
        let mut max_recovered_txn = meta.next_txn_id;
        if !plan.redo_records.is_empty() {
            for rec in &plan.redo_records {
                if rec.txn_id >= max_recovered_txn {
                    max_recovered_txn = rec.txn_id + 1;
                }
                match &rec.payload {
                    WalPayload::PutRow {
                        table_id,
                        key,
                        value,
                    } => {
                        if let Some(entry) = tables_by_id.get(table_id) {
                            let old_row = entry.tree.get(key)?;
                            entry.tree.insert(key, value, rec.lsn, true)?;
                            if key.len() == 8 {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(key);
                                let idxs: Vec<Arc<JsonIndex>> =
                                    entry.json_indexes.read().unwrap().values().cloned().collect();
                                for idx in idxs {
                                    if let Some(ref old_b) = old_row {
                                        let _ = idx.unindex_row(&entry.schema, &pk_be, old_b, rec.lsn);
                                    }
                                    let _ = idx.index_row(&entry.schema, &pk_be, value, rec.lsn);
                                }
                            }
                        }
                    }
                    WalPayload::DeleteRow { table_id, key } => {
                        if let Some(entry) = tables_by_id.get(table_id) {
                            let old_row = entry.tree.get(key)?;
                            let _ = entry.tree.delete(key, rec.lsn)?;
                            if key.len() == 8 {
                                if let Some(ref old_b) = old_row {
                                    let mut pk_be = [0u8; 8];
                                    pk_be.copy_from_slice(key);
                                    let idxs: Vec<Arc<JsonIndex>> = entry
                                        .json_indexes
                                        .read()
                                        .unwrap()
                                        .values()
                                        .cloned()
                                        .collect();
                                    for idx in idxs {
                                        let _ =
                                            idx.unindex_row(&entry.schema, &pk_be, old_b, rec.lsn);
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
            if !opts.read_only {
                for (tid, entry) in &tables_by_id {
                    let encoded = encode_catalog_entry(
                        &entry.schema,
                        entry.tree.root_page_id(),
                        &entry.constraints,
                    );
                    catalog_tree.insert(&tid.to_be_bytes(), &encoded, plan.max_lsn, true)?;
                    let idxs = entry.json_indexes.read().unwrap();
                    for idx in idxs.values() {
                        let ik = json_index::index_catalog_key(*tid, &idx.name);
                        let iv = json_index::encode_index_catalog_entry(*tid, idx);
                        catalog_tree.insert(&ik, &iv, plan.max_lsn, true)?;
                    }
                }
                let cat_root = catalog_tree.root_page_id();
                pager.update_meta(|m| {
                    m.catalog_root_page = cat_root;
                    m.next_txn_id = m.next_txn_id.max(max_recovered_txn);
                })?;
                pool.flush_all()?;
            }
        }

        // Synchronize SERIAL / AUTO_INCREMENT counters above max existing key (even after uncheckpointed crashes!)
        for entry in tables_by_id.values() {
            if let Some(ai_col) = entry.constraints.auto_inc_col {
                if entry.schema.columns[ai_col].data_type == DataType::Int64 {
                    let mut max_id = 0i64;
                    let _ = entry.tree.scan_range(None, None, |_k, bytes| {
                        if let Ok(view) = RowView::new(bytes, &entry.schema) {
                            if let Some(v) = view.get_i64(ai_col) {
                                if v > max_id {
                                    max_id = v;
                                }
                            }
                        }
                        true
                    });
                    if max_id >= 0 {
                        entry
                            .constraints
                            .next_auto_inc
                            .fetch_max((max_id as u64) + 1, Ordering::AcqRel);
                    }
                }
            }
        }

        let initial_lsn = plan.max_lsn.saturating_add(1).max(1);
        let wal = if opts.read_only {
            Arc::new(WalManager::open_read_only(&wal_path, initial_lsn))
        } else {
            Arc::new(WalManager::open_with_key(
                &wal_path,
                opts.sync_mode,
                initial_lsn,
                opts.wal_prealloc_bytes,
                opts.encryption_key,
            )?)
        };

        let initial_dict_len = json_dict.len();

        Ok(Self {
            _file_lock: file_lock,
            read_only: opts.read_only,
            pager,
            pool,
            wal,
            catalog_tree,
            tables_by_id: RwLock::new(tables_by_id),
            table_ids_by_name: RwLock::new(table_ids_by_name),
            txn_mgr: TxnManager::new(max_recovered_txn.max(1)),
            lock_mgr: RowLockManager::new(),
            version_store: VersionStore::new(),
            json_dict,
            persisted_dict_len: AtomicUsize::new(initial_dict_len),
            auto_checkpoint_threshold: opts.wal_checkpoint_threshold_bytes,
            checkpoint_lock: std::sync::Mutex::new(()),
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[inline]
    pub(crate) fn ensure_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(DovetailError::InvalidArgument(
                "Database is opened in read-only mode".into(),
            ));
        }
        Ok(())
    }

    pub fn json_dict(&self) -> &Arc<JsonKeyDict> {
        &self.json_dict
    }

    /// Parses a JSON string directly into a compact key-interned `Value::Jsonb` (`DJB`).
    pub fn parse_json(&self, json_text: &str) -> Result<Value> {
        Ok(Value::Jsonb(parse_json_to_djb(json_text, &self.json_dict)?))
    }

    /// Starts an explicit ACID Snapshot-Isolation Transaction (`BEGIN`).
    pub fn begin_txn(&self) -> Transaction<'_> {
        let snapshot = self.txn_mgr.begin();
        Transaction::new(self, snapshot)
    }

    pub fn create_table(
        &self,
        name: impl Into<String>,
        columns: Vec<ColumnDef>,
        primary_key_col: usize,
    ) -> Result<TableId> {
        self.ensure_writable()?;
        let name = name.into();
        if self.table_ids_by_name.read().unwrap().contains_key(&name) {
            return Err(DovetailError::InvalidSchema(format!(
                "Table '{}' already exists",
                name
            )));
        }

        let mut table_id = 0u32;
        self.pager.update_meta(|m| {
            table_id = m.next_table_id;
            m.next_table_id += 1;
        })?;

        let schema = Arc::new(TableSchema::new(
            table_id,
            name.clone(),
            columns,
            primary_key_col,
        )?);
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let root_id = tree.root_page_id();

        let num_cols = schema.columns.len();
        let constraints = TableConstraints::empty(num_cols);
        let cat_val = encode_catalog_entry(&schema, root_id, &constraints);
        let lsn = self.wal.current_lsn();
        self.catalog_tree
            .insert(&table_id.to_be_bytes(), &cat_val, lsn, true)?;

        let cat_root = self.catalog_tree.root_page_id();
        self.pager.update_meta(|m| m.catalog_root_page = cat_root)?;
        self.pool.flush_all()?;

        let entry = Arc::new(TableEntry {
            schema,
            tree,
            json_indexes: RwLock::new(HashMap::new()),
            constraints,
        });
        self.tables_by_id.write().unwrap().insert(table_id, entry);
        self.table_ids_by_name.write().unwrap().insert(name, table_id);

        Ok(table_id)
    }

    /// Creates a table with full SQL constraints (`AUTO_INCREMENT`/`SERIAL`, `DEFAULT`, `UNIQUE`).
    pub(crate) fn create_table_with_constraints(
        &self,
        name: impl Into<String>,
        columns: Vec<ColumnDef>,
        primary_key_col: usize,
        auto_inc_col: Option<usize>,
        defaults: Vec<Option<Value>>,
        unique_cols: Vec<usize>,
    ) -> Result<TableId> {
        let tid = self.create_table(name, columns, primary_key_col)?;
        // Replace entry with populated constraints (release read guard before taking write lock!)
        let old_opt = self.tables_by_id.read().unwrap().get(&tid).cloned();
        if let Some(old) = old_opt {
            let new_entry = Arc::new(TableEntry {
                schema: old.schema.clone(),
                tree: old.tree.clone(),
                json_indexes: RwLock::new(HashMap::new()),
                constraints: TableConstraints {
                    auto_inc_col,
                    next_auto_inc: AtomicU64::new(1),
                    defaults,
                    unique_cols: unique_cols.clone(),
                    stats_row_count: AtomicU64::new(0),
                },
            });
            let lsn = self.wal.current_lsn();
            self.persist_table_root(&new_entry, new_entry.tree.root_page_id(), lsn)?;
            self.pool.flush_all()?;
            self.tables_by_id.write().unwrap().insert(tid, new_entry);
        }
        // Automatically create a backing ScalarBTree index for every UNIQUE column!
        for ucol in unique_cols {
            let entry = self.get_table(tid)?;
            let idx_name = format!("__unique_{}_{}", entry.schema.name, entry.schema.columns[ucol].name);
            self.create_scalar_index(tid, idx_name, ucol)?;
        }
        Ok(tid)
    }

    /// Enforces `UNIQUE` constraints on a row before inserting/updating.
    pub(crate) fn enforce_unique_constraints(
        &self,
        entry: &TableEntry,
        pk: i64,
        values: &[Value],
    ) -> Result<()> {
        if entry.constraints.unique_cols.is_empty() {
            return Ok(());
        }
        let indexes = entry.json_indexes.read().unwrap();
        for &ucol in &entry.constraints.unique_cols {
            let val = &values[ucol];
            if matches!(val, Value::Null) {
                continue; // SQL standard: NULLs do not violate UNIQUE
            }
            let idx_name = format!("__unique_{}_{}", entry.schema.name, entry.schema.columns[ucol].name);
            if let Some(idx) = indexes.get(&idx_name) {
                let hits = match val {
                    Value::Text(s) => idx.lookup_expr_str(s)?,
                    Value::Int64(n) | Value::Timestamp(n) => idx.lookup_expr_i64(*n)?,
                    Value::Bool(b) => idx.lookup_bool(*b)?,
                    _ => Vec::new(),
                };
                if hits.iter().any(|&existing_pk| existing_pk != pk) {
                    return Err(DovetailError::DuplicateKey);
                }
            }
        }
        Ok(())
    }

    /// `ALTER TABLE tbl ADD COLUMN col_def`: evolves schema and backfills all existing rows with `default_val` (or NULL).
    pub(crate) fn alter_table_add_column(
        &self,
        table_name: &str,
        col_def: ColumnDef,
        default_val: Option<Value>,
        unique: bool,
    ) -> Result<()> {
        self.ensure_writable()?;
        let tid = self.table_id(table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", table_name))
        })?;
        let old_entry = self.get_table(tid)?;
        if old_entry.schema.column_index(&col_def.name).is_some() {
            return Err(DovetailError::InvalidSchema(format!(
                "Column '{}' already exists on '{}'",
                col_def.name, table_name
            )));
        }

        let mut new_cols = old_entry.schema.columns.clone();
        let new_col_idx = new_cols.len();
        new_cols.push(col_def);
        let new_schema = Arc::new(TableSchema::new(
            tid,
            old_entry.schema.name.clone(),
            new_cols,
            old_entry.schema.primary_key_col,
        )?);

        let fill_val = default_val.clone().unwrap_or(Value::Null);
        let snap = self.txn_mgr.read_only_snapshot();
        let vis = self.txn_mgr.visibility_guard();
        let mut rewritten: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut scratch = Vec::new();
        old_entry.tree.scan_range(None, None, |k, bytes| {
            if let Ok(view) = RowView::new(bytes, &old_entry.schema) {
                if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                    let mut vals = view.decode_all();
                    vals.push(fill_val.clone());
                    if encode_row(&new_schema, view.xmin(), view.xmax(), &vals, &mut scratch).is_ok()
                    {
                        rewritten.push((k.to_vec(), scratch.clone()));
                    }
                }
            }
            true
        })?;
        drop(vis);

        let lsn = self.wal.current_lsn();
        for (k, new_row) in &rewritten {
            old_entry.tree.insert(k, new_row, lsn, true)?;
        }

        let mut new_defaults = old_entry.constraints.defaults.clone();
        new_defaults.push(default_val);
        let mut new_uniques = old_entry.constraints.unique_cols.clone();
        if unique {
            new_uniques.push(new_col_idx);
        }
        let existing_idxs = old_entry.json_indexes.read().unwrap().clone();
        let new_entry = Arc::new(TableEntry {
            schema: new_schema.clone(),
            tree: old_entry.tree.clone(),
            json_indexes: RwLock::new(existing_idxs),
            constraints: TableConstraints {
                auto_inc_col: old_entry.constraints.auto_inc_col,
                next_auto_inc: AtomicU64::new(
                    old_entry.constraints.next_auto_inc.load(Ordering::Acquire),
                ),
                defaults: new_defaults,
                unique_cols: new_uniques,
                stats_row_count: AtomicU64::new(rewritten.len() as u64),
            },
        });
        self.persist_table_root(&new_entry, new_entry.tree.root_page_id(), lsn)?;
        self.tables_by_id.write().unwrap().insert(tid, new_entry);
        if unique {
            let idx_name = format!(
                "__unique_{}_{}",
                table_name, new_schema.columns[new_col_idx].name
            );
            self.create_scalar_index(tid, idx_name, new_col_idx)?;
        }
        self.checkpoint()?;
        Ok(())
    }

    /// `ALTER TABLE tbl DROP COLUMN col_name`: removes column from schema and rewrites live rows.
    pub(crate) fn alter_table_drop_column(&self, table_name: &str, col_name: &str) -> Result<()> {
        self.ensure_writable()?;
        let tid = self.table_id(table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", table_name))
        })?;
        let old_entry = self.get_table(tid)?;
        let drop_idx = old_entry.schema.column_index(col_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Column '{}' not found on '{}'", col_name, table_name))
        })?;
        if drop_idx == old_entry.schema.primary_key_col {
            return Err(DovetailError::InvalidSchema(
                "Cannot DROP primary key column".into(),
            ));
        }

        let mut new_cols = old_entry.schema.columns.clone();
        new_cols.remove(drop_idx);
        let new_pk_col = if old_entry.schema.primary_key_col > drop_idx {
            old_entry.schema.primary_key_col - 1
        } else {
            old_entry.schema.primary_key_col
        };
        let new_schema = Arc::new(TableSchema::new(
            tid,
            old_entry.schema.name.clone(),
            new_cols,
            new_pk_col,
        )?);

        let snap = self.txn_mgr.read_only_snapshot();
        let vis = self.txn_mgr.visibility_guard();
        let mut rewritten: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut scratch = Vec::new();
        old_entry.tree.scan_range(None, None, |k, bytes| {
            if let Ok(view) = RowView::new(bytes, &old_entry.schema) {
                if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                    let mut vals = view.decode_all();
                    vals.remove(drop_idx);
                    if encode_row(&new_schema, view.xmin(), view.xmax(), &vals, &mut scratch).is_ok()
                    {
                        rewritten.push((k.to_vec(), scratch.clone()));
                    }
                }
            }
            true
        })?;
        drop(vis);

        let lsn = self.wal.current_lsn();
        for (k, new_row) in &rewritten {
            old_entry.tree.insert(k, new_row, lsn, true)?;
        }

        let mut new_defaults = old_entry.constraints.defaults.clone();
        new_defaults.remove(drop_idx);
        let new_auto = old_entry.constraints.auto_inc_col.and_then(|c| {
            if c == drop_idx {
                None
            } else if c > drop_idx {
                Some(c - 1)
            } else {
                Some(c)
            }
        });
        let new_uniques: Vec<usize> = old_entry
            .constraints
            .unique_cols
            .iter()
            .filter_map(|&c| {
                if c == drop_idx {
                    None
                } else if c > drop_idx {
                    Some(c - 1)
                } else {
                    Some(c)
                }
            })
            .collect();

        // Remove any secondary index pointing to the dropped column
        let mut kept_idxs = HashMap::new();
        for (iname, idx) in old_entry.json_indexes.read().unwrap().iter() {
            if idx.json_col_idx == drop_idx {
                let ik = json_index::index_catalog_key(tid, iname);
                let _ = self.catalog_tree.delete(&ik, lsn)?;
            } else {
                kept_idxs.insert(iname.clone(), idx.clone());
            }
        }

        let new_entry = Arc::new(TableEntry {
            schema: new_schema,
            tree: old_entry.tree.clone(),
            json_indexes: RwLock::new(kept_idxs),
            constraints: TableConstraints {
                auto_inc_col: new_auto,
                next_auto_inc: AtomicU64::new(
                    old_entry.constraints.next_auto_inc.load(Ordering::Acquire),
                ),
                defaults: new_defaults,
                unique_cols: new_uniques,
                stats_row_count: AtomicU64::new(rewritten.len() as u64),
            },
        });
        self.persist_table_root(&new_entry, new_entry.tree.root_page_id(), lsn)?;
        self.tables_by_id.write().unwrap().insert(tid, new_entry);
        self.checkpoint()?;
        Ok(())
    }

    /// `ANALYZE [table_name]`: refreshes exact row count statistics for Cost-Based Optimization.
    pub fn analyze(&self, table_name: Option<&str>) -> Result<Vec<(String, u64)>> {
        let targets: Vec<Arc<TableEntry>> = match table_name {
            Some(name) => {
                let tid = self.table_id(name).ok_or_else(|| {
                    DovetailError::InvalidSchema(format!("Table '{}' not found", name))
                })?;
                vec![self.get_table(tid)?]
            }
            None => self
                .tables_by_id
                .read()
                .unwrap()
                .values()
                .cloned()
                .collect(),
        };

        let snap = self.txn_mgr.read_only_snapshot();
        let vis = self.txn_mgr.visibility_guard();
        let mut results = Vec::with_capacity(targets.len());

        for entry in targets {
            let mut count = 0u64;
            entry.tree.scan_range(None, None, |_k, bytes| {
                if let Ok(view) = RowView::new(bytes, &entry.schema) {
                    if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                        count += 1;
                    }
                }
                true
            })?;
            entry
                .constraints
                .stats_row_count
                .store(count, Ordering::Release);
            results.push((entry.schema.name.clone(), count));
        }
        results.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(results)
    }

    pub fn table_id(&self, name: &str) -> Option<TableId> {
        self.table_ids_by_name.read().unwrap().get(name).copied()
    }

    pub fn list_tables(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .table_ids_by_name
            .read()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        names.sort();
        names
    }

    pub fn table_schema(&self, name: &str) -> Option<Arc<TableSchema>> {
        let tid = self.table_id(name)?;
        self.tables_by_id
            .read()
            .unwrap()
            .get(&tid)
            .map(|e| e.schema.clone())
    }

    pub(crate) fn drop_table(&self, table_id: TableId, name: &str) -> Result<()> {
        self.ensure_writable()?;
        let removed = self.tables_by_id.write().unwrap().remove(&table_id);
        self.table_ids_by_name.write().unwrap().remove(name);
        let lsn = self.wal.current_lsn();
        let _ = self.catalog_tree.delete(&table_id.to_be_bytes(), lsn)?;
        if let Some(entry) = removed {
            let idx_names: Vec<String> = entry
                .json_indexes
                .read()
                .unwrap()
                .keys()
                .cloned()
                .collect();
            for iname in idx_names {
                let ik = json_index::index_catalog_key(table_id, &iname);
                let _ = self.catalog_tree.delete(&ik, lsn)?;
            }
        }
        Ok(())
    }

    pub(crate) fn get_table(&self, table_id: TableId) -> Result<Arc<TableEntry>> {
        self.tables_by_id
            .read()
            .unwrap()
            .get(&table_id)
            .cloned()
            .ok_or_else(|| DovetailError::InvalidSchema(format!("Table {} not found", table_id)))
    }

    /// Durable single-row autocommit upsert using Group Commit WAL + MVCC + B+Tree.
    pub fn put_row_i64(&self, table_id: TableId, pk: i64, values: &[Value]) -> Result<()> {
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        let (txn_id, _commit_ts) = self.txn_mgr.commit_autocommit();
        let key = encode_i64_key(pk);

        let mut row_buf = Vec::with_capacity(entry.schema.payload_arena_offset + 64);
        encode_row(&entry.schema, txn_id, 0, values, &mut row_buf)?;

        // Ensure any newly interned JSON key IDs are durable on disk before WAL commit!
        self.flush_json_dict_if_dirty()?;

        // Write-Ahead: log compact physiological record & commit via Group Commit BEFORE page mutation!
        let lsn = self.wal.append_batch_and_commit(
            txn_id,
            &[WalPayload::PutRow {
                table_id,
                key: key.to_vec(),
                value: row_buf.clone(),
            }],
        )?;

        let idxs: Vec<Arc<JsonIndex>> = entry.json_indexes.read().unwrap().values().cloned().collect();
        let old_row = if !idxs.is_empty() {
            entry.tree.get(&key)?
        } else {
            None
        };

        let old_root = entry.tree.root_page_id();
        entry.tree.insert(&key, &row_buf, lsn, true)?;
        let new_root = entry.tree.root_page_id();
        if new_root != old_root {
            self.persist_table_root(&entry, new_root, lsn)?;
        }

        // Maintain any secondary indexes (cleaning stale entries if overwriting an existing row!)
        for idx in idxs {
            if let Some(ref old_b) = old_row {
                idx.unindex_row(&entry.schema, &key, old_b, lsn)?;
            }
            idx.index_row(&entry.schema, &key, &row_buf, lsn)?;
        }
        self.maybe_auto_checkpoint();
        Ok(())
    }

    /// High-speed transactional batch insert (all rows committed atomically in 1 WAL Group Commit
    /// with ZERO per-row heap allocations and cached rightmost-leaf B+Tree bulk insert).
    pub fn insert_batch_i64(&self, table_id: TableId, rows: &[(i64, Vec<Value>)]) -> Result<()> {
        self.ensure_writable()?;
        if rows.is_empty() {
            return Ok(());
        }
        let entry = self.get_table(table_id)?;
        let (txn_id, _commit_ts) = self.txn_mgr.commit_autocommit();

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

        self.flush_json_dict_if_dirty()?;

        let lsn = self
            .wal
            .commit_streaming_batch(txn_id, row_spans.len(), |first_lsn, out| {
                let mut cur_lsn = first_lsn;
                let mut prev_lsn = 0u64;
                for (key, start, end) in &row_spans {
                    dovetail_wal::WalRecord::encode_put_row_into(
                        cur_lsn,
                        txn_id,
                        prev_lsn,
                        table_id,
                        key,
                        &row_arena[*start..*end],
                        out,
                    );
                    prev_lsn = cur_lsn;
                    cur_lsn += 1;
                }
                Ok(())
            })?;

        // If secondary indexes exist, capture any overwritten old rows so stale index keys are removed!
        let idxs: Vec<Arc<JsonIndex>> = entry.json_indexes.read().unwrap().values().cloned().collect();
        let mut overwritten_old: Vec<([u8; 8], Vec<u8>)> = Vec::new();
        if !idxs.is_empty() {
            for (k, _, _) in &row_spans {
                if let Some(old_b) = entry.tree.get(k)? {
                    overwritten_old.push((*k, old_b));
                }
            }
        }

        let old_root = entry.tree.root_page_id();
        entry.tree.insert_batch(
            row_spans
                .iter()
                .map(|(k, s, e)| (k.as_slice(), &row_arena[*s..*e])),
            lsn,
            true,
        )?;
        let new_root = entry.tree.root_page_id();
        if new_root != old_root {
            self.persist_table_root(&entry, new_root, lsn)?;
        }

        // Batch-maintain secondary Scalar / JSON Expression / GIN indexes
        for idx in idxs {
            for (k, old_b) in &overwritten_old {
                idx.unindex_row(&entry.schema, k, old_b, lsn)?;
            }
            idx.index_batch(
                &entry.schema,
                row_spans
                    .iter()
                    .map(|(k, s, e)| (k, &row_arena[*s..*e])),
                lsn,
            )?;
        }
        self.maybe_auto_checkpoint();
        Ok(())
    }

    /// Durable single-row autocommit delete by i64 primary key.
    pub fn delete_row_i64(&self, table_id: TableId, pk: i64) -> Result<bool> {
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        let (txn_id, _commit_ts) = self.txn_mgr.commit_autocommit();
        let key = encode_i64_key(pk);

        let lsn = self.wal.append_batch_and_commit(
            txn_id,
            &[WalPayload::DeleteRow {
                table_id,
                key: key.to_vec(),
            }],
        )?;

        let idxs: Vec<Arc<JsonIndex>> = entry.json_indexes.read().unwrap().values().cloned().collect();
        let old_row = if !idxs.is_empty() {
            entry.tree.get(&key)?
        } else {
            None
        };

        let deleted = entry.tree.delete(&key, lsn)?;
        if deleted {
            if let Some(ref old_b) = old_row {
                for idx in idxs {
                    idx.unindex_row(&entry.schema, &key, old_b, lsn)?;
                }
            }
        }
        self.maybe_auto_checkpoint();
        Ok(deleted)
    }

    pub(crate) fn get_row_i64_at_snapshot(
        &self,
        table_id: TableId,
        pk: i64,
        snapshot: &Snapshot,
    ) -> Result<Option<Vec<Value>>> {
        let entry = self.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let vis = self.txn_mgr.visibility_guard();

        let fast_res = entry.tree.get_with(&key, |bytes| {
            let view = RowView::new(bytes, &entry.schema).ok()?;
            if vis.is_visible(view.xmin(), view.xmax(), snapshot) {
                Some(Some(view.decode_all()))
            } else {
                // Latest in-place version is not visible to this snapshot -> check VersionStore!
                Some(None)
            }
        })?;
        drop(vis);

        match fast_res {
            Some(Some(Some(vals))) => Ok(Some(vals)),
            Some(Some(None)) | None => {
                if let Some(old_bytes) =
                    self.version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                {
                    let view = RowView::new(&old_bytes, &entry.schema)?;
                    Ok(Some(view.decode_all()))
                } else {
                    Ok(None)
                }
            }
            Some(None) => Ok(None),
        }
    }

    /// Autocommit snapshot-consistent point lookup decoding all columns.
    pub fn get_row_i64(&self, table_id: TableId, pk: i64) -> Result<Option<Vec<Value>>> {
        let snap = self.txn_mgr.read_only_snapshot();
        self.get_row_i64_at_snapshot(table_id, pk, &snap)
    }

    pub(crate) fn fast_get_i64_col_at_snapshot(
        &self,
        table_id: TableId,
        pk: i64,
        col_idx: usize,
        snapshot: &Snapshot,
    ) -> Result<Option<i64>> {
        let entry = self.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let vis = self.txn_mgr.visibility_guard();

        let fast_res = entry.tree.get_with(&key, |bytes| {
            let view = RowView::new(bytes, &entry.schema).ok()?;
            if vis.is_visible(view.xmin(), view.xmax(), snapshot) {
                Some(view.get_i64(col_idx))
            } else {
                None
            }
        })?;
        drop(vis);

        match fast_res {
            Some(Some(val)) => Ok(val),
            _ => {
                if let Some(old_bytes) =
                    self.version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                {
                    let view = RowView::new(&old_bytes, &entry.schema)?;
                    Ok(view.get_i64(col_idx))
                } else {
                    Ok(None)
                }
            }
        }
    }

    /// OLTP Fast-Path point lookup: reads a single i64 column directly from the page buffer with ZERO allocations!
    pub fn fast_get_i64_col(
        &self,
        table_id: TableId,
        pk: i64,
        col_idx: usize,
    ) -> Result<Option<i64>> {
        let snap = self.txn_mgr.read_only_snapshot();
        self.fast_get_i64_col_at_snapshot(table_id, pk, col_idx, &snap)
    }

    pub(crate) fn scan_filter_sum_i64_at_snapshot(
        &self,
        table_id: TableId,
        filter_col: usize,
        min_exclusive: i64,
        sum_col: usize,
        snapshot: &Snapshot,
    ) -> Result<(u64, i64)> {
        let entry = self.get_table(table_id)?;
        let schema = &entry.schema;
        let vis = self.txn_mgr.visibility_guard();
        let mut count = 0u64;
        let mut sum = 0i64;
        let mut fallback_keys: Vec<Vec<u8>> = Vec::new();

        entry.tree.scan_range(None, None, |k, bytes| {
            if let Ok(view) = RowView::new(bytes, schema) {
                if vis.is_visible(view.xmin(), view.xmax(), snapshot) {
                    if let Some(fval) = view.get_i64(filter_col) {
                        if fval > min_exclusive {
                            count += 1;
                            if let Some(sval) = view.get_i64(sum_col) {
                                sum += sval;
                            }
                        }
                    }
                } else {
                    fallback_keys.push(k.to_vec());
                }
            }
            true
        })?;
        drop(vis);

        // Resolve only the rare keys concurrently modified after `snapshot.read_ts` via VersionStore!
        for k in fallback_keys {
            if let Some(old_bytes) =
                self.version_store
                    .find_visible(table_id, &k, snapshot, &self.txn_mgr)
            {
                if let Ok(view) = RowView::new(&old_bytes, schema) {
                    if let Some(fval) = view.get_i64(filter_col) {
                        if fval > min_exclusive {
                            count += 1;
                            if let Some(sval) = view.get_i64(sum_col) {
                                sum += sval;
                            }
                        }
                    }
                }
            }
        }

        Ok((count, sum))
    }

    /// Zero-copy leaf scan with lock-amortized MVCC visibility and O(1) fixed-offset filter & sum aggregation.
    pub fn scan_filter_sum_i64(
        &self,
        table_id: TableId,
        filter_col: usize,
        min_exclusive: i64,
        sum_col: usize,
    ) -> Result<(u64, i64)> {
        let snap = self.txn_mgr.read_only_snapshot();
        self.scan_filter_sum_i64_at_snapshot(table_id, filter_col, min_exclusive, sum_col, &snap)
    }

    pub(crate) fn persist_table_root(
        &self,
        entry: &TableEntry,
        new_root: PageId,
        lsn: u64,
    ) -> Result<()> {
        let encoded = encode_catalog_entry(&entry.schema, new_root, &entry.constraints);
        self.catalog_tree
            .insert(&entry.schema.table_id.to_be_bytes(), &encoded, lsn, true)?;
        let cat_root = self.catalog_tree.root_page_id();
        self.pager.update_meta(|m| m.catalog_root_page = cat_root)?;
        Ok(())
    }

    // ========================================================================
    // Native JSON (`DJB`) Queries, Expression Indexes & GIN Inverted Indexes
    // ========================================================================

    /// Creates a persistent general scalar B+Tree secondary index on any non-JSON column
    /// (accelerates `=`, `>`, `>=`, `<`, `<=`, `BETWEEN`) and backfills existing rows.
    pub fn create_scalar_index(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        col_idx: usize,
    ) -> Result<()> {
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        let name = index_name.into();
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let idx = Arc::new(JsonIndex {
            name: name.clone(),
            json_col_idx: col_idx,
            kind: JsonIndexKind::ScalarBTree,
            tree,
        });
        self.backfill_json_index(&entry, &idx)?;
        self.persist_index_entry(table_id, &idx)?;
        entry.json_indexes.write().unwrap().insert(name, idx);
        Ok(())
    }

    /// Creates a persistent JSON Path Expression B+Tree index (e.g. `((doc->>'$.address.city'))`)
    /// and backfills all existing visible rows.
    pub fn create_json_path_index(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        json_col_idx: usize,
        json_path: &str,
    ) -> Result<()> {
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        let name = index_name.into();
        let compiled_path = json_index::compile_or_intern_json_path(json_path, &self.json_dict);
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let idx = Arc::new(JsonIndex {
            name: name.clone(),
            json_col_idx,
            kind: JsonIndexKind::PathExpression {
                path_str: json_path.to_owned(),
                compiled_path,
            },
            tree,
        });
        self.backfill_json_index(&entry, &idx)?;
        self.persist_index_entry(table_id, &idx)?;
        entry.json_indexes.write().unwrap().insert(name, idx);
        Ok(())
    }

    /// Creates a persistent GIN Inverted Path B+Tree index over a JSONB column (accelerates `@>`, `<@`, `?`, `?|`, `?&`)
    /// and backfills all existing visible rows.
    pub fn create_json_gin_index(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        json_col_idx: usize,
    ) -> Result<()> {
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        let name = index_name.into();
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let idx = Arc::new(JsonIndex {
            name: name.clone(),
            json_col_idx,
            kind: JsonIndexKind::Gin,
            tree,
        });
        self.backfill_json_index(&entry, &idx)?;
        self.persist_index_entry(table_id, &idx)?;
        entry.json_indexes.write().unwrap().insert(name, idx);
        Ok(())
    }

    /// Creates a persistent Full-Text Search (FTS) inverted B+Tree index over a TEXT column
    /// (accelerates `@@`, `fts_match`, `fts_rank` with true corpus Okapi BM25) and backfills existing rows.
    pub fn create_fts_index(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        text_col_idx: usize,
    ) -> Result<()> {
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        if entry.schema.columns[text_col_idx].data_type != DataType::Text {
            return Err(DovetailError::InvalidSchema(
                "FTS index can only be created on a TEXT column".into(),
            ));
        }
        let name = index_name.into();
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let idx = Arc::new(JsonIndex {
            name: name.clone(),
            json_col_idx: text_col_idx,
            kind: JsonIndexKind::Fts,
            tree,
        });
        self.backfill_json_index(&entry, &idx)?;
        self.persist_index_entry(table_id, &idx)?;
        entry.json_indexes.write().unwrap().insert(name, idx);
        Ok(())
    }

    /// Executes an O(log N) Full-Text Search query against a persistent FTS index with true corpus BM25
    /// scoring, MVCC visibility verification, and exact phrase recheck when needed.
    /// Returns `(pk, bm25_score)` pairs sorted by `bm25_score` descending!
    pub fn query_fts(
        &self,
        table_id: TableId,
        index_name: &str,
        query: &str,
    ) -> Result<Vec<(i64, f64)>> {
        let entry = self.get_table(table_id)?;
        let idx = entry
            .json_indexes
            .read()
            .unwrap()
            .get(index_name)
            .cloned()
            .ok_or_else(|| {
                DovetailError::InvalidSchema(format!("FTS index '{}' not found", index_name))
            })?;
        let (candidates, needs_phrase_check) = idx.lookup_fts(query)?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }
        // Fast-path: when no concurrent explicit transactions are active and phrases were already
        // verified in-index from packed token positions, all postings are committed & visible!
        let mut verified = if !needs_phrase_check && !self.txn_mgr.has_active_txns() {
            candidates
        } else {
            let snap = self.txn_mgr.read_only_snapshot();
            let vis = self.txn_mgr.visibility_guard();
            let mut out = Vec::with_capacity(candidates.len());
            for (pk, score) in candidates {
                let key = encode_i64_key(pk);
                let ok = entry
                    .tree
                    .get_with(&key, |bytes| {
                        if let Ok(view) = RowView::new(bytes, &entry.schema) {
                            if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                                if !needs_phrase_check {
                                    return true;
                                }
                                if let Some(txt) = view.get_str(idx.json_col_idx) {
                                    return fts::fts_match_doc(txt, query);
                                }
                            }
                        }
                        false
                    })?
                    .unwrap_or(false);
                if ok {
                    out.push((pk, score));
                }
            }
            out
        };
        verified.sort_unstable_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        Ok(verified)
    }

    fn persist_index_entry(&self, table_id: TableId, idx: &JsonIndex) -> Result<()> {
        let lsn = self.wal.current_lsn();
        let ik = json_index::index_catalog_key(table_id, &idx.name);
        let iv = json_index::encode_index_catalog_entry(table_id, idx);
        self.catalog_tree.insert(&ik, &iv, lsn, true)?;
        let dict_bytes = self.json_dict.encode();
        self.catalog_tree
            .insert(&JSON_DICT_CATALOG_KEY, &dict_bytes, lsn, true)?;
        let cat_root = self.catalog_tree.root_page_id();
        self.pager.update_meta(|m| m.catalog_root_page = cat_root)?;
        self.pool.flush_all()?;
        Ok(())
    }

    fn backfill_json_index(&self, entry: &TableEntry, idx: &JsonIndex) -> Result<()> {
        let snap = self.txn_mgr.read_only_snapshot();
        let vis = self.txn_mgr.visibility_guard();
        let mut rows: Vec<([u8; 8], Vec<u8>)> = Vec::new();
        entry.tree.scan_range(None, None, |k, bytes| {
            if k.len() == 8 {
                if let Ok(view) = RowView::new(bytes, &entry.schema) {
                    if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                        let mut pk_be = [0u8; 8];
                        pk_be.copy_from_slice(k);
                        rows.push((pk_be, bytes.to_vec()));
                    }
                }
            }
            true
        })?;
        drop(vis);
        let lsn = self.wal.current_lsn();
        idx.index_batch(
            &entry.schema,
            rows.iter().map(|(k, v)| (k, v.as_slice())),
            lsn,
        )?;
        Ok(())
    }

    /// O(log N) lookup using a JSON Path Expression B+Tree index for `doc->>'$.path' = target`.
    pub fn query_json_path_eq_str(
        &self,
        table_id: TableId,
        index_name: &str,
        target: &str,
    ) -> Result<Vec<i64>> {
        let entry = self.get_table(table_id)?;
        let idx = entry
            .json_indexes
            .read()
            .unwrap()
            .get(index_name)
            .cloned()
            .ok_or_else(|| {
                DovetailError::InvalidSchema(format!("JSON index '{}' not found", index_name))
            })?;
        idx.lookup_expr_str(target)
    }

    /// O(log N) GIN Inverted Path Index query for PostgreSQL `@>` containment with exact MVCC recheck.
    pub fn query_json_contains_gin(
        &self,
        table_id: TableId,
        index_name: &str,
        probe_json: &str,
    ) -> Result<Vec<i64>> {
        let entry = self.get_table(table_id)?;
        let idx = entry
            .json_indexes
            .read()
            .unwrap()
            .get(index_name)
            .cloned()
            .ok_or_else(|| {
                DovetailError::InvalidSchema(format!("JSON GIN index '{}' not found", index_name))
            })?;

        let probe_bytes = parse_json_to_djb(probe_json, &self.json_dict)?;
        let probe = DjbRef::new(&probe_bytes)?;
        let candidates = idx.lookup_gin_contains_candidates(probe)?;
        if candidates.is_empty() {
            return Ok(Vec::new());
        }

        // Exact MVCC + containment recheck on only the tiny candidate set!
        let snap = self.txn_mgr.read_only_snapshot();
        let vis = self.txn_mgr.visibility_guard();
        let mut verified = Vec::with_capacity(candidates.len());
        for pk in candidates {
            let key = encode_i64_key(pk);
            let matched = entry
                .tree
                .get_with(&key, |bytes| {
                    if let Ok(view) = RowView::new(bytes, &entry.schema) {
                        if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                            return json_index::verify_contains_on_row(
                                bytes,
                                &entry.schema,
                                idx.json_col_idx,
                                probe,
                            );
                        }
                    }
                    false
                })?
                .unwrap_or(false);
            if matched {
                verified.push(pk);
            }
        }
        Ok(verified)
    }

    /// O(log N) GIN Inverted Path Index lookup for top-level `?` key-exists operator.
    pub fn query_json_key_exists_gin(
        &self,
        table_id: TableId,
        index_name: &str,
        key: &str,
    ) -> Result<Vec<i64>> {
        let entry = self.get_table(table_id)?;
        let idx = entry
            .json_indexes
            .read()
            .unwrap()
            .get(index_name)
            .cloned()
            .ok_or_else(|| {
                DovetailError::InvalidSchema(format!("JSON GIN index '{}' not found", index_name))
            })?;
        idx.lookup_gin_key_exists(key, &self.json_dict)
    }

    /// Zero-copy compiled-path full table scan: compiles `json_path` ONCE into integer `KeyId`s
    /// and scans every row's `DJB` column with O(log k) integer binary search (ZERO string compares!).
    pub fn scan_json_path_eq_str(
        &self,
        table_id: TableId,
        json_col_idx: usize,
        json_path: &str,
        target: &str,
    ) -> Result<u64> {
        let entry = self.get_table(table_id)?;
        let Some(compiled) = compile_json_path(json_path, &self.json_dict) else {
            return Ok(0);
        };
        let snap = self.txn_mgr.read_only_snapshot();
        let vis = self.txn_mgr.visibility_guard();
        let schema = &entry.schema;
        let mut count = 0u64;

        entry.tree.scan_range(None, None, |_k, bytes| {
            if let Ok(view) = RowView::new(bytes, schema) {
                if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                    if let Some(djb_bytes) = view.get_bytes(json_col_idx) {
                        if let Ok(doc) = DjbRef::new(djb_bytes) {
                            if let Some(val) = doc.extract_compiled_path(&compiled) {
                                if val.as_str() == Some(target) {
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
            true
        })?;
        Ok(count)
    }

    /// Zero-copy full table scan executing PostgreSQL `@>` containment directly on `DJB` pages.
    pub fn scan_json_contains(
        &self,
        table_id: TableId,
        json_col_idx: usize,
        probe_json: &str,
    ) -> Result<u64> {
        let entry = self.get_table(table_id)?;
        let probe_bytes = parse_json_to_djb(probe_json, &self.json_dict)?;
        let probe = DjbRef::new(&probe_bytes)?;
        let snap = self.txn_mgr.read_only_snapshot();
        let vis = self.txn_mgr.visibility_guard();
        let schema = &entry.schema;
        let mut count = 0u64;

        entry.tree.scan_range(None, None, |_k, bytes| {
            if let Ok(view) = RowView::new(bytes, schema) {
                if vis.is_visible(view.xmin(), view.xmax(), &snap) {
                    if let Some(djb_bytes) = view.get_bytes(json_col_idx) {
                        if let Ok(doc) = DjbRef::new(djb_bytes) {
                            if op_contains(doc, probe) {
                                count += 1;
                            }
                        }
                    }
                }
            }
            true
        })?;
        Ok(count)
    }

    /// Persists `JsonKeyDict` to the catalog immediately whenever new JSON keys have been interned,
    /// guaranteeing WAL crash recovery can always decode every key-interned `DJB` value even without a checkpoint.
    /// Fast-path cost when no new keys were added: a single `AtomicUsize::load(Acquire)`.
    pub(crate) fn flush_json_dict_if_dirty(&self) -> Result<()> {
        let cur_len = self.json_dict.len();
        if cur_len > self.persisted_dict_len.load(Ordering::Acquire) {
            let _guard = self.checkpoint_lock.lock().unwrap();
            let cur_len = self.json_dict.len();
            if cur_len > self.persisted_dict_len.load(Ordering::Acquire) {
                let lsn = self.wal.current_lsn();
                let dict_bytes = self.json_dict.encode();
                self.catalog_tree
                    .insert(&JSON_DICT_CATALOG_KEY, &dict_bytes, lsn, true)?;
                let cat_root = self.catalog_tree.root_page_id();
                self.pager.update_meta(|m| m.catalog_root_page = cat_root)?;
                self.pool.flush_all()?;
                self.persisted_dict_len.store(cur_len, Ordering::Release);
            }
        }
        Ok(())
    }

    /// Opportunistically triggers an automatic checkpoint when WAL bytes exceed `wal_checkpoint_threshold_bytes`.
    pub(crate) fn maybe_auto_checkpoint(&self) {
        if self.auto_checkpoint_threshold == 0 {
            return;
        }
        if self.wal.stats().wal_bytes_written >= self.auto_checkpoint_threshold {
            if let Ok(_guard) = self.checkpoint_lock.try_lock() {
                if self.wal.stats().wal_bytes_written >= self.auto_checkpoint_threshold {
                    let _ = self.checkpoint_inner();
                }
            }
        }
    }

    /// Reclaims empty B+Tree leaf pages across all tables and secondary indexes back to the free list (`VACUUM`),
    /// then checkpoints the compacted state. Returns total pages reclaimed.
    pub fn vacuum(&self) -> Result<usize> {
        self.ensure_writable()?;
        let _guard = self.checkpoint_lock.lock().unwrap();
        let mut total_reclaimed = 0usize;
        let tables: Vec<Arc<TableEntry>> = self
            .tables_by_id
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for entry in tables {
            total_reclaimed += entry.tree.vacuum_empty_leaves()?;
            let idxs: Vec<Arc<JsonIndex>> = entry
                .json_indexes
                .read()
                .unwrap()
                .values()
                .cloned()
                .collect();
            for idx in idxs {
                total_reclaimed += idx.tree.vacuum_empty_leaves()?;
            }
        }
        self.checkpoint_inner()?;
        Ok(total_reclaimed)
    }

    /// Checkpoints all dirty buffer pool pages to `.dtdb`, updates meta header & index catalog, and recycles the WAL.
    pub fn checkpoint(&self) -> Result<()> {
        self.ensure_writable()?;
        let _guard = self.checkpoint_lock.lock().unwrap();
        self.checkpoint_inner()
    }

    fn checkpoint_inner(&self) -> Result<()> {
        let ckpt_lsn = self.wal.current_lsn();
        let tables = self.tables_by_id.read().unwrap();
        for entry in tables.values() {
            let encoded = encode_catalog_entry(
                &entry.schema,
                entry.tree.root_page_id(),
                &entry.constraints,
            );
            self.catalog_tree.insert(
                &entry.schema.table_id.to_be_bytes(),
                &encoded,
                ckpt_lsn,
                true,
            )?;
            let idxs = entry.json_indexes.read().unwrap();
            for idx in idxs.values() {
                let ik = json_index::index_catalog_key(entry.schema.table_id, &idx.name);
                let iv = json_index::encode_index_catalog_entry(entry.schema.table_id, idx);
                self.catalog_tree.insert(&ik, &iv, ckpt_lsn, true)?;
            }
        }
        drop(tables);

        let dict_bytes = self.json_dict.encode();
        self.catalog_tree
            .insert(&JSON_DICT_CATALOG_KEY, &dict_bytes, ckpt_lsn, true)?;
        self.persisted_dict_len
            .store(self.json_dict.len(), Ordering::Release);

        let cat_root = self.catalog_tree.root_page_id();
        let next_txn = self.txn_mgr.next_txn_id_hint();
        self.pool.flush_all()?;
        self.pager.update_meta(|m| {
            m.catalog_root_page = cat_root;
            m.checkpoint_lsn = ckpt_lsn;
            m.next_txn_id = next_txn;
        })?;
        self.pager.sync()?;
        let _ = self.pool.reclaim_deferred_frees()?;
        self.wal.reset_after_checkpoint(ckpt_lsn)?;
        Ok(())
    }

    pub fn wal_stats(&self) -> WalStats {
        self.wal.stats()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_to_end_crash_recovery_without_checkpoint() {
        let db_path = std::env::temp_dir().join("dovetail_e2e_crash.dtdb");
        let wal_path = wal_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        let cols = vec![
            ColumnDef::new("id", DataType::Int64, false),
            ColumnDef::new("score", DataType::Int64, false),
            ColumnDef::new("status", DataType::Text, false),
            ColumnDef::new("bio", DataType::Text, true),
        ];

        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let tid = db.create_table("users", cols.clone(), 0).unwrap();

            let mut batch = Vec::new();
            for i in 0..500i64 {
                batch.push((
                    i,
                    vec![
                        Value::Int64(i),
                        Value::Int64(i * 10),
                        Value::Text("ACTIVE".into()),
                        Value::Text(format!("User biography text number {}", i)),
                    ],
                ));
            }
            db.insert_batch_i64(tid, &batch).unwrap();

            for i in 0..10i64 {
                assert!(db.delete_row_i64(tid, i).unwrap());
            }
        }

        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let tid = db.table_id("users").expect("table must exist in catalog");

            for i in 0..10i64 {
                assert_eq!(db.get_row_i64(tid, i).unwrap(), None);
            }
            for i in 10..500i64 {
                assert_eq!(db.fast_get_i64_col(tid, i, 1).unwrap(), Some(i * 10));
            }
            let (cnt, sum) = db.scan_filter_sum_i64(tid, 1, 2500, 1).unwrap();
            assert_eq!(cnt, 249);
            let expected_sum: i64 = (251..500).map(|i| i * 10).sum();
            assert_eq!(sum, expected_sum);

            db.checkpoint().unwrap();
            assert_eq!(db.wal_stats().wal_bytes_written, 0);
        }

        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let tid = db.table_id("users").unwrap();
            assert_eq!(db.fast_get_i64_col(tid, 499, 1).unwrap(), Some(4990));
            assert_eq!(db.get_row_i64(tid, 5).unwrap(), None);
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
    }

    #[test]
    fn mvcc_snapshot_isolation_rollback_and_conflict_detection() {
        let db_path = std::env::temp_dir().join("dovetail_mvcc_acid.dtdb");
        let wal_path = wal_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        let tid = db
            .create_table(
                "accounts",
                vec![
                    ColumnDef::new("id", DataType::Int64, false),
                    ColumnDef::new("balance", DataType::Int64, false),
                ],
                0,
            )
            .unwrap();

        // Seed initial committed state: Account 1 = 1000, Account 2 = 500
        {
            let mut tx = db.begin_txn();
            tx.put_row_i64(tid, 1, &[Value::Int64(1), Value::Int64(1000)])
                .unwrap();
            tx.put_row_i64(tid, 2, &[Value::Int64(2), Value::Int64(500)])
                .unwrap();
            tx.commit().unwrap();
        }

        // Open Snapshot Reader R1 BEFORE transfer begins
        let r1 = db.begin_txn();
        assert_eq!(r1.fast_get_i64_col(tid, 1, 1).unwrap(), Some(1000));
        assert_eq!(r1.fast_get_i64_col(tid, 2, 1).unwrap(), Some(500));

        // Writer W1 transfers 300 from Account 1 -> Account 2 (not yet committed!)
        let mut w1 = db.begin_txn();
        w1.put_row_i64(tid, 1, &[Value::Int64(1), Value::Int64(700)])
            .unwrap();
        w1.put_row_i64(tid, 2, &[Value::Int64(2), Value::Int64(800)])
            .unwrap();

        // 1. Read-your-own-writes: W1 sees 700 and 800
        assert_eq!(w1.fast_get_i64_col(tid, 1, 1).unwrap(), Some(700));
        assert_eq!(w1.fast_get_i64_col(tid, 2, 1).unwrap(), Some(800));

        // 2. Zero dirty reads: R1 and fresh reader R_mid STILL see 1000 and 500!
        assert_eq!(r1.fast_get_i64_col(tid, 1, 1).unwrap(), Some(1000));
        assert_eq!(db.fast_get_i64_col(tid, 1, 1).unwrap(), Some(1000));

        // 3. Write-Write Conflict Detection: concurrent W2 trying to update Account 1 fails fast!
        let mut w2 = db.begin_txn();
        let conflict = w2.put_row_i64(tid, 1, &[Value::Int64(1), Value::Int64(999)]);
        assert!(matches!(conflict, Err(DovetailError::TxnAborted(_))));
        w2.rollback().unwrap();

        // 4. Commit W1 -> new readers see 700 & 800, while R1 STILL sees repeatable snapshot 1000 & 500!
        w1.commit().unwrap();
        assert_eq!(db.fast_get_i64_col(tid, 1, 1).unwrap(), Some(700));
        assert_eq!(db.fast_get_i64_col(tid, 2, 1).unwrap(), Some(800));
        assert_eq!(r1.fast_get_i64_col(tid, 1, 1).unwrap(), Some(1000));
        assert_eq!(r1.fast_get_i64_col(tid, 2, 1).unwrap(), Some(500));
        let (cnt, sum) = r1.scan_filter_sum_i64(tid, 1, 0, 1).unwrap();
        assert_eq!((cnt, sum), (2, 1500));

        // 5. Rollback (explicit AND via Drop) restores deleted & updated rows completely!
        {
            let mut w3 = db.begin_txn();
            w3.put_row_i64(tid, 1, &[Value::Int64(1), Value::Int64(0)])
                .unwrap();
            assert!(w3.delete_row_i64(tid, 2).unwrap());
            w3.put_row_i64(tid, 3, &[Value::Int64(3), Value::Int64(9999)])
                .unwrap();
            // Drop w3 without commit -> automatic rollback!
        }
        assert_eq!(db.fast_get_i64_col(tid, 1, 1).unwrap(), Some(700));
        assert_eq!(db.fast_get_i64_col(tid, 2, 1).unwrap(), Some(800));
        assert_eq!(db.get_row_i64(tid, 3).unwrap(), None);

        // 6. Snapshot Isolation across DELETE: R1 still sees Account 2 even after W4 deletes & commits it!
        {
            let mut w4 = db.begin_txn();
            assert!(w4.delete_row_i64(tid, 2).unwrap());
            w4.commit().unwrap();
        }
        assert_eq!(db.get_row_i64(tid, 2).unwrap(), None);
        assert_eq!(r1.fast_get_i64_col(tid, 2, 1).unwrap(), Some(500));
        r1.commit().unwrap();

        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
    }

    #[test]
    fn json_expression_index_gin_index_and_dict_persistence() {
        let db_path = std::env::temp_dir().join("dovetail_json_idx.dtdb");
        let wal_path = wal_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let tid = db
                .create_table(
                    "orders",
                    vec![
                        ColumnDef::new("id", DataType::Int64, false),
                        ColumnDef::new("payload", DataType::Jsonb, false),
                    ],
                    0,
                )
                .unwrap();

            let cities = ["Istanbul", "Ankara", "Izmir", "Bursa"];
            let mut batch = Vec::new();
            for i in 0..400i64 {
                let city = cities[(i as usize) % 4];
                let vip_tag = if i % 10 == 0 { r#","vip""# } else { "" };
                let extra = if i % 20 == 0 { r#","priority":true"# } else { "" };
                let json = format!(
                    r#"{{"shipping":{{"address":{{"city":"{}"}}}},"tags":["web"{}],"total":{}{}}}"#,
                    city, vip_tag, i * 15, extra
                );
                batch.push((i, vec![Value::Int64(i), db.parse_json(&json).unwrap()]));
            }
            db.insert_batch_i64(tid, &batch).unwrap();

            // Create both Expression Index and GIN Index (backfills existing 400 rows!)
            db.create_json_path_index(tid, "idx_city", 1, "$.shipping.address.city")
                .unwrap();
            db.create_json_gin_index(tid, "idx_payload_gin", 1).unwrap();

            // Also insert 1 more row AFTER index creation to verify live index maintenance!
            let extra_json =
                r#"{"shipping":{"address":{"city":"Istanbul"}},"tags":["web","vip"],"total":9999,"priority":true}"#;
            db.put_row_i64(tid, 1000, &[Value::Int64(1000), db.parse_json(extra_json).unwrap()])
                .unwrap();

            // 1. Expression Index lookup == Unindexed scan count
            let ist_pks = db.query_json_path_eq_str(tid, "idx_city", "Istanbul").unwrap();
            let ist_scan = db
                .scan_json_path_eq_str(tid, 1, "$.shipping.address.city", "Istanbul")
                .unwrap();
            assert_eq!(ist_pks.len(), 101);
            assert_eq!(ist_scan, 101);
            assert!(ist_pks.contains(&1000));

            // 2. GIN `@>` containment query (Istanbul + vip tag -> i % 4 == 0 && i % 10 == 0 => i % 20 == 0 => 20 rows + pk 1000 = 21!)
            let probe = r#"{"shipping":{"address":{"city":"Istanbul"}},"tags":["vip"]}"#;
            let gin_pks = db
                .query_json_contains_gin(tid, "idx_payload_gin", probe)
                .unwrap();
            let scan_cnt = db.scan_json_contains(tid, 1, probe).unwrap();
            assert_eq!(gin_pks.len(), 21);
            assert_eq!(scan_cnt, 21);
            assert!(gin_pks.contains(&0));
            assert!(gin_pks.contains(&1000));

            // 3. GIN `?` top-level key existence ("priority" -> 20 rows + pk 1000 = 21!)
            let prio_pks = db
                .query_json_key_exists_gin(tid, "idx_payload_gin", "priority")
                .unwrap();
            assert_eq!(prio_pks.len(), 21);

            db.checkpoint().unwrap();
        }

        // Reopen DB -> JsonKeyDict MUST be restored from catalog so DJB queries still resolve keys!
        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let tid = db.table_id("orders").unwrap();
            let cnt = db
                .scan_json_path_eq_str(tid, 1, "$.shipping.address.city", "Istanbul")
                .unwrap();
            assert_eq!(cnt, 101);
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
    }

    #[test]
    fn end_to_end_sql_joins_aggregates_jsonb_and_explain() {
        let db_path = std::env::temp_dir().join("dovetail_e2e_sql.dtdb");
        let wal_path = wal_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();

        db.execute_sql(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT NOT NULL, tier TEXT NOT NULL)",
        )
        .unwrap();
        db.execute_sql(
            "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, amount INTEGER NOT NULL, doc JSONB NOT NULL)",
        )
        .unwrap();

        db.execute_sql(
            "INSERT INTO users VALUES (1, 'Alice', 'gold'), (2, 'Bob', 'silver'), (3, 'Charlie', 'gold')",
        )
        .unwrap();
        db.execute_sql(
            r#"INSERT INTO orders VALUES
                (101, 1, 250, '{"city":"Istanbul","tags":["vip","web"]}'),
                (102, 1, 150, '{"city":"Istanbul","tags":["mobile"]}'),
                (103, 2, 500, '{"city":"Ankara","tags":["vip"]}'),
                (104, 3, 100, '{"city":"Izmir","tags":["web"]}')"#,
        )
        .unwrap();

        // Create GIN index via SQL!
        db.execute_sql("CREATE INDEX idx_orders_gin ON orders USING GIN (doc)")
            .unwrap();

        // 1. Multi-table JOIN + GIN JSONB `@>` + GROUP BY + ORDER BY
        let res = db
            .execute_sql(
                r#"SELECT u.name, COUNT(*) AS cnt, SUM(o.amount) AS total
                   FROM users u
                   INNER JOIN orders o ON u.id = o.user_id
                   WHERE o.doc @> '{"tags":["vip"]}'
                   GROUP BY u.name
                   ORDER BY total DESC"#,
            )
            .unwrap();
        assert_eq!(res.columns, vec!["name", "cnt", "total"]);
        assert_eq!(res.rows.len(), 2);
        assert_eq!(
            res.rows[0],
            vec![Value::Text("Bob".into()), Value::Int64(1), Value::Int64(500)]
        );
        assert_eq!(
            res.rows[1],
            vec![Value::Text("Alice".into()), Value::Int64(1), Value::Int64(250)]
        );

        // 2. LEFT JOIN + JSONB `||` & `->>` operators
        let left_res = db
            .execute_sql(
                "SELECT u.name, o.doc ->> 'city' AS city FROM users u LEFT JOIN orders o ON u.id = o.user_id WHERE u.id = 1 ORDER BY o.id ASC",
            )
            .unwrap();
        assert_eq!(left_res.rows.len(), 2);
        assert_eq!(left_res.rows[0][1], Value::Text("Istanbul".into()));

        // 3. Prepared Statement with `$1` parameter + UPDATE + DELETE
        let prep = db
            .prepare("SELECT name, tier FROM users WHERE id = $1")
            .unwrap();
        let p_res = db.execute_prepared(&prep, &[Value::Int64(3)]).unwrap();
        assert_eq!(p_res.rows[0][0], Value::Text("Charlie".into()));

        db.execute_sql("UPDATE users SET tier = 'platinum' WHERE id = 3")
            .unwrap();
        let p_res2 = db.execute_prepared(&prep, &[Value::Int64(3)]).unwrap();
        assert_eq!(p_res2.rows[0][1], Value::Text("platinum".into()));

        db.execute_sql("DELETE FROM orders WHERE id = 104").unwrap();
        let cnt_res = db.execute_sql("SELECT COUNT(*) FROM orders").unwrap();
        assert_eq!(cnt_res.rows[0][0], Value::Int64(3));

        // 4. EXPLAIN verifies GIN index + Bloom Hash Join plan!
        let exp = db
            .execute_sql(
                r#"EXPLAIN SELECT u.name FROM orders o JOIN users u ON o.user_id = u.id WHERE o.doc @> '{"tags":["vip"]}'"#,
            )
            .unwrap();
        let plan_text: String = exp
            .rows
            .iter()
            .filter_map(|r| match &r[0] {
                Value::Text(s) => Some(s.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(plan_text.contains("GIN"), "Plan should use GIN index: {}", plan_text);
        assert!(plan_text.contains("HashJoin"), "Plan should use HashJoin: {}", plan_text);

        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
    }

    #[test]
    fn production_hardening_persistent_indexes_overflow_sessions_and_vacuum() {
        let db_path = std::env::temp_dir().join("dovetail_prod_hardening.dtdb");
        let wal_path = wal_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        // 1. Open with small auto-checkpoint threshold (32 KB) to exercise automatic WAL recycling!
        {
            let db = Arc::new(
                Database::open(
                    &db_path,
                    DatabaseOptions {
                        buffer_pool_pages: 512,
                        sync_mode: SyncMode::Normal,
                        wal_prealloc_bytes: 256 * 1024,
                        wal_checkpoint_threshold_bytes: 32 * 1024,
                        ..DatabaseOptions::default()
                    },
                )
                .unwrap(),
            );

            db.execute_sql(
                "CREATE TABLE members (id INTEGER PRIMARY KEY, email TEXT NOT NULL, score INTEGER NOT NULL, doc JSONB NOT NULL)",
            )
            .unwrap();
            db.execute_sql("CREATE INDEX idx_email ON members (email)")
                .unwrap();
            db.execute_sql("CREATE INDEX idx_score ON members (score)")
                .unwrap();
            db.execute_sql("CREATE INDEX idx_doc_gin ON members USING GIN (doc)")
                .unwrap();

            // Insert 600 rows (enough to trigger auto-checkpoint & multiple leaf pages)
            let tid = db.table_id("members").unwrap();
            let mut batch = Vec::new();
            for i in 0..600i64 {
                let json = format!(r#"{{"role":"user","badge":"b{}"}}"#, i % 10);
                batch.push((
                    i,
                    vec![
                        Value::Int64(i),
                        Value::Text(format!("user{}@dovetail.io", i)),
                        Value::Int64(i * 5),
                        db.parse_json(&json).unwrap(),
                    ],
                ));
            }
            db.insert_batch_i64(tid, &batch).unwrap();

            // Insert a 100 KB Overflow JSON document via SQL!
            let big_padding = "X".repeat(95_000);
            let big_json = format!(
                r#"{{"role":"architect","title":"huge_doc","blob":"{}"}}"#,
                big_padding
            );
            db.execute_sql_params(
                "INSERT INTO members VALUES (9999, 'huge@dovetail.io', 99999, $1)",
                &[Value::Text(big_json)],
            )
            .unwrap();

            // Verify EXPLAIN uses Scalar B+Tree IndexScan for both `=` and `BETWEEN`!
            let exp_eq = db
                .execute_sql("EXPLAIN SELECT id FROM members WHERE email = 'user42@dovetail.io'")
                .unwrap();
            assert!(
                format!("{:?}", exp_eq.rows).contains("Scalar B+Tree IndexScan"),
                "Expected Scalar B+Tree IndexScan: {:?}",
                exp_eq.rows
            );
            let exp_rng = db
                .execute_sql("EXPLAIN SELECT id FROM members WHERE score BETWEEN 100 AND 150")
                .unwrap();
            assert!(
                format!("{:?}", exp_rng.rows).contains("Scalar B+Tree IndexScan"),
                "Expected Scalar B+Tree RangeScan: {:?}",
                exp_rng.rows
            );

            // Verify range scan result count: score = i*5 in [100, 150] -> i in 20..=30 -> 11 rows!
            let rng_res = db
                .execute_sql("SELECT id FROM members WHERE score BETWEEN 100 AND 150")
                .unwrap();
            assert_eq!(rng_res.rows.len(), 11);

            // Verify UPDATE cleans stale scalar index entries (no ghost hits on old email/score!)
            db.execute_sql(
                "UPDATE members SET email = 'renamed42@dovetail.io', score = 77777 WHERE id = 42",
            )
            .unwrap();
            assert_eq!(
                db.execute_sql("SELECT id FROM members WHERE email = 'user42@dovetail.io'")
                    .unwrap()
                    .rows
                    .len(),
                0
            );
            assert_eq!(
                db.execute_sql("SELECT id FROM members WHERE email = 'renamed42@dovetail.io'")
                    .unwrap()
                    .rows
                    .len(),
                1
            );

            // Verify two-Connection SQL BEGIN / ROLLBACK / COMMIT MVCC isolation!
            let mut c1 = Connection::new(db.clone());
            let mut c2 = Connection::new(db.clone());

            c1.execute_sql("BEGIN").unwrap();
            c1.execute_sql("UPDATE members SET email = 'temp10@dovetail.io' WHERE id = 10")
                .unwrap();
            // c1 sees its own uncommitted write
            assert_eq!(
                c1.execute_sql("SELECT email FROM members WHERE id = 10")
                    .unwrap()
                    .rows[0][0],
                Value::Text("temp10@dovetail.io".into())
            );
            // c2 sees ZERO dirty reads!
            assert_eq!(
                c2.execute_sql("SELECT email FROM members WHERE id = 10")
                    .unwrap()
                    .rows[0][0],
                Value::Text("user10@dovetail.io".into())
            );
            // ROLLBACK reverts both table row AND scalar index!
            c1.execute_sql("ROLLBACK").unwrap();
            assert_eq!(
                c2.execute_sql("SELECT id FROM members WHERE email = 'temp10@dovetail.io'")
                    .unwrap()
                    .rows
                    .len(),
                0
            );
            assert_eq!(
                c2.execute_sql("SELECT id FROM members WHERE email = 'user10@dovetail.io'")
                    .unwrap()
                    .rows
                    .len(),
                1
            );

            // COMMIT persists cleanly
            c1.execute_sql("BEGIN").unwrap();
            c1.execute_sql("UPDATE members SET email = 'committed10@dovetail.io' WHERE id = 10")
                .unwrap();
            c1.execute_sql("COMMIT").unwrap();
            assert_eq!(
                c2.execute_sql("SELECT id FROM members WHERE email = 'committed10@dovetail.io'")
                    .unwrap()
                    .rows
                    .len(),
                1
            );

            // Delete 550 rows and run SQL VACUUM -> reclaims empty leaf pages!
            db.execute_sql("DELETE FROM members WHERE id >= 50 AND id < 600")
                .unwrap();
            let vac = db.execute_sql("VACUUM").unwrap();
            assert_eq!(vac.columns, vec!["pages_reclaimed"]);
        }

        // 2. Reopen DB from disk -> ALL persisted indexes (Scalar + GIN) & 100KB Overflow JSON MUST work!
        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let exp_reopen = db
                .execute_sql(
                    "EXPLAIN SELECT id FROM members WHERE email = 'committed10@dovetail.io'",
                )
                .unwrap();
            assert!(
                format!("{:?}", exp_reopen.rows).contains("Scalar B+Tree IndexScan"),
                "Persisted scalar index must reload on reopen: {:?}",
                exp_reopen.rows
            );
            assert_eq!(
                db.execute_sql("SELECT id FROM members WHERE email = 'committed10@dovetail.io'")
                    .unwrap()
                    .rows
                    .len(),
                1
            );

            // Verify 100KB Overflow JSON document survived reopen AND GIN index reloaded!
            let huge = db
                .execute_sql(
                    r#"SELECT id, doc ->> 'title' AS title FROM members WHERE doc @> '{"role":"architect"}'"#,
                )
                .unwrap();
            assert_eq!(huge.rows.len(), 1);
            assert_eq!(huge.rows[0][0], Value::Int64(9999));
            assert_eq!(huge.rows[0][1], Value::Text("huge_doc".into()));
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
    }

    #[test]
    fn grup2_cte_subqueries_set_ops_lateral_json_and_schema_evolution() {
        let mut db_path = std::env::temp_dir();
        db_path.push(format!("dovetail_grup2_{}.db", std::process::id()));
        let wal_path = wal_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);

        {
            let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());

            // 1. SERIAL PRIMARY KEY + DEFAULT + UNIQUE constraints
            db.execute_sql(
                "CREATE TABLE users (
                    id SERIAL PRIMARY KEY,
                    email TEXT UNIQUE,
                    country TEXT DEFAULT 'TR',
                    tier BIGINT DEFAULT 1,
                    meta JSONB
                )",
            )
            .unwrap();

            // Omitting id & country & tier triggers SERIAL auto-increment + DEFAULTs!
            db.execute_sql(
                r#"INSERT INTO users (email, meta) VALUES
                   ('alice@dt.io', '{"role":"admin","lang":"rust"}'),
                   ('bob@dt.io', '{"role":"dev","lang":"c"}')"#,
            )
            .unwrap();
            db.execute_sql(
                r#"INSERT INTO users (email, country, tier, meta) VALUES
                   ('carol@dt.io', 'DE', 3, '{"role":"dev","lang":"sql"}'),
                   ('dave@dt.io', 'US', 2, NULL)"#,
            )
            .unwrap();

            let u_rows = db
                .execute_sql("SELECT id, email, country, tier FROM users ORDER BY id ASC")
                .unwrap();
            assert_eq!(u_rows.rows.len(), 4);
            assert_eq!(u_rows.rows[0][0], Value::Int64(1));
            assert_eq!(u_rows.rows[0][2], Value::Text("TR".into()));
            assert_eq!(u_rows.rows[0][3], Value::Int64(1));
            assert_eq!(u_rows.rows[1][0], Value::Int64(2));
            assert_eq!(u_rows.rows[2][0], Value::Int64(3));
            assert_eq!(u_rows.rows[3][0], Value::Int64(4));

            // UNIQUE violation must fail with DuplicateKey (both autocommit and inside Connection txn!)
            let dup = db.execute_sql("INSERT INTO users (email) VALUES ('alice@dt.io')");
            assert!(
                matches!(dup, Err(DovetailError::DuplicateKey)),
                "Expected DuplicateKey, got {:?}",
                dup
            );
            let mut conn = Connection::new(db.clone());
            conn.begin().unwrap();
            let dup_tx = conn.execute_sql("INSERT INTO users (email) VALUES ('bob@dt.io')");
            assert!(matches!(dup_tx, Err(DovetailError::DuplicateKey)));
            conn.rollback().unwrap();

            // 2. Orders table with JSONB items array for LATERAL + Subqueries + COUNT(DISTINCT)
            db.execute_sql(
                "CREATE TABLE orders (
                    id SERIAL PRIMARY KEY,
                    user_id BIGINT NOT NULL,
                    category TEXT NOT NULL,
                    amount BIGINT NOT NULL,
                    doc JSONB
                )",
            )
            .unwrap();
            db.execute_sql(
                r#"INSERT INTO orders (user_id, category, amount, doc) VALUES
                   (1, 'books', 100, '{"items":["rust","db"]}'),
                   (1, 'books', 100, '{"items":["wal"]}'),
                   (1, 'hw',    600, '{"items":["nvme","ram"]}'),
                   (2, 'books', 250, '{"items":["c99"]}'),
                   (3, 'hw',    800, '{"items":[]}')"#,
            )
            .unwrap();

            // 3. ANALYZE updates catalog row statistics & surfaces in EXPLAIN
            let stats = db.execute_sql("ANALYZE").unwrap();
            assert_eq!(stats.rows.len(), 2);
            let exp = db.execute_sql("EXPLAIN SELECT id FROM orders").unwrap();
            assert!(
                format!("{:?}", exp.rows).contains("[est_rows=5]"),
                "Expected [est_rows=5] in EXPLAIN, got {:?}",
                exp.rows
            );

            // 4. Chained CTEs (`WITH ...`) + Derived Table (`FROM (SELECT ...) AS sub`)
            let cte_res = db
                .execute_sql(
                    "WITH big_orders AS (
                        SELECT user_id, amount FROM orders WHERE amount >= 250
                     ),
                     totals AS (
                        SELECT user_id, SUM(amount) AS total_amt FROM big_orders GROUP BY user_id
                     )
                     SELECT u.email, t.total_amt
                     FROM totals t
                     INNER JOIN users u ON t.user_id = u.id
                     ORDER BY t.total_amt DESC",
                )
                .unwrap();
            assert_eq!(cte_res.rows.len(), 3);
            assert_eq!(cte_res.rows[0][0], Value::Text("carol@dt.io".into()));
            assert_eq!(cte_res.rows[0][1], Value::Int64(800));
            assert_eq!(cte_res.rows[1][0], Value::Text("alice@dt.io".into()));
            assert_eq!(cte_res.rows[1][1], Value::Int64(600));
            assert_eq!(cte_res.rows[2][0], Value::Text("bob@dt.io".into()));
            assert_eq!(cte_res.rows[2][1], Value::Int64(250));

            let derived = db
                .execute_sql(
                    "SELECT sub.country, COUNT(*) AS cnt
                     FROM (SELECT id, country FROM users WHERE tier >= 1) AS sub
                     GROUP BY sub.country
                     ORDER BY cnt DESC, sub.country ASC",
                )
                .unwrap();
            assert_eq!(derived.rows[0][0], Value::Text("TR".into()));
            assert_eq!(derived.rows[0][1], Value::Int64(2));

            // 5. Subqueries: IN (SELECT ...), NOT IN (SELECT ...), Correlated EXISTS, Scalar Subquery
            let in_sub = db
                .execute_sql(
                    "SELECT email FROM users
                     WHERE id IN (SELECT user_id FROM orders WHERE category = 'hw')
                     ORDER BY email ASC",
                )
                .unwrap();
            assert_eq!(
                in_sub.rows,
                vec![
                    vec![Value::Text("alice@dt.io".into())],
                    vec![Value::Text("carol@dt.io".into())],
                ]
            );

            let not_in = db
                .execute_sql(
                    "SELECT email FROM users
                     WHERE id NOT IN (SELECT user_id FROM orders)
                     ORDER BY email ASC",
                )
                .unwrap();
            assert_eq!(not_in.rows, vec![vec![Value::Text("dave@dt.io".into())]]);

            let corr_exists = db
                .execute_sql(
                    "SELECT u.email FROM users u
                     WHERE EXISTS (
                         SELECT 1 FROM orders o
                         WHERE o.user_id = u.id AND o.amount >= 600
                     )
                     ORDER BY u.email ASC",
                )
                .unwrap();
            assert_eq!(
                corr_exists.rows,
                vec![
                    vec![Value::Text("alice@dt.io".into())],
                    vec![Value::Text("carol@dt.io".into())],
                ]
            );

            let scalar_sub = db
                .execute_sql(
                    "SELECT email, (SELECT MAX(amount) FROM orders) AS max_amt
                     FROM users WHERE id = 1",
                )
                .unwrap();
            assert_eq!(scalar_sub.rows[0][1], Value::Int64(800));

            // 6. Set Operations: UNION, UNION ALL, INTERSECT, EXCEPT
            let union_res = db
                .execute_sql(
                    "SELECT country FROM users WHERE id <= 2
                     UNION
                     SELECT country FROM users WHERE id >= 2
                     ORDER BY country ASC",
                )
                .unwrap();
            assert_eq!(
                union_res.rows,
                vec![
                    vec![Value::Text("DE".into())],
                    vec![Value::Text("TR".into())],
                    vec![Value::Text("US".into())],
                ]
            );

            let union_all = db
                .execute_sql(
                    "SELECT country FROM users WHERE id <= 2
                     UNION ALL
                     SELECT country FROM users WHERE id <= 2",
                )
                .unwrap();
            assert_eq!(union_all.rows.len(), 4);

            let intersect = db
                .execute_sql(
                    "SELECT id FROM users
                     INTERSECT
                     SELECT user_id FROM orders
                     ORDER BY id ASC",
                )
                .unwrap();
            assert_eq!(
                intersect.rows,
                vec![
                    vec![Value::Int64(1)],
                    vec![Value::Int64(2)],
                    vec![Value::Int64(3)],
                ]
            );

            let except = db
                .execute_sql(
                    "SELECT id FROM users
                     EXCEPT
                     SELECT user_id FROM orders",
                )
                .unwrap();
            assert_eq!(except.rows, vec![vec![Value::Int64(4)]]);

            // 7. COUNT(DISTINCT ...) & SUM(DISTINCT ...)
            let dist_agg = db
                .execute_sql(
                    "SELECT user_id,
                            COUNT(DISTINCT category) AS uniq_cats,
                            SUM(DISTINCT amount) AS uniq_amt_sum
                     FROM orders
                     WHERE user_id = 1
                     GROUP BY user_id",
                )
                .unwrap();
            assert_eq!(dist_agg.rows.len(), 1);
            assert_eq!(dist_agg.rows[0][1], Value::Int64(2)); // 'books', 'hw'
            assert_eq!(dist_agg.rows[0][2], Value::Int64(700)); // 100 (deduped) + 600

            // 8. Standalone JSON TVF + CROSS/LEFT JOIN LATERAL jsonb_array_elements & jsonb_each_text!
            let tvf_standalone = db
                .execute_sql(
                    r#"SELECT key, value FROM jsonb_each_text('{"a":"1","b":"2"}') AS t ORDER BY key ASC"#,
                )
                .unwrap();
            assert_eq!(
                tvf_standalone.rows,
                vec![
                    vec![Value::Text("a".into()), Value::Text("1".into())],
                    vec![Value::Text("b".into()), Value::Text("2".into())],
                ]
            );

            let lat_arr = db
                .execute_sql(
                    "SELECT o.id, item.value
                     FROM orders o
                     CROSS JOIN LATERAL jsonb_array_elements_text(o.doc -> 'items') AS item
                     ORDER BY o.id ASC, item.value ASC",
                )
                .unwrap();
            // Order 1: db, rust; Order 2: wal; Order 3: nvme, ram; Order 4: c99; Order 5: [] (dropped by CROSS JOIN)
            assert_eq!(lat_arr.rows.len(), 6);
            assert_eq!(lat_arr.rows[0], vec![Value::Int64(1), Value::Text("db".into())]);
            assert_eq!(lat_arr.rows[5], vec![Value::Int64(4), Value::Text("c99".into())]);

            // LEFT JOIN LATERAL keeps dave (id=4, meta=NULL) with NULL key/value!
            let lat_left = db
                .execute_sql(
                    "SELECT u.id, kv.key, kv.value
                     FROM users u
                     LEFT JOIN LATERAL jsonb_each_text(u.meta) AS kv ON kv.key = 'role'
                     ORDER BY u.id ASC",
                )
                .unwrap();
            assert_eq!(lat_left.rows.len(), 4);
            assert_eq!(
                lat_left.rows[0],
                vec![
                    Value::Int64(1),
                    Value::Text("role".into()),
                    Value::Text("admin".into())
                ]
            );
            assert_eq!(
                lat_left.rows[3],
                vec![Value::Int64(4), Value::Null, Value::Null]
            );

            // 9. ALTER TABLE ADD COLUMN (with DEFAULT backfill) & DROP COLUMN
            db.execute_sql("ALTER TABLE users ADD COLUMN active BOOL DEFAULT TRUE")
                .unwrap();
            let after_add = db
                .execute_sql("SELECT id, active FROM users ORDER BY id ASC")
                .unwrap();
            assert_eq!(after_add.rows.len(), 4);
            assert_eq!(after_add.rows[0][1], Value::Bool(true));

            db.execute_sql("ALTER TABLE users DROP COLUMN tier").unwrap();
            let after_drop = db
                .execute_sql("SELECT * FROM users WHERE id = 1")
                .unwrap();
            assert!(!after_drop.columns.iter().any(|c| c == "tier"));
            assert!(after_drop.columns.iter().any(|c| c == "active"));
        }

        // 10. Reopen DB from disk -> verify ALTER TABLE schema evolution persisted!
        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let persisted = db
                .execute_sql("SELECT id, email, active FROM users WHERE id = 1")
                .unwrap();
            assert_eq!(persisted.rows.len(), 1);
            assert_eq!(persisted.rows[0][1], Value::Text("alice@dt.io".into()));
            assert_eq!(persisted.rows[0][2], Value::Bool(true));
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
    }

    #[test]
    fn full_text_search_index_bm25_turkish_phrases_updates_and_persistence() {
        let mut db_path = std::env::temp_dir();
        db_path.push(format!("dovetail_fts_{}.dtdb", std::process::id()));
        let wal_path = wal_path_for(&db_path);
        let lock_path = dovetail_storage::FileLock::lock_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);

        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            db.execute_sql(
                "CREATE TABLE articles (
                    id SERIAL PRIMARY KEY,
                    title TEXT NOT NULL,
                    body TEXT NOT NULL
                )",
            )
            .unwrap();

            db.execute_sql(
                "INSERT INTO articles (title, body) VALUES
                 ('DovetailDB', 'İstanbul merkezli DovetailDB Rust RDBMS: Group Commit WAL, MVCC ve hızlı B+Tree motoru'),
                 ('Rust WAL', 'Rust ile yazılmış WAL ve Group Commit ile saniyede binlerce işlem'),
                 ('SQLite Notları', 'SQLite gömülü veritabanı ve FTS5 tam metin arama özellikleri'),
                 ('Java Rehberi', 'Java sanal makinesi ve çöp toplayıcı mimarisi')",
            )
            .unwrap();

            db.execute_sql("CREATE INDEX idx_body_fts ON articles USING FTS (body)")
                .unwrap();

            // 1. EXPLAIN must select FTS Inverted IndexScan!
            let exp = db
                .execute_sql("EXPLAIN SELECT id FROM articles WHERE body @@ 'rust wal'")
                .unwrap();
            assert!(
                format!("{:?}", exp.rows).contains("FTS Inverted IndexScan"),
                "Expected FTS Inverted IndexScan, got {:?}",
                exp.rows
            );

            // 2. Turkish Unicode normalization + AND + prefix* + exclusion -term + OR + phrase
            let tr_res = db
                .execute_sql("SELECT id FROM articles WHERE body @@ 'istanbul dove*'")
                .unwrap();
            assert_eq!(tr_res.rows, vec![vec![Value::Int64(1)]]);

            let phrase = db
                .execute_sql(r#"SELECT id FROM articles WHERE body @@ '"group commit"' ORDER BY id ASC"#)
                .unwrap();
            assert_eq!(
                phrase.rows,
                vec![vec![Value::Int64(1)], vec![Value::Int64(2)]]
            );

            let neg = db
                .execute_sql("SELECT id FROM articles WHERE body @@ 'rust -mvcc'")
                .unwrap();
            assert_eq!(neg.rows, vec![vec![Value::Int64(2)]]);

            let or_q = db
                .execute_sql("SELECT id FROM articles WHERE fts_match(body, 'fts5 | java') ORDER BY id ASC")
                .unwrap();
            assert_eq!(
                or_q.rows,
                vec![vec![Value::Int64(3)], vec![Value::Int64(4)]]
            );

            // 3. BM25 ranking + highlighted snippet
            let ranked = db
                .execute_sql(
                    "SELECT id, fts_rank(body, 'rust wal') AS score, fts_snippet(body, 'rust wal') AS snip
                     FROM articles
                     WHERE body @@ 'rust wal'
                     ORDER BY score DESC",
                )
                .unwrap();
            assert_eq!(ranked.rows.len(), 2);
            if let Value::Text(ref snip) = ranked.rows[0][2] {
                assert!(snip.contains("<b>"), "Expected highlighted snippet, got {}", snip);
            } else {
                panic!("Expected TEXT snippet");
            }

            // 4. Live UPDATE & DELETE maintain the FTS index (stale terms removed!)
            db.execute_sql("UPDATE articles SET body = 'Artık sadece PostgreSQL JSONB var' WHERE id = 2")
                .unwrap();
            let after_upd = db
                .execute_sql("SELECT id FROM articles WHERE body @@ 'rust wal'")
                .unwrap();
            assert_eq!(after_upd.rows, vec![vec![Value::Int64(1)]]);
            let new_term = db
                .execute_sql("SELECT id FROM articles WHERE body @@ 'postgresql jsonb'")
                .unwrap();
            assert_eq!(new_term.rows, vec![vec![Value::Int64(2)]]);

            db.execute_sql("DELETE FROM articles WHERE id = 4").unwrap();
            let after_del = db
                .execute_sql("SELECT id FROM articles WHERE body @@ 'java'")
                .unwrap();
            assert_eq!(after_del.rows.len(), 0);

            db.checkpoint().unwrap();
        }

        // 5. Reopen from disk -> persistent FTS index MUST reload & answer immediately!
        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();
            let exp = db
                .execute_sql("EXPLAIN SELECT id FROM articles WHERE body @@ 'postgresql'")
                .unwrap();
            assert!(format!("{:?}", exp.rows).contains("FTS Inverted IndexScan"));

            let res = db
                .execute_sql("SELECT id FROM articles WHERE body @@ 'postgresql jsonb'")
                .unwrap();
            assert_eq!(res.rows, vec![vec![Value::Int64(2)]]);

            // Direct corpus-wide BM25 API check
            let tid = db.table_id("articles").unwrap();
            let bm25_hits = db.query_fts(tid, "idx_body_fts", "rust wal").unwrap();
            assert_eq!(bm25_hits.len(), 1);
            assert_eq!(bm25_hits[0].0, 1);
            assert!(bm25_hits[0].1 > 0.0);
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);
    }
}
