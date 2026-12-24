pub mod connection;
pub mod exec;
pub mod fts;
pub mod json_index;
mod op_gate;
pub mod txn;

use std::collections::{HashMap, HashSet};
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
use dovetail_storage::{
    decode_i64_key, encode_i64_key, encode_row, rewrite_row_mvcc, row_xmin_xmax, BTree, BufferPool,
    FileLock, Pager, RowView,
};
use dovetail_txn::{RowLockManager, Snapshot, TxnManager, VersionStore};
use dovetail_wal::{
    replay_wal_batches_with_key, BorrowedWalPayload, SyncMode, WalManager, WalPayload,
    WalStats, DEFAULT_PREALLOC_BYTES,
};

pub use connection::Connection;
pub use exec::stream::SqlRowCursor;
pub use exec::{PreparedStatement, QueryResult};
use json_index::{EntrySet, IndexKeys};
pub use json_index::{JsonIndex, JsonIndexKind, SecondaryIndex};
pub use txn::Transaction;

const JSON_DICT_CATALOG_KEY: [u8; 4] = u32::MAX.to_be_bytes();
const VIEW_CATALOG_PREFIX: [u8; 2] = [0xFE, 0x02];
const TRIGGER_CATALOG_PREFIX: [u8; 2] = [0xFE, 0x03];
/// Marks an index created after the last checkpoint: its pages are not on disk yet, so recovery
/// rebuilds it from the table. Followed by the rest of the index's own catalog key.
const UNBUILT_INDEX_CATALOG_PREFIX: [u8; 2] = [0xFE, 0x04];

fn unbuilt_index_key(index_key: &[u8]) -> Vec<u8> {
    [&UNBUILT_INDEX_CATALOG_PREFIX, &index_key[2..]].concat()
}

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
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ForeignKeyDef {
    pub(crate) col_idx: usize,
    pub(crate) ref_table: String,
    pub(crate) ref_col: String,
    pub(crate) on_delete: dovetail_sql::ForeignKeyAction,
    pub(crate) on_update: dovetail_sql::ForeignKeyAction,
}

pub(crate) struct TriggerDef {
    pub(crate) name: String,
    pub(crate) timing: dovetail_sql::TriggerTiming,
    pub(crate) event: dovetail_sql::TriggerEvent,
    pub(crate) table_name: String,
    pub(crate) body_sqls: Vec<String>,
    pub(crate) compiled_cache:
        RwLock<Option<(u64, Vec<crate::exec::trigger::CompiledTriggerBody>)>>,
}

pub(crate) struct TableConstraints {
    pub(crate) auto_inc_col: Option<usize>,
    pub(crate) next_auto_inc: AtomicU64,
    pub(crate) defaults: Vec<Option<Value>>,
    pub(crate) unique_cols: Vec<usize>,
    pub(crate) unique_groups: Vec<Vec<usize>>,
    pub(crate) check_exprs: Vec<String>,
    pub(crate) foreign_keys: Vec<ForeignKeyDef>,
    pub(crate) synthetic_pk: bool,
    pub(crate) temporary: bool,
    pub(crate) stats_row_count: AtomicU64,
    /// Persistent narrow PostgreSQL column OIDs `(col_idx, oid, type_size)`
    /// such as `INT2 (21, 2)`, `INT4 (23, 4)`, `FLOAT4 (700, 4)`, `OID (26, 4)`.
    pub(crate) pg_col_oids: Vec<(u16, i32, i16)>,
}

impl TableConstraints {
    fn copy(&self) -> Self {
        Self {
            auto_inc_col: self.auto_inc_col,
            next_auto_inc: AtomicU64::new(self.next_auto_inc.load(Ordering::Acquire)),
            defaults: self.defaults.clone(),
            unique_cols: self.unique_cols.clone(),
            unique_groups: self.unique_groups.clone(),
            check_exprs: self.check_exprs.clone(),
            foreign_keys: self.foreign_keys.clone(),
            synthetic_pk: self.synthetic_pk,
            temporary: self.temporary,
            stats_row_count: AtomicU64::new(self.stats_row_count.load(Ordering::Acquire)),
            pg_col_oids: self.pg_col_oids.clone(),
        }
    }

    pub(crate) fn empty(num_cols: usize) -> Self {
        Self {
            auto_inc_col: None,
            next_auto_inc: AtomicU64::new(1),
            defaults: vec![None; num_cols],
            unique_cols: Vec::new(),
            unique_groups: Vec::new(),
            check_exprs: Vec::new(),
            foreign_keys: Vec::new(),
            synthetic_pk: false,
            temporary: false,
            stats_row_count: AtomicU64::new(0),
            pg_col_oids: Vec::new(),
        }
    }
}

pub(crate) struct TableEntry {
    pub(crate) schema: Arc<TableSchema>,
    pub(crate) tree: Arc<BTree>,
    pub(crate) json_indexes: RwLock<HashMap<String, Arc<JsonIndex>>>,
    pub(crate) constraints: TableConstraints,
    pub(crate) compiled_checks:
        std::sync::OnceLock<Vec<(String, crate::exec::expr::BoundExpr)>>,
    pub(crate) has_triggers: std::sync::atomic::AtomicBool,
}

/// Set in the table number of locks on unique keys, which must not collide with row locks.
const UNIQUE_KEY_LOCKS: TableId = 1 << 31;

/// Locks of an autocommit write, released on drop.
struct HeldLocks<'a> {
    mgr: &'a RowLockManager,
    txn_id: dovetail_common::TxnId,
    keys: Vec<(TableId, [u8; 8])>,
    shard_mask: u64,
}

impl<'a> HeldLocks<'a> {
    fn new(mgr: &'a RowLockManager, txn_id: dovetail_common::TxnId) -> Self {
        Self { mgr, txn_id, keys: Vec::new(), shard_mask: 0 }
    }

    fn add(&mut self, lock: (TableId, [u8; 8]), shard: usize) {
        self.keys.push(lock);
        self.shard_mask |= 1u64 << shard;
    }

    fn lock_row(&mut self, table_id: TableId, key: [u8; 8]) -> Result<()> {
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

/// How many of the first rows have different keys.
fn distinct_keys(rows: &[(&[u8], &[u8])]) -> usize {
    let ascending = 1 + rows.windows(2).take_while(|w| w[0].0 < w[1].0).count();
    if ascending >= rows.len() {
        return rows.len();
    }
    let mut seen: HashSet<&[u8]> = rows[..ascending].iter().map(|(k, _)| *k).collect();
    ascending + rows[ascending..].iter().take_while(|(k, _)| seen.insert(k)).count()
}

impl TableEntry {
    /// Applies rows of one committed transaction from the log to the table and its indexes.
    fn redo_puts(&self, run: &[BorrowedWalPayload<'_>], lsn: u64) -> Result<()> {
        let rows: Vec<(&[u8], &[u8])> = run
            .iter()
            .filter_map(|op| match *op {
                BorrowedWalPayload::PutRow { key, value, .. } => Some((key, value)),
                BorrowedWalPayload::DeleteRow { .. } => None,
            })
            .collect();
        let idxs: Vec<Arc<JsonIndex>> = self.json_indexes.read().unwrap().values().cloned().collect();
        if idxs.is_empty() {
            return self.tree.insert_batch(rows, lsn, true);
        }
        let mut rest = rows.as_slice();
        while !rest.is_empty() {
            // The indexes need the version of each row before this batch, so no key may come twice.
            let (batch, after) = rest.split_at(distinct_keys(rest));
            rest = after;
            let min_key = batch.iter().map(|(k, _)| *k).min().unwrap_or_default();
            let mut old_rows: Vec<(&[u8], Vec<u8>)> = Vec::new();
            if !self.tree.is_strictly_after_max(min_key)? {
                for &(key, _) in batch {
                    if let Some(old) = self.tree.get(key)? {
                        if dovetail_storage::row_xmin_xmax(&old).map_or(true, |(_, xmax)| xmax == 0) {
                            old_rows.push((key, old));
                        }
                    }
                }
            }
            self.tree.insert_batch(batch.iter().copied(), lsn, true)?;
            for idx in &idxs {
                for (key, old) in &old_rows {
                    if let Ok(pk_be) = <&[u8; 8]>::try_from(*key) {
                        idx.unindex_row(&self.schema, pk_be, old, lsn)?;
                    }
                }
                let new_rows =
                    batch.iter().filter_map(|&(k, v)| Some((<&[u8; 8]>::try_from(k).ok()?, v)));
                idx.index_batch(&self.schema, new_rows, lsn)?;
            }
        }
        Ok(())
    }

    fn has_unique_index(&self) -> bool {
        self.json_indexes.read().unwrap().values().any(|idx| idx.unique)
    }

    /// For autocommit writes that change all their rows in every index.
    fn begin_key_changes(&self) -> Vec<json_index::KeyChange> {
        self.json_indexes.read().unwrap().values().map(|idx| idx.begin_key_change()).collect()
    }

    /// The same table after a change of its schema, indexes or constraints.
    fn altered(
        &self,
        schema: Arc<TableSchema>,
        indexes: HashMap<String, Arc<JsonIndex>>,
        constraints: TableConstraints,
    ) -> Arc<Self> {
        Arc::new(Self {
            schema,
            tree: self.tree.clone(),
            json_indexes: RwLock::new(indexes),
            constraints,
            compiled_checks: std::sync::OnceLock::new(),
            has_triggers: std::sync::atomic::AtomicBool::new(
                self.has_triggers.load(Ordering::Acquire),
            ),
        })
    }
}

const CATALOG_CONSTRAINTS_MAGIC: u8 = 0xC0;
const CATALOG_FKS_MAGIC: u8 = 0xC1;
const CATALOG_CHECKS_MAGIC: u8 = 0xC2;
const CATALOG_UNIQUE_GROUPS_MAGIC: u8 = 0xC3;
const CATALOG_SYNTHETIC_PK_MAGIC: u8 = 0xC4;
const CATALOG_PG_OIDS_MAGIC: u8 = 0xC5;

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
        Some(Value::TimestampTz(t)) => {
            out.push(14);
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
        Some(Value::Decimal(d)) => {
            out.push(9);
            out.extend_from_slice(&d.to_bytes_16());
        }
        Some(Value::Date(d)) => {
            out.push(10);
            out.extend_from_slice(&d.to_le_bytes());
        }
        Some(Value::Time(t)) => {
            out.push(11);
            out.extend_from_slice(&t.to_le_bytes());
        }
        Some(Value::Uuid(u)) => {
            out.push(12);
            out.extend_from_slice(u);
        }
        Some(Value::Array(b)) => {
            out.push(13);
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
        14 => {
            if *pos + 8 > buf.len() {
                return Err(DovetailError::Corruption("Truncated tstz default".into()));
            }
            let t = i64::from_le_bytes(buf[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(Some(Value::TimestampTz(t)))
        }
        6 | 7 | 8 | 13 => {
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
                8 => Ok(Some(Value::Jsonb(bytes))),
                _ => Ok(Some(Value::Array(bytes))),
            }
        }
        9 => {
            if *pos + 16 > buf.len() {
                return Err(DovetailError::Corruption("Truncated decimal default".into()));
            }
            let mut b = [0u8; 16];
            b.copy_from_slice(&buf[*pos..*pos + 16]);
            *pos += 16;
            Ok(Some(Value::Decimal(dovetail_common::Decimal::from_bytes_16(&b))))
        }
        10 => {
            if *pos + 4 > buf.len() {
                return Err(DovetailError::Corruption("Truncated date default".into()));
            }
            let d = i32::from_le_bytes(buf[*pos..*pos + 4].try_into().unwrap());
            *pos += 4;
            Ok(Some(Value::Date(d)))
        }
        11 => {
            if *pos + 8 > buf.len() {
                return Err(DovetailError::Corruption("Truncated time default".into()));
            }
            let t = i64::from_le_bytes(buf[*pos..*pos + 8].try_into().unwrap());
            *pos += 8;
            Ok(Some(Value::Time(t)))
        }
        12 => {
            if *pos + 16 > buf.len() {
                return Err(DovetailError::Corruption("Truncated uuid default".into()));
            }
            let mut u = [0u8; 16];
            u.copy_from_slice(&buf[*pos..*pos + 16]);
            *pos += 16;
            Ok(Some(Value::Uuid(u)))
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
    if !constraints.foreign_keys.is_empty() {
        out.push(CATALOG_FKS_MAGIC);
        out.extend_from_slice(&(constraints.foreign_keys.len() as u16).to_le_bytes());
        for fk in &constraints.foreign_keys {
            out.extend_from_slice(&(fk.col_idx as u16).to_le_bytes());
            let rtb = fk.ref_table.as_bytes();
            out.extend_from_slice(&(rtb.len() as u16).to_le_bytes());
            out.extend_from_slice(rtb);
            let rcb = fk.ref_col.as_bytes();
            out.extend_from_slice(&(rcb.len() as u16).to_le_bytes());
            out.extend_from_slice(rcb);
            let del_bits = match fk.on_delete {
                dovetail_sql::ForeignKeyAction::Restrict => 0u8,
                dovetail_sql::ForeignKeyAction::Cascade => 1u8,
                dovetail_sql::ForeignKeyAction::SetNull => 2u8,
            };
            let upd_bits = match fk.on_update {
                dovetail_sql::ForeignKeyAction::Restrict => 0u8,
                dovetail_sql::ForeignKeyAction::Cascade => 1u8,
                dovetail_sql::ForeignKeyAction::SetNull => 2u8,
            };
            out.push((del_bits & 0x0F) | ((upd_bits & 0x0F) << 4));
        }
    }
    if !constraints.check_exprs.is_empty() {
        out.push(CATALOG_CHECKS_MAGIC);
        out.extend_from_slice(&(constraints.check_exprs.len() as u16).to_le_bytes());
        for chk in &constraints.check_exprs {
            let b = chk.as_bytes();
            out.extend_from_slice(&(b.len() as u16).to_le_bytes());
            out.extend_from_slice(b);
        }
    }
    if !constraints.unique_groups.is_empty() {
        out.push(CATALOG_UNIQUE_GROUPS_MAGIC);
        out.extend_from_slice(&(constraints.unique_groups.len() as u16).to_le_bytes());
        for grp in &constraints.unique_groups {
            out.extend_from_slice(&(grp.len() as u16).to_le_bytes());
            for &ci in grp {
                out.extend_from_slice(&(ci as u16).to_le_bytes());
            }
        }
    }
    if constraints.synthetic_pk {
        out.push(CATALOG_SYNTHETIC_PK_MAGIC);
        out.push(1u8);
    }
    if !constraints.pg_col_oids.is_empty() {
        out.push(CATALOG_PG_OIDS_MAGIC);
        out.extend_from_slice(&(constraints.pg_col_oids.len() as u16).to_le_bytes());
        for &(col_idx, oid, sz) in &constraints.pg_col_oids {
            out.extend_from_slice(&col_idx.to_le_bytes());
            out.extend_from_slice(&oid.to_le_bytes());
            out.extend_from_slice(&sz.to_le_bytes());
        }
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
        let mut foreign_keys = Vec::new();
        if pos < buf.len() && buf[pos] == CATALOG_FKS_MAGIC {
            pos += 1;
            need(pos, 2)?;
            let fk_cnt = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            for _ in 0..fk_cnt {
                need(pos, 4)?;
                let col_idx = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
                let rt_len = u16::from_le_bytes(buf[pos + 2..pos + 4].try_into().unwrap()) as usize;
                pos += 4;
                need(pos, rt_len + 2)?;
                let ref_table = std::str::from_utf8(&buf[pos..pos + rt_len])
                    .map_err(|_| DovetailError::Corruption("Invalid FK ref_table".into()))?
                    .to_owned();
                pos += rt_len;
                let rc_len = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                need(pos, rc_len + 1)?;
                let ref_col = std::str::from_utf8(&buf[pos..pos + rc_len])
                    .map_err(|_| DovetailError::Corruption("Invalid FK ref_col".into()))?
                    .to_owned();
                pos += rc_len;
                let act = buf[pos];
                let on_delete = match act & 0x0F {
                    1 => dovetail_sql::ForeignKeyAction::Cascade,
                    2 => dovetail_sql::ForeignKeyAction::SetNull,
                    _ => dovetail_sql::ForeignKeyAction::Restrict,
                };
                let on_update = match (act >> 4) & 0x0F {
                    1 => dovetail_sql::ForeignKeyAction::Cascade,
                    2 => dovetail_sql::ForeignKeyAction::SetNull,
                    _ => dovetail_sql::ForeignKeyAction::Restrict,
                };
                pos += 1;
                foreign_keys.push(ForeignKeyDef {
                    col_idx,
                    ref_table,
                    ref_col,
                    on_delete,
                    on_update,
                });
            }
        }
        let mut check_exprs = Vec::new();
        if pos < buf.len() && buf[pos] == CATALOG_CHECKS_MAGIC {
            pos += 1;
            need(pos, 2)?;
            let cnt = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            for _ in 0..cnt {
                need(pos, 2)?;
                let len = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                need(pos, len)?;
                let s = std::str::from_utf8(&buf[pos..pos + len])
                    .map_err(|_| DovetailError::Corruption("Invalid CHECK expr UTF-8".into()))?
                    .to_owned();
                pos += len;
                check_exprs.push(s);
            }
        }
        let mut unique_groups = Vec::new();
        if pos < buf.len() && buf[pos] == CATALOG_UNIQUE_GROUPS_MAGIC {
            pos += 1;
            need(pos, 2)?;
            let gcnt = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            for _ in 0..gcnt {
                need(pos, 2)?;
                let clen = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
                pos += 2;
                need(pos, clen * 2)?;
                let mut grp = Vec::with_capacity(clen);
                for _ in 0..clen {
                    grp.push(u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize);
                    pos += 2;
                }
                unique_groups.push(grp);
            }
        }
        let mut synthetic_pk = false;
        if pos + 2 <= buf.len() && buf[pos] == CATALOG_SYNTHETIC_PK_MAGIC {
            synthetic_pk = buf[pos + 1] != 0;
            pos += 2;
        }
        let mut pg_col_oids = Vec::new();
        if pos < buf.len() && buf[pos] == CATALOG_PG_OIDS_MAGIC {
            pos += 1;
            need(pos, 2)?;
            let ocnt = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap()) as usize;
            pos += 2;
            need(pos, ocnt * 8)?;
            pg_col_oids.reserve(ocnt);
            for _ in 0..ocnt {
                let col_idx = u16::from_le_bytes(buf[pos..pos + 2].try_into().unwrap());
                let oid = i32::from_le_bytes(buf[pos + 2..pos + 6].try_into().unwrap());
                let sz = i16::from_le_bytes(buf[pos + 6..pos + 8].try_into().unwrap());
                pos += 8;
                pg_col_oids.push((col_idx, oid, sz));
            }
        }
        TableConstraints {
            auto_inc_col,
            next_auto_inc: AtomicU64::new(next_auto_inc),
            defaults,
            unique_cols,
            unique_groups,
            check_exprs,
            foreign_keys,
            synthetic_pk,
            temporary: false,
            stats_row_count: AtomicU64::new(stats_row_count),
            pg_col_oids,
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
    for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill"] {
        let _ = std::fs::remove_file(format!("{}{}", stage_path.display(), s));
    }
    Ok(())
}

/// Result of `Database::index_candidates`.
pub(crate) struct IndexCandidates {
    /// Rows to check, without duplicates.
    pub(crate) pks: Vec<i64>,
    /// Rows for which the index may not describe the version that the snapshot sees.
    pub(crate) changed: HashSet<i64>,
}

/// DovetailDB Embedded Storage & MVCC Transaction Engine.
pub struct Database {
    _file_lock: Option<FileLock>,
    read_only: bool,
    encryption_key: Option<[u8; 32]>,
    pager: Arc<Pager>,
    pub(crate) pool: Arc<BufferPool>,
    pub(crate) wal: Arc<WalManager>,
    catalog_tree: Arc<BTree>,
    tables_by_id: RwLock<HashMap<TableId, Arc<TableEntry>>>,
    table_ids_by_name: RwLock<HashMap<String, TableId>>,
    views: RwLock<HashMap<String, dovetail_sql::SelectStmt>>,
    triggers: RwLock<HashMap<String, Arc<TriggerDef>>>,
    pub(crate) trigger_count: AtomicUsize,
    pub(crate) ddl_epoch: AtomicU64,
    pub(crate) has_foreign_keys: std::sync::atomic::AtomicBool,
    pub(crate) trigger_depth: AtomicUsize,
    pub(crate) txn_mgr: TxnManager,
    pub(crate) lock_mgr: RowLockManager,
    pub(crate) version_store: VersionStore,
    json_dict: Arc<JsonKeyDict>,
    persisted_dict_len: AtomicUsize,
    auto_checkpoint_threshold: u64,
    /// Shared by all statements; exclusive for `VACUUM`, `CREATE INDEX`, `ALTER TABLE` and `TRUNCATE`.
    pub(crate) ops: op_gate::OpGate,
    /// Set while `rewrite_tables` holds `ops` exclusively.
    rewriting_tables: std::sync::atomic::AtomicBool,
    /// Held by checkpoints and by every change to `catalog_tree`.
    checkpoint_lock: std::sync::Mutex<()>,
    /// Set while a checkpoint waits for the running write transactions; new ones wait for it.
    writers_paused: std::sync::atomic::AtomicBool,
    pause_lock: std::sync::Mutex<()>,
    pause_ended: std::sync::Condvar,
    /// When to try again after a transaction has stayed open for too long.
    next_auto_checkpoint: std::sync::Mutex<Option<std::time::Instant>>,
    /// The in-memory catalog references pages that only the next full checkpoint writes.
    catalog_ahead: std::sync::atomic::AtomicBool,
    /// Catalog keys of indexes created since the last checkpoint (see `UNBUILT_INDEX_CATALOG_PREFIX`).
    unbuilt_indexes: std::sync::Mutex<HashSet<Vec<u8>>>,
    /// Atomic checkpoint barrier: WAL commits hold `.read()`, checkpoint holds `.write()`
    /// so no concurrent commit can race between `pool.flush_all()` and `wal.reset_after_checkpoint()`.
    pub(crate) checkpoint_gate: RwLock<()>,
    pub(crate) checkpoint_in_progress: std::sync::atomic::AtomicBool,
    pub(crate) checkpoints_completed: AtomicU64,
    pub(crate) last_checkpoint_us: AtomicU64,
    /// Optional per-query executor memory budget for in-memory hash GROUP BY (`0` = unlimited).
    /// Intentionally independent of `buffer_pool_pages`.
    pub(crate) work_mem_bytes: AtomicUsize,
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
        // Crash-safe VACUUM recovery: if a previous process crashed during `replace_with_compacted_file`,
        // complete the atomic replay from `<db>.dtvacuum` (verified by `<db>.dtvacuum.ready`) BEFORE
        // opening Pager/WAL; if `<db>.dtvacuum` exists without `.ready`, original `.dtdb` is untouched.
        if !opts.read_only {
            recover_interrupted_vacuum(db_path, &wal_path)?;
        }

        let pager = Arc::new(Pager::open_with_options(
            db_path,
            opts.encryption_key,
            opts.read_only,
        )?);
        let pool = Arc::new(BufferPool::new(pager.clone(), opts.buffer_pool_pages));
        pool.set_sync_on_evict(opts.sync_mode == SyncMode::Full);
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
        let mut unbuilt_indexes: HashSet<Vec<u8>> = HashSet::new();
        let mut loaded_views: HashMap<String, dovetail_sql::SelectStmt> = HashMap::new();
        let mut loaded_triggers: HashMap<String, Arc<TriggerDef>> = HashMap::new();
        catalog_tree.scan_range(None, None, |k, v| {
            if k == JSON_DICT_CATALOG_KEY {
                if let Ok(d) = JsonKeyDict::decode(v) {
                    loaded_dict = Some(d);
                }
                return true;
            }
            if k.starts_with(&VIEW_CATALOG_PREFIX) {
                if let (Ok(vname), Ok(sql_str)) = (std::str::from_utf8(&k[2..]), std::str::from_utf8(v)) {
                    if let Ok(dovetail_sql::Statement::CreateView { query, .. }) =
                        dovetail_sql::parse_sql(sql_str)
                    {
                        loaded_views.insert(vname.to_ascii_lowercase(), *query);
                    }
                }
                return true;
            }
            if k.starts_with(&TRIGGER_CATALOG_PREFIX) {
                if let Ok(sql_str) = std::str::from_utf8(v) {
                    if let Ok(dovetail_sql::Statement::CreateTrigger(ct)) =
                        dovetail_sql::parse_sql(sql_str)
                    {
                        loaded_triggers.insert(
                            ct.name.to_ascii_lowercase(),
                            Arc::new(TriggerDef {
                                name: ct.name,
                                timing: ct.timing,
                                event: ct.event,
                                table_name: ct.table_name,
                                body_sqls: ct.body_sqls,
                                compiled_cache: RwLock::new(None),
                            }),
                        );
                    }
                }
                return true;
            }
            if k.starts_with(&UNBUILT_INDEX_CATALOG_PREFIX) {
                unbuilt_indexes.insert([&json_index::INDEX_CATALOG_PREFIX, &k[2..]].concat());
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
                    compiled_checks: std::sync::OnceLock::new(),
                    has_triggers: std::sync::atomic::AtomicBool::new(false),
                });
                tables_by_id.insert(tid, entry);
                table_ids_by_name.insert(tname, tid);
            }
            true
        })?;
        let json_dict = Arc::new(loaded_dict.unwrap_or_default());

        // Indexes to rebuild from their table once the WAL has been replayed.
        let mut to_rebuild: Vec<(Arc<TableEntry>, Arc<JsonIndex>)> = Vec::new();
        // Restore all persisted secondary indexes (ScalarBTree, PathExpression, GIN) onto their tables!
        for imeta in persisted_indexes {
            if let Some(entry) = tables_by_id.get(&imeta.table_id) {
                let kind = match imeta.kind_tag {
                    1 => JsonIndexKind::ScalarBTree,
                    json_index::PATH_INDEX_TAG | json_index::OLD_PATH_INDEX_TAG => {
                        let compiled_path =
                            json_index::compile_or_intern_json_path(&imeta.path_str, &json_dict);
                        JsonIndexKind::PathExpression {
                            path_str: imeta.path_str,
                            compiled_path,
                        }
                    }
                    3 => JsonIndexKind::Gin,
                    4 => JsonIndexKind::Fts,
                    5 => {
                        let col_indices: Vec<usize> = imeta
                            .path_str
                            .split(',')
                            .filter_map(|s| s.trim().parse::<usize>().ok())
                            .collect();
                        if col_indices.is_empty() {
                            continue;
                        }
                        JsonIndexKind::CompositeBTree { col_indices }
                    }
                    _ => continue,
                };
                let predicate = imeta.predicate_sql.and_then(|ps| {
                    dovetail_sql::parse_expr_sql(&ps)
                        .ok()
                        .map(|ast| (ps, ast, json_dict.clone()))
                });
                let unbuilt = imeta.kind_tag == json_index::OLD_PATH_INDEX_TAG
                    || unbuilt_indexes
                        .contains(&json_index::index_catalog_key(imeta.table_id, &imeta.name));
                let tree = if unbuilt {
                    BTree::create(pool.clone())?
                } else {
                    BTree::open(pool.clone(), imeta.root_page_id)
                };
                let idx = Arc::new(JsonIndex {
                    name: imeta.name.clone(),
                    json_col_idx: imeta.col_idx,
                    kind,
                    tree: Arc::new(tree),
                    predicate,
                    // Files of early versions do not mark the indexes of UNIQUE constraints.
                    unique: imeta.unique || imeta.name.starts_with("__unique_"),
                    created_epoch: 0,
                    old_keys: Default::default(),
                    key_changes: Default::default(),
                });
                if unbuilt {
                    to_rebuild.push((entry.clone(), idx));
                } else {
                    entry.json_indexes.write().unwrap().insert(imeta.name, idx);
                }
            }
        }

        // ARIES-lite Bounded-RAM Zero-Alloc Streaming Crash Recovery: replay committed WAL records in batches!
        const REDO_BATCH_CAP: usize = 4096;
        // Shorter runs of rows are collected over several transactions first.
        const REDO_DIRECT_RUN: usize = 64;
        let table_has_idxs: HashMap<TableId, bool> = tables_by_id
            .iter()
            .map(|(&tid, e)| (tid, !e.json_indexes.read().unwrap().is_empty()))
            .collect();
        let mut max_recovered_txn = meta.next_txn_id;
        let mut pending_tid: Option<TableId> = None;
        let mut pending_lsn: u64 = 0;
        let mut pending_arena: Vec<u8> = Vec::with_capacity(512 * 1024);
        let mut pending_ranges: Vec<(u32, u32, u32, u32)> = Vec::with_capacity(REDO_BATCH_CAP);

        let flush_pending_puts = |pending_tid: &mut Option<TableId>,
                                  pending_lsn: u64,
                                  pending_arena: &mut Vec<u8>,
                                  pending_ranges: &mut Vec<(u32, u32, u32, u32)>,
                                  tables_by_id: &HashMap<TableId, Arc<TableEntry>>|
         -> Result<()> {
            if let Some(tid) = pending_tid.take() {
                if !pending_ranges.is_empty() {
                    if let Some(entry) = tables_by_id.get(&tid) {
                        let arena = pending_arena.as_slice();
                        entry.tree.insert_batch(
                            pending_ranges.iter().map(|&(ks, ke, vs, ve)| {
                                (&arena[ks as usize..ke as usize], &arena[vs as usize..ve as usize])
                            }),
                            pending_lsn,
                            true,
                        )?;
                    }
                    pending_ranges.clear();
                    pending_arena.clear();
                }
            }
            Ok(())
        };

        let summary = replay_wal_batches_with_key(
            &wal_path,
            meta.checkpoint_lsn,
            opts.encryption_key.as_ref(),
            |lsn, txn_id, ops| {
                dovetail_common::failpoint::check("recovery_second_crash");
                if txn_id >= max_recovered_txn {
                    max_recovered_txn = txn_id + 1;
                }
                let mut rest = ops;
                while let [op, ..] = rest {
                    let run_len = match *op {
                        BorrowedWalPayload::PutRow { table_id, .. } => rest
                            .iter()
                            .take_while(|o| matches!(o, BorrowedWalPayload::PutRow { table_id: t, .. } if *t == table_id))
                            .count(),
                        BorrowedWalPayload::DeleteRow { .. } => 1,
                    };
                    if run_len >= REDO_DIRECT_RUN {
                        let (run, after) = rest.split_at(run_len);
                        rest = after;
                        let BorrowedWalPayload::PutRow { table_id, .. } = *op else { continue };
                        let Some(entry) = tables_by_id.get(&table_id) else { continue };
                        flush_pending_puts(
                            &mut pending_tid,
                            pending_lsn,
                            &mut pending_arena,
                            &mut pending_ranges,
                            &tables_by_id,
                        )?;
                        entry.redo_puts(run, lsn)?;
                        continue;
                    }
                    rest = &rest[1..];
                    match *op {
                        BorrowedWalPayload::PutRow {
                            table_id,
                            key,
                            value,
                        } => {
                            if let Some(entry) = tables_by_id.get(&table_id) {
                                let has_idxs = *table_has_idxs.get(&table_id).unwrap_or(&false);
                                if !has_idxs {
                                    if pending_tid != Some(table_id)
                                        || pending_ranges.len() >= REDO_BATCH_CAP
                                    {
                                        flush_pending_puts(
                                            &mut pending_tid,
                                            pending_lsn,
                                            &mut pending_arena,
                                            &mut pending_ranges,
                                            &tables_by_id,
                                        )?;
                                        pending_tid = Some(table_id);
                                    }
                                    pending_lsn = lsn;
                                    let ks = pending_arena.len() as u32;
                                    pending_arena.extend_from_slice(key);
                                    let ke = pending_arena.len() as u32;
                                    pending_arena.extend_from_slice(value);
                                    let ve = pending_arena.len() as u32;
                                    pending_ranges.push((ks, ke, ke, ve));
                                } else {
                                    flush_pending_puts(
                                        &mut pending_tid,
                                        pending_lsn,
                                        &mut pending_arena,
                                        &mut pending_ranges,
                                        &tables_by_id,
                                    )?;
                                    let old_row = entry.tree.get(key)?;
                                    entry.tree.insert(key, value, lsn, true)?;
                                    if key.len() == 8 {
                                        let mut pk_be = [0u8; 8];
                                        pk_be.copy_from_slice(key);
                                        let idxs = entry.json_indexes.read().unwrap();
                                        for idx in idxs.values() {
                                            if let Some(ref old_b) = old_row {
                                                let old_is_tombstone =
                                                    dovetail_storage::row_xmin_xmax(old_b)
                                                        .map_or(false, |(_, xmax)| xmax != 0);
                                                if !old_is_tombstone {
                                                    let _ = idx.unindex_row(
                                                        &entry.schema,
                                                        &pk_be,
                                                        old_b,
                                                        lsn,
                                                    );
                                                }
                                            }
                                            let _ = idx.index_row(
                                                &entry.schema,
                                                &pk_be,
                                                value,
                                                lsn,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                        BorrowedWalPayload::DeleteRow { table_id, key } => {
                            flush_pending_puts(
                                &mut pending_tid,
                                pending_lsn,
                                &mut pending_arena,
                                &mut pending_ranges,
                                &tables_by_id,
                            )?;
                            if let Some(entry) = tables_by_id.get(&table_id) {
                                let has_idxs = *table_has_idxs.get(&table_id).unwrap_or(&false);
                                let old_row = if has_idxs {
                                    entry.tree.get(key)?
                                } else {
                                    None
                                };
                                let _ = entry.tree.delete(key, lsn)?;
                                if has_idxs && key.len() == 8 {
                                    if let Some(ref old_b) = old_row {
                                        let mut pk_be = [0u8; 8];
                                        pk_be.copy_from_slice(key);
                                        let idxs = entry.json_indexes.read().unwrap();
                                        for idx in idxs.values() {
                                            let _ = idx.unindex_row(&entry.schema, &pk_be, old_b, lsn);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Ok(())
            },
        )?;
        flush_pending_puts(
            &mut pending_tid,
            pending_lsn,
            &mut pending_arena,
            &mut pending_ranges,
            &tables_by_id,
        )?;
        if summary.max_txn_id >= max_recovered_txn {
            max_recovered_txn = summary.max_txn_id + 1;
        }
        // Keep `.dtwal` intact on disk after streaming replay instead of blocking `open()` on a full
        // doublewrite checkpoint (matches SQLite's lazy WAL recovery; idempotent on repeated crash,
        // and persisted atomically on the next `checkpoint()` or auto-checkpoint!).
        // The catalog keeps the roots of the last checkpoint until then.
        for (entry, idx) in to_rebuild {
            // Everything recovered is committed; only deleted rows are left out.
            idx.backfill_streaming(&entry.tree, &entry.schema, |_, xmax| xmax == 0, true, summary.max_lsn)?;
            entry.json_indexes.write().unwrap().insert(idx.name.clone(), idx);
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

        let initial_lsn = summary.max_lsn.saturating_add(1).max(1);
        let wal = if opts.read_only {
            Arc::new(WalManager::open_read_only(&wal_path, initial_lsn))
        } else {
            let known_tail = if wal_path.exists() {
                Some((summary.valid_end_offset, summary.max_lsn))
            } else {
                None
            };
            Arc::new(WalManager::open_with_key_and_tail(
                &wal_path,
                opts.sync_mode,
                initial_lsn,
                opts.wal_prealloc_bytes,
                opts.encryption_key,
                known_tail,
            )?)
        };

        let initial_dict_len = json_dict.len();
        let initial_trigger_count = loaded_triggers.len();
        for trig in loaded_triggers.values() {
            if let Some(&tid) = table_ids_by_name.get(&trig.table_name.to_ascii_lowercase()) {
                if let Some(te) = tables_by_id.get(&tid) {
                    te.has_triggers.store(true, Ordering::Release);
                }
            }
        }
        let initial_has_fks = tables_by_id
            .values()
            .any(|e| !e.constraints.foreign_keys.is_empty());

        Ok(Self {
            _file_lock: file_lock,
            read_only: opts.read_only,
            encryption_key: opts.encryption_key,
            pager,
            pool,
            wal,
            catalog_tree,
            tables_by_id: RwLock::new(tables_by_id),
            table_ids_by_name: RwLock::new(table_ids_by_name),
            views: RwLock::new(loaded_views),
            triggers: RwLock::new(loaded_triggers),
            trigger_count: AtomicUsize::new(initial_trigger_count),
            ddl_epoch: AtomicU64::new(1),
            has_foreign_keys: std::sync::atomic::AtomicBool::new(initial_has_fks),
            trigger_depth: AtomicUsize::new(0),
            txn_mgr: TxnManager::new(max_recovered_txn.max(1)),
            lock_mgr: RowLockManager::new(),
            version_store: VersionStore::new(),
            json_dict,
            persisted_dict_len: AtomicUsize::new(initial_dict_len),
            auto_checkpoint_threshold: opts.wal_checkpoint_threshold_bytes,
            ops: op_gate::OpGate::default(),
            rewriting_tables: std::sync::atomic::AtomicBool::new(false),
            checkpoint_lock: std::sync::Mutex::new(()),
            writers_paused: std::sync::atomic::AtomicBool::new(false),
            pause_lock: std::sync::Mutex::new(()),
            pause_ended: std::sync::Condvar::new(),
            next_auto_checkpoint: std::sync::Mutex::new(None),
            catalog_ahead: std::sync::atomic::AtomicBool::new(false),
            unbuilt_indexes: std::sync::Mutex::new(unbuilt_indexes),
            checkpoint_gate: RwLock::new(()),
            checkpoint_in_progress: std::sync::atomic::AtomicBool::new(false),
            checkpoints_completed: AtomicU64::new(0),
            last_checkpoint_us: AtomicU64::new(0),
            work_mem_bytes: AtomicUsize::new(0),
        })
    }

    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    #[inline]
    pub(crate) fn bump_ddl_epoch(&self) {
        self.ddl_epoch.fetch_add(1, Ordering::Release);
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
        let _op = self.ops.enter();
        let snapshot = self.txn_mgr.begin();
        Transaction::new(self, snapshot)
    }

    pub fn create_table(
        &self,
        name: impl Into<String>,
        columns: Vec<ColumnDef>,
        primary_key_col: usize,
    ) -> Result<TableId> {
        let _op = self.ops.enter();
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
        self.persist_catalog(&[root_id], |catalog, lsn| {
            catalog.insert(&table_id.to_be_bytes(), &cat_val, lsn, true)
        })?;

        let entry = Arc::new(TableEntry {
            schema,
            tree,
            json_indexes: RwLock::new(HashMap::new()),
            constraints,
            compiled_checks: std::sync::OnceLock::new(),
            has_triggers: std::sync::atomic::AtomicBool::new(false),
        });
        self.tables_by_id.write().unwrap().insert(table_id, entry);
        self.table_ids_by_name.write().unwrap().insert(name, table_id);

        Ok(table_id)
    }

    /// Creates a table with full SQL constraints (`AUTO_INCREMENT`/`SERIAL`, `DEFAULT`, `UNIQUE`,
    /// composite `PRIMARY KEY`/`UNIQUE`, `CHECK`, `FOREIGN KEY`, `TEMP`, synthetic rowid PK).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_table_full(
        &self,
        name: impl Into<String>,
        columns: Vec<ColumnDef>,
        primary_key_col: usize,
        auto_inc_col: Option<usize>,
        defaults: Vec<Option<Value>>,
        unique_cols: Vec<usize>,
        unique_groups: Vec<Vec<usize>>,
        check_exprs: Vec<String>,
        foreign_keys: Vec<ForeignKeyDef>,
        synthetic_pk: bool,
        temporary: bool,
        pg_col_oids: Vec<(u16, i32, i16)>,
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
        if temporary {
            // Allocate an ephemeral table_id in high range so it never collides with persisted tables
            let map = self.tables_by_id.read().unwrap();
            let mut candidate = 0x8000_0000u32;
            while map.contains_key(&candidate) {
                candidate += 1;
            }
            table_id = candidate;
        } else {
            self.pager.update_meta(|m| {
                table_id = m.next_table_id;
                m.next_table_id += 1;
            })?;
        }

        let schema = Arc::new(TableSchema::new(
            table_id,
            name.clone(),
            columns,
            primary_key_col,
        )?);
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let root_id = tree.root_page_id();

        let has_fks = !foreign_keys.is_empty();
        let constraints = TableConstraints {
            auto_inc_col,
            next_auto_inc: AtomicU64::new(1),
            defaults,
            unique_cols: unique_cols.clone(),
            unique_groups: unique_groups.clone(),
            check_exprs,
            foreign_keys,
            synthetic_pk,
            temporary,
            stats_row_count: AtomicU64::new(0),
            pg_col_oids,
        };
        if has_fks {
            self.has_foreign_keys.store(true, Ordering::Release);
        }
        let entry = Arc::new(TableEntry {
            schema,
            tree,
            json_indexes: RwLock::new(HashMap::new()),
            constraints,
            compiled_checks: std::sync::OnceLock::new(),
            has_triggers: std::sync::atomic::AtomicBool::new(false),
        });
        if !temporary {
            let encoded = encode_catalog_entry(&entry.schema, root_id, &entry.constraints);
            self.persist_catalog(&[root_id], |catalog, lsn| {
                catalog.insert(&table_id.to_be_bytes(), &encoded, lsn, true)
            })?;
        }
        self.tables_by_id.write().unwrap().insert(table_id, entry);
        self.table_ids_by_name
            .write()
            .unwrap()
            .insert(name.clone(), table_id);

        // Automatically create backing ScalarBTree indexes for single-col UNIQUE constraints
        for ucol in unique_cols {
            let entry = self.get_table(table_id)?;
            let idx_name = format!(
                "__unique_{}_{}",
                entry.schema.name, entry.schema.columns[ucol].name
            );
            self.create_scalar_index_with_pred(table_id, idx_name, ucol, None, true)?;
        }
        // Automatically create backing CompositeBTree indexes for composite UNIQUE / PRIMARY KEY groups
        for (gi, grp) in unique_groups.into_iter().enumerate() {
            let entry = self.get_table(table_id)?;
            let idx_name = format!("__unique_grp_{}_{}", entry.schema.name, gi);
            self.create_composite_index_with_pred(table_id, idx_name, grp, None, true)?;
        }
        Ok(table_id)
    }

    /// Persists a `CREATE TRIGGER` definition in both memory and on-disk catalog.
    pub(crate) fn create_trigger(
        &self,
        ct: &dovetail_sql::CreateTriggerStmt,
        raw_sql: Option<&str>,
    ) -> Result<()> {
        self.ensure_writable()?;
        let lower = ct.name.to_ascii_lowercase();
        if self.triggers.read().unwrap().contains_key(&lower) {
            if ct.if_not_exists {
                return Ok(());
            }
            return Err(DovetailError::InvalidSchema(format!(
                "Trigger '{}' already exists",
                ct.name
            )));
        }
        if self.table_id(&ct.table_name).is_none() {
            return Err(DovetailError::InvalidSchema(format!(
                "Table '{}' not found for trigger '{}'",
                ct.table_name, ct.name
            )));
        }
        // Validate every trigger body statement up front!
        for body_sql in &ct.body_sqls {
            let _ = dovetail_sql::parse_sql(body_sql)?;
        }
        let def = Arc::new(TriggerDef {
            name: ct.name.clone(),
            timing: ct.timing,
            event: ct.event,
            table_name: ct.table_name.clone(),
            body_sqls: ct.body_sqls.clone(),
            compiled_cache: RwLock::new(None),
        });
        {
            let mut trgs = self.triggers.write().unwrap();
            trgs.insert(lower.clone(), def);
            self.trigger_count.store(trgs.len(), Ordering::Release);
        }
        if let Some(tid) = self.table_id(&ct.table_name) {
            if let Ok(te) = self.get_table(tid) {
                te.has_triggers.store(true, Ordering::Release);
            }
        }
        if let Some(sql) = raw_sql {
            let mut key = Vec::with_capacity(2 + lower.len());
            key.extend_from_slice(&TRIGGER_CATALOG_PREFIX);
            key.extend_from_slice(lower.as_bytes());
            self.persist_catalog(&[], |catalog, lsn| {
                catalog.insert(&key, sql.as_bytes(), lsn, true)
            })?;
        }
        Ok(())
    }

    /// Drops a persisted trigger by name.
    pub(crate) fn drop_trigger(&self, name: &str, if_exists: bool) -> Result<()> {
        self.ensure_writable()?;
        let lower = name.to_ascii_lowercase();
        let removed_tbl = {
            let mut trgs = self.triggers.write().unwrap();
            let rem = trgs.remove(&lower);
            self.trigger_count.store(trgs.len(), Ordering::Release);
            rem.map(|t| {
                let still_has = trgs
                    .values()
                    .any(|o| o.table_name.eq_ignore_ascii_case(&t.table_name));
                (t.table_name.clone(), still_has)
            })
        };
        if let Some((tname, still_has)) = removed_tbl {
            if !still_has {
                if let Some(tid) = self.table_id(&tname) {
                    if let Ok(te) = self.get_table(tid) {
                        te.has_triggers.store(false, Ordering::Release);
                    }
                }
            }
        } else {
            if if_exists {
                return Ok(());
            }
            return Err(DovetailError::InvalidSchema(format!(
                "Trigger '{}' does not exist",
                name
            )));
        }
        let mut key = Vec::with_capacity(2 + lower.len());
        key.extend_from_slice(&TRIGGER_CATALOG_PREFIX);
        key.extend_from_slice(lower.as_bytes());
        self.persist_catalog(&[], |catalog, lsn| catalog.delete(&key, lsn).map(|_| ()))
    }

    pub(crate) fn triggers_for(
        &self,
        table_name: &str,
        timing: dovetail_sql::TriggerTiming,
        event: dovetail_sql::TriggerEvent,
    ) -> Vec<Arc<TriggerDef>> {
        let mut out: Vec<Arc<TriggerDef>> = self
            .triggers
            .read()
            .unwrap()
            .values()
            .filter(|t| {
                t.timing == timing
                    && t.event == event
                    && t.table_name.eq_ignore_ascii_case(table_name)
            })
            .cloned()
            .collect();
        out.sort_by(|a, b| a.name.cmp(&b.name));
        out
    }

    /// Persists a `CREATE [OR REPLACE] VIEW` definition in both memory and on-disk catalog.
    pub(crate) fn create_view(
        &self,
        name: &str,
        or_replace: bool,
        query: dovetail_sql::SelectStmt,
        raw_sql: Option<&str>,
    ) -> Result<()> {
        self.ensure_writable()?;
        let lower = name.to_ascii_lowercase();
        if !or_replace && self.views.read().unwrap().contains_key(&lower) {
            return Err(DovetailError::InvalidSchema(format!(
                "View '{}' already exists",
                name
            )));
        }
        self.views.write().unwrap().insert(lower.clone(), query);
        if let Some(sql) = raw_sql {
            let mut key = Vec::with_capacity(2 + lower.len());
            key.extend_from_slice(&VIEW_CATALOG_PREFIX);
            key.extend_from_slice(lower.as_bytes());
            self.persist_catalog(&[], |catalog, lsn| {
                catalog.insert(&key, sql.as_bytes(), lsn, true)
            })?;
        }
        Ok(())
    }

    /// Drops a persisted view by name.
    pub(crate) fn drop_view(&self, name: &str, if_exists: bool) -> Result<()> {
        self.ensure_writable()?;
        let lower = name.to_ascii_lowercase();
        let existed = self.views.write().unwrap().remove(&lower).is_some();
        if !existed {
            if if_exists {
                return Ok(());
            }
            return Err(DovetailError::InvalidSchema(format!(
                "View '{}' does not exist",
                name
            )));
        }
        let mut key = Vec::with_capacity(2 + lower.len());
        key.extend_from_slice(&VIEW_CATALOG_PREFIX);
        key.extend_from_slice(lower.as_bytes());
        self.persist_catalog(&[], |catalog, lsn| catalog.delete(&key, lsn).map(|_| ()))
    }

    pub(crate) fn get_view(&self, name: &str) -> Option<dovetail_sql::SelectStmt> {
        self.views
            .read()
            .unwrap()
            .get(&name.to_ascii_lowercase())
            .cloned()
    }

    /// Enforces all `FOREIGN KEY` constraints on a child row before `INSERT`/`UPDATE`.
    pub(crate) fn enforce_foreign_keys_on_write(
        &self,
        entry: &TableEntry,
        values: &[Value],
        snap: &Snapshot,
    ) -> Result<()> {
        if entry.constraints.foreign_keys.is_empty() {
            return Ok(());
        }
        for fk in &entry.constraints.foreign_keys {
            let val = &values[fk.col_idx];
            if matches!(val, Value::Null) {
                continue; // SQL standard: NULL satisfies FK
            }
            let parent_tid = self.table_id(&fk.ref_table).ok_or_else(|| {
                DovetailError::InvalidSchema(format!(
                    "Foreign key referenced table '{}' does not exist",
                    fk.ref_table
                ))
            })?;
            let parent = self.get_table(parent_tid)?;
            let ref_col_idx = parent.schema.column_index(&fk.ref_col).ok_or_else(|| {
                DovetailError::InvalidSchema(format!(
                    "Foreign key referenced column '{}.{}' does not exist",
                    fk.ref_table, fk.ref_col
                ))
            })?;
            // Fast path: parent referenced column is its i64 Primary Key!
            let exists = if ref_col_idx == parent.schema.primary_key_col {
                if let Value::Int64(pk) = val {
                    self.get_row_i64_at_snapshot(parent_tid, *pk, snap)?.is_some()
                } else {
                    false
                }
            } else {
                let vis = self.txn_mgr.visibility_guard();
                let mut found = false;
                parent.tree.scan_range(None, None, |_k, bytes| {
                    if let Ok(view) = RowView::new(bytes, &parent.schema) {
                        if vis.is_visible(view.xmin(), view.xmax(), snap) {
                            let row = view.decode_all();
                            if crate::exec::expr::compare_values(&row[ref_col_idx], val)
                                == Some(std::cmp::Ordering::Equal)
                            {
                                found = true;
                                return false;
                            }
                        }
                    }
                    true
                })?;
                found
            };
            if !exists {
                return Err(DovetailError::InvalidArgument(format!(
                    "Foreign key violation on '{}.{}' referencing '{}.{}'",
                    entry.schema.name,
                    entry.schema.columns[fk.col_idx].name,
                    fk.ref_table,
                    fk.ref_col
                )));
            }
        }
        Ok(())
    }

    /// O(log N + K) child-row lookup for Foreign Key `ON DELETE / RESTRICT / CASCADE / SET NULL`
    /// using any non-partial `ScalarBTree` index on `fk_col_idx` when available, with a targeted
    /// column-filter scan fallback when unindexed.
    pub(crate) fn find_matching_fk_child_rows(
        &self,
        child: &TableEntry,
        fk_col_idx: usize,
        target_val: &Value,
        snap: &Snapshot,
    ) -> Result<Vec<(i64, Vec<Value>)>> {
        // Fast path: non-partial ScalarBTree secondary index on `fk_col_idx` -> O(log N + K)!
        let idx_opt = {
            let idxs = child.json_indexes.read().unwrap();
            idxs.values()
                .find(|idx| {
                    matches!(idx.kind, JsonIndexKind::ScalarBTree)
                        && idx.predicate.is_none()
                        && idx.json_col_idx == fk_col_idx
                })
                .cloned()
        };
        if let Some(idx) = idx_opt {
            let lookup = |keys: IndexKeys<'_>| -> Result<Option<Vec<i64>>> {
                Ok(match target_val {
                    Value::Int64(v)
                    | Value::Timestamp(v)
                    | Value::TimestampTz(v)
                    | Value::Time(v) => {
                        Some(keys.lookup_expr_i64(*v)?)
                    }
                    Value::Date(d) => Some(keys.lookup_expr_i64(*d as i64)?),
                    Value::Text(s) => Some(keys.lookup_expr_str(s)?),
                    Value::Bool(b) => Some(keys.lookup_bool(*b)?),
                    Value::Float64(f) => Some(keys.lookup_f64(*f)?),
                    _ => None,
                })
            };
            let mut supported = true;
            let pks = self.unchecked_candidates(child, &idx, snap, |keys| {
                let found = lookup(keys)?;
                supported = found.is_some();
                Ok(found.unwrap_or_default())
            })?;
            if supported {
                let mut matching = Vec::with_capacity(pks.len());
                let ctid = child.schema.table_id;
                for cpk in pks {
                    if let Some(crow) = self.get_row_i64_at_snapshot(ctid, cpk, snap)? {
                        if crate::exec::expr::compare_values(&crow[fk_col_idx], target_val)
                            == Some(std::cmp::Ordering::Equal)
                        {
                            matching.push((cpk, crow));
                        }
                    }
                }
                return Ok(matching);
            }
        }

        // Unindexed fallback: check only `fk_col_idx` before decoding the full row!
        let mut matching_children: Vec<(i64, Vec<Value>)> = Vec::new();
        self.scan_visible_rows(child, snap, |k, view| {
            let col_val = view.get_value(fk_col_idx).to_owned();
            if crate::exec::expr::compare_values(&col_val, target_val)
                == Some(std::cmp::Ordering::Equal)
            {
                if let Ok(pk_be) = <[u8; 8]>::try_from(k) {
                    matching_children.push((decode_i64_key(&pk_be), view.decode_all()));
                }
            }
        })?;
        Ok(matching_children)
    }

    /// Enforces `ON DELETE RESTRICT / CASCADE / SET NULL` across all child tables referencing `parent_table_name`.
    /// Two-phase execution ensures ALL `RESTRICT` constraints (including across cascading grandchildren)
    /// are validated BEFORE any `CASCADE` delete or `SET NULL` mutation occurs!
    pub(crate) fn enforce_foreign_keys_on_delete(
        &self,
        parent_table_name: &str,
        parent_schema: &TableSchema,
        deleted_row: &[Value],
        snap: &Snapshot,
    ) -> Result<()> {
        if !self.has_foreign_keys.load(Ordering::Acquire) {
            return Ok(());
        }
        let all_tables: Vec<Arc<TableEntry>> = self
            .tables_by_id
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();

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

                // Collect matching child rows referencing `target_val` (uses ScalarBTree index when available!)
                let matching_children =
                    self.find_matching_fk_child_rows(child, fk.col_idx, target_val, snap)?;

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

        // Phase 1b: Recursively verify no grandchild RESTRICT violation before mutating anything!
        for (child, fk, matching_children) in &actions {
            if fk.on_delete == dovetail_sql::ForeignKeyAction::Cascade {
                for (_, crow) in matching_children {
                    self.check_fk_restrict_recursive(&all_tables, &child.schema.name, &child.schema, crow, snap)?;
                }
            }
        }

        // Phase 2: All RESTRICT checks passed — safe to apply CASCADE deletes and SET NULL updates!
        for (child, fk, matching_children) in actions {
            match fk.on_delete {
                dovetail_sql::ForeignKeyAction::Restrict => unreachable!(),
                dovetail_sql::ForeignKeyAction::Cascade => {
                    let ctid = child.schema.table_id;
                    for (cpk, crow) in matching_children {
                        self.enforce_foreign_keys_on_delete(
                            &child.schema.name,
                            &child.schema,
                            &crow,
                            snap,
                        )?;
                        self.delete_row_i64(ctid, cpk)?;
                    }
                }
                dovetail_sql::ForeignKeyAction::SetNull => {
                    let ctid = child.schema.table_id;
                    for (cpk, mut crow) in matching_children {
                        crow[fk.col_idx] = Value::Null;
                        self.put_row_i64(ctid, cpk, &crow)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn check_fk_restrict_recursive(
        &self,
        all_tables: &[Arc<TableEntry>],
        parent_table_name: &str,
        parent_schema: &TableSchema,
        deleted_row: &[Value],
        snap: &Snapshot,
    ) -> Result<()> {
        for child in all_tables {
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
                let matching =
                    self.find_matching_fk_child_rows(child, fk.col_idx, target_val, snap)?;
                if matching.is_empty() {
                    continue;
                }
                match fk.on_delete {
                    dovetail_sql::ForeignKeyAction::Restrict => {
                        return Err(DovetailError::InvalidArgument(format!(
                            "Foreign key RESTRICT violation: '{}.{}' still references '{}'",
                            child.schema.name,
                            child.schema.columns[fk.col_idx].name,
                            parent_table_name
                        )));
                    }
                    dovetail_sql::ForeignKeyAction::Cascade => {
                        for (_, crow) in &matching {
                            self.check_fk_restrict_recursive(
                                all_tables,
                                &child.schema.name,
                                &child.schema,
                                crow,
                                snap,
                            )?;
                        }
                    }
                    dovetail_sql::ForeignKeyAction::SetNull => {}
                }
            }
        }
        Ok(())
    }

    /// Enforces all `CHECK (...)` constraints on a row before `INSERT` or `UPDATE`.
    /// Per SQL standard, a CHECK expression that evaluates to NULL passes; only FALSE rejects the row.
    /// Compiled `BoundExpr` ASTs are cached once on `TableEntry` (zero SQL parsing or `RowLayout` per row!).
    pub(crate) fn enforce_check_constraints(
        &self,
        entry: &TableEntry,
        values: &[Value],
    ) -> Result<()> {
        if entry.constraints.check_exprs.is_empty() {
            return Ok(());
        }
        let compiled = if let Some(cached) = entry.compiled_checks.get() {
            cached
        } else {
            let layout =
                crate::exec::expr::RowLayout::from_schema(&entry.schema.name, &entry.schema);
            let mut built = Vec::with_capacity(entry.constraints.check_exprs.len());
            for chk_sql in &entry.constraints.check_exprs {
                let expr = dovetail_sql::parse_expr_sql(chk_sql)?;
                let bound = crate::exec::expr::bind_expr(&expr, &layout, &[])?;
                built.push((chk_sql.clone(), bound));
            }
            let _ = entry.compiled_checks.set(built);
            entry.compiled_checks.get().unwrap()
        };
        for (chk_sql, bound) in compiled {
            let res = crate::exec::expr::eval_bound(bound, values, &self.json_dict)?;
            if !matches!(res, Value::Null) && !crate::exec::expr::is_truthy(&res) {
                return Err(DovetailError::InvalidArgument(format!(
                    "CHECK constraint violation on table '{}': ({})",
                    entry.schema.name, chk_sql
                )));
            }
        }
        Ok(())
    }

    /// Enforces `ON UPDATE RESTRICT / CASCADE / SET NULL` when a referenced parent column value changes.
    pub(crate) fn enforce_foreign_keys_on_update(
        &self,
        parent_table_name: &str,
        parent_schema: &TableSchema,
        old_row: &[Value],
        new_row: &[Value],
        snap: &Snapshot,
    ) -> Result<()> {
        if !self.has_foreign_keys.load(Ordering::Acquire) {
            return Ok(());
        }
        let all_tables: Vec<Arc<TableEntry>> = self
            .tables_by_id
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();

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
                    self.find_matching_fk_child_rows(child, fk.col_idx, old_val, snap)?;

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
                actions.push((child.clone(), fk.clone(), new_val.clone(), matching_children));
            }
        }

        // Phase 2: apply CASCADE / SET NULL updates
        for (child, fk, new_val, matching_children) in actions {
            let ctid = child.schema.table_id;
            for (cpk, old_crow) in matching_children {
                let mut new_crow = old_crow.clone();
                new_crow[fk.col_idx] = match fk.on_update {
                    dovetail_sql::ForeignKeyAction::Cascade => new_val.clone(),
                    dovetail_sql::ForeignKeyAction::SetNull => Value::Null,
                    dovetail_sql::ForeignKeyAction::Restrict => unreachable!(),
                };
                self.enforce_foreign_keys_on_update(
                    &child.schema.name,
                    &child.schema,
                    &old_crow,
                    &new_crow,
                    snap,
                )?;
                self.put_row_i64(ctid, cpk, &new_crow)?;
            }
        }
        Ok(())
    }

    /// Locks the unique keys that a row gains and loses until the end of transaction `txn_id`, and fails
    /// if another row has a new one. Without the locks, two transactions could take the same key at the
    /// same time, or one could take a key that comes back when the other is rolled back.
    ///
    /// The row must be locked. `locked` receives each new lock; the caller releases them, also after an
    /// error, but not before the indexes are up to date.
    pub(crate) fn lock_unique_keys(
        &self,
        entry: &TableEntry,
        key: &[u8; 8],
        old_row: Option<&[u8]>,
        new_row: Option<&[u8]>,
        txn_id: dovetail_common::TxnId,
        mut locked: impl FnMut((TableId, [u8; 8]), usize),
    ) -> Result<()> {
        // Deleted rows are in no index.
        let old_row = old_row.filter(|b| row_xmin_xmax(b).map_or(true, |(_, xmax)| xmax == 0));
        let table = entry.schema.table_id | UNIQUE_KEY_LOCKS;
        for idx in entry.json_indexes.read().unwrap().values().filter(|idx| idx.unique) {
            let key_of = |row: Option<&[u8]>| match row {
                Some(row) => idx.unique_key(&entry.schema, row),
                None => Ok(None),
            };
            let (old_key, new_key) = (key_of(old_row)?, key_of(new_row)?);
            if old_key == new_key {
                continue;
            }
            for unique_key in [&old_key, &new_key].into_iter().flatten() {
                let lock = idx.unique_key_lock(unique_key);
                if let Some(shard) = self.lock_mgr.try_lock_8(table, lock, txn_id)? {
                    locked((table, lock), shard);
                }
            }
            if let Some(new_key) = new_key {
                if idx.other_row_with(&new_key, key)?.is_some() {
                    return Err(DovetailError::DuplicateKey);
                }
            }
        }
        Ok(())
    }

    /// Like `lock_unique_keys` for rows that are all written at once.
    fn lock_unique_keys_of_batch<'r>(
        &self,
        entry: &TableEntry,
        new_rows: impl Iterator<Item = (&'r [u8; 8], &'r [u8])> + Clone,
        locks: &mut HeldLocks<'_>,
    ) -> Result<()> {
        let table = entry.schema.table_id | UNIQUE_KEY_LOCKS;
        for idx in entry.json_indexes.read().unwrap().values().filter(|idx| idx.unique) {
            let mut taken: HashMap<Vec<u8>, [u8; 8]> = HashMap::new();
            let mut taken_before: Vec<[u8; 8]> = Vec::new();
            for (key, new_row) in new_rows.clone() {
                let old_row = entry
                    .tree
                    .get(key)?
                    .filter(|b| row_xmin_xmax(b).map_or(true, |(_, xmax)| xmax == 0));
                let old_key = match &old_row {
                    Some(old_row) => idx.unique_key(&entry.schema, old_row)?,
                    None => None,
                };
                let new_key = idx.unique_key(&entry.schema, new_row)?;
                for unique_key in [&old_key, &new_key].into_iter().flatten() {
                    let lock = idx.unique_key_lock(unique_key);
                    if let Some(shard) = self.lock_mgr.try_lock_8(table, lock, locks.txn_id)? {
                        locks.add((table, lock), shard);
                    }
                }
                if let Some(new_key) = new_key {
                    taken_before.extend(idx.other_row_with(&new_key, key)?);
                    if taken.insert(new_key, *key).is_some_and(|other| other != *key) {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
            }
            // A row that is itself replaced gives up its key; `taken` has the one it gets.
            if !taken_before.is_empty() {
                let replaced: HashSet<&[u8; 8]> = new_rows.clone().map(|(key, _)| key).collect();
                if taken_before.iter().any(|key| !replaced.contains(key)) {
                    return Err(DovetailError::DuplicateKey);
                }
            }
        }
        Ok(())
    }

    /// Enforces single-column `UNIQUE`, multi-column composite `PRIMARY KEY` / `UNIQUE (a, b)`,
    /// AND explicit `CREATE UNIQUE INDEX` (including composite, expression, and partial unique indexes).
    pub(crate) fn enforce_unique_constraints(
        &self,
        entry: &TableEntry,
        pk: i64,
        values: &[Value],
    ) -> Result<()> {
        let indexes = entry.json_indexes.read().unwrap();
        let has_explicit_unique = indexes.values().any(|idx| idx.unique);
        if entry.constraints.unique_cols.is_empty()
            && entry.constraints.unique_groups.is_empty()
            && !has_explicit_unique
        {
            return Ok(());
        }
        // 1. Validate NOT NULL on composite PK/UNIQUE groups and check any legacy non-flagged unique_cols/groups
        for &ucol in &entry.constraints.unique_cols {
            let val = &values[ucol];
            if matches!(val, Value::Null) {
                continue; // SQL standard: NULLs do not violate UNIQUE
            }
            let idx_name = format!(
                "__unique_{}_{}",
                entry.schema.name, entry.schema.columns[ucol].name
            );
            if let Some(idx) = indexes.get(&idx_name) {
                if !idx.unique {
                    let hits = idx.lookup_matching_pks_for_values(&entry.schema, values)?;
                    if hits.iter().any(|&existing_pk| existing_pk != pk) {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
            }
        }
        for (gi, grp) in entry.constraints.unique_groups.iter().enumerate() {
            let mut has_null = false;
            for &ci in grp {
                if matches!(values[ci], Value::Null) {
                    if !entry.schema.columns[ci].nullable {
                        return Err(DovetailError::InvalidArgument(format!(
                            "NOT NULL constraint failed on '{}.{}'",
                            entry.schema.name, entry.schema.columns[ci].name
                        )));
                    }
                    has_null = true;
                }
            }
            if has_null {
                continue; // SQL standard: NULL tuple in UNIQUE does not collide
            }
            let idx_name = format!("__unique_grp_{}_{}", entry.schema.name, gi);
            if let Some(idx) = indexes.get(&idx_name) {
                if !idx.unique {
                    let hits = idx.lookup_matching_pks_for_values(&entry.schema, values)?;
                    if hits.iter().any(|&existing_pk| existing_pk != pk) {
                        return Err(DovetailError::DuplicateKey);
                    }
                }
            }
        }
        // 2. The write itself checks the unique indexes, see `lock_unique_keys`. Triggers and foreign key
        // actions run before it, so a duplicate must be found earlier if there are any.
        if self.trigger_count.load(Ordering::Acquire) == 0
            && !self.has_foreign_keys.load(Ordering::Acquire)
        {
            return Ok(());
        }
        for idx in indexes.values() {
            if !idx.unique {
                continue;
            }
            let hits = idx.lookup_matching_pks_for_values(&entry.schema, values)?;
            if hits.iter().any(|&existing_pk| existing_pk != pk) {
                return Err(DovetailError::DuplicateKey);
            }
        }
        Ok(())
    }

    /// Re-encodes all rows of a table for `new_schema`, including deleted ones and the old versions kept
    /// for open snapshots, so that transactions which are already open can keep reading the table.
    /// `change` edits the values of one row.
    fn rewrite_rows(
        &self,
        entry: &TableEntry,
        new_schema: &TableSchema,
        change: impl Fn(&mut Vec<Value>),
    ) -> Result<()> {
        let convert = |bytes: &[u8]| -> Result<Vec<u8>> {
            let view = RowView::new(bytes, &entry.schema)?;
            let mut values = view.decode_all();
            change(&mut values);
            let mut out = Vec::new();
            encode_row(new_schema, view.xmin(), view.xmax(), &values, &mut out)?;
            Ok(out)
        };
        let mut rows: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        let mut failed = None;
        entry.tree.scan_range(None, None, |k, bytes| match convert(bytes) {
            Ok(row) => {
                rows.push((k.to_vec(), row));
                true
            }
            Err(e) => {
                failed = Some(e);
                false
            }
        })?;
        if let Some(e) = failed {
            return Err(e);
        }
        self.version_store.convert_rows(entry.schema.table_id, convert)?;
        let lsn = self.wal.current_lsn();
        for (k, row) in &rows {
            entry.tree.insert(k, row, lsn, true)?;
        }
        Ok(())
    }

    /// Foreign keys of all tables that refer to `column` of `table`, or to any of its columns.
    fn foreign_keys_to(&self, table: &str, column: Option<&str>) -> Vec<(Arc<TableEntry>, usize)> {
        let mut found = Vec::new();
        for child in self.all_tables() {
            for (i, fk) in child.constraints.foreign_keys.iter().enumerate() {
                if fk.ref_table.eq_ignore_ascii_case(table)
                    && column.map_or(true, |c| fk.ref_col.eq_ignore_ascii_case(c))
                {
                    found.push((child.clone(), i));
                }
            }
        }
        found
    }

    /// Applies `edit` to the foreign keys found by `foreign_keys_to`.
    fn edit_foreign_keys(
        &self,
        keys: Vec<(Arc<TableEntry>, usize)>,
        edit: impl Fn(&mut ForeignKeyDef),
    ) {
        for (child, i) in keys {
            // An earlier key may have replaced the entry already.
            let tid = child.schema.table_id;
            let mut tables = self.tables_by_id.write().unwrap();
            let Some(current) = tables.get(&tid).cloned() else {
                continue;
            };
            let mut constraints = current.constraints.copy();
            edit(&mut constraints.foreign_keys[i]);
            let indexes = current.json_indexes.read().unwrap().clone();
            tables.insert(tid, current.altered(current.schema.clone(), indexes, constraints));
        }
    }

    /// `ALTER TABLE tbl ADD COLUMN col_def`: evolves schema and backfills all existing rows with `default_val` (or NULL).
    pub(crate) fn alter_table_add_column(
        &self,
        table_name: &str,
        col_def: ColumnDef,
        default_val: Option<Value>,
        unique: bool,
        pg_type_oid: Option<(i32, i16)>,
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

        let fill_val = default_val.clone().unwrap_or(Value::Null);
        let mut live_rows = 0u64;
        old_entry.tree.scan_range(None, None, |_, bytes| {
            live_rows += RowView::new(bytes, &old_entry.schema).is_ok_and(|v| v.xmax() == 0) as u64;
            true
        })?;
        if live_rows > 0 && !col_def.nullable && matches!(fill_val, Value::Null) {
            return Err(DovetailError::InvalidArgument(format!(
                "NOT NULL constraint failed on '{}.{}': existing rows need a DEFAULT",
                table_name, col_def.name
            )));
        }
        if live_rows > 1 && unique && !matches!(fill_val, Value::Null) {
            return Err(DovetailError::DuplicateKey);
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
        self.rewrite_rows(&old_entry, &new_schema, |values| values.push(fill_val.clone()))?;

        let mut constraints = old_entry.constraints.copy();
        constraints.defaults.push(default_val);
        constraints.stats_row_count.store(live_rows, Ordering::Release);
        if unique {
            constraints.unique_cols.push(new_col_idx);
        }
        if let Some((oid, sz)) = pg_type_oid {
            constraints.pg_col_oids.push((new_col_idx as u16, oid, sz));
        }
        let indexes = old_entry.json_indexes.read().unwrap().clone();
        let new_entry = old_entry.altered(new_schema.clone(), indexes, constraints);
        self.tables_by_id.write().unwrap().insert(tid, new_entry);
        if unique {
            let idx_name = format!(
                "__unique_{}_{}",
                table_name, new_schema.columns[new_col_idx].name
            );
            self.create_scalar_index_with_pred(tid, idx_name, new_col_idx, None, true)?;
        }
        self.checkpoint_inner()?;
        Ok(())
    }

    /// `ALTER TABLE tbl DROP COLUMN col_name`: removes column from schema and rewrites all rows. Indexes,
    /// `CHECK` and `UNIQUE` constraints that use the column are dropped with it.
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
        for (child, i) in self.foreign_keys_to(table_name, Some(col_name)) {
            if child.schema.table_id != tid || child.constraints.foreign_keys[i].col_idx != drop_idx {
                return Err(DovetailError::InvalidSchema(format!(
                    "Cannot drop column '{}': a foreign key of table '{}' refers to it",
                    col_name, child.schema.name
                )));
            }
        }

        // Position of a column that stays.
        let moved = |c: usize| if c > drop_idx { c - 1 } else { c };
        let mut new_cols = old_entry.schema.columns.clone();
        new_cols.remove(drop_idx);
        let new_schema = Arc::new(TableSchema::new(
            tid,
            old_entry.schema.name.clone(),
            new_cols,
            moved(old_entry.schema.primary_key_col),
        )?);
        let old = &old_entry.constraints;
        let mut constraints = old.copy();
        constraints.check_exprs.clear();
        for check in &old.check_exprs {
            if !dovetail_sql::parse_expr_sql(check)?.uses_column(col_name) {
                constraints.check_exprs.push(check.clone());
            }
        }

        self.rewrite_rows(&old_entry, &new_schema, |values| {
            values.remove(drop_idx);
        })?;

        constraints.defaults.remove(drop_idx);
        constraints.auto_inc_col = old.auto_inc_col.filter(|&c| c != drop_idx).map(moved);
        constraints.unique_cols.retain(|&c| c != drop_idx);
        constraints.unique_cols.iter_mut().for_each(|c| *c = moved(*c));
        constraints.foreign_keys.retain(|fk| fk.col_idx != drop_idx);
        constraints.foreign_keys.iter_mut().for_each(|fk| fk.col_idx = moved(fk.col_idx));
        constraints.pg_col_oids.retain(|&(c, ..)| c as usize != drop_idx);
        constraints.pg_col_oids.iter_mut().for_each(|(c, ..)| *c = moved(*c as usize) as u16);
        // The index of a UNIQUE group is named after the position of the group.
        let group_index = |i: usize| format!("__unique_grp_{}_{}", old_entry.schema.name, i);
        let mut new_names: HashMap<String, String> = HashMap::new();
        constraints.unique_groups.clear();
        for (i, group) in old.unique_groups.iter().enumerate() {
            if !group.contains(&drop_idx) {
                new_names.insert(group_index(i), group_index(constraints.unique_groups.len()));
                constraints.unique_groups.push(group.iter().map(|&c| moved(c)).collect());
            }
        }

        let lsn = self.wal.current_lsn();
        let mut indexes = HashMap::new();
        for (name, idx) in old_entry.json_indexes.read().unwrap().iter() {
            let new_name = new_names.get(name).unwrap_or(name);
            let kept = idx.without_column(new_name, drop_idx, col_name);
            if kept.is_none() || new_name != name {
                self.delete_index_entry(tid, name, lsn)?;
            }
            if let Some(idx) = kept {
                indexes.insert(new_name.clone(), Arc::new(idx));
            }
        }
        let new_entry = old_entry.altered(new_schema, indexes, constraints);
        self.tables_by_id.write().unwrap().insert(tid, new_entry);
        self.checkpoint_inner()?;
        Ok(())
    }

    /// `ALTER TABLE old_name RENAME TO new_name`: renames table in memory, catalog, unique index names, and child FKs.
    pub(crate) fn alter_table_rename_table(&self, old_name: &str, new_name: &str) -> Result<()> {
        self.ensure_writable()?;
        let tid = self.table_id(old_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", old_name))
        })?;
        if self.table_ids_by_name.read().unwrap().contains_key(new_name) {
            return Err(DovetailError::InvalidSchema(format!(
                "Table '{}' already exists",
                new_name
            )));
        }
        let old_entry = self.get_table(tid)?;
        // Triggers are stored as SQL text with the table name in it and would silently stop firing.
        if old_entry.has_triggers.load(Ordering::Acquire) {
            return Err(DovetailError::InvalidSchema(format!(
                "Cannot rename table '{}' while it has triggers: drop them first",
                old_name
            )));
        }
        let new_schema = Arc::new(TableSchema::new(
            tid,
            new_name.to_owned(),
            old_entry.schema.columns.clone(),
            old_entry.schema.primary_key_col,
        )?);
        let lsn = self.wal.current_lsn();

        // Rename internal __unique_<old>_* indexes so enforce_unique_constraints keeps matching!
        let mut indexes = HashMap::new();
        for (name, idx) in old_entry.json_indexes.read().unwrap().iter() {
            let renamed = ["__unique_grp_", "__unique_"].iter().find_map(|kind| {
                name.strip_prefix(&format!("{kind}{old_name}_"))
                    .map(|rest| format!("{kind}{new_name}_{rest}"))
            });
            if let Some(new_index) = renamed {
                if !old_entry.constraints.temporary {
                    self.delete_index_entry(tid, name, lsn)?;
                }
                let copy = idx.copy(&new_index);
                indexes.insert(new_index, Arc::new(copy));
            } else {
                indexes.insert(name.clone(), idx.clone());
            }
        }
        let new_entry = old_entry.altered(new_schema, indexes, old_entry.constraints.copy());
        self.tables_by_id.write().unwrap().insert(tid, new_entry);
        {
            let mut names = self.table_ids_by_name.write().unwrap();
            names.remove(old_name);
            names.insert(new_name.to_owned(), tid);
        }
        self.edit_foreign_keys(self.foreign_keys_to(old_name, None), |fk| {
            fk.ref_table = new_name.to_owned();
        });
        if !old_entry.constraints.temporary {
            self.checkpoint_inner()?;
        }
        Ok(())
    }

    /// `ALTER TABLE tbl RENAME [COLUMN] old_col TO new_col`: renames a column in-place without rewriting row payloads!
    pub(crate) fn alter_table_rename_column(
        &self,
        table_name: &str,
        old_col: &str,
        new_col: &str,
    ) -> Result<()> {
        self.ensure_writable()?;
        let tid = self.table_id(table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", table_name))
        })?;
        let old_entry = self.get_table(tid)?;
        let col_idx = old_entry.schema.column_index(old_col).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Column '{}' not found on '{}'", old_col, table_name))
        })?;
        if old_entry.schema.column_index(new_col).is_some() {
            return Err(DovetailError::InvalidSchema(format!(
                "Column '{}' already exists on '{}'",
                new_col, table_name
            )));
        }

        let mut new_cols = old_entry.schema.columns.clone();
        new_cols[col_idx].name = new_col.to_owned();
        let new_schema = Arc::new(TableSchema::new(
            tid,
            old_entry.schema.name.clone(),
            new_cols,
            old_entry.schema.primary_key_col,
        )?);
        let mut constraints = old_entry.constraints.copy();
        for check in &mut constraints.check_exprs {
            *check = dovetail_sql::rename_column_in_expr(check, old_col, new_col)?;
        }

        let lsn = self.wal.current_lsn();
        let old_uq_name = format!("__unique_{}_{}", table_name, old_col);
        let mut indexes = HashMap::new();
        for (name, idx) in old_entry.json_indexes.read().unwrap().iter() {
            let new_name = if *name == old_uq_name {
                if !old_entry.constraints.temporary {
                    self.delete_index_entry(tid, name, lsn)?;
                }
                format!("__unique_{}_{}", table_name, new_col)
            } else {
                name.clone()
            };
            let mut copy = idx.copy(&new_name);
            if let Some((sql, expr, _)) = &mut copy.predicate {
                *sql = dovetail_sql::rename_column_in_expr(sql, old_col, new_col)?;
                *expr = dovetail_sql::parse_expr_sql(sql)?;
            }
            indexes.insert(new_name, Arc::new(copy));
        }
        let new_entry = old_entry.altered(new_schema, indexes, constraints);
        self.tables_by_id.write().unwrap().insert(tid, new_entry);
        self.edit_foreign_keys(self.foreign_keys_to(table_name, Some(old_col)), |fk| {
            fk.ref_col = new_col.to_owned();
        });
        if !old_entry.constraints.temporary {
            self.checkpoint_inner()?;
        }
        Ok(())
    }

    /// `DROP INDEX [IF EXISTS] idx_name`: removes secondary index from its table and on-disk catalog.
    pub(crate) fn drop_index(&self, index_name: &str, if_exists: bool) -> Result<()> {
        self.ensure_writable()?;
        let tables: Vec<Arc<TableEntry>> = self
            .tables_by_id
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        for entry in tables {
            let removed = entry.json_indexes.write().unwrap().remove(index_name);
            if removed.is_some() {
                self.bump_ddl_epoch();
                if !entry.constraints.temporary {
                    self.persist_catalog(&[], |_, lsn| {
                        self.delete_index_entry(entry.schema.table_id, index_name, lsn)
                    })?;
                }
                return Ok(());
            }
        }
        if if_exists {
            return Ok(());
        }
        Err(DovetailError::InvalidSchema(format!(
            "Index '{}' does not exist",
            index_name
        )))
    }

    /// `TRUNCATE [TABLE] tbl_name`: resets table B+Tree and all secondary indexes atomically!
    pub(crate) fn truncate_table(&self, table_name: &str) -> Result<()> {
        self.ensure_writable()?;
        self.bump_ddl_epoch();
        let tid = self.table_id(table_name).ok_or_else(|| {
            DovetailError::InvalidSchema(format!("Table '{}' not found", table_name))
        })?;
        let old_entry = self.get_table(tid)?;

        // Check if any child table has non-empty referencing rows under RESTRICT
        let all_tables: Vec<Arc<TableEntry>> = self
            .tables_by_id
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect();
        let snap = self.txn_mgr.read_only_snapshot();
        for child in &all_tables {
            if child.schema.table_id == tid {
                continue;
            }
            for fk in &child.constraints.foreign_keys {
                if fk.ref_table.eq_ignore_ascii_case(table_name) {
                    let vis = self.txn_mgr.visibility_guard();
                    let mut has_ref = false;
                    child.tree.scan_range(None, None, |_k, bytes| {
                        if let Ok(view) = RowView::new(bytes, &child.schema) {
                            if vis.is_visible(view.xmin(), view.xmax(), &snap)
                                && !view.is_null(fk.col_idx)
                            {
                                has_ref = true;
                                return false;
                            }
                        }
                        true
                    })?;
                    if has_ref {
                        return Err(DovetailError::InvalidArgument(format!(
                            "Cannot TRUNCATE table '{}': referenced by foreign key in '{}'",
                            table_name, child.schema.name
                        )));
                    }
                }
            }
        }

        let new_tree = Arc::new(BTree::create(self.pool.clone())?);
        let old_idxs: Vec<(String, Arc<JsonIndex>)> = old_entry
            .json_indexes
            .read()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        let mut new_idxs = HashMap::with_capacity(old_idxs.len());
        for (iname, idx) in old_idxs {
            let fresh_tree = Arc::new(BTree::create(self.pool.clone())?);
            let cloned_kind = match &idx.kind {
                JsonIndexKind::ScalarBTree => JsonIndexKind::ScalarBTree,
                JsonIndexKind::PathExpression {
                    path_str,
                    compiled_path,
                } => JsonIndexKind::PathExpression {
                    path_str: path_str.clone(),
                    compiled_path: compiled_path.clone(),
                },
                JsonIndexKind::Gin => JsonIndexKind::Gin,
                JsonIndexKind::Fts => JsonIndexKind::Fts,
                JsonIndexKind::CompositeBTree { col_indices } => JsonIndexKind::CompositeBTree {
                    col_indices: col_indices.clone(),
                },
            };
            let fresh_idx = Arc::new(JsonIndex {
                name: iname.clone(),
                json_col_idx: idx.json_col_idx,
                kind: cloned_kind,
                tree: fresh_tree,
                predicate: idx.predicate.clone(),
                unique: idx.unique,
                created_epoch: 0,
                old_keys: Default::default(),
                key_changes: Default::default(),
            });
            new_idxs.insert(iname, fresh_idx);
        }

        let new_entry = Arc::new(TableEntry {
            schema: old_entry.schema.clone(),
            tree: new_tree.clone(),
            json_indexes: RwLock::new(new_idxs),
            constraints: TableConstraints {
                auto_inc_col: old_entry.constraints.auto_inc_col,
                next_auto_inc: AtomicU64::new(1),
                defaults: old_entry.constraints.defaults.clone(),
                unique_cols: old_entry.constraints.unique_cols.clone(),
                unique_groups: old_entry.constraints.unique_groups.clone(),
                check_exprs: old_entry.constraints.check_exprs.clone(),
                foreign_keys: old_entry.constraints.foreign_keys.clone(),
                synthetic_pk: old_entry.constraints.synthetic_pk,
                temporary: old_entry.constraints.temporary,
                stats_row_count: AtomicU64::new(0),
                pg_col_oids: old_entry.constraints.pg_col_oids.clone(),
            },
            compiled_checks: std::sync::OnceLock::new(),
            has_triggers: std::sync::atomic::AtomicBool::new(
                old_entry.has_triggers.load(Ordering::Acquire),
            ),
        });
        self.tables_by_id.write().unwrap().insert(tid, new_entry);
        if !old_entry.constraints.temporary {
            self.checkpoint_inner()?;
        }
        Ok(())
    }

    /// `ANALYZE [table_name]`: refreshes exact row count statistics for Cost-Based Optimization.
    pub fn analyze(&self, table_name: Option<&str>) -> Result<Vec<(String, u64)>> {
        let _op = self.ops.enter();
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

    pub fn has_view(&self, name: &str) -> bool {
        self.views
            .read()
            .unwrap()
            .contains_key(&name.to_ascii_lowercase())
    }

    pub(crate) fn all_tables(&self) -> Vec<Arc<TableEntry>> {
        self.tables_by_id
            .read()
            .unwrap()
            .values()
            .cloned()
            .collect()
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

    /// Returns persisted narrow PostgreSQL column OID overrides `(col_name_lower, oid, size)`
    /// for a single table (e.g. `INT2=(21,2)`, `INT4=(23,4)`, `FLOAT4=(700,4)`, `OID=(26,4)`).
    pub fn table_pg_col_oids(&self, name: &str) -> HashMap<String, (i32, i16)> {
        let Some(tid) = self.table_id(name) else {
            return HashMap::new();
        };
        let guard = self.tables_by_id.read().unwrap();
        let Some(entry) = guard.get(&tid) else {
            return HashMap::new();
        };
        let mut out = HashMap::with_capacity(entry.constraints.pg_col_oids.len());
        for &(ci, oid, sz) in &entry.constraints.pg_col_oids {
            if let Some(col) = entry.schema.columns.get(ci as usize) {
                out.insert(col.name.to_ascii_lowercase(), (oid, sz));
            }
        }
        out
    }

    /// Returns persisted narrow PostgreSQL column OID overrides for all cataloged tables,
    /// keyed by lower-case table name -> lower-case column name -> `(oid, type_size)`.
    pub fn all_table_pg_col_oids(&self) -> HashMap<String, HashMap<String, (i32, i16)>> {
        let guard = self.tables_by_id.read().unwrap();
        let mut all = HashMap::new();
        for entry in guard.values() {
            if entry.constraints.pg_col_oids.is_empty() {
                continue;
            }
            let mut cols = HashMap::with_capacity(entry.constraints.pg_col_oids.len());
            for &(ci, oid, sz) in &entry.constraints.pg_col_oids {
                if let Some(col) = entry.schema.columns.get(ci as usize) {
                    cols.insert(col.name.to_ascii_lowercase(), (oid, sz));
                }
            }
            if !cols.is_empty() {
                all.insert(entry.schema.name.to_ascii_lowercase(), cols);
            }
        }
        all
    }

    pub(crate) fn drop_table(&self, table_id: TableId, name: &str) -> Result<()> {
        self.ensure_writable()?;
        self.bump_ddl_epoch();
        let removed = self.tables_by_id.write().unwrap().remove(&table_id);
        self.table_ids_by_name.write().unwrap().remove(name);
        if let Some(entry) = removed.filter(|e| !e.constraints.temporary) {
            let idx_names: Vec<String> =
                entry.json_indexes.read().unwrap().keys().cloned().collect();
            self.persist_catalog(&[], |catalog, lsn| {
                catalog.delete(&table_id.to_be_bytes(), lsn)?;
                for name in &idx_names {
                    self.delete_index_entry(table_id, name, lsn)?;
                }
                Ok(())
            })?;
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
        let entry = self.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let _index_change = (!entry.json_indexes.read().unwrap().is_empty())
            .then(|| self.version_store.begin_index_change(table_id, vec![key]));
        let txn_id = self.txn_mgr.reserve_txn_id();

        // Acquire exclusive row lock BEFORE PK check & WAL commit -> ZERO check-then-insert race!
        self.wait_for_checkpoint();
        let mut locks = HeldLocks::new(&self.lock_mgr, txn_id);
        locks.lock_row(table_id, key)?;

        let idxs: Vec<Arc<JsonIndex>> =
            entry.json_indexes.read().unwrap().values().cloned().collect();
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
            self.lock_unique_keys(&entry, &key, old, Some(&row_buf), txn_id, |lock, shard| {
                locks.add(lock, shard)
            })?;
        }

        // Ensure any newly interned JSON key IDs are durable on disk before WAL commit!
        self.flush_json_dict_if_dirty()?;

        let live_row = old_row
            .as_deref()
            .filter(|old| dovetail_storage::row_xmin_xmax(old).map_or(true, |(_, xmax)| xmax == 0));
        let mut key_changes = Vec::new();
        for idx in &idxs {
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
        let entry = self.get_table(table_id)?;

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

        let _key_changes = entry.begin_key_changes();
        let _index_change = (!entry.json_indexes.read().unwrap().is_empty())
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

        if has_unique_index {
            let new_rows = row_spans.iter().map(|(k, s, e)| (k, &row_arena[*s..*e]));
            self.lock_unique_keys_of_batch(&entry, new_rows, &mut locks)?;
        }

        self.flush_json_dict_if_dirty()?;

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
                entry.json_indexes.read().unwrap().values().cloned().collect();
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
        let entry = self.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let _index_change = (!entry.json_indexes.read().unwrap().is_empty())
            .then(|| self.version_store.begin_index_change(table_id, vec![key]));
        let _key_changes = entry.begin_key_changes();
        let txn_id = self.txn_mgr.reserve_txn_id();

        // Acquire exclusive row lock BEFORE deleting -> prevents lost deletes & resurrection races!
        self.wait_for_checkpoint();
        let mut locks = HeldLocks::new(&self.lock_mgr, txn_id);
        locks.lock_row(table_id, key)?;

        let deleted = {
            let _ckpt_guard = self.checkpoint_gate.read().unwrap();
            let idxs: Vec<Arc<JsonIndex>> =
                entry.json_indexes.read().unwrap().values().cloned().collect();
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
                    self.lock_unique_keys(&entry, &key, old, None, txn_id, |lock, shard| {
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
        let entry = self.get_table(table_id)?;
        let _key_changes = entry.begin_key_changes();
        let _index_change = (!entry.json_indexes.read().unwrap().is_empty())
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
                self.lock_unique_keys(&entry, key, old_row.as_deref(), None, txn_id, |lock, shard| {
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
                entry.json_indexes.read().unwrap().values().cloned().collect();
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

    pub(crate) fn get_projected_row_i64_at_snapshot(
        &self,
        table_id: TableId,
        entry: &TableEntry,
        pk: i64,
        proj_cols: &[usize],
        snapshot: &Snapshot,
    ) -> Result<Option<Vec<Value>>> {
        let key = encode_i64_key(pk);
        let mut last_invis: Option<(u64, u64)> = None;

        loop {
            let vis = self.txn_mgr.visibility_guard();
            let fast_res = entry.tree.get_with(&key, |bytes| {
                let view = RowView::new(bytes, &entry.schema).ok()?;
                let (xmin, xmax) = (view.xmin(), view.xmax());
                if vis.is_visible(xmin, xmax, snapshot) {
                    let mut vals = Vec::with_capacity(proj_cols.len());
                    for &ci in proj_cols {
                        vals.push(view.get_value(ci).to_owned());
                    }
                    Some(Ok(vals))
                } else {
                    Some(Err((xmin, xmax)))
                }
            })?;
            drop(vis);

            match fast_res {
                Some(Some(Ok(vals))) => return Ok(Some(vals)),
                Some(Some(Err(invis_ver))) => {
                    if let Some(old_bytes) = self
                        .version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                    {
                        let view = RowView::new(&old_bytes, &entry.schema)?;
                        let mut vals = Vec::with_capacity(proj_cols.len());
                        for &ci in proj_cols {
                            vals.push(view.get_value(ci).to_owned());
                        }
                        return Ok(Some(vals));
                    }
                    // If a concurrent rollback restored the previous version to B+Tree and popped
                    // VersionStore between our B+Tree read and VersionStore read, re-read B+Tree once!
                    if last_invis == Some(invis_ver) {
                        return Ok(None);
                    }
                    last_invis = Some(invis_ver);
                }
                None => {
                    if let Some(old_bytes) = self
                        .version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                    {
                        let view = RowView::new(&old_bytes, &entry.schema)?;
                        let mut vals = Vec::with_capacity(proj_cols.len());
                        for &ci in proj_cols {
                            vals.push(view.get_value(ci).to_owned());
                        }
                        return Ok(Some(vals));
                    }
                    return Ok(None);
                }
                Some(None) => return Ok(None),
            }
        }
    }

    pub(crate) fn get_row_i64_at_snapshot(
        &self,
        table_id: TableId,
        pk: i64,
        snapshot: &Snapshot,
    ) -> Result<Option<Vec<Value>>> {
        let entry = self.get_table(table_id)?;
        let key = encode_i64_key(pk);
        let mut last_invis: Option<(u64, u64)> = None;

        loop {
            let vis = self.txn_mgr.visibility_guard();
            let fast_res = entry.tree.get_with(&key, |bytes| {
                let view = RowView::new(bytes, &entry.schema).ok()?;
                let (xmin, xmax) = (view.xmin(), view.xmax());
                if vis.is_visible(xmin, xmax, snapshot) {
                    Some(Ok(view.decode_all()))
                } else {
                    Some(Err((xmin, xmax)))
                }
            })?;
            drop(vis);

            match fast_res {
                Some(Some(Ok(vals))) => return Ok(Some(vals)),
                Some(Some(Err(invis_ver))) => {
                    if let Some(old_bytes) = self
                        .version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                    {
                        let view = RowView::new(&old_bytes, &entry.schema)?;
                        return Ok(Some(view.decode_all()));
                    }
                    if last_invis == Some(invis_ver) {
                        return Ok(None);
                    }
                    last_invis = Some(invis_ver);
                }
                None => {
                    if let Some(old_bytes) = self
                        .version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                    {
                        let view = RowView::new(&old_bytes, &entry.schema)?;
                        return Ok(Some(view.decode_all()));
                    }
                    return Ok(None);
                }
                Some(None) => return Ok(None),
            }
        }
    }

    /// The version of a row that `snapshot` sees, as encoded bytes.
    fn row_bytes_at_snapshot(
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
            let old = self.version_store.find_visible(tid, key, snapshot, &self.txn_mgr);
            // A rollback puts the old version back into the tree and then removes it from the store.
            // If one did so between the two lookups, both missed it.
            if old.is_some() || self.version_store.rollbacks() == rollbacks {
                return Ok(old);
            }
        }
    }

    /// Reads many rows by key: the results of `read` for the versions that `snapshot` sees, in the order
    /// of `pks`. Missing rows, and those for which `read` returns `None`, are left out.
    pub(crate) fn rows_at_snapshot<R>(
        &self,
        entry: &TableEntry,
        pks: &[i64],
        snapshot: &Snapshot,
        mut read: impl FnMut(i64, &RowView<'_>) -> Result<Option<R>>,
    ) -> Result<Vec<R>> {
        /// Splits of pages wait while a chunk is read.
        const CHUNK: usize = 256;
        let mut rows = Vec::with_capacity(pks.len());
        let mut not_visible: Vec<usize> = Vec::new();
        for chunk in pks.chunks(CHUNK) {
            let first = rows.len();
            // Positions in `chunk` of the rows found so far, needed only if some are not visible.
            let mut positions: Vec<usize> = Vec::new();
            not_visible.clear();
            let mut error = None;
            {
                let vis = self.txn_mgr.visibility_guard();
                let keys = chunk.iter().map(|pk| encode_i64_key(*pk));
                entry.tree.get_many(keys, |i, bytes| {
                    let view = bytes.and_then(|bytes| RowView::new(bytes, &entry.schema).ok());
                    match view {
                        Some(view) if vis.is_visible(view.xmin(), view.xmax(), snapshot) => {
                            match read(chunk[i], &view) {
                                Ok(Some(row)) => {
                                    rows.push(row);
                                    positions.push(i);
                                }
                                Ok(None) => {}
                                Err(e) => error = Some(e),
                            }
                        }
                        _ => not_visible.push(i),
                    }
                    error.is_none()
                })?;
            }
            if let Some(e) = error {
                return Err(e);
            }
            for &i in &not_visible {
                let key = encode_i64_key(chunk[i]);
                let Some(bytes) = self.find_older_version(entry, &key, snapshot)? else {
                    continue;
                };
                if let Some(row) = read(chunk[i], &RowView::new(&bytes, &entry.schema)?)? {
                    let at = positions.partition_point(|p| *p < i);
                    positions.insert(at, i);
                    rows.insert(first + at, row);
                }
            }
        }
        Ok(rows)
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
        match self.version_store.find_visible(tid, key, snapshot, &self.txn_mgr) {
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

    /// Autocommit snapshot-consistent point lookup decoding all columns.
    pub fn get_row_i64(&self, table_id: TableId, pk: i64) -> Result<Option<Vec<Value>>> {
        let _op = self.ops.enter();
        self.read_one_row(|snap| self.get_row_i64_at_snapshot(table_id, pk, snap), Option::is_none)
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
        let mut last_invis: Option<(u64, u64)> = None;

        loop {
            let vis = self.txn_mgr.visibility_guard();
            let fast_res = entry.tree.get_with(&key, |bytes| {
                let view = RowView::new(bytes, &entry.schema).ok()?;
                let (xmin, xmax) = (view.xmin(), view.xmax());
                if vis.is_visible(xmin, xmax, snapshot) {
                    Some(Ok(view.get_i64(col_idx)))
                } else {
                    Some(Err((xmin, xmax)))
                }
            })?;
            drop(vis);

            match fast_res {
                Some(Some(Ok(val))) => return Ok(val),
                Some(Some(Err(invis_ver))) => {
                    if let Some(old_bytes) = self
                        .version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                    {
                        let view = RowView::new(&old_bytes, &entry.schema)?;
                        return Ok(view.get_i64(col_idx));
                    }
                    if last_invis == Some(invis_ver) {
                        return Ok(None);
                    }
                    last_invis = Some(invis_ver);
                }
                None => {
                    if let Some(old_bytes) = self
                        .version_store
                        .find_visible(table_id, &key, snapshot, &self.txn_mgr)
                    {
                        let view = RowView::new(&old_bytes, &entry.schema)?;
                        return Ok(view.get_i64(col_idx));
                    }
                    return Ok(None);
                }
                Some(None) => return Ok(None),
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
        let _op = self.ops.enter();
        self.read_one_row(
            |snap| self.fast_get_i64_col_at_snapshot(table_id, pk, col_idx, snap),
            Option::is_none,
        )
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
                } else if vis.may_have_older_version(view.xmin(), snapshot) {
                    fallback_keys.push(k.to_vec());
                }
            }
            true
        })?;
        drop(vis);

        // Resolve only the rare keys concurrently modified after `snapshot.read_ts` via VersionStore!
        for k in fallback_keys {
            if let Some(old_bytes) =
                self.find_older_version(&entry, &k, snapshot)?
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
        let _op = self.ops.enter();
        let snap = self.txn_mgr.read_snapshot();
        self.scan_filter_sum_i64_at_snapshot(table_id, filter_col, min_exclusive, sum_col, &snap)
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
        self.create_scalar_index_with_pred(table_id, index_name, col_idx, None, false)
    }

    pub(crate) fn create_scalar_index_with_pred(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        col_idx: usize,
        predicate: Option<(String, dovetail_sql::Expr)>,
        unique: bool,
    ) -> Result<()> {
        let _exclusive = self.ops.exclusive_unless_nested();
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        let name = index_name.into();
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let idx = Arc::new(JsonIndex {
            name: name.clone(),
            json_col_idx: col_idx,
            kind: JsonIndexKind::ScalarBTree,
            tree,
            predicate: predicate.map(|(s, e)| (s, e, self.json_dict.clone())),
            unique,
            created_epoch: self.ddl_epoch.load(Ordering::Acquire) + 1,
            old_keys: Default::default(),
            key_changes: Default::default(),
        });
        self.backfill_json_index(&entry, &idx)?;
        if !entry.constraints.temporary {
            self.persist_index_entry(table_id, &idx)?;
        }
        entry.json_indexes.write().unwrap().insert(name, idx);
        self.bump_ddl_epoch();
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
        self.create_json_path_index_with_pred(
            table_id,
            index_name,
            json_col_idx,
            json_path,
            None,
            false,
        )
    }

    pub(crate) fn create_json_path_index_with_pred(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        json_col_idx: usize,
        json_path: &str,
        predicate: Option<(String, dovetail_sql::Expr)>,
        unique: bool,
    ) -> Result<()> {
        let _exclusive = self.ops.exclusive_unless_nested();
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
            predicate: predicate.map(|(s, e)| (s, e, self.json_dict.clone())),
            unique,
            created_epoch: self.ddl_epoch.load(Ordering::Acquire) + 1,
            old_keys: Default::default(),
            key_changes: Default::default(),
        });
        self.backfill_json_index(&entry, &idx)?;
        if !entry.constraints.temporary {
            self.persist_index_entry(table_id, &idx)?;
        }
        entry.json_indexes.write().unwrap().insert(name, idx);
        self.bump_ddl_epoch();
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
        self.create_json_gin_index_with_pred(table_id, index_name, json_col_idx, None)
    }

    pub(crate) fn create_json_gin_index_with_pred(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        json_col_idx: usize,
        predicate: Option<(String, dovetail_sql::Expr)>,
    ) -> Result<()> {
        let _exclusive = self.ops.exclusive_unless_nested();
        self.ensure_writable()?;
        let entry = self.get_table(table_id)?;
        let name = index_name.into();
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let idx = Arc::new(JsonIndex {
            name: name.clone(),
            json_col_idx,
            kind: JsonIndexKind::Gin,
            tree,
            predicate: predicate.map(|(s, e)| (s, e, self.json_dict.clone())),
            unique: false,
            created_epoch: self.ddl_epoch.load(Ordering::Acquire) + 1,
            old_keys: Default::default(),
            key_changes: Default::default(),
        });
        self.backfill_json_index(&entry, &idx)?;
        if !entry.constraints.temporary {
            self.persist_index_entry(table_id, &idx)?;
        }
        entry.json_indexes.write().unwrap().insert(name, idx);
        self.bump_ddl_epoch();
        Ok(())
    }

    /// Creates a persistent multi-column Composite B+Tree index (e.g. `CREATE INDEX idx ON t (a, b)`)
    /// supporting exact lookups on any leading column prefix (`a = ?`, `a = ? AND b = ?`).
    pub fn create_composite_index(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        col_indices: Vec<usize>,
    ) -> Result<()> {
        self.create_composite_index_with_pred(table_id, index_name, col_indices, None, false)
    }

    pub(crate) fn create_composite_index_with_pred(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        col_indices: Vec<usize>,
        predicate: Option<(String, dovetail_sql::Expr)>,
        unique: bool,
    ) -> Result<()> {
        let _exclusive = self.ops.exclusive_unless_nested();
        self.ensure_writable()?;
        if col_indices.is_empty() {
            return Err(DovetailError::InvalidSchema(
                "Composite index requires at least 1 column".into(),
            ));
        }
        let entry = self.get_table(table_id)?;
        let name = index_name.into();
        let tree = Arc::new(BTree::create(self.pool.clone())?);
        let first_col = col_indices[0];
        let idx = Arc::new(JsonIndex {
            name: name.clone(),
            json_col_idx: first_col,
            kind: JsonIndexKind::CompositeBTree { col_indices },
            tree,
            predicate: predicate.map(|(s, e)| (s, e, self.json_dict.clone())),
            unique,
            created_epoch: self.ddl_epoch.load(Ordering::Acquire) + 1,
            old_keys: Default::default(),
            key_changes: Default::default(),
        });
        self.backfill_json_index(&entry, &idx)?;
        if !entry.constraints.temporary {
            self.persist_index_entry(table_id, &idx)?;
        }
        entry.json_indexes.write().unwrap().insert(name, idx);
        self.bump_ddl_epoch();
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
        self.create_fts_index_with_pred(table_id, index_name, text_col_idx, None)
    }

    pub(crate) fn create_fts_index_with_pred(
        &self,
        table_id: TableId,
        index_name: impl Into<String>,
        text_col_idx: usize,
        predicate: Option<(String, dovetail_sql::Expr)>,
    ) -> Result<()> {
        let _exclusive = self.ops.exclusive_unless_nested();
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
            predicate: predicate.map(|(s, e)| (s, e, self.json_dict.clone())),
            unique: false,
            created_epoch: self.ddl_epoch.load(Ordering::Acquire) + 1,
            old_keys: Default::default(),
            key_changes: Default::default(),
        });
        self.backfill_json_index(&entry, &idx)?;
        if !entry.constraints.temporary {
            self.persist_index_entry(table_id, &idx)?;
        }
        entry.json_indexes.write().unwrap().insert(name, idx);
        self.bump_ddl_epoch();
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
        let _op = self.ops.enter();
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
        let snap = self.txn_mgr.read_snapshot();
        let matches = |row: &[u8]| -> Result<bool> {
            let text = RowView::new(row, &entry.schema)?.get_str(idx.json_col_idx);
            Ok(idx.row_matches_predicate(&entry.schema, row)?
                && text.is_some_and(|t| fts::fts_match_doc(t, query)))
        };
        let settled = self.settled_indexes(&snap);
        let mut needs_phrase_check = false;
        let mut scores: HashMap<i64, f64> = HashMap::new();
        let candidates = self.index_candidates(&entry, &idx, |keys| {
            let (scored, phrase) = keys.lookup_fts(query)?;
            needs_phrase_check |= phrase;
            let pks = scored.iter().map(|&(pk, _)| pk).collect();
            scores.extend(scored);
            Ok(pks)
        })?;
        let check_visibility = settled.is_none() || self.settled_indexes(&snap) != settled;
        let mut verified: Vec<(i64, f64)> = Vec::with_capacity(candidates.pks.len());
        for pk in candidates.pks {
            let changed = candidates.changed.contains(&pk);
            if !changed && !needs_phrase_check && !check_visibility {
                verified.push((pk, scores[&pk]));
                continue;
            }
            let Some(row) = self.row_bytes_at_snapshot(&entry, &encode_i64_key(pk), &snap)? else {
                continue;
            };
            if (changed || needs_phrase_check) && !matches(&row)? {
                continue;
            }
            let score = match scores.get(&pk) {
                Some(score) if !changed => *score,
                // The index has no score for an older version: rank it by its own text.
                _ => {
                    let text = RowView::new(&row, &entry.schema)?.get_str(idx.json_col_idx);
                    fts::fts_rank_doc(text.unwrap_or(""), query)
                }
            };
            verified.push((pk, score));
        }
        verified.sort_unstable_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
        Ok(verified)
    }

    fn persist_index_entry(&self, table_id: TableId, idx: &JsonIndex) -> Result<()> {
        if self.rewriting_tables.load(Ordering::Relaxed) && self.ops.is_exclusive_here() {
            return Ok(()); // Part of ALTER TABLE, whose final checkpoint writes the index.
        }
        let ik = json_index::index_catalog_key(table_id, &idx.name);
        let iv = json_index::encode_index_catalog_entry(table_id, idx);
        self.persist_catalog(&[], |catalog, lsn| {
            self.unbuilt_indexes.lock().unwrap().insert(ik.clone());
            catalog.insert(&unbuilt_index_key(&ik), &[1], lsn, true)?;
            catalog.insert(&ik, &iv, lsn, true)?;
            catalog.insert(&JSON_DICT_CATALOG_KEY, &self.json_dict.encode(), lsn, true)
        })
    }

    /// Removes an index from the in-memory catalog. The caller holds `checkpoint_lock`.
    fn delete_index_entry(&self, table_id: TableId, name: &str, lsn: u64) -> Result<()> {
        let ik = json_index::index_catalog_key(table_id, name);
        self.catalog_tree.delete(&ik, lsn)?;
        if self.unbuilt_indexes.lock().unwrap().remove(&ik) {
            self.catalog_tree.delete(&unbuilt_index_key(&ik), lsn)?;
        }
        Ok(())
    }

    /// Changes the catalog and makes the change durable, together with the empty root pages `new_roots`.
    fn persist_catalog(
        &self,
        new_roots: &[PageId],
        edit: impl FnOnce(&BTree, u64) -> Result<()>,
    ) -> Result<()> {
        let _guard = self.checkpoint_lock.lock().unwrap();
        self.persist_catalog_locked(new_roots, edit)
    }

    /// Writes only catalog pages, not table or index pages: those may hold uncommitted rows, and with
    /// a row-level WAL they must stay exactly as the last checkpoint left them. This works because the
    /// catalog refers to the roots of that checkpoint until the next one updates them.
    fn persist_catalog_locked(
        &self,
        new_roots: &[PageId],
        edit: impl FnOnce(&BTree, u64) -> Result<()>,
    ) -> Result<()> {
        if self.catalog_ahead.load(Ordering::Acquire) {
            self.checkpoint_inner()?;
            if self.catalog_ahead.load(Ordering::Acquire) {
                return Err(DovetailError::TxnAborted(
                    "Schema changes need a checkpoint after an earlier failure; \
                     retry when no write transaction is open"
                        .into(),
                ));
            }
        }
        edit(&self.catalog_tree, self.wal.current_lsn())?;
        let mut pages = self.catalog_tree.all_pages()?;
        pages.extend_from_slice(new_roots);
        let cat_root = self.catalog_tree.root_page_id();
        self.pool.flush_pages_with_meta(pages, |m| m.catalog_root_page = cat_root)
    }

    /// Runs `ALTER TABLE` / `TRUNCATE`: these rewrite rows outside the WAL and are made durable by the
    /// checkpoint at their end, which an open write transaction would prevent.
    pub(crate) fn rewrite_tables<R>(&self, rewrite: impl FnOnce() -> Result<R>) -> Result<R> {
        let _exclusive = self.ops.exclusive()?;
        let _guard = self.checkpoint_lock.lock().unwrap();
        if self.pool.has_active_write_txns() {
            return Err(DovetailError::TxnAborted(
                "ALTER TABLE and TRUNCATE cannot run while a transaction has uncommitted writes"
                    .into(),
            ));
        }
        // A change of names alone leaves no dirty page that would make the checkpoint write it.
        self.catalog_ahead.store(true, Ordering::Release);
        self.rewriting_tables.store(true, Ordering::Relaxed);
        let result = rewrite();
        self.rewriting_tables.store(false, Ordering::Relaxed);
        result
    }

    fn backfill_json_index(&self, entry: &TableEntry, idx: &JsonIndex) -> Result<()> {
        // An index follows the current version of each row, committed or not: writes update it at once,
        // and a rollback takes them back out.
        let lsn = self.wal.current_lsn();
        idx.backfill_streaming(&entry.tree, &entry.schema, |_, xmax| xmax == 0, false, lsn)?;
        if idx.unique {
            self.lock_uncommitted_unique_keys(entry, idx)?;
        }
        Ok(())
    }

    /// Locks the keys of a new unique index that rows get back if the transactions that are changing
    /// them now are rolled back. Fails if another row has such a key.
    fn lock_uncommitted_unique_keys(&self, entry: &TableEntry, idx: &JsonIndex) -> Result<()> {
        let table_id = entry.schema.table_id;
        let mut restorable: HashMap<Vec<u8>, ([u8; 8], dovetail_common::TxnId)> = HashMap::new();
        for (pk, txn_id, row) in self.version_store.uncommitted_changes(table_id, &self.txn_mgr) {
            let Some(unique_key) = idx.unique_key(&entry.schema, &row)? else {
                continue;
            };
            if idx.other_row_with(&unique_key, &pk)?.is_some()
                || restorable.insert(unique_key, (pk, txn_id)).is_some_and(|(other, _)| other != pk)
            {
                return Err(DovetailError::TxnAborted(
                    "Cannot create a unique index: rows would have the same key if an open transaction \
                     were rolled back; commit it first"
                        .into(),
                ));
            }
        }
        for (unique_key, (_, txn_id)) in restorable {
            let lock = idx.unique_key_lock(&unique_key);
            self.lock_mgr.lock_for(table_id | UNIQUE_KEY_LOCKS, lock, txn_id)?;
        }
        Ok(())
    }

    /// O(log N) lookup using a JSON Path Expression B+Tree index for `doc->>'$.path' = target`.
    pub fn query_json_path_eq_str(
        &self,
        table_id: TableId,
        index_name: &str,
        target: &str,
    ) -> Result<Vec<i64>> {
        let _op = self.ops.enter();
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
        if json_index::may_be_json_container(target) {
            // Objects and arrays are not in the index.
            let JsonIndexKind::PathExpression { compiled_path, .. } = &idx.kind else {
                return Ok(Vec::new());
            };
            let mut pks = Vec::new();
            let snap = self.txn_mgr.read_snapshot();
            self.scan_visible_rows(&entry, &snap, |k, view| {
                let text = view
                    .get_bytes(idx.json_col_idx)
                    .and_then(|djb| DjbRef::new(djb).ok())
                    .and_then(|doc| doc.extract_compiled_path(compiled_path))
                    .and_then(|value| value.to_pg_text(&self.json_dict));
                if text.as_deref() == Some(target) {
                    if let Ok(pk) = <[u8; 8]>::try_from(k) {
                        pks.push(decode_i64_key(&pk));
                    }
                }
            })?;
            return Ok(pks);
        }
        self.checked_index_lookup(
            &entry,
            &idx,
            |row| idx.row_matches_expr_str(&entry.schema, row, target),
            |keys| keys.lookup_expr_str(target),
        )
    }

    /// O(log N) GIN Inverted Path Index query for PostgreSQL `@>` containment with exact MVCC recheck.
    pub fn query_json_contains_gin(
        &self,
        table_id: TableId,
        index_name: &str,
        probe_json: &str,
    ) -> Result<Vec<i64>> {
        let _op = self.ops.enter();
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
        // Candidates only share tokens with the probe, so every row is checked.
        let snap = self.txn_mgr.read_snapshot();
        let matches = |row: &[u8]| -> Result<bool> {
            Ok(idx.row_matches_predicate(&entry.schema, row)?
                && json_index::verify_contains_on_row(row, &entry.schema, idx.json_col_idx, probe))
        };
        let candidates = self.unchecked_candidates(&entry, &idx, &snap, |keys| {
            keys.lookup_gin_contains_candidates(probe)
        })?;
        let mut verified = Vec::with_capacity(candidates.len());
        for pk in candidates {
            if let Some(row) = self.row_bytes_at_snapshot(&entry, &encode_i64_key(pk), &snap)? {
                if matches(&row)? {
                    verified.push(pk);
                }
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
        let _op = self.ops.enter();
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
        self.checked_index_lookup(
            &entry,
            &idx,
            |row| idx.row_matches_gin_key(&entry.schema, row, key, &self.json_dict),
            |keys| keys.lookup_gin_key_exists(key, &self.json_dict),
        )
    }

    /// Index lookup returning exactly the rows whose committed version satisfies `matches`.
    fn checked_index_lookup(
        &self,
        entry: &TableEntry,
        index: &JsonIndex,
        matches: impl Fn(&[u8]) -> Result<bool>,
        mut lookup: impl FnMut(IndexKeys<'_>) -> Result<Vec<i64>>,
    ) -> Result<Vec<i64>> {
        let snap = self.txn_mgr.read_snapshot();
        if let Some(settled) = self.settled_indexes(&snap) {
            let pks = lookup(index.current_keys())?;
            if self.settled_indexes(&snap) == Some(settled) {
                return Ok(pks);
            }
        }
        let mut verified = Vec::new();
        for pk in self.unchecked_candidates(entry, index, &snap, lookup)? {
            if let Some(row) = self.row_bytes_at_snapshot(entry, &encode_i64_key(pk), &snap)? {
                if matches(&row)? {
                    verified.push(pk);
                }
            }
        }
        Ok(verified)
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
        let _op = self.ops.enter();
        let entry = self.get_table(table_id)?;
        let Some(compiled) = compile_json_path(json_path, &self.json_dict) else {
            return Ok(0);
        };
        let snap = self.txn_mgr.read_snapshot();
        let mut count = 0u64;

        self.scan_visible_rows(&entry, &snap, |_k, view| {
            if let Some(djb_bytes) = view.get_bytes(json_col_idx) {
                if let Ok(doc) = DjbRef::new(djb_bytes) {
                    if let Some(val) = doc.extract_compiled_path(&compiled) {
                        if val.as_str() == Some(target)
                            || (val.as_str().is_none()
                                && val.to_pg_text(&self.json_dict).as_deref() == Some(target))
                        {
                            count += 1;
                        }
                    }
                }
            }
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
        let _op = self.ops.enter();
        let entry = self.get_table(table_id)?;
        let probe_bytes = parse_json_to_djb(probe_json, &self.json_dict)?;
        let probe = DjbRef::new(&probe_bytes)?;
        let snap = self.txn_mgr.read_snapshot();
        let mut count = 0u64;

        self.scan_visible_rows(&entry, &snap, |_k, view| {
            if let Some(djb_bytes) = view.get_bytes(json_col_idx) {
                if let Ok(doc) = DjbRef::new(djb_bytes) {
                    if op_contains(doc, probe) {
                        count += 1;
                    }
                }
            }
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
                let dict_bytes = self.json_dict.encode();
                self.persist_catalog_locked(&[], |catalog, lsn| {
                    catalog.insert(&JSON_DICT_CATALOG_KEY, &dict_bytes, lsn, true)
                })?;
                self.persisted_dict_len.store(cur_len, Ordering::Release);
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
            if self.version_store.is_empty() {
                self.clear_old_index_keys();
            }
        }
    }

    /// Skips what is locked: a later call or lookup clears it.
    fn clear_old_index_keys(&self) {
        let Ok(tables) = self.tables_by_id.try_read() else {
            return;
        };
        for entry in tables.values() {
            if let Ok(indexes) = entry.json_indexes.try_read() {
                indexes.values().for_each(|index| index.old_keys.clear());
            }
        }
    }

    /// Opportunistically triggers an automatic checkpoint when WAL bytes exceed `wal_checkpoint_threshold_bytes`.
    pub(crate) fn maybe_auto_checkpoint(&self) {
        let due = || self.wal.wal_bytes() >= self.auto_checkpoint_threshold;
        if self.auto_checkpoint_threshold == 0 || !due() {
            return;
        }
        let Ok(_guard) = self.checkpoint_lock.try_lock() else {
            return;
        };
        let mut next = self.next_auto_checkpoint.lock().unwrap();
        let too_early = next.is_some_and(|t| std::time::Instant::now() < t);
        if !due() || (too_early && self.pool.has_active_write_txns()) {
            return;
        }
        let _ = self.checkpoint_between_writers();
        *next = due().then(|| std::time::Instant::now() + CHECKPOINT_RETRY);
    }

    /// Checkpoints as soon as no transaction has written anything uncommitted. With several clients such
    /// a moment may never come by itself, so new write transactions wait for a short time.
    ///
    /// Does nothing if a transaction stays open for longer. The caller holds `checkpoint_lock`.
    fn checkpoint_between_writers(&self) -> Result<()> {
        struct Pause<'a>(&'a Database);
        impl Drop for Pause<'_> {
            fn drop(&mut self) {
                let _lock = self.0.pause_lock.lock().unwrap_or_else(|e| e.into_inner());
                self.0.writers_paused.store(false, Ordering::SeqCst);
                self.0.pause_ended.notify_all();
            }
        }
        if !self.pool.has_active_write_txns() {
            let before = self.checkpoints_completed.load(Ordering::Acquire);
            self.checkpoint_inner()?;
            if self.checkpoints_completed.load(Ordering::Acquire) != before {
                return Ok(());
            }
        }
        self.writers_paused.store(true, Ordering::SeqCst);
        let _pause = Pause(self);
        let end = std::time::Instant::now() + WRITER_PAUSE;
        loop {
            if !self.pool.has_active_write_txns() {
                // A transaction that did not see the pause may still begin before the checkpoint.
                let before = self.checkpoints_completed.load(Ordering::Acquire);
                self.checkpoint_inner()?;
                if self.checkpoints_completed.load(Ordering::Acquire) != before {
                    return Ok(());
                }
            }
            if std::time::Instant::now() >= end {
                return Ok(());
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
        let _guard = self.checkpoint_lock.lock().unwrap();

        // If another explicit transaction is currently active, run non-disruptive online leaf cleanup.
        if self.txn_mgr.has_active_txns() {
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
            return Ok(total_reclaimed);
        }

        // Full physical compaction: rebuild cleanly into a deterministic sibling file `<db>.dtvacuum`,
        // fsync it, write CRC-verified `<db>.dtvacuum.ready` marker BEFORE touching live `.dtdb`,
        // then replace `.dtdb` in-place, truncate `.dtwal`, and remove the marker + staging file!
        let old_pages = self.pager.meta_snapshot().page_count as usize;
        let tmp_path = vacuum_stage_path_for(self.pager.path());
        let ready_path = vacuum_ready_path_for(self.pager.path());
        let _ = std::fs::remove_file(&ready_path);
        for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill"] {
            let _ = std::fs::remove_file(format!("{}{}", tmp_path.display(), s));
        }

        // Preserve any TEMP tables across physical swap
        let temp_tables: Vec<(TableId, String, Arc<TableEntry>)> = self
            .tables_by_id
            .read()
            .unwrap()
            .iter()
            .filter(|(_, e)| e.constraints.temporary)
            .map(|(&tid, e)| (tid, e.schema.name.clone(), e.clone()))
            .collect();

        // If there are TEMP tables, stay on safe in-place leaf vacuum so temp pages remain valid.
        if !temp_tables.is_empty() {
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
            }
            self.checkpoint_inner()?;
            return Ok(total_reclaimed);
        }

        let compacted = match self.vacuum_into_inner(&tmp_path, true) {
            Ok((_, file)) => file,
            Err(e) => {
                let _ = std::fs::remove_file(&ready_path);
                for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill"] {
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

            // Reload table entries & secondary indexes from the newly compacted catalog B+Tree!
            let mut new_by_id: HashMap<TableId, Arc<TableEntry>> = HashMap::new();
            let mut new_by_name: HashMap<String, TableId> = HashMap::new();
            let mut persisted_indexes: Vec<json_index::PersistedIndexMeta> = Vec::new();
            self.catalog_tree.scan_range(None, None, |k, v| {
                if k == JSON_DICT_CATALOG_KEY
                    || k.starts_with(&UNBUILT_INDEX_CATALOG_PREFIX)
                    || k.starts_with(&VIEW_CATALOG_PREFIX)
                    || k.starts_with(&TRIGGER_CATALOG_PREFIX)
                {
                    return true;
                }
                if k.starts_with(&json_index::INDEX_CATALOG_PREFIX) {
                    if let Ok(im) = json_index::decode_index_catalog_entry(v) {
                        persisted_indexes.push(im);
                    }
                    return true;
                }
                if let Ok((schema, root_id, constraints)) = decode_catalog_entry(v) {
                    let tid = schema.table_id;
                    let tname = schema.name.clone();
                    let tree = Arc::new(BTree::open(self.pool.clone(), root_id));
                    let entry = Arc::new(TableEntry {
                        schema: Arc::new(schema),
                        tree,
                        json_indexes: RwLock::new(HashMap::new()),
                        constraints,
                        compiled_checks: std::sync::OnceLock::new(),
                        has_triggers: std::sync::atomic::AtomicBool::new(false),
                    });
                    new_by_id.insert(tid, entry);
                    new_by_name.insert(tname, tid);
                }
                true
            })?;

            {
                let trgs = self.triggers.read().unwrap();
                for trig in trgs.values() {
                    if let Some(&tid) = new_by_name.get(&trig.table_name.to_ascii_lowercase()) {
                        if let Some(te) = new_by_id.get(&tid) {
                            te.has_triggers.store(true, Ordering::Release);
                        }
                    }
                }
            }

            for imeta in persisted_indexes {
                if let Some(entry) = new_by_id.get(&imeta.table_id) {
                    let kind = match imeta.kind_tag {
                        1 => JsonIndexKind::ScalarBTree,
                        json_index::PATH_INDEX_TAG => {
                            let compiled_path = json_index::compile_or_intern_json_path(
                                &imeta.path_str,
                                &self.json_dict,
                            );
                            JsonIndexKind::PathExpression {
                                path_str: imeta.path_str,
                                compiled_path,
                            }
                        }
                        3 => JsonIndexKind::Gin,
                        4 => JsonIndexKind::Fts,
                        5 => {
                            let col_indices: Vec<usize> = imeta
                                .path_str
                                .split(',')
                                .filter_map(|s| s.trim().parse::<usize>().ok())
                                .collect();
                            if col_indices.is_empty() {
                                continue;
                            }
                            JsonIndexKind::CompositeBTree { col_indices }
                        }
                        _ => continue,
                    };
                    let predicate = imeta.predicate_sql.and_then(|ps| {
                        dovetail_sql::parse_expr_sql(&ps)
                            .ok()
                            .map(|ast| (ps, ast, self.json_dict.clone()))
                    });
                    let idx = Arc::new(JsonIndex {
                        name: imeta.name.clone(),
                        json_col_idx: imeta.col_idx,
                        kind,
                        tree: Arc::new(BTree::open(self.pool.clone(), imeta.root_page_id)),
                        predicate,
                        // Files of early versions do not mark the indexes of UNIQUE constraints.
                        unique: imeta.unique || imeta.name.starts_with("__unique_"),
                        created_epoch: 0,
                        old_keys: Default::default(),
                        key_changes: Default::default(),
                    });
                    entry.json_indexes.write().unwrap().insert(imeta.name, idx);
                }
            }

            *self.tables_by_id.write().unwrap() = new_by_id;
            *self.table_ids_by_name.write().unwrap() = new_by_name;
            self.ddl_epoch.fetch_add(1, Ordering::Release);
            self.unbuilt_indexes.lock().unwrap().clear();
            self.catalog_ahead.store(false, Ordering::Release);
            self.wal.reset_and_truncate(new_meta.checkpoint_lsn)?;
            new_meta.page_count as usize
        };

        // Remove ready marker FIRST so a crash during cleanup never triggers a stale replay.
        let _ = std::fs::remove_file(&ready_path);
        for s in ["", ".dtwal", ".dtdwb", ".lock", ".dtspill"] {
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
        };
        let backup = Database::open(target, backup_opts)?;
        let backup_res: Result<(u64, std::fs::File)> = (|| {
            // 1. Copy JsonKeyDict in exact KeyId order so all DJB JSONB & ARRAY bytes remain bit-for-bit valid!
            for k in self.json_dict.all_keys_in_order() {
                backup.json_dict.intern(&k);
            }
            backup.flush_json_dict_if_dirty()?;

            // 2. Copy all non-temporary tables (sorted by table_id) + rows at `&snap` + secondary indexes
            let mut tables: Vec<Arc<TableEntry>> = self
                .all_tables()
                .into_iter()
                .filter(|e| !e.constraints.temporary)
                .collect();
            tables.sort_by_key(|e| e.schema.table_id);

            let mut freeze_scratch: Vec<u8> = Vec::with_capacity(256);

            let mut total_rows = 0u64;
            for entry in &tables {
                let src_tid = entry.schema.table_id;
                // Keep table ids: callers and waiting statements may still refer to them.
                backup.pager.update_meta(|m| m.next_table_id = src_tid)?;
                let dst_tid = backup.create_table_full(
                    entry.schema.name.clone(),
                    entry.schema.columns.clone(),
                    entry.schema.primary_key_col,
                    entry.constraints.auto_inc_col,
                    entry.constraints.defaults.clone(),
                    entry.constraints.unique_cols.clone(),
                    entry.constraints.unique_groups.clone(),
                    entry.constraints.check_exprs.clone(),
                    entry.constraints.foreign_keys.clone(),
                    entry.constraints.synthetic_pk,
                    false,
                    entry.constraints.pg_col_oids.clone(),
                )?;
                let dst_entry = backup.get_table(dst_tid)?;

                // Zero-decode, zero-temp-WAL raw byte streaming into `dst_entry.tree` in bounded chunks
                // (<= 4,096 rows AND <= 2 MiB), stamping frozen `xmin = freeze_txn_id, xmax = 0`.
                const VACUUM_CHUNK_ROWS: usize = 4096;
                const VACUUM_CHUNK_BYTES: usize = 2 * 1024 * 1024;
                let mut row_cnt = 0u64;
                let mut raw_arena: Vec<u8> = Vec::with_capacity(256 * 1024);
                let mut raw_ranges: Vec<([u8; 8], u32, u32)> = Vec::with_capacity(256);
                let mut fallback_keys: Vec<Vec<u8>> = Vec::new();
                let mut flush_err: Option<DovetailError> = None;

                let flush_raw = |arena: &mut Vec<u8>, ranges: &mut Vec<([u8; 8], u32, u32)>| -> Result<()> {
                    if ranges.is_empty() {
                        return Ok(());
                    }
                    let buf = arena.as_slice();
                    dst_entry.tree.insert_batch(
                        ranges
                            .iter()
                            .map(|(k, s, e)| (k.as_slice(), &buf[*s as usize..*e as usize])),
                        1,
                        true,
                    )?;
                    ranges.clear();
                    arena.clear();
                    Ok(())
                };

                {
                    let vis = self.txn_mgr.visibility_guard();
                    entry.tree.scan_range(None, None, |k, bytes| {
                        if k.len() != 8 {
                            return true;
                        }
                        let Some((xmin, xmax)) = row_xmin_xmax(bytes) else {
                            return true;
                        };
                        if vis.is_visible(xmin, xmax, &snap) {
                            let mut kb = [0u8; 8];
                            kb.copy_from_slice(k);
                            rewrite_row_mvcc(bytes, 0, 0, &mut freeze_scratch);
                            let s = raw_arena.len() as u32;
                            raw_arena.extend_from_slice(&freeze_scratch);
                            let e = raw_arena.len() as u32;
                            raw_ranges.push((kb, s, e));
                            row_cnt += 1;
                            if raw_ranges.len() >= VACUUM_CHUNK_ROWS
                                || raw_arena.len() >= VACUUM_CHUNK_BYTES
                            {
                                if let Err(err) = flush_raw(&mut raw_arena, &mut raw_ranges) {
                                    flush_err = Some(err);
                                    return false;
                                }
                            }
                        } else if vis.may_have_older_version(xmin, &snap) {
                            fallback_keys.push(k.to_vec());
                        }
                        true
                    })?;
                }
                if let Some(e) = flush_err {
                    return Err(e);
                }
                flush_raw(&mut raw_arena, &mut raw_ranges)?;

                for fk in fallback_keys {
                    if fk.len() == 8 {
                        if let Some(old_bytes) =
                            self.find_older_version(&entry, &fk, &snap)?
                        {
                            if row_xmin_xmax(&old_bytes).is_some() {
                                let mut kb = [0u8; 8];
                                kb.copy_from_slice(&fk);
                                rewrite_row_mvcc(&old_bytes, 0, 0, &mut freeze_scratch);
                                let s = raw_arena.len() as u32;
                                raw_arena.extend_from_slice(&freeze_scratch);
                                let e = raw_arena.len() as u32;
                                raw_ranges.push((kb, s, e));
                                row_cnt += 1;
                                if raw_ranges.len() >= VACUUM_CHUNK_ROWS
                                    || raw_arena.len() >= VACUUM_CHUNK_BYTES
                                {
                                    flush_raw(&mut raw_arena, &mut raw_ranges)?;
                                }
                            }
                        }
                    }
                }
                flush_raw(&mut raw_arena, &mut raw_ranges)?;
                total_rows += row_cnt;

                // Preserve exact SERIAL / synthetic_pk counter and row stats
                let next_ai = entry.constraints.next_auto_inc.load(Ordering::Acquire);
                dst_entry
                    .constraints
                    .next_auto_inc
                    .store(next_ai, Ordering::Release);
                dst_entry
                    .constraints
                    .stats_row_count
                    .store(row_cnt, Ordering::Release);

                // Backfill any auto-created __unique_* indexes on `dst_entry` since we bulk-loaded raw rows!
                let auto_idxs: Vec<Arc<JsonIndex>> = dst_entry
                    .json_indexes
                    .read()
                    .unwrap()
                    .values()
                    .cloned()
                    .collect();
                for aidx in auto_idxs {
                    backup.backfill_json_index(&dst_entry, &aidx)?;
                }

                // Recreate all user-defined secondary indexes (skipping auto-created __unique_* indexes)
                let src_idxs: Vec<Arc<JsonIndex>> = entry
                    .json_indexes
                    .read()
                    .unwrap()
                    .values()
                    .cloned()
                    .collect();
                for idx in src_idxs {
                    if dst_entry
                        .json_indexes
                        .read()
                        .unwrap()
                        .contains_key(&idx.name)
                    {
                        continue;
                    }
                    let pred = idx
                        .predicate
                        .as_ref()
                        .map(|(ps, ast, _)| (ps.clone(), ast.clone()));
                    match &idx.kind {
                        JsonIndexKind::ScalarBTree => {
                            backup.create_scalar_index_with_pred(
                                dst_tid,
                                idx.name.clone(),
                                idx.json_col_idx,
                                pred,
                                idx.unique,
                            )?;
                        }
                        JsonIndexKind::CompositeBTree { col_indices } => {
                            backup.create_composite_index_with_pred(
                                dst_tid,
                                idx.name.clone(),
                                col_indices.clone(),
                                pred,
                                idx.unique,
                            )?;
                        }
                        JsonIndexKind::PathExpression { path_str, .. } => {
                            backup.create_json_path_index_with_pred(
                                dst_tid,
                                idx.name.clone(),
                                idx.json_col_idx,
                                path_str,
                                pred,
                                idx.unique,
                            )?;
                        }
                        JsonIndexKind::Gin => {
                            backup.create_json_gin_index_with_pred(
                                dst_tid,
                                idx.name.clone(),
                                idx.json_col_idx,
                                pred,
                            )?;
                        }
                        JsonIndexKind::Fts => {
                            backup.create_fts_index_with_pred(
                                dst_tid,
                                idx.name.clone(),
                                idx.json_col_idx,
                                pred,
                            )?;
                        }
                    }
                }
            }

            let next_table_id = self.pager.meta_snapshot().next_table_id;
            backup.pager.update_meta(|m| m.next_table_id = next_table_id)?;

            // 3. Copy all persisted VIEWs and TRIGGERs from catalog
            let mut persisted_views: Vec<(String, String)> = Vec::new();
            let mut persisted_triggers: Vec<String> = Vec::new();
            self.catalog_tree.scan_range(None, None, |k, v| {
                if k.starts_with(&VIEW_CATALOG_PREFIX) {
                    if let (Ok(vn), Ok(sql_s)) =
                        (std::str::from_utf8(&k[2..]), std::str::from_utf8(v))
                    {
                        persisted_views.push((vn.to_owned(), sql_s.to_owned()));
                    }
                } else if k.starts_with(&TRIGGER_CATALOG_PREFIX) {
                    if let Ok(sql_s) = std::str::from_utf8(v) {
                        persisted_triggers.push(sql_s.to_owned());
                    }
                }
                true
            })?;

            for (vname, sql_s) in persisted_views {
                if let Ok(dovetail_sql::Statement::CreateView { query, .. }) =
                    dovetail_sql::parse_sql(&sql_s)
                {
                    backup.create_view(&vname, true, *query, Some(&sql_s))?;
                }
            }
            for sql_s in persisted_triggers {
                if let Ok(dovetail_sql::Statement::CreateTrigger(ct)) =
                    dovetail_sql::parse_sql(&sql_s)
                {
                    backup.create_trigger(&ct, Some(&sql_s))?;
                }
            }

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
        let _guard = self.checkpoint_lock.lock().unwrap();
        self.checkpoint_between_writers()
    }

    #[inline]
    fn is_clean_for_checkpoint(&self) -> bool {
        !self.catalog_ahead.load(Ordering::Acquire)
            && !self.pool.has_dirty_pages()
            && !self.pool.has_deferred_frees()
            && self.wal.wal_bytes() == 0
            && self.json_dict.len() == self.persisted_dict_len.load(Ordering::Acquire)
            && self.pager.meta_snapshot().checkpoint_lsn >= self.wal.current_lsn()
    }

    fn checkpoint_inner(&self) -> Result<()> {
        struct CkptFlagGuard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for CkptFlagGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let t_ckpt = std::time::Instant::now();
        self.checkpoint_in_progress.store(true, Ordering::Release);
        let _ckpt_flag_guard = CkptFlagGuard(&self.checkpoint_in_progress);

        // Fast-path O(1) no-op on a 100% clean database (zero dirty pages, empty WAL, up-to-date
        // checkpoint_lsn, no deferred frees, no unpersisted JSON dict keys). Avoids dirtying
        // catalog pages and paying a multi-second full `.dtdb` fsync on clean shutdown/reopen!
        if self.is_clean_for_checkpoint() {
            let _gate = self.checkpoint_gate.write().unwrap();
            if self.is_clean_for_checkpoint() {
                self.last_checkpoint_us
                    .store(t_ckpt.elapsed().as_micros() as u64, Ordering::Release);
                self.checkpoints_completed.fetch_add(1, Ordering::AcqRel);
                return Ok(());
            }
        }

        // Atomic Checkpoint under `checkpoint_gate.write()`:
        // Logical row-level WAL requires `.dtdb` on disk to transition ONLY between complete,
        // structurally consistent B+Tree snapshots (catalog + all table/index pages + MetaHeader
        // flushed together through `.dtdwb` in one atomic `.dtdb` fsync). Never flush fuzzy/partial
        // pages outside `checkpoint_gate.write()` or while an active explicit write transaction
        // holds uncommitted dirty B+Tree splits (strict NO-STEAL).
        let _gate = self.checkpoint_gate.write().unwrap();

        if self.pool.has_active_write_txns() {
            return Ok(());
        }
        let ckpt_lsn = self.wal.current_lsn();
        self.catalog_ahead.store(true, Ordering::Release);
        for ik in self.unbuilt_indexes.lock().unwrap().iter() {
            self.catalog_tree.delete(&unbuilt_index_key(ik), ckpt_lsn)?;
        }
        let tables = self.tables_by_id.read().unwrap();
        for entry in tables.values() {
            if entry.constraints.temporary {
                continue;
            }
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

        let cur_dict_len = self.json_dict.len();
        if cur_dict_len != self.persisted_dict_len.load(Ordering::Acquire) {
            let dict_bytes = self.json_dict.encode();
            self.catalog_tree
                .insert(&JSON_DICT_CATALOG_KEY, &dict_bytes, ckpt_lsn, true)?;
            self.persisted_dict_len
                .store(cur_dict_len, Ordering::Release);
        }

        let cat_root = self.catalog_tree.root_page_id();
        let next_txn = self.txn_mgr.next_txn_id_hint();
        // Flush ALL committed dirty + spilled pages + alternating A/B MetaHeader slot atomically with ONE `.dtdb` fsync!
        self.pool.flush_all_with_meta(|m| {
            m.catalog_root_page = cat_root;
            m.checkpoint_lsn = ckpt_lsn;
            m.next_txn_id = next_txn;
        })?;
        self.unbuilt_indexes.lock().unwrap().clear();
        self.catalog_ahead.store(false, Ordering::Release);
        let _ = self.pool.reclaim_deferred_frees()?;
        dovetail_common::failpoint::check("ckpt_after_data_before_wal_reset");
        self.wal.reset_after_checkpoint(ckpt_lsn)?;
        let _ = self
            .version_store
            .gc(self.txn_mgr.oldest_needed_ts(), &self.txn_mgr);
        let _ = self.txn_mgr.prune_committed();
        self.last_checkpoint_us
            .store(t_ckpt.elapsed().as_micros() as u64, Ordering::Release);
        self.checkpoints_completed.fetch_add(1, Ordering::AcqRel);
        Ok(())
    }

    fn flush_fresh_compacted(&self) -> Result<()> {
        let ckpt_lsn = self.wal.current_lsn();
        self.catalog_ahead.store(true, Ordering::Release);
        for ik in self.unbuilt_indexes.lock().unwrap().iter() {
            self.catalog_tree.delete(&unbuilt_index_key(ik), ckpt_lsn)?;
        }
        let tables = self.tables_by_id.read().unwrap();
        for entry in tables.values() {
            if entry.constraints.temporary {
                continue;
            }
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
        self.pool.flush_all_direct_with_meta(true, |m| {
            m.catalog_root_page = cat_root;
            m.checkpoint_lsn = ckpt_lsn;
            m.next_txn_id = next_txn;
        })?;
        self.unbuilt_indexes.lock().unwrap().clear();
        self.catalog_ahead.store(false, Ordering::Release);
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
        let mut tables: Vec<Arc<TableEntry>> = self
            .all_tables()
            .into_iter()
            .filter(|e| !e.constraints.temporary)
            .collect();
        tables.sort_by(|a, b| a.schema.name.cmp(&b.schema.name));

        let compare_indexes = exclusive.is_some() || self.ops.is_exclusive_here();
        // A connection adds its GIN and full-text entries only when it commits or needs them itself.
        let entries_pending = self.pool.has_active_write_txns();

        for entry in tables {
            let tlabel = format!("table '{}'", entry.schema.name);
            let tree_errs =
                entry
                    .tree
                    .verify_integrity_with_owned(&tlabel, !quick, &mut global_owned);
            let tree_ok = tree_errs.is_empty();
            errors.extend(tree_errs);

            let mut idxs: Vec<Arc<JsonIndex>> = entry
                .json_indexes
                .read()
                .unwrap()
                .values()
                .cloned()
                .collect();
            idxs.sort_by(|a, b| a.name.cmp(&b.name));

            // Entries that each index should have. An index follows the newest version of each row, whether
            // or not it is committed.
            let mut expected: Vec<Option<EntrySet>> = Vec::with_capacity(idxs.len());
            for idx in &idxs {
                let columns = entry.schema.columns.len();
                let in_range = idx.json_col_idx < columns
                    && match &idx.kind {
                        JsonIndexKind::CompositeBTree { col_indices } => {
                            col_indices.iter().all(|&c| c < columns)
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

    /// Files written by earlier versions may have duplicates in a unique index. The check must name them,
    /// and the database must still open when it has to build the index again.
    /// A writer that waited for a checkpoint with its row locked made all others fail until the end.
    #[test]
    fn writers_wait_for_a_checkpoint_before_they_lock_rows() {
        use std::time::{Duration, Instant};
        let path = std::env::temp_dir().join(format!("dovetail_ckpt_locks_{}.dtdb", std::process::id()));
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)").unwrap();
        db.execute_sql("INSERT INTO t VALUES (1, 0), (2, 0)").unwrap();
        let statements = |i: usize| match i % 4 {
            0 => vec!["UPDATE t SET n = n + 1 WHERE id = 1"],
            1 => vec!["INSERT INTO t VALUES (1, 0) ON CONFLICT (id) DO UPDATE SET n = t.n + 1"],
            2 => vec!["BEGIN", "UPDATE t SET n = n + 1 WHERE id = 1", "COMMIT"],
            _ => vec!["DELETE FROM t WHERE id = 2", "INSERT INTO t VALUES (2, 0)"],
        };
        // What a slow checkpoint holds.
        let gate = db.checkpoint_gate.write().unwrap();
        db.checkpoint_in_progress.store(true, Ordering::Release);
        let during = std::sync::atomic::AtomicUsize::new(0);
        std::thread::scope(|scope| {
            for i in 0..8 {
                let (db, during) = (db.clone(), &during);
                scope.spawn(move || {
                    let end = Instant::now() + Duration::from_secs(20);
                    let mut c = Connection::new(db.clone());
                    loop {
                        let failed = statements(i).into_iter().find_map(|sql| c.execute_sql(sql).err());
                        let Some(e) = failed else { break };
                        if i % 4 == 3 && matches!(e, DovetailError::DuplicateKey) {
                            break; // the other one was faster
                        }
                        let _ = c.execute_sql("ROLLBACK");
                        if db.checkpoint_in_progress.load(Ordering::Acquire) {
                            during.fetch_add(1, Ordering::Relaxed);
                        }
                        assert!(Instant::now() < end, "{e}");
                        std::thread::sleep(Duration::from_millis(1));
                    }
                });
            }
            std::thread::sleep(Duration::from_millis(300));
            db.checkpoint_in_progress.store(false, Ordering::Release);
            drop(gate);
        });
        assert_eq!(during.load(Ordering::Relaxed), 0, "conflicts while the checkpoint ran");
        assert_eq!(db.execute_sql("SELECT n FROM t WHERE id = 1").unwrap().rows, [[Value::Int64(6)]]);
        drop(db);
        for suffix in ["", ".dtwal", ".dtdwb", ".dtspill", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
        }
    }

    #[test]
    fn integrity_check_reports_duplicates_in_unique_indexes() {
        let path = std::env::temp_dir().join(format!("dovetail_unique_dup_{}.dtdb", std::process::id()));
        let remove = || {
            for suffix in ["", ".dtwal", ".dtdwb", ".lock"] {
                let _ = std::fs::remove_file(format!("{}{}", path.display(), suffix));
            }
        };
        remove();
        let open = || Database::open(&path, DatabaseOptions::default()).unwrap();
        let expected = ["index 't.u': rows 1 and 2 have the same unique key"];
        {
            let db = open();
            db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v TEXT)").unwrap();
            db.execute_sql("INSERT INTO t VALUES (1, 'a'), (2, 'a'), (3, 'b')").unwrap();
            let entry = db.get_table(db.table_id("t").unwrap()).unwrap();
            assert!(db.execute_sql("CREATE UNIQUE INDEX u ON t (v)").is_err());
            let idx = Arc::new(JsonIndex {
                name: "u".into(),
                json_col_idx: 1,
                kind: JsonIndexKind::ScalarBTree,
                tree: Arc::new(BTree::create(db.pool.clone()).unwrap()),
                predicate: None,
                unique: true,
                created_epoch: 0,
                old_keys: Default::default(),
                key_changes: Default::default(),
            });
            idx.backfill_streaming(&entry.tree, &entry.schema, |_, xmax| xmax == 0, true, 0).unwrap();
            // Like an index created since the last checkpoint: it is built again after a crash.
            db.persist_index_entry(entry.schema.table_id, &idx).unwrap();
            entry.json_indexes.write().unwrap().insert("u".into(), idx);
            assert_eq!(db.verify_integrity(false), expected);
            // Closing does not write a checkpoint.
        }
        let db = open();
        assert_eq!(db.verify_integrity(false), expected);
        db.execute_sql("DELETE FROM t WHERE id = 2").unwrap();
        assert_eq!(db.verify_integrity(false), ["ok"]);
        assert!(db.execute_sql("INSERT INTO t VALUES (4, 'a')").is_err());
        drop(db);
        remove();
    }

    /// Regression: the check never looked into GIN and full-text indexes, compared only the number of
    /// entries of the others, and checked none of them while a transaction was open.
    #[test]
    fn integrity_check_compares_the_contents_of_every_index() {
        let path = std::env::temp_dir().join(format!("dovetail_integrity_{}.dtdb", std::process::id()));
        let remove = || {
            for ext in ["dtdb", "dtwal", "dtdwb", "dtspill", "lock"] {
                let _ = std::fs::remove_file(path.with_extension(ext));
            }
        };
        remove();
        let db = Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap());
        for sql in [
            "CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT, s TEXT, d JSONB)",
            "CREATE INDEX i_scalar ON t (n)",
            "CREATE INDEX i_composite ON t (n, s)",
            "CREATE INDEX i_partial ON t (s) WHERE n > 1",
            "CREATE INDEX i_path ON t ((d->>'$.a'))",
            "CREATE INDEX i_gin ON t USING gin (d)",
            "CREATE INDEX i_fts ON t USING fts (s)",
            "INSERT INTO t VALUES (1, 1, NULL, NULL), (2, 2, 'red fox', '{\"a\": 1}'), (3, 3, 'blue', '{\"a\": \"x\"}')",
        ] {
            db.execute_sql(sql).unwrap();
        }
        let mut open_txn = Connection::new(db.clone());
        open_txn.begin().unwrap();
        open_txn.execute_sql("UPDATE t SET s = '', n = 7 WHERE id = 1").unwrap();
        open_txn.execute_sql("INSERT INTO t VALUES (600, 5, 'red red', '[1, 2]')").unwrap();
        let check = || {
            let rows = db.execute_sql("PRAGMA integrity_check").unwrap().rows;
            rows.iter().map(|r| format!("{:?}", r[0])).collect::<Vec<_>>().join("; ")
        };
        assert_eq!(check(), "Text(\"ok\")", "uncommitted writes are not damage");

        let entry = db.get_table(db.table_id("t").unwrap()).unwrap();
        let row = |id| entry.tree.get(&encode_i64_key(id)).unwrap().unwrap();
        let indexes = entry.json_indexes.read().unwrap().clone();
        assert_eq!(indexes.len(), 6);
        // While writes are uncommitted, GIN and full-text entries may be missing legitimately.
        let (posting_lists, others): (Vec<_>, Vec<_>) = indexes
            .iter()
            .partition(|(_, idx)| matches!(idx.kind, JsonIndexKind::Gin | JsonIndexKind::Fts));
        assert_eq!((posting_lists.len(), others.len()), (2, 4));
        let mut open_txn = Some(open_txn);
        for (name, idx) in others.into_iter().chain(posting_lists) {
            if matches!(idx.kind, JsonIndexKind::Gin | JsonIndexKind::Fts) {
                if let Some(mut txn) = open_txn.take() {
                    txn.rollback().unwrap();
                }
            }
            let two = encode_i64_key(2);
            idx.unindex_row(&entry.schema, &two, &row(2), 0).unwrap();
            assert!(check().contains(name), "{name}: entry of a row is missing");
            // Same number of entries, but one has the key of another row.
            idx.index_row(&entry.schema, &two, &row(3), 0).unwrap();
            assert!(check().contains(name), "{name}: entry has the wrong key");
            idx.unindex_row(&entry.schema, &two, &row(3), 0).unwrap();
            idx.index_row(&entry.schema, &two, &row(2), 0).unwrap();
            assert_eq!(check(), "Text(\"ok\")", "{name} is repaired");
            idx.index_row(&entry.schema, &encode_i64_key(9), &row(3), 0).unwrap();
            assert!(check().contains(name), "{name}: entry of a row that does not exist");
            idx.unindex_row(&entry.schema, &encode_i64_key(9), &row(3), 0).unwrap();
        }
        drop((indexes, entry, open_txn, db));
        remove();
    }

    /// Regression: a checkpoint checks for active write transactions only once, so a transaction must
    /// not dirty its first page while one is running. Otherwise uncommitted rows reach `.dtdb` and
    /// committed rows sharing a page with them are skipped just before the WAL is reset.
    #[test]
    fn first_write_of_a_transaction_waits_for_a_running_checkpoint() {
        type Write = fn(&Arc<Database>, TableId);
        let writes: [(&str, Write); 5] = [
            ("Connection INSERT", |db, _| {
                let mut c = Connection::new(db.clone());
                c.begin().unwrap();
                c.execute_sql("INSERT INTO t VALUES (100, 1)").unwrap();
                c.commit().unwrap();
            }),
            ("Connection UPDATE", |db, _| {
                let mut c = Connection::new(db.clone());
                let update = db.prepare("UPDATE t SET v = $1 WHERE id = $2").unwrap();
                c.begin().unwrap();
                c.execute_prepared(&update, &[Value::Int64(7), Value::Int64(1)])
                    .unwrap();
                c.commit().unwrap();
            }),
            ("Connection DELETE", |db, _| {
                let mut c = Connection::new(db.clone());
                c.begin().unwrap();
                c.execute_sql("DELETE FROM t WHERE id = 2").unwrap();
                c.commit().unwrap();
            }),
            ("Transaction insert", |db, tid| {
                let mut t = db.begin_txn();
                t.put_row_i64(tid, 101, &[Value::Int64(101), Value::Int64(1)])
                    .unwrap();
                t.commit().unwrap();
            }),
            ("Transaction delete", |db, tid| {
                let mut t = db.begin_txn();
                assert!(t.delete_row_i64(tid, 3).unwrap());
                t.commit().unwrap();
            }),
        ];

        let db_path = std::env::temp_dir().join(format!(
            "dovetail_txn_vs_checkpoint_{}.dtdb",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(wal_path_for(&db_path));
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let cols = vec![
            ColumnDef::new("id", DataType::Int64, false),
            ColumnDef::new("v", DataType::Int64, false),
        ];
        let tid = db.create_table("t", cols, 0).unwrap();
        for i in 0..10i64 {
            db.insert_row_i64_strict(tid, i, &[Value::Int64(i), Value::Int64(0)])
                .unwrap();
        }

        let mut violations = Vec::new();
        for (name, write) in writes {
            db.checkpoint().unwrap();
            // Stand in for a checkpoint that has already checked for active transactions.
            let running_checkpoint = db.checkpoint_gate.write().unwrap();
            let writer = {
                let db = db.clone();
                std::thread::spawn(move || write(&db, tid))
            };
            std::thread::sleep(std::time::Duration::from_millis(150));
            let started = db.pool.has_active_write_txns();
            let dirtied = db.pool.has_dirty_pages();
            drop(running_checkpoint);
            writer.join().unwrap();
            if started || dirtied {
                violations.push(name);
            }
            assert!(!db.pool.has_active_write_txns());
        }

        assert!(violations.is_empty(), "wrote during a checkpoint: {violations:?}");
        let rows = db.execute_sql("SELECT id FROM t").unwrap().rows.len();
        assert_eq!(rows, 10); // +2 inserts, -2 deletes
        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(wal_path_for(&db_path));
    }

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

    #[test]
    fn grup4_upsert_returning_windows_recursive_views_savepoints_composite_fk() {
        let db_path = std::env::temp_dir().join("dovetail_grup4_parity.dtdb");
        let wal_path = wal_path_for(&db_path);
        let lock_path = db_path.with_extension("dtlock");
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);

        {
            let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());

            // 1. RETURNING on INSERT / UPDATE / DELETE + INSERT ... SELECT + ON CONFLICT (UPSERT)
            db.execute_sql(
                "CREATE TABLE accounts (
                    id SERIAL PRIMARY KEY,
                    email TEXT UNIQUE,
                    score BIGINT DEFAULT 0
                )",
            )
            .unwrap();

            let r_ins = db
                .execute_sql(
                    "INSERT INTO accounts (email, score)
                     VALUES ('alice@dt.io', 100), ('bob@dt.io', 50)
                     RETURNING id, email, score",
                )
                .unwrap();
            assert_eq!(r_ins.rows_affected, 2);
            assert_eq!(r_ins.columns, vec!["id", "email", "score"]);
            assert_eq!(
                r_ins.rows,
                vec![
                    vec![Value::Int64(1), Value::Text("alice@dt.io".into()), Value::Int64(100)],
                    vec![Value::Int64(2), Value::Text("bob@dt.io".into()), Value::Int64(50)],
                ]
            );

            // ON CONFLICT DO NOTHING (PK conflict + UNIQUE email conflict)
            let r_nothing = db
                .execute_sql(
                    "INSERT INTO accounts (id, email, score)
                     VALUES (1, 'dup@dt.io', 999), (99, 'bob@dt.io', 999), (3, 'carol@dt.io', 75)
                     ON CONFLICT DO NOTHING
                     RETURNING id, email",
                )
                .unwrap();
            assert_eq!(r_nothing.rows_affected, 1);
            assert_eq!(
                r_nothing.rows,
                vec![vec![Value::Int64(3), Value::Text("carol@dt.io".into())]]
            );

            // ON CONFLICT (email) DO UPDATE SET score = score + EXCLUDED.score RETURNING ...
            let r_upsert = db
                .execute_sql(
                    "INSERT INTO accounts (id, email, score)
                     VALUES (100, 'alice@dt.io', 40), (4, 'dave@dt.io', 20)
                     ON CONFLICT (email) DO UPDATE SET score = score + EXCLUDED.score
                     RETURNING id, email, score",
                )
                .unwrap();
            assert_eq!(r_upsert.rows_affected, 2);
            assert_eq!(
                r_upsert.rows,
                vec![
                    vec![Value::Int64(1), Value::Text("alice@dt.io".into()), Value::Int64(140)],
                    vec![Value::Int64(4), Value::Text("dave@dt.io".into()), Value::Int64(20)],
                ]
            );

            // UPDATE ... RETURNING & DELETE ... RETURNING
            let r_upd = db
                .execute_sql("UPDATE accounts SET score = score + 10 WHERE id = 2 RETURNING id, score")
                .unwrap();
            assert_eq!(r_upd.rows, vec![vec![Value::Int64(2), Value::Int64(60)]]);

            let r_del = db
                .execute_sql("DELETE FROM accounts WHERE id = 4 RETURNING id, email")
                .unwrap();
            assert_eq!(
                r_del.rows,
                vec![vec![Value::Int64(4), Value::Text("dave@dt.io".into())]]
            );

            // INSERT INTO ... SELECT ...
            db.execute_sql("CREATE TABLE high_scorers (id BIGINT PRIMARY KEY, email TEXT, score BIGINT)")
                .unwrap();
            let r_isel = db
                .execute_sql(
                    "INSERT INTO high_scorers (id, email, score)
                     SELECT id, email, score FROM accounts WHERE score >= 70
                     RETURNING id, score",
                )
                .unwrap();
            assert_eq!(r_isel.rows_affected, 2);
            assert_eq!(r_isel.rows.len(), 2);

            // 2. Window Functions + Bonus Scalar Functions (NULLIF, TRIM, SUBSTR, REPLACE)
            db.execute_sql(
                "CREATE TABLE staff (
                    id BIGINT PRIMARY KEY,
                    name TEXT,
                    dept TEXT,
                    role TEXT,
                    salary BIGINT
                )",
            )
            .unwrap();
            db.execute_sql(
                "INSERT INTO staff VALUES
                 (1, '  Alice  ', 'eng', 'lead', 200),
                 (2, 'Bob', 'eng', 'senior', 150),
                 (3, 'Carol', 'eng', 'senior', 150),
                 (4, 'Dave', 'sales', 'lead', 180),
                 (5, 'Eve', 'sales', 'rep', 120)",
            )
            .unwrap();

            let win = db
                .execute_sql(
                    "SELECT id, dept, salary,
                            ROW_NUMBER() OVER (PARTITION BY dept ORDER BY salary DESC, id ASC) AS rn,
                            RANK() OVER (PARTITION BY dept ORDER BY salary DESC) AS rnk,
                            DENSE_RANK() OVER (PARTITION BY dept ORDER BY salary DESC) AS drnk,
                            LAG(salary, 1, 0) OVER (PARTITION BY dept ORDER BY salary DESC, id ASC) AS prev_sal,
                            LEAD(salary) OVER (PARTITION BY dept ORDER BY salary DESC, id ASC) AS next_sal,
                            SUM(salary) OVER (PARTITION BY dept ORDER BY salary DESC, id ASC) AS run_sum,
                            SUM(salary) OVER (PARTITION BY dept) AS dept_total,
                            salary - LAG(salary, 1, salary) OVER (PARTITION BY dept ORDER BY salary DESC, id ASC) AS diff
                     FROM staff
                     ORDER BY dept ASC, rn ASC",
                )
                .unwrap();
            assert_eq!(win.rows.len(), 5);
            // eng: Alice (200, rn=1, rnk=1, drnk=1, prev=0, next=150, run=200, tot=500, diff=0)
            assert_eq!(
                win.rows[0],
                vec![
                    Value::Int64(1),
                    Value::Text("eng".into()),
                    Value::Int64(200),
                    Value::Int64(1),
                    Value::Int64(1),
                    Value::Int64(1),
                    Value::Int64(0),
                    Value::Int64(150),
                    Value::Int64(200),
                    Value::Int64(500),
                    Value::Int64(0),
                ]
            );
            // eng: Bob (150, rn=2, rnk=2, drnk=2, prev=200, next=150, run=350, tot=500, diff=-50)
            assert_eq!(
                win.rows[1],
                vec![
                    Value::Int64(2),
                    Value::Text("eng".into()),
                    Value::Int64(150),
                    Value::Int64(2),
                    Value::Int64(2),
                    Value::Int64(2),
                    Value::Int64(200),
                    Value::Int64(150),
                    Value::Int64(350),
                    Value::Int64(500),
                    Value::Int64(-50),
                ]
            );
            // eng: Carol (150, rn=3, rnk=2, drnk=2, prev=150, next=NULL, run=500, tot=500, diff=0)
            assert_eq!(
                win.rows[2],
                vec![
                    Value::Int64(3),
                    Value::Text("eng".into()),
                    Value::Int64(150),
                    Value::Int64(3),
                    Value::Int64(2),
                    Value::Int64(2),
                    Value::Int64(150),
                    Value::Null,
                    Value::Int64(500),
                    Value::Int64(500),
                    Value::Int64(0),
                ]
            );

            // Bonus scalar functions
            let sc = db
                .execute_sql(
                    "SELECT TRIM(name), SUBSTR(TRIM(name), 1, 3), REPLACE(dept, 'eng', 'engineering'), NULLIF(salary, 200)
                     FROM staff WHERE id = 1",
                )
                .unwrap();
            assert_eq!(
                sc.rows,
                vec![vec![
                    Value::Text("Alice".into()),
                    Value::Text("Ali".into()),
                    Value::Text("engineering".into()),
                    Value::Null,
                ]]
            );

            // 3. WITH RECURSIVE (counter 1..5 AND org-chart tree traversal!)
            let rec_cnt = db
                .execute_sql(
                    "WITH RECURSIVE cnt(n) AS (
                         SELECT 1
                         UNION ALL
                         SELECT n + 1 FROM cnt WHERE n < 5
                     )
                     SELECT n FROM cnt ORDER BY n ASC",
                )
                .unwrap();
            assert_eq!(
                rec_cnt.rows,
                vec![
                    vec![Value::Int64(1)],
                    vec![Value::Int64(2)],
                    vec![Value::Int64(3)],
                    vec![Value::Int64(4)],
                    vec![Value::Int64(5)],
                ]
            );

            db.execute_sql("CREATE TABLE categories (id BIGINT PRIMARY KEY, parent_id BIGINT, label TEXT)")
                .unwrap();
            db.execute_sql(
                "INSERT INTO categories VALUES
                 (1, NULL, 'Root'),
                 (2, 1, 'DB'),
                 (3, 2, 'SQL'),
                 (4, 2, 'JSONB'),
                 (5, 3, 'Window')",
            )
            .unwrap();
            let rec_tree = db
                .execute_sql(
                    "WITH RECURSIVE sub(id, label, depth) AS (
                         SELECT id, label, 0 FROM categories WHERE id = 1
                         UNION ALL
                         SELECT c.id, c.label, s.depth + 1
                         FROM categories c
                         INNER JOIN sub s ON c.parent_id = s.id
                     )
                     SELECT id, label, depth FROM sub ORDER BY id ASC",
                )
                .unwrap();
            assert_eq!(
                rec_tree.rows,
                vec![
                    vec![Value::Int64(1), Value::Text("Root".into()), Value::Int64(0)],
                    vec![Value::Int64(2), Value::Text("DB".into()), Value::Int64(1)],
                    vec![Value::Int64(3), Value::Text("SQL".into()), Value::Int64(2)],
                    vec![Value::Int64(4), Value::Text("JSONB".into()), Value::Int64(2)],
                    vec![Value::Int64(5), Value::Text("Window".into()), Value::Int64(3)],
                ]
            );

            // 4. Composite Multi-Column B+Tree Index (2-col full match AND 1-col leftmost prefix!)
            db.execute_sql("CREATE INDEX idx_dept_role ON staff (dept, role)")
                .unwrap();
            let exp_2col = db
                .execute_sql("EXPLAIN SELECT id FROM staff WHERE dept = 'eng' AND role = 'senior'")
                .unwrap();
            assert!(
                format!("{:?}", exp_2col.rows).contains("Composite B+Tree IndexScan")
                    && format!("{:?}", exp_2col.rows).contains("2 prefix cols"),
                "Unexpected EXPLAIN: {:?}",
                exp_2col.rows
            );
            let res_2col = db
                .execute_sql("SELECT id FROM staff WHERE dept = 'eng' AND role = 'senior' ORDER BY id ASC")
                .unwrap();
            assert_eq!(res_2col.rows, vec![vec![Value::Int64(2)], vec![Value::Int64(3)]]);

            let exp_1col = db
                .execute_sql("EXPLAIN SELECT id FROM staff WHERE dept = 'sales'")
                .unwrap();
            assert!(
                format!("{:?}", exp_1col.rows).contains("Composite B+Tree IndexScan")
                    && format!("{:?}", exp_1col.rows).contains("1 prefix cols"),
                "Unexpected 1-col prefix EXPLAIN: {:?}",
                exp_1col.rows
            );
            let res_1col = db
                .execute_sql("SELECT id FROM staff WHERE dept = 'sales' ORDER BY id ASC")
                .unwrap();
            assert_eq!(res_1col.rows, vec![vec![Value::Int64(4)], vec![Value::Int64(5)]]);

            // 5. Persistent Views (CREATE / OR REPLACE / query / EXPLAIN / DROP)
            db.execute_sql("CREATE VIEW eng_staff AS SELECT id, salary FROM staff WHERE dept = 'eng'")
                .unwrap();
            let v1 = db.execute_sql("SELECT id, salary FROM eng_staff ORDER BY id ASC").unwrap();
            assert_eq!(v1.rows.len(), 3);

            db.execute_sql(
                "CREATE OR REPLACE VIEW eng_staff AS SELECT id, salary FROM staff WHERE dept = 'eng' AND salary >= 160",
            )
            .unwrap();
            let v2 = db.execute_sql("SELECT id, salary FROM eng_staff").unwrap();
            assert_eq!(v2.rows, vec![vec![Value::Int64(1), Value::Int64(200)]]);
            let v_exp = db.execute_sql("EXPLAIN SELECT * FROM eng_staff").unwrap();
            assert!(format!("{:?}", v_exp.rows).contains("ViewScan(eng_staff)"));

            // 6. SAVEPOINT / ROLLBACK TO SAVEPOINT / RELEASE SAVEPOINT on Connection
            {
                let mut conn = Connection::new(db.clone());
                conn.execute_sql("BEGIN").unwrap();
                conn.execute_sql("INSERT INTO staff VALUES (10, 'Frank', 'ops', 'lead', 170)").unwrap();
                conn.execute_sql("SAVEPOINT sp1").unwrap();
                conn.execute_sql("INSERT INTO staff VALUES (11, 'Grace', 'ops', 'rep', 110)").unwrap();
                conn.execute_sql("UPDATE staff SET salary = 999 WHERE id = 10").unwrap();
                conn.execute_sql("SAVEPOINT sp2").unwrap();
                conn.execute_sql("DELETE FROM staff WHERE id = 10").unwrap();
                // Rollback sp2 -> id=10 comes back with salary=999
                conn.execute_sql("ROLLBACK TO SAVEPOINT sp2").unwrap();
                let mid = conn.execute_sql("SELECT salary FROM staff WHERE id = 10").unwrap();
                assert_eq!(mid.rows, vec![vec![Value::Int64(999)]]);
                // Rollback sp1 -> id=11 vanishes (including composite index entry!) and id=10 reverts to 170
                conn.execute_sql("ROLLBACK TO SAVEPOINT sp1").unwrap();
                conn.execute_sql("INSERT INTO staff VALUES (12, 'Heidi', 'ops', 'rep', 130)").unwrap();
                conn.execute_sql("RELEASE SAVEPOINT sp1").unwrap();
                conn.execute_sql("COMMIT").unwrap();
            }
            let ops = db
                .execute_sql("SELECT id, salary FROM staff WHERE dept = 'ops' ORDER BY id ASC")
                .unwrap();
            assert_eq!(
                ops.rows,
                vec![
                    vec![Value::Int64(10), Value::Int64(170)],
                    vec![Value::Int64(12), Value::Int64(130)],
                ]
            );

            // 7. Foreign Keys: RESTRICT, CASCADE, SET NULL
            db.execute_sql("CREATE TABLE teams (id BIGINT PRIMARY KEY, title TEXT)")
                .unwrap();
            db.execute_sql(
                "CREATE TABLE members (
                    id BIGINT PRIMARY KEY,
                    team_id BIGINT REFERENCES teams(id) ON DELETE CASCADE
                )",
            )
            .unwrap();
            db.execute_sql(
                "CREATE TABLE tasks (
                    id BIGINT PRIMARY KEY,
                    team_id BIGINT REFERENCES teams(id) ON DELETE SET NULL
                )",
            )
            .unwrap();
            db.execute_sql(
                "CREATE TABLE budgets (
                    id BIGINT PRIMARY KEY,
                    team_id BIGINT REFERENCES teams(id) ON DELETE RESTRICT
                )",
            )
            .unwrap();

            db.execute_sql("INSERT INTO teams VALUES (1, 'Core'), (2, 'Growth')").unwrap();
            // Invalid parent FK -> MUST fail!
            assert!(db.execute_sql("INSERT INTO members VALUES (1, 999)").is_err());

            db.execute_sql("INSERT INTO members VALUES (1, 1), (2, 2)").unwrap();
            db.execute_sql("INSERT INTO tasks VALUES (1, 1), (2, 2)").unwrap();
            db.execute_sql("INSERT INTO budgets VALUES (1, 1)").unwrap();

            // Team 1 has a RESTRICT child in budgets -> DELETE MUST fail!
            assert!(db.execute_sql("DELETE FROM teams WHERE id = 1").is_err());

            // Team 2 has CASCADE in members + SET NULL in tasks -> DELETE succeeds!
            db.execute_sql("DELETE FROM teams WHERE id = 2").unwrap();
            let rem_members = db.execute_sql("SELECT id FROM members ORDER BY id ASC").unwrap();
            assert_eq!(rem_members.rows, vec![vec![Value::Int64(1)]]);
            let t2 = db.execute_sql("SELECT id, team_id FROM tasks WHERE id = 2").unwrap();
            assert_eq!(t2.rows, vec![vec![Value::Int64(2), Value::Null]]);

            db.checkpoint().unwrap();
        }

        // 8. Reopen DB from disk -> Views, Composite Indexes, and Foreign Keys MUST persist!
        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();

            // View persisted
            let v = db.execute_sql("SELECT id, salary FROM eng_staff").unwrap();
            assert_eq!(v.rows, vec![vec![Value::Int64(1), Value::Int64(200)]]);
            db.execute_sql("DROP VIEW eng_staff").unwrap();
            assert!(db.execute_sql("SELECT * FROM eng_staff").is_err());
            db.execute_sql("DROP VIEW IF EXISTS eng_staff").unwrap();

            // Composite index persisted
            let exp = db
                .execute_sql("EXPLAIN SELECT id FROM staff WHERE dept = 'eng' AND role = 'senior'")
                .unwrap();
            assert!(format!("{:?}", exp.rows).contains("Composite B+Tree IndexScan"));
            let res = db
                .execute_sql("SELECT id FROM staff WHERE dept = 'eng' AND role = 'senior' ORDER BY id ASC")
                .unwrap();
            assert_eq!(res.rows, vec![vec![Value::Int64(2)], vec![Value::Int64(3)]]);

            // Foreign keys persisted (inserting invalid team_id & deleting restricted team 1 still blocked!)
            assert!(db.execute_sql("INSERT INTO members VALUES (99, 777)").is_err());
            assert!(db.execute_sql("DELETE FROM teams WHERE id = 1").is_err());
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);
    }

    #[test]
    fn grup5_ddl_constraints_triggers_partial_idx_and_advanced_joins_queries() {
        let db_path = std::env::temp_dir().join("dovetail_grup5_ddl_joins.dtdb");
        let wal_path = wal_path_for(&db_path);
        let lock_path = db_path.with_extension("dtlock");
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);

        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();

            // 1. CHECK constraints (inline + table-level)
            db.execute_sql(
                "CREATE TABLE products (
                    id BIGINT PRIMARY KEY,
                    name TEXT,
                    min_price BIGINT CHECK (min_price >= 0),
                    max_price BIGINT,
                    CHECK (max_price >= min_price)
                )",
            )
            .unwrap();
            db.execute_sql("INSERT INTO products VALUES (1, 'Widget', 10, 50)").unwrap();
            // Inline CHECK violation
            assert!(db.execute_sql("INSERT INTO products VALUES (2, 'Bad', -5, 10)").is_err());
            // Table-level CHECK violation
            assert!(db.execute_sql("INSERT INTO products VALUES (3, 'Bad2', 100, 50)").is_err());
            // UPDATE CHECK violation
            assert!(db.execute_sql("UPDATE products SET max_price = 5 WHERE id = 1").is_err());
            // SQL standard: NULL satisfies CHECK
            db.execute_sql("INSERT INTO products VALUES (4, 'NullMax', 10, NULL)").unwrap();

            // 2. Composite PRIMARY KEY (a, b) + Composite UNIQUE (c, d)
            db.execute_sql(
                "CREATE TABLE enrollments (
                    student_id BIGINT,
                    course_id BIGINT,
                    term TEXT,
                    seat INT,
                    grade INT DEFAULT 0,
                    PRIMARY KEY (student_id, course_id),
                    UNIQUE (term, seat)
                )",
            )
            .unwrap();
            db.execute_sql("INSERT INTO enrollments VALUES (1, 101, 'Fall', 1, 80)").unwrap();
            db.execute_sql("INSERT INTO enrollments VALUES (1, 102, 'Fall', 2, 90)").unwrap();
            // Duplicate composite PK -> rejected
            assert!(
                db.execute_sql("INSERT INTO enrollments VALUES (1, 101, 'Spring', 1, 70)")
                    .is_err()
            );
            // Duplicate composite UNIQUE (term, seat) -> rejected
            assert!(
                db.execute_sql("INSERT INTO enrollments VALUES (2, 101, 'Fall', 1, 70)")
                    .is_err()
            );
            // ON CONFLICT DO UPDATE on composite PK works!
            db.execute_sql(
                "INSERT INTO enrollments VALUES (1, 101, 'Fall', 1, 95)
                 ON CONFLICT DO UPDATE SET grade = EXCLUDED.grade",
            )
            .unwrap();
            let g = db
                .execute_sql("SELECT grade FROM enrollments WHERE student_id = 1 AND course_id = 101")
                .unwrap();
            assert_eq!(g.rows, vec![vec![Value::Int64(95)]]);
            // UPDATE & DELETE on synthetic-PK composite-PK table work!
            db.execute_sql("UPDATE enrollments SET grade = 99 WHERE student_id = 1 AND course_id = 102")
                .unwrap();
            db.execute_sql("DELETE FROM enrollments WHERE student_id = 1 AND course_id = 102")
                .unwrap();
            assert_eq!(
                db.execute_sql("SELECT COUNT(*) FROM enrollments").unwrap().rows,
                vec![vec![Value::Int64(1)]]
            );

            // 3. ON UPDATE CASCADE / SET NULL / RESTRICT on Foreign Keys
            db.execute_sql("CREATE TABLE orgs (id BIGINT PRIMARY KEY, name TEXT)")
                .unwrap();
            db.execute_sql(
                "CREATE TABLE org_members (
                    id BIGINT PRIMARY KEY,
                    org_id BIGINT REFERENCES orgs(id) ON UPDATE CASCADE ON DELETE CASCADE
                )",
            )
            .unwrap();
            db.execute_sql(
                "CREATE TABLE org_notes (
                    id BIGINT PRIMARY KEY,
                    org_id BIGINT REFERENCES orgs(id) ON UPDATE SET NULL
                )",
            )
            .unwrap();
            db.execute_sql(
                "CREATE TABLE org_locks (
                    id BIGINT PRIMARY KEY,
                    org_id BIGINT REFERENCES orgs(id) ON UPDATE RESTRICT
                )",
            )
            .unwrap();
            db.execute_sql("INSERT INTO orgs VALUES (1, 'Alpha'), (2, 'Beta')").unwrap();
            db.execute_sql("INSERT INTO org_members VALUES (10, 1), (20, 2)").unwrap();
            db.execute_sql("INSERT INTO org_notes VALUES (10, 1), (20, 2)").unwrap();
            db.execute_sql("INSERT INTO org_locks VALUES (10, 2)").unwrap();

            // Org 2 has ON UPDATE RESTRICT in org_locks -> updating its PK fails!
            assert!(db.execute_sql("UPDATE orgs SET id = 200 WHERE id = 2").is_err());
            // Org 1 cascades to org_members (1 -> 100) and SET NULLs org_notes!
            db.execute_sql("UPDATE orgs SET id = 100 WHERE id = 1").unwrap();
            assert_eq!(
                db.execute_sql("SELECT org_id FROM org_members WHERE id = 10").unwrap().rows,
                vec![vec![Value::Int64(100)]]
            );
            assert_eq!(
                db.execute_sql("SELECT org_id FROM org_notes WHERE id = 10").unwrap().rows,
                vec![vec![Value::Null]]
            );

            // 4. CREATE TRIGGER (BEFORE/AFTER INSERT/UPDATE/DELETE) + DROP TRIGGER
            db.execute_sql(
                "CREATE TABLE audit_log (id SERIAL PRIMARY KEY, kind TEXT, ref_id BIGINT, detail BIGINT)",
            )
            .unwrap();
            db.execute_sql("CREATE TABLE wallets (id BIGINT PRIMARY KEY, balance BIGINT)")
                .unwrap();
            db.execute_sql(
                "CREATE TRIGGER trg_wallet_ins AFTER INSERT ON wallets FOR EACH ROW
                 BEGIN
                     INSERT INTO audit_log (kind, ref_id, detail) VALUES ('INS', NEW.id, NEW.balance);
                 END",
            )
            .unwrap();
            db.execute_sql(
                "CREATE TRIGGER trg_wallet_upd AFTER UPDATE ON wallets FOR EACH ROW
                 BEGIN
                     INSERT INTO audit_log (kind, ref_id, detail) VALUES ('UPD', NEW.id, NEW.balance - OLD.balance);
                 END",
            )
            .unwrap();
            db.execute_sql(
                "CREATE TRIGGER trg_wallet_del BEFORE DELETE ON wallets FOR EACH ROW
                 BEGIN
                     INSERT INTO audit_log (kind, ref_id, detail) VALUES ('DEL', OLD.id, OLD.balance);
                 END",
            )
            .unwrap();

            db.execute_sql("INSERT INTO wallets VALUES (1, 100)").unwrap();
            db.execute_sql("UPDATE wallets SET balance = 175 WHERE id = 1").unwrap();
            db.execute_sql("DELETE FROM wallets WHERE id = 1").unwrap();

            let audit = db
                .execute_sql("SELECT kind, ref_id, detail FROM audit_log ORDER BY id ASC")
                .unwrap();
            assert_eq!(
                audit.rows,
                vec![
                    vec![Value::Text("INS".into()), Value::Int64(1), Value::Int64(100)],
                    vec![Value::Text("UPD".into()), Value::Int64(1), Value::Int64(75)],
                    vec![Value::Text("DEL".into()), Value::Int64(1), Value::Int64(175)],
                ]
            );

            // 5. Partial Index + DROP INDEX
            db.execute_sql(
                "CREATE TABLE users_p (id BIGINT PRIMARY KEY, email TEXT, active BOOL)",
            )
            .unwrap();
            db.execute_sql(
                "INSERT INTO users_p VALUES
                 (1, 'a@dt.io', TRUE),
                 (2, 'b@dt.io', FALSE),
                 (3, 'c@dt.io', TRUE)",
            )
            .unwrap();
            db.execute_sql("CREATE INDEX idx_active_email ON users_p (email) WHERE active = TRUE")
                .unwrap();

            // Query matching partial predicate MUST use Partial Index!
            let exp_partial = db
                .execute_sql("EXPLAIN SELECT id FROM users_p WHERE active = TRUE AND email = 'a@dt.io'")
                .unwrap();
            assert!(
                format!("{:?}", exp_partial.rows).contains("Partial Scalar B+Tree IndexScan"),
                "Expected Partial IndexScan, got {:?}",
                exp_partial.rows
            );
            let res_p = db
                .execute_sql("SELECT id FROM users_p WHERE active = TRUE AND email = 'a@dt.io'")
                .unwrap();
            assert_eq!(res_p.rows, vec![vec![Value::Int64(1)]]);

            // Query WITHOUT `active = TRUE` MUST NOT use partial index (must still find inactive row 2)!
            let exp_full = db
                .execute_sql("EXPLAIN SELECT id FROM users_p WHERE email = 'b@dt.io'")
                .unwrap();
            assert!(
                !format!("{:?}", exp_full.rows).contains("Partial"),
                "Should NOT use partial index without predicate: {:?}",
                exp_full.rows
            );
            let res_inactive = db
                .execute_sql("SELECT id FROM users_p WHERE email = 'b@dt.io'")
                .unwrap();
            assert_eq!(res_inactive.rows, vec![vec![Value::Int64(2)]]);

            // 6. ALTER TABLE RENAME TABLE + RENAME COLUMN + TRUNCATE TABLE + CTAS + CREATE TEMP TABLE
            db.execute_sql("CREATE TABLE scratch_t (id SERIAL PRIMARY KEY, old_col TEXT)")
                .unwrap();
            db.execute_sql("CREATE INDEX idx_scratch_col ON scratch_t (old_col)")
                .unwrap();
            db.execute_sql("INSERT INTO scratch_t (old_col) VALUES ('hello'), ('world')")
                .unwrap();
            db.execute_sql("ALTER TABLE scratch_t RENAME COLUMN old_col TO new_col")
                .unwrap();
            db.execute_sql("ALTER TABLE scratch_t RENAME TO renamed_t")
                .unwrap();
            let ren = db
                .execute_sql("SELECT id, new_col FROM renamed_t ORDER BY id ASC")
                .unwrap();
            assert_eq!(
                ren.rows,
                vec![
                    vec![Value::Int64(1), Value::Text("hello".into())],
                    vec![Value::Int64(2), Value::Text("world".into())],
                ]
            );
            // DROP INDEX works
            db.execute_sql("DROP INDEX idx_scratch_col").unwrap();
            db.execute_sql("DROP INDEX IF EXISTS idx_scratch_col").unwrap();
            let exp_after_drop = db
                .execute_sql("EXPLAIN SELECT id FROM renamed_t WHERE new_col = 'hello'")
                .unwrap();
            assert!(format!("{:?}", exp_after_drop.rows).contains("MVCC Leaf Scan"));

            // TRUNCATE TABLE resets rows & SERIAL counter
            db.execute_sql("TRUNCATE TABLE renamed_t").unwrap();
            assert_eq!(
                db.execute_sql("SELECT COUNT(*) FROM renamed_t").unwrap().rows,
                vec![vec![Value::Int64(0)]]
            );
            db.execute_sql("INSERT INTO renamed_t (new_col) VALUES ('fresh')").unwrap();
            assert_eq!(
                db.execute_sql("SELECT id, new_col FROM renamed_t").unwrap().rows,
                vec![vec![Value::Int64(1), Value::Text("fresh".into())]]
            );

            // CREATE TEMP TABLE (ephemeral across reopen)
            db.execute_sql("CREATE TEMP TABLE tmp_stage (k TEXT, v BIGINT)")
                .unwrap();
            db.execute_sql("INSERT INTO tmp_stage VALUES ('x', 42)").unwrap();
            assert_eq!(
                db.execute_sql("SELECT k, v FROM tmp_stage").unwrap().rows,
                vec![vec![Value::Text("x".into()), Value::Int64(42)]]
            );

            // 7. JOIN & Query Pack: FULL OUTER, NATURAL, USING, UPDATE FROM, DELETE USING, DISTINCT ON, ROLLUP/CUBE/GROUPING SETS, FILTER
            db.execute_sql("CREATE TABLE depts (dept_id BIGINT PRIMARY KEY, dname TEXT)")
                .unwrap();
            db.execute_sql(
                "CREATE TABLE emps (id BIGINT PRIMARY KEY, dept_id BIGINT, role TEXT, name TEXT, sal BIGINT)",
            )
            .unwrap();
            db.execute_sql("INSERT INTO depts VALUES (1, 'Eng'), (2, 'Sales'), (3, 'HR')")
                .unwrap();
            db.execute_sql(
                "INSERT INTO emps VALUES
                 (1, 1, 'lead', 'Alice', 200),
                 (2, 1, 'dev', 'Bob', 150),
                 (3, 2, 'rep', 'Carol', 120),
                 (4, 99, 'ext', 'Ghost', 80)",
            )
            .unwrap();

            // CTAS with non-i64 first column!
            db.execute_sql(
                "CREATE TABLE dept_summary AS
                 SELECT d.dname, COUNT(*) AS cnt, SUM(e.sal) AS total_sal
                 FROM depts d INNER JOIN emps e ON d.dept_id = e.dept_id
                 GROUP BY d.dname",
            )
            .unwrap();
            let ctas_res = db
                .execute_sql("SELECT dname, cnt, total_sal FROM dept_summary ORDER BY dname ASC")
                .unwrap();
            assert_eq!(
                ctas_res.rows,
                vec![
                    vec![Value::Text("Eng".into()), Value::Int64(2), Value::Int64(350)],
                    vec![Value::Text("Sales".into()), Value::Int64(1), Value::Int64(120)],
                ]
            );

            // FULL OUTER JOIN USING (dept_id) -> includes HR (no emps) AND Ghost (dept 99 not in depts), coalesced dept_id!
            let full_j = db
                .execute_sql(
                    "SELECT dept_id, dname, name
                     FROM depts
                     FULL OUTER JOIN emps USING (dept_id)
                     ORDER BY dept_id ASC, name ASC",
                )
                .unwrap();
            assert_eq!(full_j.rows.len(), 5);
            assert_eq!(
                full_j.rows[3],
                vec![Value::Int64(3), Value::Text("HR".into()), Value::Null]
            );
            assert_eq!(
                full_j.rows[4],
                vec![Value::Int64(99), Value::Null, Value::Text("Ghost".into())]
            );

            // NATURAL JOIN -> automatically joins on `dept_id` and `SELECT *` emits `dept_id` ONCE!
            let nat_j = db
                .execute_sql("SELECT * FROM depts NATURAL JOIN emps ORDER BY id ASC")
                .unwrap();
            assert_eq!(nat_j.columns, vec!["dept_id", "dname", "id", "role", "name", "sal"]);
            assert_eq!(nat_j.rows.len(), 3);

            // DISTINCT ON (dept_id) -> top earner per department!
            let dist_on = db
                .execute_sql(
                    "SELECT DISTINCT ON (dept_id) dept_id, name, sal
                     FROM emps
                     ORDER BY dept_id ASC, sal DESC",
                )
                .unwrap();
            assert_eq!(
                dist_on.rows,
                vec![
                    vec![Value::Int64(1), Value::Text("Alice".into()), Value::Int64(200)],
                    vec![Value::Int64(2), Value::Text("Carol".into()), Value::Int64(120)],
                    vec![Value::Int64(99), Value::Text("Ghost".into()), Value::Int64(80)],
                ]
            );

            // AGG(...) FILTER (WHERE ...)
            let filt = db
                .execute_sql(
                    "SELECT COUNT(*) AS all_cnt,
                            COUNT(*) FILTER (WHERE sal >= 150) AS high_cnt,
                            SUM(sal) FILTER (WHERE dept_id = 1) AS eng_sal
                     FROM emps",
                )
                .unwrap();
            assert_eq!(
                filt.rows,
                vec![vec![Value::Int64(4), Value::Int64(2), Value::Int64(350)]]
            );

            // GROUP BY ROLLUP(dept_id, role)
            let rollup = db
                .execute_sql(
                    "SELECT dept_id, role, SUM(sal) AS s
                     FROM emps
                     WHERE dept_id IN (1, 2)
                     GROUP BY ROLLUP (dept_id, role)",
                )
                .unwrap();
            // 3 detail rows + 2 dept subtotals + 1 grand total = 6 rows!
            assert_eq!(rollup.rows.len(), 6);
            assert!(rollup
                .rows
                .contains(&vec![Value::Null, Value::Null, Value::Int64(470)]));
            assert!(rollup
                .rows
                .contains(&vec![Value::Int64(1), Value::Null, Value::Int64(350)]));

            // GROUP BY CUBE(dept_id, role) -> includes (NULL, 'lead', 200) etc.
            let cube = db
                .execute_sql(
                    "SELECT dept_id, role, SUM(sal) AS s
                     FROM emps
                     WHERE dept_id IN (1, 2)
                     GROUP BY CUBE (dept_id, role)",
                )
                .unwrap();
            // 3 detail + 2 dept + 3 role + 1 grand total = 9 rows!
            assert_eq!(cube.rows.len(), 9);
            assert!(cube
                .rows
                .contains(&vec![Value::Null, Value::Text("lead".into()), Value::Int64(200)]));

            // GROUP BY GROUPING SETS ((dept_id), ())
            let gsets = db
                .execute_sql(
                    "SELECT dept_id, SUM(sal) AS s
                     FROM emps
                     WHERE dept_id IN (1, 2)
                     GROUP BY GROUPING SETS ((dept_id), ())",
                )
                .unwrap();
            assert_eq!(gsets.rows.len(), 3);
            assert!(gsets.rows.contains(&vec![Value::Null, Value::Int64(470)]));

            // UPDATE ... FROM ... RETURNING
            db.execute_sql("CREATE TABLE raises (dept_id BIGINT PRIMARY KEY, bonus BIGINT)")
                .unwrap();
            db.execute_sql("INSERT INTO raises VALUES (1, 50), (2, 30)").unwrap();
            let u_from = db
                .execute_sql(
                    "UPDATE emps e SET sal = e.sal + r.bonus
                     FROM raises r
                     WHERE e.dept_id = r.dept_id
                     RETURNING id, sal",
                )
                .unwrap();
            assert_eq!(u_from.rows_affected, 3);
            assert_eq!(
                db.execute_sql("SELECT sal FROM emps WHERE id = 1").unwrap().rows,
                vec![vec![Value::Int64(250)]]
            );

            // DELETE ... USING ... RETURNING
            db.execute_sql("CREATE TABLE remove_depts (dept_id BIGINT PRIMARY KEY)")
                .unwrap();
            db.execute_sql("INSERT INTO remove_depts VALUES (99)").unwrap();
            let d_using = db
                .execute_sql(
                    "DELETE FROM emps e USING remove_depts rd WHERE e.dept_id = rd.dept_id RETURNING id, name",
                )
                .unwrap();
            assert_eq!(
                d_using.rows,
                vec![vec![Value::Int64(4), Value::Text("Ghost".into())]]
            );

            db.checkpoint().unwrap();
        }

        // 8. Reopen from disk -> verify persistence of CHECK, Composite PK/UNIQUE, ON UPDATE FK,
        //    Partial Index, Triggers, Renamed Table/Column, CTAS table, and disappearance of TEMP table!
        {
            let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();

            // TEMP table MUST NOT survive reopen!
            assert!(db.execute_sql("SELECT * FROM tmp_stage").is_err());

            // CHECK persisted
            assert!(db.execute_sql("INSERT INTO products VALUES (99, 'Fail', -1, 10)").is_err());

            // Composite PK & UNIQUE persisted
            assert!(
                db.execute_sql("INSERT INTO enrollments VALUES (1, 101, 'Winter', 9, 50)")
                    .is_err()
            );

            // ON UPDATE CASCADE persisted
            db.execute_sql("UPDATE orgs SET id = 500 WHERE id = 100").unwrap();
            assert_eq!(
                db.execute_sql("SELECT org_id FROM org_members WHERE id = 10").unwrap().rows,
                vec![vec![Value::Int64(500)]]
            );

            // Trigger persisted and still fires, then stops after DROP TRIGGER!
            db.execute_sql("INSERT INTO wallets VALUES (2, 333)").unwrap();
            let last_a = db
                .execute_sql("SELECT kind, ref_id, detail FROM audit_log ORDER BY id DESC LIMIT 1")
                .unwrap();
            assert_eq!(
                last_a.rows,
                vec![vec![Value::Text("INS".into()), Value::Int64(2), Value::Int64(333)]]
            );
            db.execute_sql("DROP TRIGGER trg_wallet_ins").unwrap();
            db.execute_sql("DROP TRIGGER IF EXISTS trg_wallet_ins").unwrap();
            db.execute_sql("INSERT INTO wallets VALUES (3, 444)").unwrap();
            assert_eq!(
                db.execute_sql("SELECT COUNT(*) FROM audit_log WHERE ref_id = 3")
                    .unwrap()
                    .rows,
                vec![vec![Value::Int64(0)]]
            );

            // Partial Index persisted
            let exp = db
                .execute_sql("EXPLAIN SELECT id FROM users_p WHERE active = TRUE AND email = 'c@dt.io'")
                .unwrap();
            assert!(format!("{:?}", exp.rows).contains("Partial Scalar B+Tree IndexScan"));
            assert_eq!(
                db.execute_sql("SELECT id FROM users_p WHERE active = TRUE AND email = 'c@dt.io'")
                    .unwrap()
                    .rows,
                vec![vec![Value::Int64(3)]]
            );

            // Renamed table + renamed column + CTAS table persisted
            assert_eq!(
                db.execute_sql("SELECT new_col FROM renamed_t").unwrap().rows,
                vec![vec![Value::Text("fresh".into())]]
            );
            assert_eq!(
                db.execute_sql("SELECT COUNT(*) FROM dept_summary").unwrap().rows,
                vec![vec![Value::Int64(2)]]
            );
        }

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);
    }

    #[test]
    fn grup6_window_frames_string_json_agg_datetime_math_regex_sys_and_copy() {
        let db_path = std::env::temp_dir().join("dovetail_grup6_parity.dtdb");
        let wal_path = wal_path_for(&db_path);
        let lock_path = db_path.with_extension("dtlock");
        let csv_path = std::env::temp_dir().join("dovetail_grup6_export.csv");
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);
        let _ = std::fs::remove_file(&csv_path);

        let db = Database::open(&db_path, DatabaseOptions::default()).unwrap();

        // 1. Window Frames (`ROWS BETWEEN ... AND ...`) + NTILE + PERCENT_RANK + CUME_DIST + NTH_VALUE
        db.execute_sql("CREATE TABLE metrics (id BIGINT PRIMARY KEY, grp TEXT, val BIGINT)")
            .unwrap();
        db.execute_sql(
            "INSERT INTO metrics VALUES
             (1, 'a', 10), (2, 'a', 20), (3, 'a', 30), (4, 'a', 40), (5, 'a', 50)",
        )
        .unwrap();

        let wf = db
            .execute_sql(
                "SELECT id,
                        SUM(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING) AS slide_sum,
                        AVG(val) OVER (ORDER BY id ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) AS mov2_avg,
                        LAST_VALUE(val) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS part_last,
                        NTH_VALUE(val, 2) OVER (ORDER BY id ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING) AS second_v,
                        NTILE(2) OVER (ORDER BY id) AS tile,
                        PERCENT_RANK() OVER (ORDER BY id) AS prank,
                        CUME_DIST() OVER (ORDER BY id) AS cdist
                 FROM metrics
                 ORDER BY id ASC",
            )
            .unwrap();
        assert_eq!(wf.rows.len(), 5);
        // id=1: slide_sum=10+20=30, mov2_avg=10.0, part_last=50, second_v=20, tile=1, prank=0.0, cdist=0.2
        assert_eq!(
            wf.rows[0],
            vec![
                Value::Int64(1),
                Value::Int64(30),
                Value::Float64(10.0),
                Value::Int64(50),
                Value::Int64(20),
                Value::Int64(1),
                Value::Float64(0.0),
                Value::Float64(0.2),
            ]
        );
        // id=3: slide_sum=20+30+40=90, mov2_avg=25.0, part_last=50, second_v=20, tile=1, prank=0.5, cdist=0.6
        assert_eq!(
            wf.rows[2],
            vec![
                Value::Int64(3),
                Value::Int64(90),
                Value::Float64(25.0),
                Value::Int64(50),
                Value::Int64(20),
                Value::Int64(1),
                Value::Float64(0.5),
                Value::Float64(0.6),
            ]
        );
        // id=5: slide_sum=40+50=90, tile=2, prank=1.0, cdist=1.0
        assert_eq!(wf.rows[4][1], Value::Int64(90));
        assert_eq!(wf.rows[4][5], Value::Int64(2));
        assert_eq!(wf.rows[4][6], Value::Float64(1.0));
        assert_eq!(wf.rows[4][7], Value::Float64(1.0));

        // 2. STRING_AGG, GROUP_CONCAT, JSONB_AGG, ARRAY_AGG
        db.execute_sql("CREATE TABLE tags (id BIGINT PRIMARY KEY, cat TEXT, tag TEXT)")
            .unwrap();
        db.execute_sql(
            "INSERT INTO tags VALUES
             (1, 'db', 'rust'), (2, 'db', 'wal'), (3, 'db', 'rust'), (4, 'ui', 'tauri')",
        )
        .unwrap();
        let aggs = db
            .execute_sql(
                "SELECT cat,
                        STRING_AGG(DISTINCT tag, '|') AS uniq_tags,
                        GROUP_CONCAT(tag) AS all_tags,
                        JSONB_AGG(tag) AS j_tags,
                        ARRAY_AGG(DISTINCT tag) AS a_tags
                 FROM tags
                 GROUP BY cat
                 ORDER BY cat ASC",
            )
            .unwrap();
        assert_eq!(aggs.rows.len(), 2);
        assert_eq!(aggs.rows[0][0], Value::Text("db".into()));
        assert_eq!(aggs.rows[0][1], Value::Text("rust|wal".into()));
        assert_eq!(aggs.rows[0][2], Value::Text("rust,wal,rust".into()));
        // JSONB_AGG & ARRAY_AGG produce true DJB JSON arrays queryable with JSONB functions!
        let jlen = db
            .execute_sql(
                "SELECT jsonb_array_length(j_tags), jsonb_array_length(a_tags)
                 FROM (SELECT JSONB_AGG(tag) AS j_tags, ARRAY_AGG(DISTINCT tag) AS a_tags FROM tags WHERE cat = 'db') sub",
            )
            .unwrap();
        assert_eq!(jlen.rows, vec![vec![Value::Int64(3), Value::Int64(2)]]);

        // 3. Date/Time (`NOW()`, `CURRENT_TIMESTAMP`, `DATE_TRUNC`, `EXTRACT`, `INTERVAL`, `TO_CHAR`)
        let dt = db
            .execute_sql(
                "SELECT EXTRACT(YEAR FROM TIMESTAMP('2026-12-18 14:35:22')),
                        EXTRACT(MONTH FROM TIMESTAMP('2026-12-18 14:35:22')),
                        EXTRACT(DAY FROM TIMESTAMP('2026-12-18 14:35:22')),
                        TO_CHAR(DATE_TRUNC('month', TIMESTAMP('2026-12-18 14:35:22'))),
                        TO_CHAR(TIMESTAMP('2026-12-18 10:00:00') + INTERVAL '2 days 3 hours'),
                        NOW() > 1700000000",
            )
            .unwrap();
        assert_eq!(
            dt.rows,
            vec![vec![
                Value::Int64(2026),
                Value::Int64(12),
                Value::Int64(18),
                Value::Text("2026-12-01 00:00:00".into()),
                Value::Text("2026-12-20 13:00:00".into()),
                Value::Bool(true),
            ]]
        );

        // 4. Regex (`~`, `~*`, `!~`, `!~*`), String (`CONCAT`, `CONCAT_WS`, `LEFT`, `RIGHT`, `REVERSE`, `REPEAT`, `SPLIT_PART`, `LPAD`, `POSITION`), Math & UUID
        let fns = db
            .execute_sql(
                "SELECT 'DovetailDB' ~ '^Dove.*DB$',
                        'DovetailDB' ~* 'dovetail',
                        'abc123' !~ '^[a-z]+$',
                        CONCAT('Hello', NULL, ' ', 2026),
                        CONCAT_WS('-', 'a', NULL, 'b', 'c'),
                        LEFT('Dovetail', 4),
                        RIGHT('Dovetail', 4),
                        REVERSE('rust'),
                        SPLIT_PART('a/b/c', '/', 2),
                        LPAD('7', 3, '0'),
                        POSITION('tail' IN 'Dovetail'),
                        ROUND(3.14159, 2),
                        FLOOR(3.9),
                        CEIL(3.1),
                        POWER(2, 10),
                        SQRT(81),
                        MOD(17, 5),
                        GREATEST(10, 42, 7),
                        LEAST(10, 42, 7),
                        LENGTH(GEN_RANDOM_UUID()),
                        RANDOM() >= 0.0 AND RANDOM() < 1.0",
            )
            .unwrap();
        assert_eq!(
            fns.rows,
            vec![vec![
                Value::Bool(true),
                Value::Bool(true),
                Value::Bool(true),
                Value::Text("Hello 2026".into()),
                Value::Text("a-b-c".into()),
                Value::Text("Dove".into()),
                Value::Text("tail".into()),
                Value::Text("tsur".into()),
                Value::Text("b".into()),
                Value::Text("007".into()),
                Value::Int64(5),
                Value::Float64(3.14),
                Value::Float64(3.0),
                Value::Float64(4.0),
                Value::Float64(1024.0),
                Value::Float64(9.0),
                Value::Int64(2),
                Value::Int64(42),
                Value::Int64(7),
                Value::Int64(36),
                Value::Bool(true),
            ]]
        );

        // 5. System Catalogs (`SHOW`, `DESCRIBE`, `PRAGMA`, `information_schema.*`, `sqlite_master`, `EXPLAIN ANALYZE`)
        db.execute_sql("CREATE INDEX idx_tags_cat ON tags (cat)").unwrap();
        db.execute_sql("CREATE VIEW v_db_tags AS SELECT tag FROM tags WHERE cat = 'db'")
            .unwrap();

        let show_t = db.execute_sql("SHOW TABLES").unwrap();
        assert!(show_t.rows.contains(&vec![Value::Text("metrics".into())]));
        assert!(show_t.rows.contains(&vec![Value::Text("tags".into())]));

        let show_v = db.execute_sql("SHOW VIEWS").unwrap();
        assert_eq!(show_v.rows, vec![vec![Value::Text("v_db_tags".into())]]);

        let show_i = db.execute_sql("SHOW INDEXES FROM tags").unwrap();
        assert_eq!(show_i.rows.len(), 1);
        assert_eq!(show_i.rows[0][1], Value::Text("idx_tags_cat".into()));

        let desc_t = db.execute_sql("DESCRIBE tags").unwrap();
        assert_eq!(desc_t.rows.len(), 3);
        let pragma_ti = db.execute_sql("PRAGMA table_info(tags)").unwrap();
        assert_eq!(pragma_ti.rows.len(), 3);
        let pragma_jm = db.execute_sql("PRAGMA journal_mode").unwrap();
        assert_eq!(pragma_jm.rows, vec![vec![Value::Text("wal".into())]]);

        let info_t = db
            .execute_sql("SELECT table_name, table_type FROM information_schema.tables ORDER BY table_name ASC")
            .unwrap();
        assert!(info_t
            .rows
            .contains(&vec![Value::Text("tags".into()), Value::Text("BASE TABLE".into())]));
        assert!(info_t
            .rows
            .contains(&vec![Value::Text("v_db_tags".into()), Value::Text("VIEW".into())]));

        let info_c = db
            .execute_sql("SELECT column_name, data_type FROM information_schema.columns WHERE table_name = 'tags' ORDER BY ordinal_position ASC")
            .unwrap();
        assert_eq!(info_c.rows.len(), 3);
        assert_eq!(info_c.rows[0][0], Value::Text("id".into()));

        let sq_m = db
            .execute_sql("SELECT type, name FROM sqlite_master WHERE tbl_name = 'tags' ORDER BY type ASC")
            .unwrap();
        assert_eq!(
            sq_m.rows,
            vec![
                vec![Value::Text("index".into()), Value::Text("idx_tags_cat".into())],
                vec![Value::Text("table".into()), Value::Text("tags".into())],
            ]
        );

        let exp_an = db
            .execute_sql("EXPLAIN ANALYZE SELECT id FROM tags WHERE cat = 'db'")
            .unwrap();
        let exp_text = format!("{:?}", exp_an.rows);
        assert!(
            exp_text.contains("Scalar B+Tree IndexScan")
                && exp_text.contains("Execution Time:")
                && exp_text.contains("actual_rows=3"),
            "Unexpected EXPLAIN ANALYZE output: {}",
            exp_text
        );

        // 6. COPY TO / COPY FROM CSV (roundtrip with quotes & commas & HEADER)
        db.execute_sql("CREATE TABLE people (id BIGINT PRIMARY KEY, name TEXT, score DOUBLE)")
            .unwrap();
        db.execute_sql(
            "INSERT INTO people VALUES (1, 'Ada, Lovelace', 99.5), (2, 'Grace \"COBOL\" Hopper', 100.0)",
        )
        .unwrap();
        let csv_str = csv_path.to_string_lossy().replace('\\', "/");
        let export_res = db
            .execute_sql(&format!(
                "COPY people TO '{}' WITH (FORMAT CSV, HEADER TRUE)",
                csv_str
            ))
            .unwrap();
        assert_eq!(export_res.rows_affected, 2);

        db.execute_sql("CREATE TABLE people_copy (id BIGINT PRIMARY KEY, name TEXT, score DOUBLE)")
            .unwrap();
        let import_res = db
            .execute_sql(&format!(
                "COPY people_copy FROM '{}' CSV HEADER",
                csv_str
            ))
            .unwrap();
        assert_eq!(import_res.rows_affected, 2);

        let copied = db
            .execute_sql("SELECT id, name, score FROM people_copy ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            copied.rows,
            vec![
                vec![Value::Int64(1), Value::Text("Ada, Lovelace".into()), Value::Float64(99.5)],
                vec![Value::Int64(2), Value::Text("Grace \"COBOL\" Hopper".into()), Value::Float64(100.0)],
            ]
        );

        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);
        let _ = std::fs::remove_file(&csv_path);
    }

    #[test]
    fn grup2_polish_decimal_date_time_uuid_array_unique_index_and_connection_txn_parity() {
        let mut db_path = std::env::temp_dir();
        db_path.push("dovetail_grup2_polish_test.dtdb");
        let wal_path = wal_path_for(&db_path);
        let lock_path = dovetail_storage::FileLock::lock_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);

        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());

        // --------------------------------------------------------------------
        // 1. Exact Fixed-Point DECIMAL(p, s) — zero floating-point drift!
        // --------------------------------------------------------------------
        let exact = db
            .execute_sql("SELECT DECIMAL '0.1' + DECIMAL '0.2' = DECIMAL '0.3', DECIMAL '19.99' * 3")
            .unwrap();
        assert_eq!(exact.rows[0][0], Value::Bool(true));
        assert_eq!(
            exact.rows[0][1],
            Value::Decimal(dovetail_common::Decimal::parse_str("59.97").unwrap())
        );

        db.execute_sql(
            "CREATE TABLE ledger (
                id BIGINT PRIMARY KEY,
                amount DECIMAL(18, 4),
                d DATE,
                t TIME,
                uid UUID,
                tags TEXT[],
                scores INT[]
            )",
        )
        .unwrap();
        db.execute_sql(
            "INSERT INTO ledger VALUES
                (1, DECIMAL '0.10', DATE '2026-06-15', TIME '09:30:00', UUID '550e8400-e29b-41d4-a716-446655440000', ARRAY['rust', 'db'], ARRAY[10, 20, 30]),
                (2, DECIMAL '0.20', DATE '2026-06-20', TIME '14:45:12.500000', GEN_RANDOM_UUID(), ARRAY['sql', 'wal'], ARRAY[40, 50]),
                (3, DECIMAL '0.30', DATE '2026-06-25', TIME '23:59:59', UUID '11111111-2222-4333-8444-555555555555', ARRAY['acid'], ARRAY[60])",
        )
        .unwrap();

        // Exact DECIMAL SUM + Window running SUM!
        let sum_res = db
            .execute_sql("SELECT SUM(amount) FROM ledger")
            .unwrap();
        assert_eq!(
            sum_res.rows[0][0],
            Value::Decimal(dovetail_common::Decimal::parse_str("0.60").unwrap())
        );
        let win_sum = db
            .execute_sql("SELECT id, SUM(amount) OVER (ORDER BY id ASC) AS running FROM ledger ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            win_sum.rows[1][1],
            Value::Decimal(dovetail_common::Decimal::parse_str("0.30").unwrap())
        );
        assert_eq!(
            win_sum.rows[2][1],
            Value::Decimal(dovetail_common::Decimal::parse_str("0.60").unwrap())
        );

        // --------------------------------------------------------------------
        // 2. Binary DATE, TIME, UUID, ARRAY + subscript + UNNEST + B+Tree indexes
        // --------------------------------------------------------------------
        let typed = db
            .execute_sql(
                "SELECT d, t, uid, tags[1], scores[2], ARRAY_LENGTH(tags), CARDINALITY(scores),
                        ARRAY_CONTAINS(tags, 'db'), DATE '2026-06-20' - d, d + 5
                 FROM ledger WHERE id = 1",
            )
            .unwrap();
        assert_eq!(
            typed.rows[0][0],
            Value::Date(dovetail_common::parse_date_str("2026-06-15").unwrap())
        );
        assert_eq!(
            typed.rows[0][1],
            Value::Time(dovetail_common::parse_time_str("09:30:00").unwrap())
        );
        assert_eq!(
            typed.rows[0][2],
            Value::Uuid(dovetail_common::parse_uuid_str("550e8400-e29b-41d4-a716-446655440000").unwrap())
        );
        assert_eq!(typed.rows[0][3], Value::Text("rust".into()));
        assert_eq!(typed.rows[0][4], Value::Int64(20));
        assert_eq!(typed.rows[0][5], Value::Int64(2));
        assert_eq!(typed.rows[0][6], Value::Int64(3));
        assert_eq!(typed.rows[0][7], Value::Bool(true));
        assert_eq!(typed.rows[0][8], Value::Int64(5));
        assert_eq!(
            typed.rows[0][9],
            Value::Date(dovetail_common::parse_date_str("2026-06-20").unwrap())
        );

        // ARRAY_APPEND, ARRAY_CAT, standalone UNNEST & LATERAL UNNEST
        let arr_ops = db
            .execute_sql("SELECT ARRAY_LENGTH(ARRAY_APPEND(ARRAY[1, 2], 3)), ARRAY_LENGTH(ARRAY_CAT(ARRAY[1], ARRAY[2, 3]))")
            .unwrap();
        assert_eq!(arr_ops.rows[0], vec![Value::Int64(3), Value::Int64(3)]);

        let unnest_standalone = db
            .execute_sql("SELECT value FROM UNNEST(ARRAY[10, 20, 30])")
            .unwrap();
        assert_eq!(
            unnest_standalone.rows,
            vec![vec![Value::Int64(10)], vec![Value::Int64(20)], vec![Value::Int64(30)]]
        );

        let unnest_join = db
            .execute_sql("SELECT l.id, u.value FROM ledger l JOIN UNNEST(l.tags) AS u ON TRUE WHERE l.id = 1")
            .unwrap();
        assert_eq!(
            unnest_join.rows,
            vec![
                vec![Value::Int64(1), Value::Text("rust".into())],
                vec![Value::Int64(1), Value::Text("db".into())],
            ]
        );

        // Scalar B+Tree index on DATE, UUID, DECIMAL
        db.execute_sql("CREATE INDEX idx_ledger_d ON ledger (d)").unwrap();
        db.execute_sql("CREATE UNIQUE INDEX idx_ledger_uid ON ledger (uid)").unwrap();
        db.execute_sql("CREATE INDEX idx_ledger_amt ON ledger (amount)").unwrap();

        let by_date = db
            .execute_sql("SELECT id FROM ledger WHERE d = DATE '2026-06-20'")
            .unwrap();
        assert_eq!(by_date.rows, vec![vec![Value::Int64(2)]]);
        let by_uid = db
            .execute_sql("SELECT id FROM ledger WHERE uid = UUID '550e8400-e29b-41d4-a716-446655440000'")
            .unwrap();
        assert_eq!(by_uid.rows, vec![vec![Value::Int64(1)]]);
        let by_dec = db
            .execute_sql("SELECT id FROM ledger WHERE amount = DECIMAL '0.2'")
            .unwrap();
        assert_eq!(by_dec.rows, vec![vec![Value::Int64(2)]]);

        // --------------------------------------------------------------------
        // 3. CREATE UNIQUE INDEX Enforcement (backfill, single, composite, partial, ON CONFLICT)
        // --------------------------------------------------------------------
        db.execute_sql(
            "CREATE TABLE accounts (
                id BIGINT PRIMARY KEY,
                tenant_id BIGINT,
                email TEXT,
                slug TEXT,
                active BOOL,
                score BIGINT
            )",
        )
        .unwrap();
        db.execute_sql(
            "INSERT INTO accounts VALUES
                (1, 10, 'alice@x.io', 'main', TRUE, 100),
                (2, 10, 'alice@x.io', 'old', FALSE, 50),
                (3, 20, 'bob@x.io', 'old', FALSE, 60)",
        )
        .unwrap();

        // Backfill on non-partial duplicate email MUST fail!
        assert!(db
            .execute_sql("CREATE UNIQUE INDEX idx_email_all ON accounts (email)")
            .is_err());

        // Partial UNIQUE index WHERE active = TRUE MUST succeed (only id=1 has active=TRUE)!
        db.execute_sql("CREATE UNIQUE INDEX idx_email_active ON accounts (email) WHERE active = TRUE")
            .unwrap();

        // Duplicate email with active = FALSE is ALLOWED!
        db.execute_sql("INSERT INTO accounts VALUES (4, 10, 'alice@x.io', 'archived', FALSE, 10)")
            .unwrap();
        // Duplicate email with active = TRUE MUST FAIL!
        assert!(db
            .execute_sql("INSERT INTO accounts VALUES (5, 10, 'alice@x.io', 'dup', TRUE, 20)")
            .is_err());
        // UPDATE promoting inactive duplicate to active = TRUE MUST FAIL!
        assert!(db
            .execute_sql("UPDATE accounts SET active = TRUE WHERE id = 2")
            .is_err());
        // ON CONFLICT DO UPDATE resolves against partial CREATE UNIQUE INDEX!
        db.execute_sql(
            "INSERT INTO accounts VALUES (99, 10, 'alice@x.io', 'upserted', TRUE, 999)
             ON CONFLICT (email) DO UPDATE SET score = EXCLUDED.score",
        )
        .unwrap();
        let upserted = db
            .execute_sql("SELECT id, score FROM accounts WHERE id = 1")
            .unwrap();
        assert_eq!(upserted.rows, vec![vec![Value::Int64(1), Value::Int64(999)]]);

        // Composite UNIQUE index allows NULL tuples, rejects duplicate non-NULL tuples!
        db.execute_sql("CREATE UNIQUE INDEX idx_tenant_slug ON accounts (tenant_id, slug)")
            .unwrap();
        db.execute_sql("INSERT INTO accounts VALUES (6, 10, 'n1@x.io', NULL, FALSE, 1)")
            .unwrap();
        db.execute_sql("INSERT INTO accounts VALUES (7, 10, 'n2@x.io', NULL, FALSE, 2)")
            .unwrap();
        assert!(db
            .execute_sql("INSERT INTO accounts VALUES (8, 10, 'dup_slug@x.io', 'main', FALSE, 3)")
            .is_err());

        // --------------------------------------------------------------------
        // 4. Connection Explicit Transaction Full DML Parity (CHECK, UNIQUE INDEX,
        //    synthetic_pk, ON UPDATE CASCADE, UPDATE FROM, DELETE USING, Trigger + SAVEPOINT!)
        // --------------------------------------------------------------------
        db.execute_sql(
            "CREATE TABLE depts (
                id BIGINT PRIMARY KEY CHECK (id > 0),
                name TEXT
            )",
        )
        .unwrap();
        db.execute_sql(
            "CREATE TABLE emps (
                id BIGINT PRIMARY KEY,
                dept_id BIGINT REFERENCES depts(id) ON UPDATE CASCADE ON DELETE CASCADE,
                salary BIGINT CHECK (salary >= 0)
            )",
        )
        .unwrap();
        db.execute_sql("CREATE TABLE bonuses (emp_id BIGINT PRIMARY KEY, delta BIGINT)")
            .unwrap();
        db.execute_sql("CREATE TABLE txn_audit (id SERIAL PRIMARY KEY, kind TEXT, ref_id BIGINT)")
            .unwrap();
        db.execute_sql(
            "CREATE TABLE pair_items (k1 TEXT, k2 BIGINT, qty BIGINT CHECK (qty > 0), PRIMARY KEY (k1, k2))",
        )
        .unwrap();
        db.execute_sql(
            "CREATE TRIGGER trg_emp_ins AFTER INSERT ON emps FOR EACH ROW
             BEGIN
                 INSERT INTO txn_audit (kind, ref_id) VALUES ('emp_ins', NEW.id);
             END",
        )
        .unwrap();

        db.execute_sql("INSERT INTO depts VALUES (10, 'Eng')").unwrap();
        db.execute_sql("INSERT INTO bonuses VALUES (1, 500)").unwrap();

        let mut conn = Connection::new(db.clone());
        conn.execute_sql("BEGIN").unwrap();

        // CHECK constraint enforced inside explicit transaction
        assert!(conn
            .execute_sql("INSERT INTO emps VALUES (1, 10, -50)")
            .is_err());
        // Valid insert fires AFTER INSERT trigger inside same transaction!
        conn.execute_sql("INSERT INTO emps VALUES (1, 10, 1000)")
            .unwrap();
        let audit_in_txn = conn
            .execute_sql("SELECT kind, ref_id FROM txn_audit")
            .unwrap();
        assert_eq!(
            audit_in_txn.rows,
            vec![vec![Value::Text("emp_ins".into()), Value::Int64(1)]]
        );

        // Composite PK (synthetic_pk) INSERT + UPDATE inside explicit transaction!
        conn.execute_sql("INSERT INTO pair_items VALUES ('bolt', 1, 5)")
            .unwrap();
        assert!(conn
            .execute_sql("INSERT INTO pair_items VALUES ('bolt', 1, 9)")
            .is_err()); // Duplicate composite PK rejected in txn!
        conn.execute_sql("UPDATE pair_items SET qty = 12 WHERE k1 = 'bolt' AND k2 = 1")
            .unwrap();

        // UPDATE ... FROM inside explicit transaction!
        conn.execute_sql(
            "UPDATE emps SET salary = emps.salary + b.delta FROM bonuses b WHERE emps.id = b.emp_id",
        )
        .unwrap();
        assert_eq!(
            conn.execute_sql("SELECT salary FROM emps WHERE id = 1").unwrap().rows,
            vec![vec![Value::Int64(1500)]]
        );

        // SAVEPOINT + ON UPDATE CASCADE + Trigger rollback atomicity!
        conn.execute_sql("SAVEPOINT sp_cascade").unwrap();
        conn.execute_sql("UPDATE depts SET id = 20 WHERE id = 10")
            .unwrap();
        assert_eq!(
            conn.execute_sql("SELECT dept_id FROM emps WHERE id = 1").unwrap().rows,
            vec![vec![Value::Int64(20)]]
        );
        conn.execute_sql("INSERT INTO emps VALUES (2, 20, 2000)")
            .unwrap();
        assert_eq!(
            conn.execute_sql("SELECT COUNT(*) FROM txn_audit").unwrap().rows,
            vec![vec![Value::Int64(2)]]
        );

        // ROLLBACK TO SAVEPOINT must undo BOTH ON UPDATE CASCADE AND the trigger's audit row!
        conn.execute_sql("ROLLBACK TO SAVEPOINT sp_cascade").unwrap();
        assert_eq!(
            conn.execute_sql("SELECT dept_id FROM emps WHERE id = 1").unwrap().rows,
            vec![vec![Value::Int64(10)]]
        );
        assert_eq!(
            conn.execute_sql("SELECT COUNT(*) FROM txn_audit").unwrap().rows,
            vec![vec![Value::Int64(1)]]
        );

        // DELETE ... USING inside explicit transaction!
        conn.execute_sql("INSERT INTO emps VALUES (3, 10, 700)").unwrap();
        conn.execute_sql("INSERT INTO bonuses VALUES (3, 0)").unwrap();
        conn.execute_sql("DELETE FROM emps USING bonuses b WHERE emps.id = b.emp_id AND b.delta = 0")
            .unwrap();
        assert_eq!(
            conn.execute_sql("SELECT id FROM emps ORDER BY id ASC").unwrap().rows,
            vec![vec![Value::Int64(1)]]
        );

        conn.execute_sql("COMMIT").unwrap();
        drop(conn);

        // --------------------------------------------------------------------
        // 5. Persistence across full database reopen (DECIMAL, DATE, TIME, UUID, ARRAY, UNIQUE INDEX!)
        // --------------------------------------------------------------------
        db.checkpoint().unwrap();
        drop(db);

        let db2 = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        let r_reopen = db2
            .execute_sql("SELECT amount, d, t, uid, tags[2] FROM ledger WHERE id = 1")
            .unwrap();
        assert_eq!(
            r_reopen.rows[0],
            vec![
                Value::Decimal(dovetail_common::Decimal::parse_str("0.10").unwrap()),
                Value::Date(dovetail_common::parse_date_str("2026-06-15").unwrap()),
                Value::Time(dovetail_common::parse_time_str("09:30:00").unwrap()),
                Value::Uuid(dovetail_common::parse_uuid_str("550e8400-e29b-41d4-a716-446655440000").unwrap()),
                Value::Text("db".into()),
            ]
        );
        // Persisted partial UNIQUE INDEX still enforces uniqueness after reopen!
        assert!(db2
            .execute_sql("INSERT INTO accounts VALUES (50, 10, 'alice@x.io', 'after_reopen', TRUE, 1)")
            .is_err());
        // Persisted transactional commit survived reopen!
        assert_eq!(
            db2.execute_sql("SELECT salary FROM emps WHERE id = 1").unwrap().rows,
            vec![vec![Value::Int64(1500)]]
        );
        assert_eq!(
            db2.execute_sql("SELECT qty FROM pair_items WHERE k1 = 'bolt' AND k2 = 1").unwrap().rows,
            vec![vec![Value::Int64(12)]]
        );

        drop(db2);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);
    }

    #[test]
    fn multi_statement_batch_execute_for_database_connection_triggers_and_prepared() {
        let mut db_path = std::env::temp_dir();
        db_path.push("dovetail_batch_exec_test.dtdb");
        let wal_path = wal_path_for(&db_path);
        let lock_path = dovetail_storage::FileLock::lock_path_for(&db_path);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);

        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());

        // 1. Empty / comment-only input returns empty result without error
        let empty = db.execute_sql("  ;;; -- comment only\n /* block; */ ").unwrap();
        assert_eq!(empty.rows_affected, 0);
        assert!(empty.columns.is_empty());

        // 2. Single execute_sql call with DDL + Trigger (BEGIN..END with internal `;` & CASE..END) + View + DML + SELECT!
        let res = db
            .execute_sql(
                r#"
                -- schema setup
                CREATE TABLE tasks (id BIGINT PRIMARY KEY, title TEXT, priority INT);
                CREATE TABLE task_log (id SERIAL PRIMARY KEY, msg TEXT);
                CREATE VIEW high_tasks AS SELECT id, title FROM tasks WHERE priority >= 5;
                CREATE TRIGGER trg_task_ins AFTER INSERT ON tasks FOR EACH ROW
                BEGIN
                    INSERT INTO task_log (msg) VALUES (
                        CASE WHEN NEW.priority >= 5 THEN 'high;prio' ELSE 'normal;prio' END
                    );
                END;
                INSERT INTO tasks VALUES (1, 'build;engine', 10), (2, 'write''s;docs', 2);
                SELECT id, title FROM high_tasks ORDER BY id ASC;
                "#,
            )
            .unwrap();
        assert_eq!(res.columns, vec!["id", "title"]);
        assert_eq!(
            res.rows,
            vec![vec![Value::Int64(1), Value::Text("build;engine".into())]]
        );

        // 3. execute_sql_batch returns every individual QueryResult (e.g. for multi-tab Studio results!)
        let batch_res = db
            .execute_sql_batch(
                "SELECT COUNT(*) FROM tasks; SELECT msg FROM task_log ORDER BY id ASC;",
            )
            .unwrap();
        assert_eq!(batch_res.len(), 2);
        assert_eq!(batch_res[0].rows, vec![vec![Value::Int64(2)]]);
        assert_eq!(
            batch_res[1].rows,
            vec![
                vec![Value::Text("high;prio".into())],
                vec![Value::Text("normal;prio".into())],
            ]
        );

        // 4. Stateful Connection multi-statement transaction + SAVEPOINT + SELECT + COMMIT in ONE call!
        let mut conn = Connection::new(db.clone());
        let txn_res = conn
            .execute_sql(
                r#"
                BEGIN;
                INSERT INTO tasks VALUES (3, 'keep;me', 8);
                SAVEPOINT sp1;
                INSERT INTO tasks VALUES (4, 'drop;me', 9);
                ROLLBACK TO SAVEPOINT sp1;
                SELECT id, title FROM tasks WHERE id >= 3 ORDER BY id ASC;
                COMMIT;
                "#,
            )
            .unwrap();
        assert!(!conn.in_transaction());
        // COMMIT follows SELECT with empty result, so the SELECT result is surfaced!
        assert_eq!(
            txn_res.rows,
            vec![vec![Value::Int64(3), Value::Text("keep;me".into())]]
        );

        // 5. PreparedStatement multi-statement batch + cumulative rows_affected!
        let prep = conn
            .prepare("INSERT INTO tasks VALUES (10, 'p1', 1); INSERT INTO tasks VALUES (11, 'p2', 1);")
            .unwrap();
        let prep_res = conn.execute_prepared(&prep, &[]).unwrap();
        assert_eq!(prep_res.rows_affected, 2);

        drop(conn);
        db.checkpoint().unwrap();
        drop(db);

        // 6. Trigger and View created inside a batch persist cleanly across reopen!
        let db2 = Database::open(&db_path, DatabaseOptions::default()).unwrap();
        db2.execute_sql("INSERT INTO tasks VALUES (20, 'after;reopen', 7)")
            .unwrap();
        let high_after = db2
            .execute_sql("SELECT id FROM high_tasks ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            high_after.rows,
            vec![
                vec![Value::Int64(1)],
                vec![Value::Int64(3)],
                vec![Value::Int64(20)],
            ]
        );
        let log_cnt = db2
            .execute_sql("SELECT COUNT(*) FROM task_log")
            .unwrap();
        assert_eq!(log_cnt.rows, vec![vec![Value::Int64(6)]]);

        drop(db2);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&wal_path);
        let _ = std::fs::remove_file(&lock_path);
    }

    #[test]
    fn vacuum_into_hot_online_snapshot_backup_full_catalog_and_encrypted() {
        let tmp = std::env::temp_dir();
        let src_path = tmp.join("dovetail_vinto_src.dtdb");
        let dst_path = tmp.join("dovetail_vinto_backup.dtdb");
        let enc_src = tmp.join("dovetail_vinto_enc_src.dtdb");
        let enc_dst = tmp.join("dovetail_vinto_enc_backup.dtdb");
        for p in [&src_path, &dst_path, &enc_src, &enc_dst] {
            let _ = std::fs::remove_file(p);
            let _ = std::fs::remove_file(wal_path_for(p));
            let _ = std::fs::remove_file(dovetail_storage::FileLock::lock_path_for(p));
        }

        // 1. Populate live database with rich types, JSONB, FTS, Partial UNIQUE Index, View, Trigger, Temp table
        let db = Arc::new(Database::open(&src_path, DatabaseOptions::default()).unwrap());
        db.execute_sql(
            r#"
            CREATE TABLE articles (
                id SERIAL PRIMARY KEY,
                title TEXT,
                price DECIMAL(10, 2),
                published DATE,
                doc JSONB,
                tags TEXT[],
                active BOOL
            );
            CREATE TABLE audit_bak (id SERIAL PRIMARY KEY, ref_id BIGINT);
            CREATE TEMP TABLE ephemeral_scratch (id BIGINT PRIMARY KEY);
            INSERT INTO ephemeral_scratch VALUES (1);
            CREATE UNIQUE INDEX idx_art_title_active ON articles (title) WHERE active = TRUE;
            CREATE INDEX idx_art_fts ON articles USING FTS (title);
            CREATE VIEW active_articles AS SELECT id, title, price FROM articles WHERE active = TRUE;
            CREATE TRIGGER trg_art_ins AFTER INSERT ON articles FOR EACH ROW
            BEGIN
                INSERT INTO audit_bak (ref_id) VALUES (NEW.id);
            END;
            INSERT INTO articles (title, price, published, doc, tags, active) VALUES
                ('Rust Embedded Database', DECIMAL '49.99', DATE '2026-06-15', '{"city":"Istanbul"}', ARRAY['rust','db'], TRUE),
                ('Archive Draft', DECIMAL '10.00', DATE '2026-01-01', '{"city":"Ankara"}', ARRAY['draft'], FALSE);
            "#,
        )
        .unwrap();

        // 2. Open an uncommitted transaction on live DB (must NOT leak into hot snapshot backup!)
        let mut live_conn = Connection::new(db.clone());
        live_conn.execute_sql("BEGIN").unwrap();
        live_conn
            .execute_sql("UPDATE articles SET price = DECIMAL '999.99' WHERE id = 1")
            .unwrap();
        // VACUUM INTO inside active transaction must be rejected
        assert!(live_conn
            .execute_sql(&format!(
                "VACUUM INTO '{}'",
                dst_path.to_string_lossy().replace('\\', "/")
            ))
            .is_err());

        // 3. Run hot VACUUM INTO from live Database while source DB + active txn are STILL OPEN!
        let v_res = db
            .execute_sql_params(
                "VACUUM INTO $1",
                &[Value::Text(dst_path.to_string_lossy().into_owned())],
            )
            .unwrap();
        assert_eq!(v_res.rows_affected, 4); // 2 articles + 2 audit_bak rows (temp table excluded!)

        // Target must be a single clean .dtdb file with NO stray .dtwal or .lock!
        assert!(dst_path.exists());
        assert!(!wal_path_for(&dst_path).exists());
        assert!(!dovetail_storage::FileLock::lock_path_for(&dst_path).exists());

        // Overwriting an existing backup file must fail safely
        assert!(db.vacuum_into(&dst_path).is_err());

        // 4. Open backup independently WHILE live DB is still open & verify EVERYTHING!
        let bak = Database::open(&dst_path, DatabaseOptions::default()).unwrap();
        // Temp table was NOT backed up
        assert!(bak.table_id("ephemeral_scratch").is_none());
        // Uncommitted price=999.99 did NOT leak into backup — snapshot has exact committed 49.99!
        let r = bak
            .execute_sql("SELECT title, price, published, doc->>'$.city', tags[1] FROM articles WHERE id = 1")
            .unwrap();
        assert_eq!(
            r.rows[0],
            vec![
                Value::Text("Rust Embedded Database".into()),
                Value::Decimal(dovetail_common::Decimal::parse_str("49.99").unwrap()),
                Value::Date(dovetail_common::parse_date_str("2026-06-15").unwrap()),
                Value::Text("Istanbul".into()),
                Value::Text("rust".into()),
            ]
        );
        // FTS index works in backup!
        let fts_r = bak
            .execute_sql("SELECT id FROM articles WHERE title @@ 'embedded'")
            .unwrap();
        assert_eq!(fts_r.rows, vec![vec![Value::Int64(1)]]);
        // View works in backup!
        let view_r = bak.execute_sql("SELECT id FROM active_articles").unwrap();
        assert_eq!(view_r.rows, vec![vec![Value::Int64(1)]]);
        // Partial UNIQUE index works in backup!
        assert!(bak
            .execute_sql(
                "INSERT INTO articles (title, price, published, doc, tags, active)
                 VALUES ('Rust Embedded Database', DECIMAL '1.00', DATE '2026-06-16', '{}', ARRAY['x'], TRUE)"
            )
            .is_err());
        // Trigger + SERIAL continuation work in backup!
        // (Note: the rejected UNIQUE insert above consumed SERIAL id=3, so this insert gets id=4)
        bak.execute_sql(
            "INSERT INTO articles (title, price, published, doc, tags, active)
             VALUES ('New Post In Backup', DECIMAL '5.00', DATE '2026-06-17', '{}', ARRAY['new'], TRUE)",
        )
        .unwrap();
        let audit_r = bak
            .execute_sql("SELECT ref_id FROM audit_bak ORDER BY id ASC")
            .unwrap();
        assert_eq!(
            audit_r.rows,
            vec![
                vec![Value::Int64(1)],
                vec![Value::Int64(2)],
                vec![Value::Int64(4)],
            ]
        );

        drop(bak);
        live_conn.execute_sql("ROLLBACK").unwrap();
        drop(live_conn);
        drop(db);

        // 5. Encrypted Database hot backup preserves AEAD encryption!
        let key = [0x42u8; 32];
        let enc_db = Database::open(
            &enc_src,
            DatabaseOptions {
                encryption_key: Some(key),
                ..Default::default()
            },
        )
        .unwrap();
        enc_db
            .execute_sql("CREATE TABLE secrets (id BIGINT PRIMARY KEY, val TEXT); INSERT INTO secrets VALUES (1, 'top-secret');")
            .unwrap();
        enc_db.vacuum_into(&enc_dst).unwrap();
        drop(enc_db);

        // Opening encrypted backup without key MUST fail!
        assert!(Database::open(&enc_dst, DatabaseOptions::default()).is_err());
        // Opening with correct key succeeds with exact data!
        let enc_bak = Database::open(
            &enc_dst,
            DatabaseOptions {
                encryption_key: Some(key),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(
            enc_bak.execute_sql("SELECT val FROM secrets WHERE id = 1").unwrap().rows,
            vec![vec![Value::Text("top-secret".into())]]
        );
        drop(enc_bak);

        for p in [&src_path, &dst_path, &enc_src, &enc_dst] {
            let _ = std::fs::remove_file(p);
            let _ = std::fs::remove_file(wal_path_for(p));
            let _ = std::fs::remove_file(dovetail_storage::FileLock::lock_path_for(p));
        }
    }
}
