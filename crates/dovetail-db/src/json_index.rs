use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

use dovetail_common::{DataType, DovetailError, PageId, Result, TableId, TableSchema};
use dovetail_json::{
    compile_json_path, extract_gin_contains_query_tokens, extract_gin_doc_tokens,
    gin_key_exists_token, op_contains, CompiledPathStep, DjbRef, DjbTag, JsonKeyDict,
};
use crate::fts::FtsNode;
use dovetail_storage::{decode_i64_key, encode_i64_key, BTree, RowView};
use dovetail_txn::{Snapshot, TxnManager, VersionPositions, VersionStore};

/// Secondary index kind backed by DovetailDB's 16KB Hinted B+Tree.
#[derive(Clone)]
pub enum JsonIndexKind {
    /// General scalar B+Tree index on any non-JSON column (supports `=`, `>`, `>=`, `<`, `<=`, `BETWEEN`).
    ScalarBTree,
    /// Expression B+Tree index over a specific JSON path (e.g. `((doc->>'$.address.city'))`).
    PathExpression {
        path_str: String,
        compiled_path: Vec<CompiledPathStep>,
    },
    /// GIN Inverted Path Index accelerating `@>`, `<@`, `?`, `?|`, `?&` containment & existence queries.
    Gin,
    /// Full-Text Search Inverted Index with Okapi BM25 ranking, prefix (`term*`), boolean, and phrase queries.
    Fts,
    /// Multi-column composite B+Tree index (e.g. `CREATE INDEX idx ON t (a, b)`) supporting leftmost-prefix lookups.
    CompositeBTree {
        col_indices: Vec<usize>,
    },
}

pub struct JsonIndex {
    pub name: String,
    pub json_col_idx: usize,
    pub kind: JsonIndexKind,
    pub tree: Arc<BTree>,
    /// Optional Partial Index filter (`CREATE INDEX ... WHERE <predicate>`): `(raw_sql, ast, json_dict)`.
    pub predicate: Option<(String, dovetail_sql::Expr, Arc<JsonKeyDict>)>,
    /// True for `CREATE UNIQUE INDEX` (enforces uniqueness on insert/update/backfill).
    pub unique: bool,
    /// `Database::ddl_epoch` that `CREATE INDEX` ended with; 0 if no transaction can predate the index.
    pub(crate) created_epoch: u64,
    pub(crate) old_keys: OldKeys,
    pub(crate) key_changes: KeyChanges,
}

/// Tells readers whether the current keys of an index are exactly those that their snapshot sees. That is
/// so most of the time, because most writes do not change indexed columns, and then the old row versions
/// do not matter. Not maintained for GIN and full-text indexes.
#[repr(align(64))]
pub(crate) struct KeyChanges {
    /// Incremented before each change of the keys.
    changes: AtomicU64,
    /// Autocommit writes that change keys and have not committed yet. Unlike other transactions, they
    /// are not in the list of active ones.
    open: AtomicU64,
    /// All transactions that made this many `changes` have ended, none after `settled_ts`.
    settled: AtomicU64,
    settled_ts: AtomicU64,
    /// A number of `changes`, and a transaction id that is higher than those of who made them.
    seen: Mutex<(u64, u64)>,
}

impl Default for KeyChanges {
    fn default() -> Self {
        Self {
            changes: AtomicU64::new(1),
            open: AtomicU64::new(0),
            settled: AtomicU64::new(0),
            settled_ts: AtomicU64::new(0),
            seen: Mutex::new((0, 0)),
        }
    }
}

/// An autocommit write that changes keys of an index. To be dropped after it has committed.
pub(crate) struct KeyChange(Arc<JsonIndex>);

impl Drop for KeyChange {
    fn drop(&mut self) {
        self.0.key_changes.open.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Index keys of the old row versions in the version store, so that a lookup finds those as quickly as
/// the current versions in the tree. Only lookups update it. It may contain keys of versions that are
/// gone, so the rows found must be checked.
#[derive(Default)]
pub(crate) struct OldKeys {
    state: RwLock<OldKeysState>,
    in_use: AtomicBool,
}

#[derive(Default)]
struct OldKeysState {
    keys: BTreeSet<Vec<u8>>,
    positions: VersionPositions,
    /// `VersionStore::additions` that `keys` covers.
    additions: u64,
    /// Versions added since `keys` was last empty.
    versions: usize,
}

impl OldKeys {
    /// Frees the memory. The next lookup starts over with the versions that exist then.
    pub(crate) fn clear(&self) {
        if self.in_use.load(Ordering::Acquire) {
            let mut state = self.state.write().unwrap();
            *state = OldKeysState::default();
            self.in_use.store(false, Ordering::Release);
        }
    }
}

/// Where an index lookup reads: the tree with the current version of each row, or the old versions.
#[derive(Clone, Copy)]
pub(crate) enum IndexKeys<'a> {
    Current(&'a BTree),
    Old(&'a BTreeSet<Vec<u8>>),
}

/// Read access to `OldKeys`.
pub(crate) struct OldKeysGuard<'a>(RwLockReadGuard<'a, OldKeysState>);

impl OldKeysGuard<'_> {
    pub(crate) fn keys(&self) -> IndexKeys<'_> {
        IndexKeys::Old(&self.0.keys)
    }
}

/// Count and order-independent checksum of index entries: compares an index with its table without
/// keeping all entries in memory.
#[derive(Default, PartialEq)]
pub(crate) struct EntrySet {
    pub(crate) count: u64,
    checksum: u64,
}

impl EntrySet {
    pub(crate) fn add(&mut self, entry: &(impl std::hash::Hash + ?Sized)) {
        use std::hash::Hasher;
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        entry.hash(&mut hasher);
        self.count += 1;
        self.checksum = self.checksum.wrapping_add(hasher.finish());
    }
}

pub type SecondaryIndex = JsonIndex;

/// Order-preserving IEEE-754 f64 key encoding (positive flips sign bit; negative flips all bits).
#[inline]
pub fn encode_f64_key(v: f64) -> [u8; 8] {
    let norm = if v == 0.0 { 0.0f64 } else { v };
    let bits = norm.to_bits();
    let ordered = if (bits & (1u64 << 63)) != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    };
    ordered.to_be_bytes()
}

/// Encodes a B+Tree key for a text/expression entry: `[ 0x02 | val_bytes | 0x00 | pk_be(8) ]`.
pub fn encode_expr_str_key(val: &str, pk_be: &[u8; 8]) -> Vec<u8> {
    let b = val.as_bytes();
    let mut k = Vec::with_capacity(1 + b.len() + 1 + 8);
    k.push(0x02);
    k.extend_from_slice(b);
    k.push(0x00);
    k.extend_from_slice(pk_be);
    k
}

/// Encodes a B+Tree key for an i64/timestamp entry: `[ 0x01 | i64_be(8) | pk_be(8) ]`.
pub fn encode_expr_i64_key(val: i64, pk_be: &[u8; 8]) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = 0x01;
    k[1..9].copy_from_slice(&encode_i64_key(val));
    k[9..17].copy_from_slice(pk_be);
    k
}

pub fn encode_bool_key(val: bool, pk_be: &[u8; 8]) -> [u8; 10] {
    let mut k = [0u8; 10];
    k[0] = 0x03;
    k[1] = val as u8;
    k[2..10].copy_from_slice(pk_be);
    k
}

pub fn encode_f64_idx_key(val: f64, pk_be: &[u8; 8]) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = 0x04;
    k[1..9].copy_from_slice(&encode_f64_key(val));
    k[9..17].copy_from_slice(pk_be);
    k
}

/// Tag byte for packed 512-PK delta-varint GIN posting buckets.
/// Key layout: `[ 0x01 | token_bytes | 0x00 | bucket_hi_be(7) ]`
/// Value layout: unsigned LEB128 varint stream `[ first_off, delta_1, delta_2, ... ]` (offsets in 0..512).
const GIN_BUCKET_TAG: u8 = 0x01;

#[inline]
fn pk_to_ordered_u64(pk: i64) -> u64 {
    (pk as u64) ^ (1u64 << 63)
}

#[inline]
fn ordered_u64_to_pk(ord: u64) -> i64 {
    (ord ^ (1u64 << 63)) as i64
}

#[inline]
fn encode_gin_bucket_key(token: &[u8], bucket_hi: u64) -> Vec<u8> {
    let hi_be = bucket_hi.to_be_bytes(); // top byte is always 0 (55-bit bucket id)
    let mut k = Vec::with_capacity(1 + token.len() + 1 + 7);
    k.push(GIN_BUCKET_TAG);
    k.extend_from_slice(token);
    k.push(0x00);
    k.extend_from_slice(&hi_be[1..8]);
    k
}

#[inline]
fn decode_bucket_hi_7(bytes: &[u8]) -> u64 {
    let mut b = [0u8; 8];
    b[1..8].copy_from_slice(bytes);
    u64::from_be_bytes(b)
}

#[inline]
fn push_varint_u16(mut v: u16, out: &mut Vec<u8>) {
    while v >= 0x80 {
        out.push(((v as u8) & 0x7F) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

#[inline]
fn read_varint_u16(bytes: &[u8], pos: &mut usize) -> Option<u16> {
    let mut res = 0u16;
    let mut shift = 0u32;
    while *pos < bytes.len() {
        let b = bytes[*pos];
        *pos += 1;
        res |= ((b & 0x7F) as u16) << shift;
        if (b & 0x80) == 0 {
            return Some(res);
        }
        shift += 7;
        if shift >= 16 {
            return None;
        }
    }
    None
}

fn encode_gin_bucket_offsets(sorted_offsets: &[u16], out: &mut Vec<u8>) {
    out.clear();
    if sorted_offsets.is_empty() {
        return;
    }
    let mut prev = sorted_offsets[0];
    push_varint_u16(prev, out);
    for &off in &sorted_offsets[1..] {
        push_varint_u16(off - prev, out);
        prev = off;
    }
}

fn decode_gin_bucket_offsets(bytes: &[u8], out: &mut Vec<u16>) {
    out.clear();
    let mut pos = 0usize;
    let Some(mut cur) = read_varint_u16(bytes, &mut pos) else {
        return;
    };
    out.push(cur);
    while pos < bytes.len() {
        let Some(delta) = read_varint_u16(bytes, &mut pos) else {
            break;
        };
        cur = cur.saturating_add(delta);
        out.push(cur);
    }
}

fn decode_gin_bucket_pks(bucket_hi: u64, bytes: &[u8], out: &mut Vec<i64>) {
    let base = bucket_hi << 9;
    let mut pos = 0usize;
    let Some(mut cur) = read_varint_u16(bytes, &mut pos) else {
        return;
    };
    out.push(ordered_u64_to_pk(base | (cur as u64)));
    while pos < bytes.len() {
        let Some(delta) = read_varint_u16(bytes, &mut pos) else {
            break;
        };
        cur = cur.saturating_add(delta);
        out.push(ordered_u64_to_pk(base | (cur as u64)));
    }
}

fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut end = prefix.to_vec();
    for b in end.iter_mut().rev() {
        if *b < 0xFF {
            *b += 1;
            return Some(end);
        }
    }
    None
}

// ---------- Persistent Index Catalog Encoding ----------
// Catalog key: `[ 0xFE, 0x01 | table_id_be(4) | name_bytes ]`

pub const INDEX_CATALOG_PREFIX: [u8; 2] = [0xFE, 0x01];
const INDEX_PREDICATE_MAGIC: u8 = 0xD0;
const INDEX_UNIQUE_MAGIC: u8 = 0xD1;

pub fn index_catalog_key(table_id: TableId, index_name: &str) -> Vec<u8> {
    let nb = index_name.as_bytes();
    let mut k = Vec::with_capacity(6 + nb.len());
    k.extend_from_slice(&INDEX_CATALOG_PREFIX);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(nb);
    k
}

pub struct PersistedIndexMeta {
    pub kind_tag: u8, // 1=ScalarBTree, 6=PathExpression (2 before), 3=Gin, 4=Fts, 5=CompositeBTree
    pub table_id: TableId,
    pub col_idx: usize,
    pub root_page_id: PageId,
    pub name: String,
    pub path_str: String,
    pub predicate_sql: Option<String>,
    pub unique: bool,
}

/// Path indexes with this tag hold every value as text, like `->>` returns it.
pub(crate) const PATH_INDEX_TAG: u8 = 6;
/// These hold integers in another form and no other numbers or booleans. They are rebuilt.
pub(crate) const OLD_PATH_INDEX_TAG: u8 = 2;

/// Text of the value that a path index stores for `doc`. Objects and arrays are not indexed.
pub(crate) fn json_path_text(doc: DjbRef<'_>, path: &[CompiledPathStep]) -> Option<String> {
    let value = doc.extract_compiled_path(path)?;
    match value.tag() {
        DjbTag::Array | DjbTag::Object => None,
        DjbTag::String => Some(value.as_str()?.to_owned()),
        // Only objects need the keys.
        _ => value.to_pg_text(&JsonKeyDict::new()),
    }
}

/// True if a path index may not contain all rows whose value has this text.
pub(crate) fn may_be_json_container(text: &str) -> bool {
    text.starts_with(['{', '['])
}

pub fn encode_index_catalog_entry(table_id: TableId, idx: &JsonIndex) -> Vec<u8> {
    let (kind_tag, path_owned): (u8, String) = match &idx.kind {
        JsonIndexKind::ScalarBTree => (1, String::new()),
        JsonIndexKind::PathExpression { path_str, .. } => (PATH_INDEX_TAG, path_str.clone()),
        JsonIndexKind::Gin => (3, String::new()),
        JsonIndexKind::Fts => (4, String::new()),
        JsonIndexKind::CompositeBTree { col_indices } => {
            let joined = col_indices
                .iter()
                .map(|c| c.to_string())
                .collect::<Vec<_>>()
                .join(",");
            (5, joined)
        }
    };
    let nb = idx.name.as_bytes();
    let pb = path_owned.as_bytes();
    let mut out = Vec::with_capacity(28 + nb.len() + pb.len());
    out.push(kind_tag);
    out.extend_from_slice(&table_id.to_le_bytes());
    out.extend_from_slice(&(idx.json_col_idx as u32).to_le_bytes());
    out.extend_from_slice(&idx.tree.root_page_id().to_le_bytes());
    out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
    out.extend_from_slice(nb);
    out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
    out.extend_from_slice(pb);
    if let Some((ref pred_sql, _, _)) = idx.predicate {
        let prb = pred_sql.as_bytes();
        out.push(INDEX_PREDICATE_MAGIC);
        out.extend_from_slice(&(prb.len() as u16).to_le_bytes());
        out.extend_from_slice(prb);
    }
    if idx.unique {
        out.push(INDEX_UNIQUE_MAGIC);
        out.push(1u8);
    }
    out
}

pub fn decode_index_catalog_entry(buf: &[u8]) -> Result<PersistedIndexMeta> {
    if buf.len() < 17 {
        return Err(DovetailError::Corruption("Truncated index catalog entry".into()));
    }
    let kind_tag = buf[0];
    let table_id = u32::from_le_bytes(buf[1..5].try_into().unwrap());
    let col_idx = u32::from_le_bytes(buf[5..9].try_into().unwrap()) as usize;
    let root_page_id = u32::from_le_bytes(buf[9..13].try_into().unwrap());
    let nlen = u16::from_le_bytes(buf[13..15].try_into().unwrap()) as usize;
    if 15 + nlen + 2 > buf.len() {
        return Err(DovetailError::Corruption("Truncated index name".into()));
    }
    let name = std::str::from_utf8(&buf[15..15 + nlen])
        .map_err(|_| DovetailError::Corruption("Invalid UTF-8 index name".into()))?
        .to_owned();
    let p_off = 15 + nlen;
    let plen = u16::from_le_bytes(buf[p_off..p_off + 2].try_into().unwrap()) as usize;
    if p_off + 2 + plen > buf.len() {
        return Err(DovetailError::Corruption("Truncated index path".into()));
    }
    let path_str = std::str::from_utf8(&buf[p_off + 2..p_off + 2 + plen])
        .map_err(|_| DovetailError::Corruption("Invalid UTF-8 index path".into()))?
        .to_owned();

    let mut predicate_sql = None;
    let mut tail = p_off + 2 + plen;
    if tail + 3 <= buf.len() && buf[tail] == INDEX_PREDICATE_MAGIC {
        let pr_len = u16::from_le_bytes(buf[tail + 1..tail + 3].try_into().unwrap()) as usize;
        if tail + 3 + pr_len <= buf.len() {
            if let Ok(s) = std::str::from_utf8(&buf[tail + 3..tail + 3 + pr_len]) {
                predicate_sql = Some(s.to_owned());
            }
            tail += 3 + pr_len;
        }
    }
    let mut unique = false;
    if tail + 2 <= buf.len() && buf[tail] == INDEX_UNIQUE_MAGIC {
        unique = buf[tail + 1] != 0;
    }

    Ok(PersistedIndexMeta {
        kind_tag,
        table_id,
        col_idx,
        root_page_id,
        name,
        path_str,
        predicate_sql,
        unique,
    })
}

impl JsonIndex {
    /// The same index, on the same tree, as `ALTER TABLE` needs it.
    pub(crate) fn copy(&self, name: &str) -> Self {
        Self {
            name: name.to_owned(),
            json_col_idx: self.json_col_idx,
            kind: self.kind.clone(),
            tree: self.tree.clone(),
            predicate: self.predicate.clone(),
            unique: self.unique,
            created_epoch: self.created_epoch,
            old_keys: OldKeys::default(),
            key_changes: KeyChanges::default(),
        }
    }

    /// The index after column number `dropped` was removed from the table; `None` if it needs that column.
    pub(crate) fn without_column(&self, name: &str, dropped: usize, column: &str) -> Option<Self> {
        let moved = |c: usize| match c.cmp(&dropped) {
            std::cmp::Ordering::Less => Some(c),
            std::cmp::Ordering::Equal => None,
            std::cmp::Ordering::Greater => Some(c - 1),
        };
        if self.predicate.as_ref().is_some_and(|(_, expr, _)| expr.uses_column(column)) {
            return None;
        }
        let mut index = self.copy(name);
        index.json_col_idx = moved(index.json_col_idx)?;
        if let JsonIndexKind::CompositeBTree { col_indices } = &mut index.kind {
            for c in col_indices {
                *c = moved(*c)?;
            }
        }
        Some(index)
    }

    /// Returns true if this index has no partial-index predicate, or if `values` satisfies it.
    pub fn values_match_predicate(
        &self,
        schema: &TableSchema,
        values: &[dovetail_common::Value],
    ) -> Result<bool> {
        let Some((_, ref pred_expr, ref dict)) = self.predicate else {
            return Ok(true);
        };
        let layout = crate::exec::expr::RowLayout::from_schema(&schema.name, schema);
        let bound = crate::exec::expr::bind_expr(pred_expr, &layout, &[])?;
        let res = crate::exec::expr::eval_bound(&bound, values, dict)?;
        Ok(crate::exec::expr::is_truthy(&res))
    }

    /// Returns true if this index has no partial-index predicate, or if `row_bytes` satisfies it.
    pub fn row_matches_predicate(&self, schema: &TableSchema, row_bytes: &[u8]) -> Result<bool> {
        if self.predicate.is_none() {
            return Ok(true);
        }
        let view = RowView::new(row_bytes, schema)?;
        let vals = view.decode_all();
        self.values_match_predicate(schema, &vals)
    }

    /// Looks up all existing PKs in this index that match `values` (for UNIQUE index / ON CONFLICT checks).
    pub fn lookup_matching_pks_for_values(
        &self,
        schema: &TableSchema,
        values: &[dovetail_common::Value],
    ) -> Result<Vec<i64>> {
        if !self.values_match_predicate(schema, values)? {
            return Ok(Vec::new());
        }
        match &self.kind {
            JsonIndexKind::ScalarBTree => {
                let val = &values[self.json_col_idx];
                match val {
                    dovetail_common::Value::Null => Ok(Vec::new()),
                    dovetail_common::Value::Text(s) => self.current_keys().lookup_expr_str(s),
                    dovetail_common::Value::Int64(n)
                    | dovetail_common::Value::Timestamp(n) | dovetail_common::Value::TimestampTz(n)
                    | dovetail_common::Value::Time(n) => self.current_keys().lookup_expr_i64(*n),
                    dovetail_common::Value::Date(d) => self.current_keys().lookup_expr_i64(*d as i64),
                    dovetail_common::Value::Bool(b) => self.current_keys().lookup_bool(*b),
                    dovetail_common::Value::Float64(f) => self.current_keys().lookup_f64(*f),
                    dovetail_common::Value::Uuid(u) => {
                        self.current_keys().lookup_expr_str(&dovetail_common::format_uuid(u))
                    }
                    dovetail_common::Value::Decimal(d) => {
                        self.current_keys().lookup_expr_str(&d.normalize().to_string())
                    }
                    _ => Ok(Vec::new()),
                }
            }
            JsonIndexKind::CompositeBTree { col_indices } => {
                let mut key_vals = Vec::with_capacity(col_indices.len());
                for &ci in col_indices {
                    if matches!(values[ci], dovetail_common::Value::Null) {
                        return Ok(Vec::new());
                    }
                    key_vals.push(values[ci].clone());
                }
                self.current_keys().lookup_composite_prefix(&key_vals)
            }
            JsonIndexKind::PathExpression { compiled_path, .. } => {
                if let dovetail_common::Value::Jsonb(ref bytes) = values[self.json_col_idx] {
                    let doc = DjbRef::new(bytes)?;
                    if let Some(text) = json_path_text(doc, compiled_path) {
                        return self.current_keys().lookup_expr_str(&text);
                    }
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Extracts all B+Tree index key(s) produced by `row_bytes` for this index.
    /// True if `lookup_expr_str(target)` on an up-to-date index would return this row.
    pub(crate) fn row_matches_expr_str(
        &self,
        schema: &TableSchema,
        row_bytes: &[u8],
        target: &str,
    ) -> Result<bool> {
        let pk_be = [0u8; 8];
        let mut keys = Vec::new();
        self.extract_keys_for_row(schema, &pk_be, row_bytes, &mut keys)?;
        Ok(keys.contains(&encode_expr_str_key(target, &pk_be)))
    }

    /// True if `lookup_gin_key_exists(key)` on an up-to-date index would return this row.
    pub(crate) fn row_matches_gin_key(
        &self,
        schema: &TableSchema,
        row_bytes: &[u8],
        key: &str,
        dict: &JsonKeyDict,
    ) -> Result<bool> {
        let Some(kid) = dict.lookup(key) else {
            return Ok(false);
        };
        if !self.row_matches_predicate(schema, row_bytes)? {
            return Ok(false);
        }
        match RowView::new(row_bytes, schema)?.get_bytes(self.json_col_idx) {
            Some(djb) => {
                let token = gin_key_exists_token(kid);
                Ok(extract_gin_doc_tokens(DjbRef::new(djb)?).iter().any(|t| t[..] == token[..]))
            }
            None => Ok(false),
        }
    }

    fn extract_keys_for_row(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        row_bytes: &[u8],
        out: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        if !self.row_matches_predicate(schema, row_bytes)? {
            return Ok(());
        }
        let view = RowView::new(row_bytes, schema)?;
        match &self.kind {
            JsonIndexKind::ScalarBTree => {
                if view.is_null(self.json_col_idx) {
                    return Ok(());
                }
                match schema.columns[self.json_col_idx].data_type {
                    DataType::Int64 | DataType::Timestamp | DataType::TimestampTz | DataType::Time => {
                        if let Some(v) = view.get_i64(self.json_col_idx) {
                            out.push(encode_expr_i64_key(v, pk_be).to_vec());
                        }
                    }
                    DataType::Date => {
                        if let dovetail_common::ValueRef::Date(d) = view.get_value(self.json_col_idx) {
                            out.push(encode_expr_i64_key(d as i64, pk_be).to_vec());
                        }
                    }
                    DataType::Text => {
                        if let Some(s) = view.get_str(self.json_col_idx) {
                            out.push(encode_expr_str_key(s, pk_be));
                        }
                    }
                    DataType::Uuid => {
                        if let dovetail_common::ValueRef::Uuid(u) = view.get_value(self.json_col_idx) {
                            out.push(encode_expr_str_key(&dovetail_common::format_uuid(&u), pk_be));
                        }
                    }
                    DataType::Decimal => {
                        if let dovetail_common::ValueRef::Decimal(d) = view.get_value(self.json_col_idx) {
                            out.push(encode_expr_str_key(&d.normalize().to_string(), pk_be));
                        }
                    }
                    DataType::Bool => {
                        if let Some(b) = view.get_bool(self.json_col_idx) {
                            out.push(encode_bool_key(b, pk_be).to_vec());
                        }
                    }
                    DataType::Float64 => {
                        if let Some(f) = view.get_f64(self.json_col_idx) {
                            out.push(encode_f64_idx_key(f, pk_be).to_vec());
                        }
                    }
                    _ => {}
                }
            }
            JsonIndexKind::PathExpression { compiled_path, .. } => {
                let Some(djb_bytes) = view.get_bytes(self.json_col_idx) else {
                    return Ok(());
                };
                let doc = DjbRef::new(djb_bytes)?;
                if let Some(text) = json_path_text(doc, compiled_path) {
                    out.push(encode_expr_str_key(&text, pk_be));
                }
            }
            JsonIndexKind::Gin => {
                // GIN handles delta-varint packed 512-PK posting buckets directly in index_row/unindex_row/index_batch.
            }
            JsonIndexKind::Fts => {
                // FTS handles posting keys + (tf, doc_len) values directly in index_row/unindex_row/index_batch.
            }
            JsonIndexKind::CompositeBTree { col_indices } => {
                let mut key = Vec::with_capacity(32);
                key.push(0x05);
                for &ci in col_indices {
                    if view.is_null(ci) {
                        key.push(0x00); // NULL sorts first
                        continue;
                    }
                    match schema.columns[ci].data_type {
                        DataType::Int64 | DataType::Timestamp | DataType::TimestampTz | DataType::Time => {
                            if let Some(v) = view.get_i64(ci) {
                                key.push(0x01);
                                key.extend_from_slice(&encode_i64_key(v));
                            } else {
                                key.push(0x00);
                            }
                        }
                        DataType::Date => {
                            if let dovetail_common::ValueRef::Date(d) = view.get_value(ci) {
                                key.push(0x01);
                                key.extend_from_slice(&encode_i64_key(d as i64));
                            } else {
                                key.push(0x00);
                            }
                        }
                        DataType::Text => {
                            if let Some(s) = view.get_str(ci) {
                                key.push(0x02);
                                key.extend_from_slice(s.as_bytes());
                                key.push(0x00);
                            } else {
                                key.push(0x00);
                            }
                        }
                        DataType::Uuid => {
                            if let dovetail_common::ValueRef::Uuid(u) = view.get_value(ci) {
                                key.push(0x02);
                                key.extend_from_slice(dovetail_common::format_uuid(&u).as_bytes());
                                key.push(0x00);
                            } else {
                                key.push(0x00);
                            }
                        }
                        DataType::Decimal => {
                            if let dovetail_common::ValueRef::Decimal(d) = view.get_value(ci) {
                                key.push(0x02);
                                key.extend_from_slice(d.normalize().to_string().as_bytes());
                                key.push(0x00);
                            } else {
                                key.push(0x00);
                            }
                        }
                        DataType::Bool => {
                            if let Some(b) = view.get_bool(ci) {
                                key.push(0x03);
                                key.push(b as u8);
                            } else {
                                key.push(0x00);
                            }
                        }
                        DataType::Float64 => {
                            if let Some(f) = view.get_f64(ci) {
                                key.push(0x04);
                                key.extend_from_slice(&encode_f64_key(f));
                            } else {
                                key.push(0x00);
                            }
                        }
                        _ => key.push(0x00),
                    }
                }
                key.extend_from_slice(pk_be);
                out.push(key);
            }
        }
        Ok(())
    }

    /// Adds the entries that the index should have for one row, for `integrity_check`.
    pub(crate) fn add_expected_entries(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        row_bytes: &[u8],
        entries: &mut EntrySet,
    ) -> Result<()> {
        if !matches!(self.kind, JsonIndexKind::Gin | JsonIndexKind::Fts) {
            let mut keys = Vec::new();
            self.extract_keys_for_row(schema, pk_be, row_bytes, &mut keys)?;
            keys.iter().for_each(|key| entries.add(key));
            return Ok(());
        }
        if !self.row_matches_predicate(schema, row_bytes)? {
            return Ok(());
        }
        let view = RowView::new(row_bytes, schema)?;
        if view.is_null(self.json_col_idx) {
            return Ok(());
        }
        if matches!(self.kind, JsonIndexKind::Fts) {
            if let Some(text) = view.get_str(self.json_col_idx) {
                crate::fts::add_expected_entries(pk_be, text, entries);
            }
        } else if let Some(djb) = view.get_bytes(self.json_col_idx) {
            let mut tokens = extract_gin_doc_tokens(DjbRef::new(djb)?);
            tokens.sort_unstable();
            tokens.dedup();
            tokens.iter().for_each(|token| entries.add(&(&token[..], decode_i64_key(pk_be))));
        }
        Ok(())
    }

    /// The entries that the index has.
    pub(crate) fn stored_entries(&self) -> Result<EntrySet> {
        let mut entries = EntrySet::default();
        let mut pks = Vec::new();
        self.tree.scan_range(None, None, |key, value| {
            match &self.kind {
                JsonIndexKind::Fts => crate::fts::add_stored_entries(key, value, &mut entries),
                JsonIndexKind::Gin if key.len() >= 9 && key[0] == GIN_BUCKET_TAG => {
                    let (token, bucket) = key[1..].split_at(key.len() - 9);
                    pks.clear();
                    decode_gin_bucket_pks(decode_bucket_hi_7(&bucket[1..]), value, &mut pks);
                    pks.iter().for_each(|pk| entries.add(&(token, *pk)));
                }
                _ => entries.add(key),
            }
            true
        })?;
        Ok(entries)
    }

    /// What no other row may share with this one in a unique index: the index key without the row's own
    /// key. `None` if the row is not restricted.
    pub(crate) fn unique_key(&self, schema: &TableSchema, row_bytes: &[u8]) -> Result<Option<Vec<u8>>> {
        if !self.unique {
            return Ok(None);
        }
        if let JsonIndexKind::CompositeBTree { col_indices } = &self.kind {
            let view = RowView::new(row_bytes, schema)?;
            if col_indices.iter().any(|&c| view.is_null(c)) {
                return Ok(None);
            }
        }
        let mut keys = Vec::new();
        self.extract_keys_for_row(schema, &[0; 8], row_bytes, &mut keys)?;
        Ok(keys.pop().map(|mut key| {
            key.truncate(key.len() - 8);
            key
        }))
    }

    /// Another row than `pk_be` that currently has `unique_key`.
    pub(crate) fn other_row_with(&self, unique_key: &[u8], pk_be: &[u8; 8]) -> Result<Option<[u8; 8]>> {
        let mut other = None;
        let end = prefix_upper_bound(unique_key);
        self.tree.scan_range(Some(unique_key), end.as_deref(), |k, _| {
            if k.len() == unique_key.len() + 8 && k.starts_with(unique_key) {
                other = <[u8; 8]>::try_from(&k[unique_key.len()..]).ok().filter(|pk| pk != pk_be);
            }
            other.is_none()
        })?;
        Ok(other)
    }

    /// Identifies `unique_key` of this index for the lock manager.
    pub(crate) fn unique_key_lock(&self, unique_key: &[u8]) -> [u8; 8] {
        use std::hash::{Hash, Hasher};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        // ALTER TABLE replaces the index but keeps its tree.
        (Arc::as_ptr(&self.tree) as usize).hash(&mut hasher);
        unique_key.hash(&mut hasher);
        hasher.finish().to_be_bytes()
    }

    /// Two rows with the same unique key, for `integrity_check`.
    pub(crate) fn find_duplicate(&self, schema: &TableSchema, table: &BTree) -> Result<Option<(i64, i64)>> {
        if !self.unique {
            return Ok(None);
        }
        let mut pairs: Vec<(i64, i64)> = Vec::new();
        let mut previous: Vec<u8> = Vec::new();
        self.tree.scan_range(None, None, |k, _| {
            let same = k.len() > 8
                && k.len() == previous.len()
                && k[..k.len() - 8] == previous[..k.len() - 8];
            if same {
                let pk = |key: &[u8]| decode_i64_key(&key[key.len() - 8..]);
                pairs.push((pk(&previous), pk(k)));
            }
            previous.clear();
            previous.extend_from_slice(k);
            true
        })?;
        // Keys with NULL may repeat.
        for (a, b) in pairs {
            if let Some(row) = table.get(&encode_i64_key(a))? {
                if self.unique_key(schema, &row)?.is_some() {
                    return Ok(Some((a, b)));
                }
            }
        }
        Ok(None)
    }

    /// Must be called before an autocommit write changes keys.
    pub(crate) fn begin_key_change(self: &Arc<Self>) -> KeyChange {
        self.key_changes.open.fetch_add(1, Ordering::SeqCst);
        self.keys_change();
        KeyChange(self.clone())
    }

    fn keys_change(&self) {
        self.key_changes.changes.fetch_add(1, Ordering::SeqCst);
    }

    /// `Some` if `current_keys` are exactly the keys of the row versions that `snapshot` sees. The lookup
    /// that follows is only valid if `keys_unchanged` says so afterwards.
    pub(crate) fn settled_keys(&self, snapshot: &Snapshot, txn_mgr: &TxnManager) -> Option<u64> {
        if matches!(self.kind, JsonIndexKind::Gin | JsonIndexKind::Fts) {
            return None;
        }
        let state = &self.key_changes;
        let changes = state.changes.load(Ordering::SeqCst);
        if state.open.load(Ordering::SeqCst) != 0 {
            return None;
        }
        if state.settled.load(Ordering::Acquire) != changes {
            let mut seen = state.seen.try_lock().ok()?;
            if seen.0 != changes {
                *seen = (changes, txn_mgr.next_txn_id_hint());
            }
            let ts = txn_mgr.all_ended_before(seen.1)?;
            state.settled_ts.fetch_max(ts, Ordering::AcqRel);
            state.settled.store(changes, Ordering::Release);
        }
        (state.settled_ts.load(Ordering::Acquire) <= snapshot.read_ts).then_some(changes)
    }

    pub(crate) fn keys_unchanged(&self, settled: u64) -> bool {
        self.key_changes.changes.load(Ordering::SeqCst) == settled
    }

    /// Whether `replace_row` would change keys.
    pub(crate) fn has_other_keys(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        old_row_bytes: Option<&[u8]>,
        new_row_bytes: &[u8],
    ) -> Result<bool> {
        let Some(old_row_bytes) = old_row_bytes else {
            return Ok(true);
        };
        if matches!(self.kind, JsonIndexKind::Gin | JsonIndexKind::Fts) {
            return Ok(true);
        }
        let (mut old, mut new) = (Vec::new(), Vec::new());
        self.extract_keys_for_row(schema, pk_be, old_row_bytes, &mut old)?;
        self.extract_keys_for_row(schema, pk_be, new_row_bytes, &mut new)?;
        Ok(old != new)
    }

    /// Replaces the entries of the old version of a row by those of the new one. Entries that both have
    /// stay in the index all the time, so that a unique key is never missing in between.
    pub(crate) fn replace_row(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        old_row_bytes: Option<&[u8]>,
        new_row_bytes: &[u8],
        lsn: u64,
    ) -> Result<()> {
        let Some(old_row_bytes) = old_row_bytes else {
            return self.index_row(schema, pk_be, new_row_bytes, lsn);
        };
        if !matches!(self.kind, JsonIndexKind::Gin | JsonIndexKind::Fts) {
            let (mut old, mut new) = (Vec::new(), Vec::new());
            self.extract_keys_for_row(schema, pk_be, old_row_bytes, &mut old)?;
            self.extract_keys_for_row(schema, pk_be, new_row_bytes, &mut new)?;
            if old != new {
                self.keys_change();
                for k in &old {
                    let _ = self.tree.delete(k, lsn)?;
                }
                for k in &new {
                    self.tree.insert(k, &[], lsn, true)?;
                }
            }
            return Ok(());
        }
        self.unindex_row(schema, pk_be, old_row_bytes, lsn)?;
        self.index_row(schema, pk_be, new_row_bytes, lsn)
    }

    /// GIN and full-text entries hold lists shared by many rows, which concurrent writers would
    /// otherwise overwrite for each other. The B-tree kinds have one entry per row.
    fn lock_posting_lists(&self) -> Option<std::sync::MutexGuard<'_, ()>> {
        matches!(self.kind, JsonIndexKind::Gin | JsonIndexKind::Fts)
            .then(|| self.tree.lock_for_update())
    }

    /// Inserts index entries for a single row.
    pub fn index_row(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        row_bytes: &[u8],
        lsn: u64,
    ) -> Result<()> {
        self.keys_change();
        let _update = self.lock_posting_lists();
        if matches!(self.kind, JsonIndexKind::Fts) {
            if !self.row_matches_predicate(schema, row_bytes)? {
                return Ok(());
            }
            let view = RowView::new(row_bytes, schema)?;
            if !view.is_null(self.json_col_idx) {
                if let Some(text) = view.get_str(self.json_col_idx) {
                    crate::fts::fts_index_document(&self.tree, pk_be, text, lsn)?;
                }
            }
            return Ok(());
        }
        if matches!(self.kind, JsonIndexKind::Gin) {
            if !self.row_matches_predicate(schema, row_bytes)? {
                return Ok(());
            }
            let view = RowView::new(row_bytes, schema)?;
            let Some(djb_bytes) = view.get_bytes(self.json_col_idx) else {
                return Ok(());
            };
            let doc = DjbRef::new(djb_bytes)?;
            let mut tokens = extract_gin_doc_tokens(doc);
            tokens.sort_unstable();
            tokens.dedup();
            let ord = pk_to_ordered_u64(decode_i64_key(pk_be));
            let bucket_hi = ord >> 9;
            let off = (ord & 0x1FF) as u16;
            let mut offsets = Vec::with_capacity(32);
            let mut encoded = Vec::with_capacity(64);
            for tok in tokens {
                let bkey = encode_gin_bucket_key(&tok, bucket_hi);
                offsets.clear();
                if let Some(existing) = self.tree.get(&bkey)? {
                    decode_gin_bucket_offsets(&existing, &mut offsets);
                }
                if let Err(pos) = offsets.binary_search(&off) {
                    offsets.insert(pos, off);
                    encode_gin_bucket_offsets(&offsets, &mut encoded);
                    self.tree.insert(&bkey, &encoded, lsn, true)?;
                }
            }
            return Ok(());
        }
        // Zero-allocation fast path for non-predicate ScalarBTree Int64/Timestamp indexes!
        if matches!(self.kind, JsonIndexKind::ScalarBTree) && self.predicate.is_none() {
            let dt = schema.columns[self.json_col_idx].data_type;
            if matches!(dt, DataType::Int64 | DataType::Timestamp | DataType::TimestampTz) {
                let view = RowView::new(row_bytes, schema)?;
                if let Some(v) = view.get_i64(self.json_col_idx) {
                    let k = encode_expr_i64_key(v, pk_be);
                    self.tree.insert(&k, &[], lsn, true)?;
                }
                return Ok(());
            }
        }
        let mut keys = Vec::new();
        self.extract_keys_for_row(schema, pk_be, row_bytes, &mut keys)?;
        for k in keys {
            self.tree.insert(&k, &[], lsn, true)?;
        }
        Ok(())
    }

    /// Removes stale index entries for a deleted or overwritten row!
    pub fn unindex_row(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        old_row_bytes: &[u8],
        lsn: u64,
    ) -> Result<()> {
        self.keys_change();
        let _update = self.lock_posting_lists();
        if matches!(self.kind, JsonIndexKind::Fts) {
            if !self.row_matches_predicate(schema, old_row_bytes)? {
                return Ok(());
            }
            let view = RowView::new(old_row_bytes, schema)?;
            if !view.is_null(self.json_col_idx) {
                if let Some(text) = view.get_str(self.json_col_idx) {
                    crate::fts::fts_unindex_document(&self.tree, pk_be, text, lsn)?;
                }
            }
            return Ok(());
        }
        if matches!(self.kind, JsonIndexKind::Gin) {
            if !self.row_matches_predicate(schema, old_row_bytes)? {
                return Ok(());
            }
            let view = RowView::new(old_row_bytes, schema)?;
            let Some(djb_bytes) = view.get_bytes(self.json_col_idx) else {
                return Ok(());
            };
            let doc = DjbRef::new(djb_bytes)?;
            let mut tokens = extract_gin_doc_tokens(doc);
            tokens.sort_unstable();
            tokens.dedup();
            let ord = pk_to_ordered_u64(decode_i64_key(pk_be));
            let bucket_hi = ord >> 9;
            let off = (ord & 0x1FF) as u16;
            let mut offsets = Vec::with_capacity(32);
            let mut encoded = Vec::with_capacity(64);
            for tok in tokens {
                let bkey = encode_gin_bucket_key(&tok, bucket_hi);
                if let Some(existing) = self.tree.get(&bkey)? {
                    decode_gin_bucket_offsets(&existing, &mut offsets);
                    if let Ok(pos) = offsets.binary_search(&off) {
                        offsets.remove(pos);
                        if offsets.is_empty() {
                            let _ = self.tree.delete(&bkey, lsn)?;
                        } else {
                            encode_gin_bucket_offsets(&offsets, &mut encoded);
                            self.tree.insert(&bkey, &encoded, lsn, true)?;
                        }
                    }
                }
            }
            return Ok(());
        }
        // Zero-allocation fast path for non-predicate ScalarBTree Int64/Timestamp indexes!
        if matches!(self.kind, JsonIndexKind::ScalarBTree) && self.predicate.is_none() {
            let dt = schema.columns[self.json_col_idx].data_type;
            if matches!(dt, DataType::Int64 | DataType::Timestamp | DataType::TimestampTz) {
                let view = RowView::new(old_row_bytes, schema)?;
                if let Some(v) = view.get_i64(self.json_col_idx) {
                    let k = encode_expr_i64_key(v, pk_be);
                    let _ = self.tree.delete(&k, lsn)?;
                }
                return Ok(());
            }
        }
        let mut keys = Vec::new();
        self.extract_keys_for_row(schema, pk_be, old_row_bytes, &mut keys)?;
        for k in keys {
            let _ = self.tree.delete(&k, lsn)?;
        }
        Ok(())
    }

    /// High-speed batch indexing for bulk loads (sorts keys first so rightmost-append applies!).
    pub fn index_batch<'a, I>(&self, schema: &'a TableSchema, rows: I, lsn: u64) -> Result<()>
    where
        I: IntoIterator<Item = (&'a [u8; 8], &'a [u8])>,
    {
        let _update = self.lock_posting_lists();
        self.index_batch_inner(schema, rows, lsn, false)
    }

    /// Applies a deduplicated batch of row mutations `([pk_be], old_row_bytes, new_row_bytes)`
    /// to a GIN or FTS index in a single bucket-grouped pass (each 256/512-doc bucket read and
    /// written AT MOST ONCE per transaction!).
    pub fn apply_gin_fts_deltas(
        &self,
        schema: &TableSchema,
        deltas: &[([u8; 8], Option<Vec<u8>>, Option<Vec<u8>>)],
        lsn: u64,
    ) -> Result<()> {
        self.keys_change();
        let _update = self.lock_posting_lists();
        if deltas.is_empty() {
            return Ok(());
        }
        match self.kind {
            JsonIndexKind::Fts => {
                let mut fts_deltas: Vec<(i64, Option<&str>, Option<&str>)> =
                    Vec::with_capacity(deltas.len());
                for (pk_be, old_b, new_b) in deltas {
                    let old_text = if let Some(ref b) = old_b {
                        if self.row_matches_predicate(schema, b)? {
                            let view = RowView::new(b, schema)?;
                            if !view.is_null(self.json_col_idx) {
                                view.get_str(self.json_col_idx)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let new_text = if let Some(ref b) = new_b {
                        if self.row_matches_predicate(schema, b)? {
                            let view = RowView::new(b, schema)?;
                            if !view.is_null(self.json_col_idx) {
                                view.get_str(self.json_col_idx)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if old_text != new_text {
                        fts_deltas.push((decode_i64_key(pk_be), old_text, new_text));
                    }
                }
                crate::fts::fts_apply_deltas(&self.tree, &fts_deltas, lsn)
            }
            JsonIndexKind::Gin => {
                // Map `(token, bucket_hi) -> (removes, adds)`
                let mut buckets: crate::exec::hash_join::FxHashMap<
                    (Vec<u8>, u64),
                    (Vec<u16>, Vec<u16>),
                > = crate::exec::hash_join::FxHashMap::with_capacity_and_hasher(
                    512,
                    Default::default(),
                );
                for (pk_be, old_b, new_b) in deltas {
                    let old_djb = if let Some(ref b) = old_b {
                        if self.row_matches_predicate(schema, b)? {
                            RowView::new(b, schema)?.get_bytes(self.json_col_idx)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    let new_djb = if let Some(ref b) = new_b {
                        if self.row_matches_predicate(schema, b)? {
                            RowView::new(b, schema)?.get_bytes(self.json_col_idx)
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if old_djb == new_djb {
                        continue;
                    }
                    let ord = pk_to_ordered_u64(decode_i64_key(pk_be));
                    let bucket_hi = ord >> 9;
                    let off = (ord & 0x1FF) as u16;

                    let mut old_toks = match old_djb {
                        Some(bytes) => {
                            let mut t = extract_gin_doc_tokens(DjbRef::new(bytes)?);
                            t.sort_unstable();
                            t.dedup();
                            t
                        }
                        None => Vec::new(),
                    };
                    let mut new_toks = match new_djb {
                        Some(bytes) => {
                            let mut t = extract_gin_doc_tokens(DjbRef::new(bytes)?);
                            t.sort_unstable();
                            t.dedup();
                            t
                        }
                        None => Vec::new(),
                    };
                    // Two-pointer diff: skip tokens unchanged between old and new JSONB docs!
                    let (mut i, mut j) = (0usize, 0usize);
                    while i < old_toks.len() && j < new_toks.len() {
                        match old_toks[i].cmp(&new_toks[j]) {
                            std::cmp::Ordering::Equal => {
                                i += 1;
                                j += 1;
                            }
                            std::cmp::Ordering::Less => {
                                let tok = std::mem::take(&mut old_toks[i]);
                                buckets.entry((tok, bucket_hi)).or_default().0.push(off);
                                i += 1;
                            }
                            std::cmp::Ordering::Greater => {
                                let tok = std::mem::take(&mut new_toks[j]);
                                buckets.entry((tok, bucket_hi)).or_default().1.push(off);
                                j += 1;
                            }
                        }
                    }
                    while i < old_toks.len() {
                        let tok = std::mem::take(&mut old_toks[i]);
                        buckets.entry((tok, bucket_hi)).or_default().0.push(off);
                        i += 1;
                    }
                    while j < new_toks.len() {
                        let tok = std::mem::take(&mut new_toks[j]);
                        buckets.entry((tok, bucket_hi)).or_default().1.push(off);
                        j += 1;
                    }
                }
                if buckets.is_empty() {
                    return Ok(());
                }
                let mut work: Vec<(Vec<u8>, Vec<u16>, Vec<u16>)> =
                    Vec::with_capacity(buckets.len());
                for ((tok, b_hi), (rems, adds)) in buckets {
                    work.push((encode_gin_bucket_key(&tok, b_hi), rems, adds));
                }
                work.sort_unstable_by(|a, b| a.0.cmp(&b.0));

                let mut key_arena: Vec<u8> = Vec::with_capacity(work.len() * 16);
                let mut val_arena: Vec<u8> = Vec::with_capacity(work.len() * 32);
                let mut spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(work.len());
                let mut to_delete: Vec<Vec<u8>> = Vec::new();
                let mut offsets: Vec<u16> = Vec::with_capacity(256);
                let mut enc_buf: Vec<u8> = Vec::with_capacity(256);

                for (bkey, mut rems, adds) in work {
                    let existing = self.tree.get(&bkey)?;
                    if existing.is_none() && adds.is_empty() {
                        continue;
                    }
                    offsets.clear();
                    if let Some(ref ex) = existing {
                        decode_gin_bucket_offsets(ex, &mut offsets);
                    }
                    if !rems.is_empty() && !offsets.is_empty() {
                        rems.sort_unstable();
                        rems.dedup();
                        let mut r_idx = 0usize;
                        offsets.retain(|&o| {
                            while r_idx < rems.len() && rems[r_idx] < o {
                                r_idx += 1;
                            }
                            !(r_idx < rems.len() && rems[r_idx] == o)
                        });
                    }
                    if !adds.is_empty() {
                        offsets.extend_from_slice(&adds);
                        offsets.sort_unstable();
                        offsets.dedup();
                    }
                    if offsets.is_empty() {
                        if existing.is_some() {
                            to_delete.push(bkey);
                        }
                    } else {
                        encode_gin_bucket_offsets(&offsets, &mut enc_buf);
                        let ks = key_arena.len();
                        key_arena.extend_from_slice(&bkey);
                        let ke = key_arena.len();
                        let vs = val_arena.len();
                        val_arena.extend_from_slice(&enc_buf);
                        let ve = val_arena.len();
                        spans.push((ks, ke, vs, ve));
                    }
                }
                if !spans.is_empty() {
                    self.tree.insert_batch(
                        spans
                            .iter()
                            .map(|&(ks, ke, vs, ve)| (&key_arena[ks..ke], &val_arena[vs..ve])),
                        lsn,
                        true,
                    )?;
                }
                for dk in &to_delete {
                    let _ = self.tree.delete(dk, lsn)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn index_batch_inner<'a, I>(
        &self,
        schema: &'a TableSchema,
        rows: I,
        lsn: u64,
        is_fresh_empty: bool,
    ) -> Result<()>
    where
        I: IntoIterator<Item = (&'a [u8; 8], &'a [u8])>,
    {
        if matches!(self.kind, JsonIndexKind::Fts) {
            let mut docs: Vec<(&'a [u8; 8], &'a str)> = Vec::new();
            for (pk_be, row_bytes) in rows {
                if !self.row_matches_predicate(schema, row_bytes)? {
                    continue;
                }
                let view = RowView::new(row_bytes, schema)?;
                if !view.is_null(self.json_col_idx) {
                    if let Some(text) = view.get_str(self.json_col_idx) {
                        docs.push((pk_be, text));
                    }
                }
            }
            return crate::fts::fts_index_batch(&self.tree, docs, lsn);
        }
        if matches!(self.kind, JsonIndexKind::Gin) {
            let mut by_token: std::collections::HashMap<Vec<u8>, Vec<u64>> =
                std::collections::HashMap::new();
            for (pk_be, row_bytes) in rows {
                if !self.row_matches_predicate(schema, row_bytes)? {
                    continue;
                }
                let view = RowView::new(row_bytes, schema)?;
                let Some(djb_bytes) = view.get_bytes(self.json_col_idx) else {
                    continue;
                };
                let doc = DjbRef::new(djb_bytes)?;
                let ord = pk_to_ordered_u64(decode_i64_key(pk_be));
                for tok in extract_gin_doc_tokens(doc) {
                    by_token.entry(tok).or_default().push(ord);
                }
            }
            return self.flush_gin_token_map(by_token, lsn, is_fresh_empty);
        }
        let mut keys_to_insert: Vec<(Vec<u8>, bool)> = Vec::new();
        let mut row_keys: Vec<Vec<u8>> = Vec::new();
        for (pk_be, row_bytes) in rows {
            row_keys.clear();
            self.extract_keys_for_row(schema, pk_be, row_bytes, &mut row_keys)?;
            let has_null = if let JsonIndexKind::CompositeBTree { ref col_indices } = self.kind {
                RowView::new(row_bytes, schema)
                    .map(|v| col_indices.iter().any(|&ci| v.is_null(ci)))
                    .unwrap_or(false)
            } else {
                false
            };
            for k in row_keys.drain(..) {
                keys_to_insert.push((k, has_null));
            }
        }
        // The rows are in the table already, and writers have checked them.
        self.insert_sorted_keys(keys_to_insert, true, lsn)
    }

    pub(crate) fn flush_gin_token_map(
        &self,
        by_token: std::collections::HashMap<Vec<u8>, Vec<u64>>,
        lsn: u64,
        is_fresh_empty: bool,
    ) -> Result<()> {
        if by_token.is_empty() {
            return Ok(());
        }
        let mut sorted_tokens: Vec<(Vec<u8>, Vec<u64>)> = by_token.into_iter().collect();
        sorted_tokens.sort_unstable_by(|a, b| a.0.cmp(&b.0));

        // Pack into flat key/value arenas in strict ascending B+Tree key order -> 100% rightmost-append!
        let mut key_arena: Vec<u8> = Vec::with_capacity(64 * 1024);
        let mut val_arena: Vec<u8> = Vec::with_capacity(64 * 1024);
        let mut spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(4096);
        let mut offsets: Vec<u16> = Vec::with_capacity(512);
        let mut enc_buf: Vec<u8> = Vec::with_capacity(512);

        for (tok, mut ords) in sorted_tokens {
            ords.sort_unstable();
            ords.dedup();
            let mut i = 0usize;
            while i < ords.len() {
                let b_hi = ords[i] >> 9;
                offsets.clear();
                while i < ords.len() && (ords[i] >> 9) == b_hi {
                    offsets.push((ords[i] & 0x1FF) as u16);
                    i += 1;
                }
                let bkey = encode_gin_bucket_key(&tok, b_hi);
                if !is_fresh_empty {
                    if let Some(existing) = self.tree.get(&bkey)? {
                        let mut merged = Vec::with_capacity(offsets.len() + 32);
                        decode_gin_bucket_offsets(&existing, &mut merged);
                        merged.extend_from_slice(&offsets);
                        merged.sort_unstable();
                        merged.dedup();
                        offsets.clear();
                        offsets.extend_from_slice(&merged);
                    }
                }
                encode_gin_bucket_offsets(&offsets, &mut enc_buf);
                let ks = key_arena.len();
                key_arena.extend_from_slice(&bkey);
                let ke = key_arena.len();
                let vs = val_arena.len();
                val_arena.extend_from_slice(&enc_buf);
                let ve = val_arena.len();
                spans.push((ks, ke, vs, ve));

                // Flush in bounded chunks (~8K buckets) to keep peak RAM flat!
                if spans.len() >= 8192 {
                    self.tree.insert_batch(
                        spans
                            .iter()
                            .map(|&(ks, ke, vs, ve)| (&key_arena[ks..ke], &val_arena[vs..ve])),
                        lsn,
                        true,
                    )?;
                    spans.clear();
                    key_arena.clear();
                    val_arena.clear();
                }
            }
        }
        if !spans.is_empty() {
            self.tree.insert_batch(
                spans
                    .iter()
                    .map(|&(ks, ke, vs, ve)| (&key_arena[ks..ke], &val_arena[vs..ve])),
                lsn,
                true,
            )?;
        }
        Ok(())
    }

    pub(crate) fn insert_sorted_keys(
        &self,
        mut keys_to_insert: Vec<(Vec<u8>, bool)>,
        allow_duplicates: bool,
        lsn: u64,
    ) -> Result<()> {
        self.keys_change();
        keys_to_insert.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        keys_to_insert.dedup_by(|a, b| a.0 == b.0);
        if self.unique && !allow_duplicates {
            // Every B+Tree key ends with 8-byte pk_be; identical prefix across distinct PKs = DuplicateKey
            // (SQL standard: tuples containing NULL never violate UNIQUE).
            for win in keys_to_insert.windows(2) {
                let ((a, a_null), (b, b_null)) = (&win[0], &win[1]);
                if !*a_null
                    && !*b_null
                    && a.len() > 8
                    && a.len() == b.len()
                    && a[..a.len() - 8] == b[..b.len() - 8]
                {
                    return Err(DovetailError::DuplicateKey);
                }
            }
        }
        self.tree.insert_batch(
            keys_to_insert.iter().map(|(k, _)| (k.as_slice(), &[][..])),
            lsn,
            true,
        )?;
        Ok(())
    }

    /// Fills a new index from its table. An existing index that is built again must allow duplicates:
    /// earlier versions could let some into a unique index, and the database has to open.
    ///
    /// Streams a brand-new index backfill directly from `table_tree` with ZERO full-row byte cloning!
    pub(crate) fn backfill_streaming<F>(
        &self,
        table_tree: &BTree,
        schema: &TableSchema,
        is_visible: F,
        allow_duplicates: bool,
        lsn: u64,
    ) -> Result<()>
    where
        F: Fn(u64, u64) -> bool,
    {
        match &self.kind {
            JsonIndexKind::ScalarBTree
                if !self.unique
                    && self.predicate.is_none()
                    && matches!(
                        schema.columns[self.json_col_idx].data_type,
                        DataType::Int64 | DataType::Timestamp | DataType::TimestampTz | DataType::Time | DataType::Date | DataType::Float64
                    ) =>
            {
                // Ultra-low-RAM flat 17-byte array backfill (ZERO per-row heap allocation!)
                let mut flat_keys: Vec<[u8; 17]> = Vec::new();
                let dtype = schema.columns[self.json_col_idx].data_type;
                let col_idx = self.json_col_idx;
                table_tree.scan_range(None, None, |k, bytes| {
                    if k.len() == 8 {
                        if let Ok(view) = RowView::new(bytes, schema) {
                            if is_visible(view.xmin(), view.xmax()) && !view.is_null(col_idx) {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(k);
                                match dtype {
                                    DataType::Int64 | DataType::Timestamp | DataType::TimestampTz | DataType::Time => {
                                        if let Some(v) = view.get_i64(col_idx) {
                                            flat_keys.push(encode_expr_i64_key(v, &pk_be));
                                        }
                                    }
                                    DataType::Date => {
                                        if let dovetail_common::ValueRef::Date(d) = view.get_value(col_idx) {
                                            flat_keys.push(encode_expr_i64_key(d as i64, &pk_be));
                                        }
                                    }
                                    DataType::Float64 => {
                                        if let Some(f) = view.get_f64(col_idx) {
                                            flat_keys.push(encode_f64_idx_key(f, &pk_be));
                                        }
                                    }
                                    _ => {}
                                }
                            }
                        }
                    }
                    true
                })?;
                flat_keys.sort_unstable();
                flat_keys.dedup();
                self.tree
                    .insert_batch(flat_keys.iter().map(|k| (k.as_slice(), &[][..])), lsn, true)?;
                Ok(())
            }
            JsonIndexKind::Gin => {
                let mut by_token: std::collections::HashMap<Vec<u8>, Vec<u64>> =
                    std::collections::HashMap::new();
                let col_idx = self.json_col_idx;
                let mut err_opt: Option<DovetailError> = None;
                table_tree.scan_range(None, None, |k, bytes| {
                    if k.len() == 8 {
                        if let Ok(view) = RowView::new(bytes, schema) {
                            if is_visible(view.xmin(), view.xmax()) {
                                match self.row_matches_predicate(schema, bytes) {
                                    Ok(true) => {
                                        if let Some(djb_bytes) = view.get_bytes(col_idx) {
                                            if let Ok(doc) = DjbRef::new(djb_bytes) {
                                                let mut pk_be = [0u8; 8];
                                                pk_be.copy_from_slice(k);
                                                let ord = pk_to_ordered_u64(decode_i64_key(&pk_be));
                                                for tok in extract_gin_doc_tokens(doc) {
                                                    by_token.entry(tok).or_default().push(ord);
                                                }
                                            }
                                        }
                                    }
                                    Ok(false) => {}
                                    Err(e) => {
                                        err_opt = Some(e);
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    true
                })?;
                if let Some(e) = err_opt {
                    return Err(e);
                }
                self.flush_gin_token_map(by_token, lsn, true)
            }
            JsonIndexKind::Fts => {
                // Zero-copy on-the-fly streaming varint FTS builder (no String cloning!)
                let mut builder = crate::fts::FtsStreamBuilder::new();
                let col_idx = self.json_col_idx;
                table_tree.scan_range(None, None, |k, bytes| {
                    if k.len() == 8 {
                        if let Ok(view) = RowView::new(bytes, schema) {
                            if is_visible(view.xmin(), view.xmax())
                                && !view.is_null(col_idx)
                                && self.row_matches_predicate(schema, bytes).unwrap_or(false)
                            {
                                if let Some(text) = view.get_str(col_idx) {
                                    let pk = decode_i64_key(k);
                                    builder.add_doc_sorted(pk, text);
                                }
                            }
                        }
                    }
                    true
                })?;
                builder.finish_fresh(&self.tree, lsn)
            }
            _ => {
                let mut keys_to_insert: Vec<(Vec<u8>, bool)> = Vec::new();
                let mut row_keys: Vec<Vec<u8>> = Vec::new();
                let mut err_opt: Option<DovetailError> = None;
                table_tree.scan_range(None, None, |k, bytes| {
                    if k.len() == 8 {
                        if let Ok(view) = RowView::new(bytes, schema) {
                            if is_visible(view.xmin(), view.xmax()) {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(k);
                                row_keys.clear();
                                match self.extract_keys_for_row(schema, &pk_be, bytes, &mut row_keys) {
                                    Ok(()) => {
                                        let has_null = if let JsonIndexKind::CompositeBTree {
                                            ref col_indices,
                                        } = self.kind
                                        {
                                            col_indices.iter().any(|&ci| view.is_null(ci))
                                        } else {
                                            false
                                        };
                                        for rk in row_keys.drain(..) {
                                            keys_to_insert.push((rk, has_null));
                                        }
                                    }
                                    Err(e) => {
                                        err_opt = Some(e);
                                        return false;
                                    }
                                }
                            }
                        }
                    }
                    true
                })?;
                if let Some(e) = err_opt {
                    return Err(e);
                }
                self.insert_sorted_keys(keys_to_insert, allow_duplicates, lsn)
            }
        }
    }

    /// The current versions; see `old_keys` for the others.
    pub(crate) fn current_keys(&self) -> IndexKeys<'_> {
        IndexKeys::Current(&self.tree)
    }

    /// The old versions in `store`, including all that were added before this call.
    pub(crate) fn old_keys(
        &self,
        store: &VersionStore,
        schema: &TableSchema,
    ) -> Result<OldKeysGuard<'_>> {
        let additions = store.additions();
        loop {
            {
                let state = self.old_keys.state.read().unwrap();
                if state.additions >= additions {
                    return Ok(OldKeysGuard(state));
                }
            }
            let mut state = self.old_keys.state.write().unwrap();
            self.old_keys.in_use.store(true, Ordering::Release);
            // Get rid of the keys of versions that are gone.
            if state.versions > 2 * store.len() + 64 {
                *state = OldKeysState::default();
            }
            let covered = store.additions();
            let state = &mut *state;
            store.for_each_added(schema.table_id, &mut state.positions, |pk_be, row| {
                state.versions += 1;
                self.extract_old_keys(schema, pk_be, row, &mut state.keys)
            })?;
            state.additions = covered;
        }
    }

    /// Like the keys in the tree, but the shared lists of GIN and full-text indexes are replaced by one
    /// key per row: `[token][0x00][pk_be]`.
    fn extract_old_keys(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        row_bytes: &[u8],
        out: &mut BTreeSet<Vec<u8>>,
    ) -> Result<()> {
        let with_pk = |parts: [&[u8]; 3]| -> Vec<u8> {
            let mut key = parts.concat();
            key.extend_from_slice(pk_be);
            key
        };
        match self.kind {
            JsonIndexKind::Gin => {
                if self.row_matches_predicate(schema, row_bytes)? {
                    if let Some(djb) = RowView::new(row_bytes, schema)?.get_bytes(self.json_col_idx) {
                        let tokens = extract_gin_doc_tokens(DjbRef::new(djb)?);
                        out.extend(tokens.iter().map(|t| with_pk([&[GIN_BUCKET_TAG], t, &[0]])));
                    }
                }
            }
            JsonIndexKind::Fts => {
                if self.row_matches_predicate(schema, row_bytes)? {
                    if let Some(text) = RowView::new(row_bytes, schema)?.get_str(self.json_col_idx) {
                        let terms = crate::fts::tokenize_fts(text);
                        out.extend(terms.iter().map(|t| with_pk([t.as_bytes(), &[0], &[]])));
                    }
                }
            }
            _ => {
                let mut keys = Vec::new();
                self.extract_keys_for_row(schema, pk_be, row_bytes, &mut keys)?;
                out.extend(keys);
            }
        }
        Ok(())
    }

    /// Zero-allocation O(log N + K) covering scan over an Int64/Timestamp ScalarBTree index,
    /// invoking `f(col_val, pk)` directly from each 17-byte index key `[0x01][val_be: 8][pk_be: 8]`.
    pub fn scan_range_i64_values<F: FnMut(i64, i64)>(
        &self,
        min_inclusive: Option<i64>,
        max_inclusive: Option<i64>,
        mut f: F,
    ) -> Result<()> {
        let mut start = [0u8; 17];
        start[0] = 0x01;
        if let Some(lo) = min_inclusive {
            start[1..9].copy_from_slice(&encode_i64_key(lo));
        }
        let end_exclusive: [u8; 17] = match max_inclusive {
            Some(hi) if hi < i64::MAX => {
                let mut e = [0u8; 17];
                e[0] = 0x01;
                e[1..9].copy_from_slice(&encode_i64_key(hi + 1));
                e
            }
            _ => {
                let mut e = [0u8; 17];
                e[0] = 0x02;
                e
            }
        };
        self.tree
            .scan_range(Some(&start), Some(&end_exclusive), |k, _| {
                if k.len() == 17 && k[0] == 0x01 {
                    let val = decode_i64_key(&k[1..9]);
                    let pk = decode_i64_key(&k[9..17]);
                    f(val, pk);
                }
                true
            })?;
        Ok(())
    }
}

impl IndexKeys<'_> {
    fn scan_range(
        self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        mut f: impl FnMut(&[u8], &[u8]) -> bool,
    ) -> Result<()> {
        match self {
            IndexKeys::Current(tree) => tree.scan_range(start, end, f),
            IndexKeys::Old(keys) => {
                if start.zip(end).is_some_and(|(start, end)| start >= end) {
                    return Ok(());
                }
                let range = (
                    start.map_or(Bound::Unbounded, Bound::Included),
                    end.map_or(Bound::Unbounded, Bound::Excluded),
                );
                for key in keys.range::<[u8], _>(range) {
                    if !f(key, &[]) {
                        break;
                    }
                }
                Ok(())
            }
        }
    }

    /// O(log N) Full-Text Search inverted index lookup returning `(pk, bm25_score)` pairs sorted by `pk`.
    /// Old versions have no score, and the rows found there need not match.
    pub(crate) fn lookup_fts(self, query: &str) -> Result<(Vec<(i64, f64)>, bool)> {
        match self {
            IndexKeys::Current(tree) => crate::fts::fts_query_index(tree, query),
            IndexKeys::Old(_) => {
                let pks = match crate::fts::FtsQuery::parse(query).root {
                    Some(root) => self.old_fts_rows(&root)?,
                    None => Vec::new(),
                };
                Ok((pks.into_iter().map(|pk| (pk, 0.0)).collect(), false))
            }
        }
    }

    /// Rows with an old version that may match `node`, sorted. Like the index, it finds nothing for
    /// conditions that only exclude terms.
    fn old_fts_rows(self, node: &FtsNode) -> Result<Vec<i64>> {
        let term = |term: &str, exact: bool| -> Result<Vec<i64>> {
            let mut prefix = term.as_bytes().to_vec();
            if exact {
                prefix.push(0x00);
            }
            let mut pks = Vec::new();
            self.scan_range(Some(&prefix), prefix_upper_bound(&prefix).as_deref(), |k, _| {
                pks.push(decode_i64_key(&k[k.len() - 8..]));
                true
            })?;
            pks.sort_unstable();
            pks.dedup();
            Ok(pks)
        };
        let mut found: Option<Vec<i64>> = None;
        match node {
            FtsNode::Term(t) => return term(t, true),
            FtsNode::Prefix(p) => return term(p, false),
            FtsNode::Not(_) => {}
            FtsNode::Phrase(words) => {
                for word in words {
                    let pks = term(word, true)?;
                    found = Some(found.map_or_else(|| pks.clone(), |f| intersect_sorted(&f, &pks)));
                }
            }
            FtsNode::And(parts) => {
                for part in parts.iter().filter(|p| !matches!(p, FtsNode::Not(_))) {
                    let pks = self.old_fts_rows(part)?;
                    if pks.is_empty() {
                        return Ok(pks);
                    }
                    found = Some(found.map_or_else(|| pks.clone(), |f| intersect_sorted(&f, &pks)));
                }
            }
            FtsNode::Or(parts) => {
                let mut all = Vec::new();
                for part in parts {
                    all.extend(self.old_fts_rows(part)?);
                }
                all.sort_unstable();
                all.dedup();
                return Ok(all);
            }
        }
        Ok(found.unwrap_or_default())
    }

    /// O(log N) Multi-column Composite B+Tree lookup on any non-empty leading prefix of indexed columns!
    pub(crate) fn lookup_composite_prefix(self, prefix_values: &[dovetail_common::Value]) -> Result<Vec<i64>> {
        let mut prefix = Vec::with_capacity(32);
        prefix.push(0x05);
        for v in prefix_values {
            match v {
                dovetail_common::Value::Null => prefix.push(0x00),
                dovetail_common::Value::Int64(n)
                | dovetail_common::Value::Timestamp(n) | dovetail_common::Value::TimestampTz(n)
                | dovetail_common::Value::Time(n) => {
                    prefix.push(0x01);
                    prefix.extend_from_slice(&encode_i64_key(*n));
                }
                dovetail_common::Value::Date(d) => {
                    prefix.push(0x01);
                    prefix.extend_from_slice(&encode_i64_key(*d as i64));
                }
                dovetail_common::Value::Text(s) => {
                    prefix.push(0x02);
                    prefix.extend_from_slice(s.as_bytes());
                    prefix.push(0x00);
                }
                dovetail_common::Value::Uuid(u) => {
                    prefix.push(0x02);
                    prefix.extend_from_slice(dovetail_common::format_uuid(u).as_bytes());
                    prefix.push(0x00);
                }
                dovetail_common::Value::Decimal(d) => {
                    prefix.push(0x02);
                    prefix.extend_from_slice(d.normalize().to_string().as_bytes());
                    prefix.push(0x00);
                }
                dovetail_common::Value::Bool(b) => {
                    prefix.push(0x03);
                    prefix.push(*b as u8);
                }
                dovetail_common::Value::Float64(f) => {
                    prefix.push(0x04);
                    prefix.extend_from_slice(&encode_f64_key(*f));
                }
                _ => return Ok(Vec::new()),
            }
        }
        let upper = prefix_upper_bound(&prefix);
        let mut pks = Vec::new();
        self
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() >= prefix.len() + 8 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[k.len() - 8..]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_str` (ScalarBTree TEXT or JSON PathExpression).
    pub(crate) fn lookup_expr_str(self, target: &str) -> Result<Vec<i64>> {
        let mut prefix = Vec::with_capacity(1 + target.len() + 1);
        prefix.push(0x02);
        prefix.extend_from_slice(target.as_bytes());
        prefix.push(0x00);
        let upper = prefix_upper_bound(&prefix);

        let mut pks = Vec::new();
        self
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == prefix.len() + 8 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[prefix.len()..]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_i64` (ScalarBTree BIGINT or JSON PathExpression).
    pub(crate) fn lookup_expr_i64(self, target: i64) -> Result<Vec<i64>> {
        let mut prefix = [0u8; 9];
        prefix[0] = 0x01;
        prefix[1..9].copy_from_slice(&encode_i64_key(target));
        let upper = prefix_upper_bound(&prefix);

        let mut pks = Vec::new();
        self
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == 17 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[9..17]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N + K) ordered range scan on an Int64/Timestamp ScalarBTree index!
    /// Supports `[min_inclusive, max_inclusive]` (`BETWEEN`, `>=`, `<=`, `>`, `<`).
    pub(crate) fn range_scan_i64(
        self,
        min_inclusive: Option<i64>,
        max_inclusive: Option<i64>,
    ) -> Result<Vec<i64>> {
        let mut start = [0u8; 17];
        start[0] = 0x01;
        if let Some(lo) = min_inclusive {
            start[1..9].copy_from_slice(&encode_i64_key(lo));
        }

        let end_exclusive: [u8; 17] = match max_inclusive {
            Some(hi) if hi < i64::MAX => {
                let mut e = [0u8; 17];
                e[0] = 0x01;
                e[1..9].copy_from_slice(&encode_i64_key(hi + 1));
                e
            }
            _ => {
                let mut e = [0u8; 17];
                e[0] = 0x02; // exclusive upper bound of all tag 0x01 keys
                e
            }
        };

        let mut pks = Vec::new();
        self
            .scan_range(Some(&start), Some(&end_exclusive), |k, _| {
                if k.len() == 17 && k[0] == 0x01 {
                    pks.push(decode_i64_key(&k[9..17]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_bool` on a ScalarBTree BOOL index.
    pub(crate) fn lookup_bool(self, target: bool) -> Result<Vec<i64>> {
        let prefix = [0x03u8, target as u8];
        let upper = prefix_upper_bound(&prefix);
        let mut pks = Vec::new();
        self
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == 10 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[2..10]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_f64` on a ScalarBTree DOUBLE index.
    pub(crate) fn lookup_f64(self, target: f64) -> Result<Vec<i64>> {
        let mut prefix = [0u8; 9];
        prefix[0] = 0x04;
        prefix[1..9].copy_from_slice(&encode_f64_key(target));
        let upper = prefix_upper_bound(&prefix);
        let mut pks = Vec::new();
        self
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == 17 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[9..17]));
                }
                true
            })?;
        Ok(pks)
    }

    fn scan_gin_token(self, token: &[u8]) -> Result<Vec<i64>> {
        let mut prefix = Vec::with_capacity(1 + token.len() + 1);
        prefix.push(GIN_BUCKET_TAG);
        prefix.extend_from_slice(token);
        prefix.push(0x00);
        let upper = prefix_upper_bound(&prefix);

        let mut pks = Vec::new();
        self
            .scan_range(Some(&prefix), upper.as_deref(), |k, v| {
                if matches!(self, IndexKeys::Old(_)) {
                    if k.len() == prefix.len() + 8 {
                        pks.push(decode_i64_key(&k[prefix.len()..]));
                    }
                } else if k.len() == prefix.len() + 7 && k.starts_with(&prefix) {
                    let b_hi = decode_bucket_hi_7(&k[prefix.len()..]);
                    decode_gin_bucket_pks(b_hi, v, &mut pks);
                }
                true
            })?;
        Ok(pks)
    }

    pub(crate) fn lookup_gin_key_exists(self, key: &str, dict: &JsonKeyDict) -> Result<Vec<i64>> {
        let Some(kid) = dict.lookup(key) else {
            return Ok(Vec::new());
        };
        let tok = gin_key_exists_token(kid);
        self.scan_gin_token(&tok)
    }

    pub(crate) fn lookup_gin_contains_candidates(self, probe: DjbRef<'_>) -> Result<Vec<i64>> {
        let tokens = extract_gin_contains_query_tokens(probe);
        if tokens.is_empty() {
            return Ok(Vec::new());
        }

        let mut lists: Vec<Vec<i64>> = Vec::with_capacity(tokens.len());
        for tok in &tokens {
            let pks = self.scan_gin_token(tok)?;
            if pks.is_empty() {
                return Ok(Vec::new());
            }
            lists.push(pks);
        }

        lists.sort_by_key(|l| l.len());
        let mut acc = lists.remove(0);
        for other in lists {
            acc = intersect_sorted(&acc, &other);
            if acc.is_empty() {
                return Ok(Vec::new());
            }
        }
        Ok(acc)
    }
}

fn intersect_sorted(a: &[i64], b: &[i64]) -> Vec<i64> {
    let mut out = Vec::with_capacity(a.len().min(b.len()));
    let (mut i, mut j) = (0, 0);
    while i < a.len() && j < b.len() {
        match a[i].cmp(&b[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(a[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

pub fn compile_or_intern_json_path(path: &str, dict: &JsonKeyDict) -> Vec<CompiledPathStep> {
    let mut s = path.trim();
    if let Some(rest) = s.strip_prefix('$') {
        s = rest;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'.' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                let k = &s[start..i];
                if !k.is_empty() {
                    dict.intern(k);
                }
            }
            b'[' => {
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != b']' {
                    i += 1;
                }
                let inside = s[start..i].trim();
                if i < bytes.len() && bytes[i] == b']' {
                    i += 1;
                }
                if (inside.starts_with('"') && inside.ends_with('"'))
                    || (inside.starts_with('\'') && inside.ends_with('\''))
                {
                    dict.intern(&inside[1..inside.len() - 1]);
                }
            }
            _ => {
                let start = i;
                while i < bytes.len() && bytes[i] != b'.' && bytes[i] != b'[' {
                    i += 1;
                }
                let k = &s[start..i];
                if !k.is_empty() {
                    dict.intern(k);
                }
            }
        }
    }
    compile_json_path(path, dict).unwrap_or_default()
}

#[inline]
pub fn verify_contains_on_row(
    row_bytes: &[u8],
    schema: &TableSchema,
    json_col_idx: usize,
    probe: DjbRef<'_>,
) -> bool {
    let Ok(view) = RowView::new(row_bytes, schema) else {
        return false;
    };
    let Some(djb_bytes) = view.get_bytes(json_col_idx) else {
        return false;
    };
    let Ok(doc) = DjbRef::new(djb_bytes) else {
        return false;
    };
    op_contains(doc, probe)
}
