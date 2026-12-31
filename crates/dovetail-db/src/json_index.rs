use std::collections::BTreeSet;
use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard};

use dovetail_common::{DataType, DovetailError, PageId, Result, TableId, TableSchema, SqlType, Value, ValueRef};
use dovetail_json::{
    compile_json_path, extract_gin_contains_query_tokens, extract_gin_doc_tokens,
    gin_key_exists_token, op_contains, CompiledPathStep, DjbRef, DjbTag, JsonKeyDict,
};
use dovetail_query::func::hash::sha256;
use dovetail_query::plan::EXPRESSION;
use dovetail_query::value::push_key;

use crate::catalog::Column;
use crate::fts::FtsNode;
use dovetail_query::fulltext::{TsQuery, TsVector};
use crate::fx::FxHashMap;
use crate::key_list::{KeyList, MOST_BYTES};
use crate::rules::{KeyExpression, Predicate};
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
    /// A number from `EXPRESSION` on stands for one of `JsonIndex::expressions`.
    CompositeBTree {
        col_indices: Vec<usize>,
    },
}

pub struct JsonIndex {
    pub name: String,
    pub json_col_idx: usize,
    pub kind: JsonIndexKind,
    pub tree: Arc<BTree>,
    /// The condition of a partial index.
    pub(crate) predicate: Option<Predicate>,
    /// Those of `CREATE INDEX ON t (lower(a))`. Only the composite kind has them.
    pub(crate) expressions: Arc<Vec<KeyExpression>>,
    /// The columns of `INCLUDE`. They are only part of the definition.
    pub include: Vec<usize>,
    /// Like [`CreateIndexStmt::orders`](dovetail_sql::CreateIndexStmt), also only part of the definition.
    pub orders: Vec<u8>,
    /// True for `CREATE UNIQUE INDEX` (enforces uniqueness on insert/update/backfill).
    pub unique: bool,
    /// In a unique index, NULL is equal to NULL. Such an index is always of the composite kind.
    pub nulls_not_distinct: bool,
    /// The places in the key that have a text of type `bpchar`. Blanks at its end do not count, so the key
    /// has none. (Those of a `char(n)` always have the same length.)
    trimmed: Vec<usize>,
    /// Encoded values that are longer are kept as their start and a hash. `None` if there is no limit.
    longest: Option<usize>,
    /// An index on a single column that has marks for NULL, see [`null_mark`]. The composite kind has a key for
    /// every row instead.
    with_nulls: bool,
    /// Of a `DEFERRABLE` constraint: other rows may have the same key until it is checked.
    pub(crate) is_deferrable: bool,
    /// Shared by all definitions of an index with the same tree.
    pub(crate) old_keys: Arc<OldKeys>,
    pub(crate) key_changes: Arc<KeyChanges>,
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
    /// The end of a mark for NULL that is in the tree, see [`null_mark`].
    last_mark: AtomicU64,
}

impl Default for KeyChanges {
    fn default() -> Self {
        Self {
            changes: AtomicU64::new(1),
            open: AtomicU64::new(0),
            settled: AtomicU64::new(0),
            settled_ts: AtomicU64::new(0),
            seen: Mutex::new((0, 0)),
            // Marks end with a zero.
            last_mark: AtomicU64::new(u64::MAX),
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
    // NaN is greater than all other numbers.
    let norm = if v.is_nan() { f64::NAN.abs() } else if v == 0.0 { 0.0 } else { v };
    let bits = norm.to_bits();
    let ordered = if (bits & (1u64 << 63)) != 0 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    };
    ordered.to_be_bytes()
}

/// Encodes a B+Tree key for an i64/timestamp entry: `[ 0x01 | i64_be(8) | pk_be(8) ]`.
pub fn encode_expr_i64_key(val: i64, pk_be: &[u8; 8]) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = 0x01;
    k[1..9].copy_from_slice(&encode_i64_key(val));
    k[9..17].copy_from_slice(pk_be);
    k
}

/// Rows whose own keys are the same but for the last byte share a mark if one of them has NULL in an index on a
/// single column. A key for every such row would make the index larger and writing slower.
pub(crate) const MARKED_ROWS: i64 = 256;

/// The mark for a row with NULL. It stays when the row changes or goes, until the index is built again, so
/// there may be none with NULL. It is as long as the key of a number, because pages with nothing but such keys
/// hold twice as many.
fn null_mark(pk_be: &[u8; 8]) -> [u8; 17] {
    let mut key = [0; 17];
    key[9..16].copy_from_slice(&pk_be[..7]);
    key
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

/// Sorts keys and moves them to a file.
fn spill_flat(keys: &mut Vec<[u8; 17]>, parts: &mut KeyList) -> Result<()> {
    keys.sort_unstable();
    let mut part = parts.new_part()?;
    keys.iter().try_for_each(|key| part.push(&[key], false))?;
    keys.clear();
    part.finish()
}

/// Adds a value to an index key. No encoding is the start of another one, and integers, times, floats and
/// texts sort like their values.
pub(crate) fn push_index_value(value: ValueRef<'_>, key: &mut Vec<u8>) {
    let mut text = |s: &str| {
        key.push(0x02);
        key.extend_from_slice(s.as_bytes());
        key.push(0x00);
    };
    match value {
        ValueRef::Null => key.push(0x00),
        ValueRef::Text(s) => text(s),
        ValueRef::Uuid(u) => text(&dovetail_common::format_uuid(&u)),
        ValueRef::Decimal(d) => text(&d.normalize().to_string()),
        ValueRef::Int64(n) | ValueRef::Timestamp(n) | ValueRef::TimestampTz(n) | ValueRef::Time(n) => {
            key.push(0x01);
            key.extend_from_slice(&encode_i64_key(n));
        }
        ValueRef::Date(d) => {
            key.push(0x01);
            key.extend_from_slice(&encode_i64_key(d as i64));
        }
        ValueRef::Bool(b) => key.extend_from_slice(&[0x03, b as u8]),
        ValueRef::Float64(f) => {
            key.push(0x04);
            key.extend_from_slice(&encode_f64_key(f));
        }
        other => {
            let mut bytes = Vec::new();
            push_key(&other.to_owned(), &mut bytes);
            key.push(0x06);
            for b in bytes {
                key.push(b);
                if b == 0 {
                    key.push(0xFF);
                }
            }
            key.extend_from_slice(&[0x00, 0x01]);
        }
    }
}

fn as_ref(value: &Value) -> ValueRef<'_> {
    match value {
        Value::Null => ValueRef::Null,
        Value::Bool(b) => ValueRef::Bool(*b),
        Value::Int64(n) => ValueRef::Int64(*n),
        Value::Float64(n) => ValueRef::Float64(*n),
        Value::Timestamp(n) => ValueRef::Timestamp(*n),
        Value::TimestampTz(n) => ValueRef::TimestampTz(*n),
        Value::Interval(i) => ValueRef::Interval(*i),
        Value::Text(s) => ValueRef::Text(s),
        Value::Blob(b) => ValueRef::Blob(b),
        Value::Jsonb(b) => ValueRef::Jsonb(b),
        Value::Decimal(d) => ValueRef::Decimal(d.clone()),
        Value::Date(d) => ValueRef::Date(*d),
        Value::Time(n) => ValueRef::Time(*n),
        Value::Uuid(u) => ValueRef::Uuid(*u),
        Value::Array(b) => ValueRef::Array(b),
    }
}

/// What the index keeps of a lexeme. Keys have a greatest length, and the rows are checked again.
fn lexeme_token(text: &str) -> &[u8] {
    &text.as_bytes()[..text.len().min(1000)]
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

/// The first key behind all keys that start with `prefix`.
pub(crate) fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let last = prefix.iter().rposition(|&b| b < 0xFF)?;
    let mut end = prefix[..=last].to_vec();
    end[last] += 1;
    Some(end)
}

// ---------- Persistent Index Catalog Encoding ----------
// Catalog key: `[ 0xFE, 0x01 | table_id_be(4) | name_bytes ]`

pub const INDEX_CATALOG_PREFIX: [u8; 2] = [0xFE, 0x01];
const INDEX_PREDICATE_MAGIC: u8 = 0xD0;
const INDEX_UNIQUE_MAGIC: u8 = 0xD1;
const INDEX_EXPRESSIONS_MAGIC: u8 = 0xD2;
const INDEX_ORDERS_MAGIC: u8 = 0xD3;
const INDEX_SHORTENED_MAGIC: u8 = 0xD4;
const INDEX_NULLS_MAGIC: u8 = 0xD5;
/// The longest key that a tree takes.
const MAX_KEY: usize = 2048;
const HASH_LEN: usize = 32;
/// The longest text of an expression that fits into the catalog.
pub(crate) const MAX_EXPRESSION: usize = u16::MAX as usize;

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
    pub nulls_not_distinct: bool,
    pub expressions: Vec<String>,
    pub include: Vec<usize>,
    pub orders: Vec<u8>,
    pub is_shortened: bool,
    pub with_nulls: bool,
    pub is_deferrable: bool,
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
    if let Some(predicate) = &idx.predicate {
        let prb = predicate.sql.as_bytes();
        out.push(INDEX_PREDICATE_MAGIC);
        out.extend_from_slice(&(prb.len() as u16).to_le_bytes());
        out.extend_from_slice(prb);
    }
    if idx.unique {
        out.push(INDEX_UNIQUE_MAGIC);
        out.push(1 + idx.nulls_not_distinct as u8 + 2 * idx.is_deferrable as u8);
    }
    if !idx.expressions.is_empty() || !idx.include.is_empty() {
        out.push(INDEX_EXPRESSIONS_MAGIC);
        out.extend_from_slice(&(idx.expressions.len() as u16).to_le_bytes());
        for expression in idx.expressions.iter() {
            out.extend_from_slice(&(expression.sql.len() as u16).to_le_bytes());
            out.extend_from_slice(expression.sql.as_bytes());
        }
        out.extend_from_slice(&(idx.include.len() as u16).to_le_bytes());
        idx.include.iter().for_each(|c| out.extend_from_slice(&(*c as u16).to_le_bytes()));
    }
    if !idx.orders.is_empty() {
        out.push(INDEX_ORDERS_MAGIC);
        out.push(idx.orders.len() as u8);
        out.extend_from_slice(&idx.orders);
    }
    if idx.longest.is_some() {
        out.push(INDEX_SHORTENED_MAGIC);
    }
    if idx.with_nulls {
        out.push(INDEX_NULLS_MAGIC);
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
    let (mut unique, mut nulls_not_distinct, mut is_deferrable) = (false, false, false);
    if tail + 2 <= buf.len() && buf[tail] == INDEX_UNIQUE_MAGIC {
        unique = buf[tail + 1] != 0;
        nulls_not_distinct = matches!(buf[tail + 1], 2 | 4);
        is_deferrable = buf[tail + 1] > 2;
        tail += 2;
    }
    let (mut expressions, mut include) = (Vec::new(), Vec::new());
    if buf.get(tail) == Some(&INDEX_EXPRESSIONS_MAGIC) {
        let broken = || DovetailError::Corruption("Truncated index expressions".into());
        let mut rest = &buf[tail + 1..];
        let mut take = |len: usize| {
            let (taken, after) = rest.split_at_checked(len).ok_or_else(broken)?;
            rest = after;
            Ok::<_, DovetailError>(taken)
        };
        let number = |bytes: &[u8]| u16::from_le_bytes([bytes[0], bytes[1]]) as usize;
        for _ in 0..number(take(2)?) {
            let len = number(take(2)?);
            expressions.push(String::from_utf8(take(len)?.to_vec()).map_err(|_| broken())?);
        }
        for _ in 0..number(take(2)?) {
            include.push(number(take(2)?));
        }
        tail = buf.len() - rest.len();
    }

    let mut orders = Vec::new();
    if buf.get(tail) == Some(&INDEX_ORDERS_MAGIC) {
        let len = buf.get(tail + 1).map_or(0, |len| *len as usize);
        let found = buf.get(tail + 2..tail + 2 + len).ok_or_else(|| DovetailError::Corruption("Truncated index orders".into()))?;
        orders = found.to_vec();
        tail += 2 + len;
    }
    let is_shortened = buf.get(tail) == Some(&INDEX_SHORTENED_MAGIC);
    tail += is_shortened as usize;
    let with_nulls = buf.get(tail) == Some(&INDEX_NULLS_MAGIC);

    Ok(PersistedIndexMeta {
        kind_tag,
        table_id,
        col_idx,
        root_page_id,
        name,
        path_str,
        predicate_sql,
        unique,
        nulls_not_distinct,
        expressions,
        include,
        orders,
        is_shortened,
        with_nulls,
        is_deferrable,
    })
}

impl JsonIndex {
    pub(crate) fn new(name: String, column: usize, kind: JsonIndexKind, tree: Arc<BTree>, unique: bool) -> Self {
        Self {
            name,
            json_col_idx: column,
            kind,
            tree,
            predicate: None,
            expressions: Arc::default(),
            include: Vec::new(),
            orders: Vec::new(),
            unique,
            nulls_not_distinct: false,
            is_deferrable: false,
            trimmed: Vec::new(),
            longest: None,
            with_nulls: false,
            old_keys: Arc::default(),
            key_changes: Arc::default(),
        }
    }

    /// The same index, on the same tree, with another name.
    pub(crate) fn renamed(&self, name: &str) -> Self {
        Self {
            name: name.to_owned(),
            json_col_idx: self.json_col_idx,
            kind: self.kind.clone(),
            tree: self.tree.clone(),
            predicate: self.predicate.clone(),
            expressions: self.expressions.clone(),
            include: self.include.clone(),
            orders: self.orders.clone(),
            unique: self.unique,
            nulls_not_distinct: self.nulls_not_distinct,
            is_deferrable: self.is_deferrable,
            trimmed: self.trimmed.clone(),
            longest: self.longest,
            with_nulls: self.with_nulls,
            old_keys: self.old_keys.clone(),
            key_changes: self.key_changes.clone(),
        }
    }

    /// The same definition with a new tree.
    pub(crate) fn rebuilt(&self, tree: Arc<BTree>) -> Self {
        Self { tree, old_keys: Arc::default(), key_changes: Arc::default(), ..self.renamed(&self.name) }
    }

    /// Must be called for a new index, once it has its expressions.
    pub(crate) fn set_types(&mut self, columns: &[Column]) {
        if !matches!(self.kind, JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. }) {
            return;
        }
        let is_trimmed = |c: usize| {
            let ty = self.expression(c).map(|e| &e.ty).or_else(|| columns.get(c).map(|c| &c.ty));
            ty == Some(&SqlType::Char(None))
        };
        self.trimmed = self.columns().into_iter().enumerate().filter(|(_, c)| is_trimmed(*c)).map(|(at, _)| at).collect();
    }

    /// Long values are kept as their start and a hash from now on, so that every row fits. Indexes of older
    /// files do not have this until they are built again. Must be called before the index has any keys.
    pub(crate) fn shorten_values(&mut self) {
        // The first byte of the key, and the key of the row.
        let room = (MAX_KEY - 1 - 8) / self.columns().len();
        self.longest = Some((room - HASH_LEN).min(1000));
    }

    /// An index on a single column also marks where NULL is from now on. Indexes of older files do not have
    /// that until they are built again. Must be called before the index has any keys.
    pub(crate) fn add_null_marks(&mut self) {
        self.with_nulls = matches!(self.kind, JsonIndexKind::ScalarBTree);
    }

    /// If this index has marks where NULL is, and no keys for these rows.
    pub(crate) fn has_null_marks(&self) -> bool {
        self.with_nulls
    }

    /// If a row has had NULL since the index was built. It need not have it still.
    pub(crate) fn has_any_null_mark(&self) -> Result<bool> {
        let mut has_any = false;
        self.tree.scan_range(Some(&[0x00]), Some(&[0x01]), |_, _| {
            has_any = true;
            false
        })?;
        Ok(has_any)
    }

    /// The mark that a row needs.
    fn null_mark_for(&self, schema: &TableSchema, pk_be: &[u8; 8], row_bytes: &[u8]) -> Result<Option<[u8; 17]>> {
        let is_needed = self.with_nulls && RowView::new(row_bytes, schema)?.is_null(self.json_col_idx) && self.row_matches_predicate(schema, row_bytes)?;
        Ok(is_needed.then(|| null_mark(pk_be)))
    }

    /// Nearly always the mark is there already.
    fn add_null_mark(&self, mark: Option<[u8; 17]>, lsn: u64) -> Result<()> {
        let Some(mark) = mark else { return Ok(()) };
        let end = mark[9..].iter().fold(0, |n, b| n << 8 | *b as u64);
        // Marks never go, and an index that is built again has its own `key_changes`.
        if self.key_changes.last_mark.load(Ordering::Acquire) != end {
            if self.tree.get(&mark)?.is_none() {
                self.tree.insert(&mark, &[], lsn, true)?;
            }
            self.key_changes.last_mark.store(end, Ordering::Release);
        }
        Ok(())
    }

    /// Adds the value that is at this place in the key. If it is too long for that, returns how much of the
    /// key is still in the order of the values; the rest is a hash.
    fn push_value(&self, at: usize, value: ValueRef<'_>, key: &mut Vec<u8>) -> Option<usize> {
        let start = key.len();
        match value {
            ValueRef::Text(s) if self.trimmed.contains(&at) => push_index_value(ValueRef::Text(s.trim_end_matches(' ')), key),
            value => push_index_value(value, key),
        }
        // All values with the same start are shortened if one is, since no value is the start of another.
        let end = self.longest.map(|longest| start + longest).filter(|end| key.len() > *end)?;
        let hash = sha256(&key[start..]);
        key.truncate(end);
        key.extend_from_slice(&hash);
        Some(end)
    }

    /// If [`Self::values_of_key`] gives this column of the table, at least as long as its values are short.
    pub(crate) fn has_value_of(&self, schema: &TableSchema, column: usize) -> bool {
        use DataType::*;
        // Expressions have no place in the table.
        let Some(layout) = schema.layouts.get(column) else { return false };
        let is_exact = |at: usize| match layout.data_type {
            Int64 | Date | Time | Timestamp | TimestampTz => true,
            Text => !self.trimmed.contains(&at),
            _ => false,
        };
        self.columns().iter().position(|c| *c == column).is_some_and(is_exact)
    }

    /// Reads the values of the columns back from a key, for those that [`Self::has_value_of`] accepts.
    /// Returns how many bytes of the key they take, or `None` if one of them is not whole.
    pub(crate) fn values_of_key<'k>(&self, schema: &TableSchema, columns: &[usize], key: &'k [u8], visit: impl FnMut(usize, ValueRef<'k>)) -> Option<usize> {
        self.walk_key::<true>(schema, columns, key, visit)
    }

    /// If a text of a column that is a text is whole in a key.
    pub(crate) fn has_room_for(&self, text: &str) -> bool {
        self.longest.is_none_or(|longest| text.len() + 2 <= longest)
    }

    /// If the values of the columns are whole in a key. Does not look at the characters of texts.
    pub(crate) fn has_whole_values(&self, schema: &TableSchema, columns: &[usize], key: &[u8]) -> bool {
        self.walk_key::<false>(schema, columns, key, |_, _| {}).is_some()
    }

    fn walk_key<'k, const WITH_TEXTS: bool>(&self, schema: &TableSchema, columns: &[usize], key: &'k [u8], mut visit: impl FnMut(usize, ValueRef<'k>)) -> Option<usize> {
        let whole = key.len() - 8;
        let mut key = &key[..whole];
        if matches!(self.kind, JsonIndexKind::CompositeBTree { .. }) {
            key = &key[1..];
        }
        for column in columns {
            let (tag, rest) = key.split_first()?;
            let ty = schema.layouts.get(*column).map(|l| l.data_type);
            key = match tag {
                0x00 => {
                    visit(*column, ValueRef::Null);
                    rest
                }
                0x01 => {
                    let n = decode_i64_key(rest.get(..8)?);
                    match ty {
                        Some(DataType::Date) => visit(*column, ValueRef::Date(n as i32)),
                        Some(DataType::Time) => visit(*column, ValueRef::Time(n)),
                        Some(DataType::Timestamp) => visit(*column, ValueRef::Timestamp(n)),
                        Some(DataType::TimestampTz) => visit(*column, ValueRef::TimestampTz(n)),
                        Some(DataType::Int64) => visit(*column, ValueRef::Int64(n)),
                        Some(_) => return None,
                        // Expressions have no column that could get it.
                        None => {}
                    }
                    &rest[8..]
                }
                0x02 => {
                    // A value that was shortened has no end within the part that is left of it.
                    // In blocks, as texts can be long.
                    let block = rest.chunks(32).position(|block| block.iter().fold(false, |found, b| found | (*b == 0)))? * 32;
                    let end = block + rest[block..].iter().position(|b| *b == 0)?;
                    if self.longest.is_some_and(|longest| end + 2 > longest) {
                        return None;
                    }
                    if WITH_TEXTS && ty == Some(DataType::Text) {
                        visit(*column, ValueRef::Text(std::str::from_utf8(&rest[..end]).ok()?));
                    }
                    &rest[end + 1..]
                }
                0x03 => rest.get(1..)?,
                0x04 => rest.get(8..)?,
                _ => return None,
            };
        }
        Some(whole - key.len())
    }

    /// What `c`, one of the columns, stands for if it is not a column of the table.
    pub(crate) fn expression(&self, c: usize) -> Option<&KeyExpression> {
        self.expressions.get(c.checked_sub(EXPRESSION)?)
    }

    /// The values of the columns for a row.
    pub(crate) fn key_values(&self, row: &[Value]) -> Result<Vec<Value>> {
        if let (JsonIndexKind::PathExpression { compiled_path, .. }, Value::Jsonb(document)) = (&self.kind, &row[self.json_col_idx]) {
            return Ok(vec![json_path_text(DjbRef::new(document)?, compiled_path).map_or(Value::Null, Value::Text)]);
        }
        let value = |c: usize| self.expression(c).map_or_else(|| Ok(row[c].clone()), |e| e.value(row));
        self.columns().into_iter().map(value).collect()
    }

    /// Fails if this index cannot hold the row. Must be called before a row is written for good.
    pub(crate) fn check_row(&self, schema: &TableSchema, row_bytes: &[u8]) -> Result<()> {
        if self.predicate.is_none() && self.expressions.is_empty() {
            return Ok(());
        }
        if matches!(self.kind, JsonIndexKind::Gin) {
            return self.gin_tokens(schema, row_bytes).map(|_| ());
        }
        self.extract_keys_for_row(schema, &[0; 8], row_bytes, &mut Vec::new()).map(|_| ())
    }

    pub(crate) fn columns(&self) -> Vec<usize> {
        match &self.kind {
            JsonIndexKind::CompositeBTree { col_indices } => col_indices.clone(),
            _ if !self.expressions.is_empty() => vec![EXPRESSION],
            _ => vec![self.json_col_idx],
        }
    }

    /// True if this index has no predicate, or if the row fulfills it.
    pub(crate) fn row_matches_predicate(&self, schema: &TableSchema, row_bytes: &[u8]) -> Result<bool> {
        match &self.predicate {
            Some(predicate) => predicate.holds(&RowView::new(row_bytes, schema)?.decode_all()),
            None => Ok(true),
        }
    }

    /// What the keys of all rows start with whose first columns have these values.
    pub(crate) fn key_prefix(&self, values: &[Value]) -> Vec<u8> {
        let long = |v: &Value| if let Value::Text(s) = v { s.len() } else { 0 };
        let mut key = Vec::with_capacity(32 + values.iter().map(long).sum::<usize>());
        if matches!(self.kind, JsonIndexKind::CompositeBTree { .. }) {
            key.push(0x05);
        }
        for (at, v) in values.iter().enumerate() {
            self.push_value(at, as_ref(v), &mut key);
        }
        key
    }

    /// The keys, start included and end excluded, of rows whose first columns have the values `equal`
    /// and whose next one is in a range. NULL is in no range. There may be more rows if an end is a long value.
    pub(crate) fn key_range(&self, equal: &[Value], low: Option<(&Value, bool)>, high: Option<(&Value, bool)>) -> (Vec<u8>, Option<Vec<u8>>) {
        let prefix = self.key_prefix(equal);
        let with = |value: &Value| {
            let mut key = prefix.clone();
            let ordered = self.push_value(equal.len(), as_ref(value), &mut key);
            key.truncate(ordered.unwrap_or(key.len()));
            (key, ordered.is_some())
        };
        let after = |key: Vec<u8>| prefix_upper_bound(&key);
        let start = match low {
            Some((value, inclusive)) => match with(value) {
                (key, is_short) if inclusive || is_short => key,
                (key, _) => after(key).unwrap_or_else(|| vec![0xFF; 9]),
            },
            // Behind NULL.
            None if high.is_some() || self.with_nulls => [&prefix[..], &[0x01]].concat(),
            None => prefix.clone(),
        };
        let end = match high {
            Some((value, inclusive)) => match with(value) {
                (key, is_short) if inclusive || is_short => after(key),
                (key, _) => Some(key),
            },
            None => after(prefix),
        };
        (start, end)
    }

    /// Extracts all B+Tree index key(s) produced by `row_bytes` for this index.
    /// True if the value at the path in this row is `target`.
    pub(crate) fn row_matches_expr_str(
        &self,
        schema: &TableSchema,
        row_bytes: &[u8],
        target: &str,
    ) -> Result<bool> {
        let pk_be = [0u8; 8];
        let mut keys = Vec::new();
        self.extract_keys_for_row(schema, &pk_be, row_bytes, &mut keys)?;
        let mut key = self.key_prefix(&[Value::Text(target.to_owned())]);
        key.extend_from_slice(&pk_be);
        Ok(keys.contains(&key))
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

    /// The keys of the document in a row or, of a `tsvector`, the lexemes. Each is there once, in order.
    fn gin_tokens(&self, schema: &TableSchema, row_bytes: &[u8]) -> Result<Vec<Vec<u8>>> {
        if !self.row_matches_predicate(schema, row_bytes)? {
            return Ok(vec![]);
        }
        let view = RowView::new(row_bytes, schema)?;
        let lexemes = |text: &str| Ok::<_, DovetailError>(TsVector::parse(text)?.0.iter().map(|l| lexeme_token(&l.text).to_vec()).collect());
        let mut tokens: Vec<Vec<u8>> = if let Some(e) = self.expressions.first() {
            match e.value(&view.decode_all())? {
                Value::Text(text) => lexemes(&text)?,
                _ => vec![],
            }
        } else {
            match view.get_bytes(self.json_col_idx) {
                Some(value) if schema.columns[self.json_col_idx].data_type == DataType::Text => {
                    lexemes(std::str::from_utf8(value).map_err(|_| DovetailError::sql("XX001", "a tsvector is not valid text"))?)?
                }
                Some(value) => extract_gin_doc_tokens(DjbRef::new(value)?),
                None => vec![],
            }
        };
        tokens.sort_unstable();
        tokens.dedup();
        Ok(tokens)
    }

    /// If two versions of a row have the same values where a GIN index looks.
    fn has_same_source(&self, schema: &TableSchema, old: &[u8], new: &[u8]) -> Result<bool> {
        if self.predicate.is_some() {
            return Ok(false);
        }
        let (old, new) = (RowView::new(old, schema)?, RowView::new(new, schema)?);
        let is_same = |c: &usize| old.get_value(*c) == new.get_value(*c);
        Ok(match self.expressions.first() {
            Some(e) => e.columns.iter().all(is_same),
            None => is_same(&self.json_col_idx),
        })
    }

    /// Returns whether a key has a NULL in it that makes it different from all others.
    fn extract_keys_for_row(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        row_bytes: &[u8],
        out: &mut Vec<Vec<u8>>,
    ) -> Result<bool> {
        if !self.row_matches_predicate(schema, row_bytes)? {
            return Ok(false);
        }
        let mut has_null = false;
        let view = RowView::new(row_bytes, schema)?;
        match &self.kind {
            JsonIndexKind::ScalarBTree => {
                if !view.is_null(self.json_col_idx) {
                    let mut key = Vec::with_capacity(24);
                    self.push_value(0, view.get_value(self.json_col_idx), &mut key);
                    key.extend_from_slice(pk_be);
                    out.push(key);
                }
            }
            JsonIndexKind::PathExpression { compiled_path, .. } => {
                let Some(djb_bytes) = view.get_bytes(self.json_col_idx) else {
                    return Ok(false);
                };
                let doc = DjbRef::new(djb_bytes)?;
                if let Some(text) = json_path_text(doc, compiled_path) {
                    let mut key = Vec::with_capacity(text.len() + 10);
                    self.push_value(0, ValueRef::Text(&text), &mut key);
                    key.extend_from_slice(pk_be);
                    out.push(key);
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
                let row = if self.expressions.is_empty() { vec![] } else { view.decode_all() };
                for (at, &c) in col_indices.iter().enumerate() {
                    let computed = self.expression(c).map(|e| e.value(&row)).transpose()?;
                    let value = computed.as_ref().map_or_else(|| view.get_value(c), as_ref);
                    has_null |= matches!(value, ValueRef::Null);
                    self.push_value(at, value, &mut key);
                }
                key.extend_from_slice(pk_be);
                out.push(key);
            }
        }
        Ok(has_null && !self.nulls_not_distinct)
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
            // Marks may be there without need, but none may be missing.
            if let Some(mark) = self.null_mark_for(schema, pk_be, row_bytes)? {
                if self.tree.get(&mark)?.is_none() {
                    entries.add(&mark[..]);
                }
            }
            return Ok(());
        }
        if matches!(self.kind, JsonIndexKind::Gin) {
            let tokens = self.gin_tokens(schema, row_bytes)?;
            tokens.iter().for_each(|token| entries.add(&(&token[..], decode_i64_key(pk_be))));
            return Ok(());
        }
        if self.row_matches_predicate(schema, row_bytes)? {
            if let Some(text) = RowView::new(row_bytes, schema)?.get_str(self.json_col_idx) {
                crate::fts::add_expected_entries(pk_be, text, entries);
            }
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
                _ if self.with_nulls && key[0] == 0 => {}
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
        if let JsonIndexKind::PathExpression { compiled_path, .. } = &self.kind {
            let view = RowView::new(row_bytes, schema)?;
            let document = view.get_bytes(self.json_col_idx).map(DjbRef::new).transpose()?;
            let value = document.and_then(|d| d.extract_compiled_path(compiled_path));
            if value.is_some_and(|v| matches!(v.tag(), DjbTag::Array | DjbTag::Object)) {
                return Err(DovetailError::unsupported("an object or array as the value of a unique index on JSON"));
            }
        }
        let mut keys = Vec::new();
        if self.extract_keys_for_row(schema, &[0; 8], row_bytes, &mut keys)? {
            return Ok(None);
        }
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
            // Marks for NULL begin with 0.
            let same = k.len() > 8
                && k[0] != 0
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
        // A row with NULL has no key, but it may need a mark once it fulfills the condition.
        let needs_mark = |row| Ok::<_, DovetailError>(self.null_mark_for(schema, pk_be, row)?.is_some());
        Ok(old != new || self.predicate.is_some() && new.is_empty() && needs_mark(new_row_bytes)? && !needs_mark(old_row_bytes)?)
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
            if new.is_empty() && (old != new || self.predicate.is_some()) {
                self.add_null_mark(self.null_mark_for(schema, pk_be, new_row_bytes)?, lsn)?;
            }
            return Ok(());
        }
        if matches!(self.kind, JsonIndexKind::Gin) && self.has_same_source(schema, old_row_bytes, new_row_bytes)? {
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
            let tokens = self.gin_tokens(schema, row_bytes)?;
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
                } else if self.with_nulls {
                    self.add_null_mark(Some(null_mark(pk_be)), lsn)?;
                }
                return Ok(());
            }
        }
        let mut keys = Vec::new();
        self.extract_keys_for_row(schema, pk_be, row_bytes, &mut keys)?;
        if keys.is_empty() {
            return self.add_null_mark(self.null_mark_for(schema, pk_be, row_bytes)?, lsn);
        }
        for k in keys {
            self.tree.insert(&k, &[], lsn, true)?;
        }
        Ok(())
    }

    /// [`Self::index_row`] for many rows. Not for indexes of lists.
    pub(crate) fn index_rows<'r>(&self, schema: &TableSchema, rows: impl Iterator<Item = (&'r [u8; 8], &'r [u8])>, lsn: u64) -> Result<()> {
        self.keys_change();
        let is_number = matches!(schema.columns[self.json_col_idx].data_type, DataType::Int64 | DataType::Timestamp | DataType::TimestampTz);
        if matches!(self.kind, JsonIndexKind::ScalarBTree) && self.predicate.is_none() && is_number {
            let mut keys = Vec::with_capacity(rows.size_hint().0);
            for (pk_be, row_bytes) in rows {
                match RowView::new(row_bytes, schema)?.get_i64(self.json_col_idx) {
                    Some(n) => keys.push(encode_expr_i64_key(n, pk_be)),
                    None => self.add_null_mark(self.with_nulls.then(|| null_mark(pk_be)), lsn)?,
                }
            }
            keys.sort_unstable();
            return self.tree.insert_keys(&keys, lsn);
        }
        let mut keys = vec![];
        for (pk_be, row_bytes) in rows {
            let before = keys.len();
            self.extract_keys_for_row(schema, pk_be, row_bytes, &mut keys)?;
            if keys.len() == before {
                self.add_null_mark(self.null_mark_for(schema, pk_be, row_bytes)?, lsn)?;
            }
        }
        keys.sort_unstable();
        self.tree.insert_keys(&keys, lsn)
    }

    /// Adds the keys of a row that is deleted, for [`Self::remove_keys`]. Not for indexes of lists.
    pub(crate) fn push_keys(&self, schema: &TableSchema, pk_be: &[u8; 8], row_bytes: &[u8], keys: &mut Vec<Vec<u8>>) -> Result<()> {
        self.extract_keys_for_row(schema, pk_be, row_bytes, keys).map(|_| ())
    }

    pub(crate) fn remove_keys(&self, mut keys: Vec<Vec<u8>>, lsn: u64) -> Result<()> {
        self.keys_change();
        keys.sort_unstable();
        self.tree.delete_batch(&keys, lsn).map(|_| ())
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
            let tokens = self.gin_tokens(schema, old_row_bytes)?;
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
                let mut buckets: FxHashMap<
                    (Vec<u8>, u64),
                    (Vec<u16>, Vec<u16>),
                > = FxHashMap::with_capacity_and_hasher(
                    512,
                    Default::default(),
                );
                for (pk_be, old_b, new_b) in deltas {
                    if let (Some(old), Some(new)) = (old_b, new_b) {
                        if self.has_same_source(schema, old, new)? {
                            continue;
                        }
                    }
                    let ord = pk_to_ordered_u64(decode_i64_key(pk_be));
                    let bucket_hi = ord >> 9;
                    let off = (ord & 0x1FF) as u16;

                    let tokens = |row: &Option<Vec<u8>>| row.as_ref().map_or_else(|| Ok(vec![]), |b| self.gin_tokens(schema, b));
                    let (mut old_toks, mut new_toks) = (tokens(old_b)?, tokens(new_b)?);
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
                let ord = pk_to_ordered_u64(decode_i64_key(pk_be));
                for tok in self.gin_tokens(schema, row_bytes)? {
                    by_token.entry(tok).or_default().push(ord);
                }
            }
            return self.flush_gin_token_map(by_token, lsn, is_fresh_empty);
        }
        let mut keys = KeyList::default();
        let mut row_keys: Vec<Vec<u8>> = Vec::new();
        let mut last_mark = None;
        for (pk_be, row_bytes) in rows {
            row_keys.clear();
            let has_null = self.extract_keys_for_row(schema, pk_be, row_bytes, &mut row_keys)?;
            if row_keys.is_empty() {
                let mark = self.null_mark_for(schema, pk_be, row_bytes)?;
                if mark.is_some() && mark != last_mark {
                    self.add_null_mark(mark, lsn)?;
                    last_mark = mark;
                }
            }
            for k in row_keys.drain(..) {
                keys.push(&k, has_null);
            }
        }
        // The rows are in the table already, and writers have checked them.
        self.insert_sorted_keys(keys, true, lsn)
    }

    /// Writes the entries of a new index to a file: key, value and the length of the key.
    fn spill_gin(&self, by_token: std::collections::HashMap<Vec<u8>, Vec<u64>>, parts: &mut KeyList) -> Result<()> {
        let mut part = parts.new_part()?;
        self.gin_buckets(by_token, true, &mut |key, value| part.push(&[key, value, &(key.len() as u16).to_le_bytes()], false))?;
        part.finish()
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
        // Pack into flat key/value arenas in strict ascending B+Tree key order -> 100% rightmost-append!
        let mut key_arena: Vec<u8> = Vec::with_capacity(64 * 1024);
        let mut val_arena: Vec<u8> = Vec::with_capacity(64 * 1024);
        let mut spans: Vec<(usize, usize, usize, usize)> = Vec::with_capacity(4096);
        self.gin_buckets(by_token, is_fresh_empty, &mut |bkey, value| {
            let (ks, vs) = (key_arena.len(), val_arena.len());
            key_arena.extend_from_slice(bkey);
            val_arena.extend_from_slice(value);
            spans.push((ks, key_arena.len(), vs, val_arena.len()));
            // Flush in bounded chunks (~8K buckets) to keep peak RAM flat!
            if spans.len() >= 8192 {
                self.tree
                    .insert_batch(spans.iter().map(|&(ks, ke, vs, ve)| (&key_arena[ks..ke], &val_arena[vs..ve])), lsn, true)?;
                spans.clear();
                key_arena.clear();
                val_arena.clear();
            }
            Ok(())
        })?;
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

    /// The entries for these rows in the order of their keys, with what the index has for them already.
    fn gin_buckets(
        &self,
        by_token: std::collections::HashMap<Vec<u8>, Vec<u64>>,
        is_fresh_empty: bool,
        visit: &mut dyn FnMut(&[u8], &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut sorted_tokens: Vec<(Vec<u8>, Vec<u64>)> = by_token.into_iter().collect();
        sorted_tokens.sort_unstable_by(|a, b| a.0.cmp(&b.0));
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
                visit(&bkey, &enc_buf)?;
            }
        }
        Ok(())
    }

    pub(crate) fn insert_sorted_keys(
        &self,
        mut keys: KeyList,
        allow_duplicates: bool,
        lsn: u64,
    ) -> Result<()> {
        self.keys_change();
        if self.unique && !allow_duplicates {
            // Every B+Tree key ends with 8-byte pk_be; identical prefix across distinct PKs = DuplicateKey
            // (SQL standard: tuples containing NULL never violate UNIQUE).
            let is_duplicate = |a: &[u8], b: &[u8]| a.len() > 8 && a.len() == b.len() && a[..a.len() - 8] == b[..b.len() - 8];
            // The last key of the list before.
            let mut last: Option<(Vec<u8>, bool)> = None;
            // Before the first one is inserted, so that a failure leaves nothing.
            keys.in_order(&mut |list| {
                let mut before = last.as_ref().map(|(k, has_null)| (&k[..], *has_null));
                for (b, b_null) in list.iter() {
                    if before.is_some_and(|(a, a_null)| !a_null && !b_null && is_duplicate(a, b)) {
                        return Err(DovetailError::DuplicateKey);
                    }
                    before = Some((b, b_null));
                }
                last = before.map(|(k, has_null)| (k.to_vec(), has_null));
                Ok(())
            })?;
        }
        keys.in_order(&mut |list| self.tree.insert_batch(list.iter().map(|(k, _)| (k, &[][..])), lsn, true))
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
                let (mut parts, mut failed) = (KeyList::default(), None);
                let mut last_mark = None;
                let dtype = schema.columns[self.json_col_idx].data_type;
                let col_idx = self.json_col_idx;
                table_tree.scan_range(None, None, |k, bytes| {
                    if k.len() == 8 {
                        if let Ok(view) = RowView::new(bytes, schema) {
                            if is_visible(view.xmin(), view.xmax()) {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(k);
                                if view.is_null(col_idx) {
                                    let mark = self.with_nulls.then(|| null_mark(&pk_be));
                                    if mark != last_mark {
                                        flat_keys.extend(mark);
                                        last_mark = mark;
                                    }
                                    return true;
                                }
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
                                if std::mem::size_of_val(&flat_keys[..]) >= MOST_BYTES {
                                    failed = spill_flat(&mut flat_keys, &mut parts).err();
                                    return failed.is_none();
                                }
                            }
                        }
                    }
                    true
                })?;
                if let Some(e) = failed {
                    return Err(e);
                }
                if parts.is_spilled() {
                    spill_flat(&mut flat_keys, &mut parts)?;
                    drop(flat_keys);
                    return self.insert_sorted_keys(parts, allow_duplicates, lsn);
                }
                dovetail_common::memory::taken(std::mem::size_of_val(&flat_keys[..]));
                flat_keys.sort_unstable();
                flat_keys.dedup();
                self.tree
                    .insert_batch(flat_keys.iter().map(|k| (k.as_slice(), &[][..])), lsn, true)?;
                Ok(())
            }
            JsonIndexKind::Gin => {
                let mut by_token: std::collections::HashMap<Vec<u8>, Vec<u64>> =
                    std::collections::HashMap::new();
                let mut err_opt: Option<DovetailError> = None;
                // About the memory of `by_token`, and what has been moved to a file.
                let (mut taken, mut parts, mut last_bucket) = (0, KeyList::default(), 0);
                table_tree.scan_range(None, None, |k, bytes| {
                    if k.len() == 8 {
                        if let Ok(view) = RowView::new(bytes, schema) {
                            if is_visible(view.xmin(), view.xmax()) {
                                match self.gin_tokens(schema, bytes) {
                                    Ok(tokens) => {
                                        let ord = pk_to_ordered_u64(decode_i64_key(k));
                                        // Then no two parts have an entry in common.
                                        if taken >= MOST_BYTES && ord >> 9 != last_bucket {
                                            if let Err(e) = self.spill_gin(std::mem::take(&mut by_token), &mut parts) {
                                                err_opt = Some(e);
                                                return false;
                                            }
                                            taken = 0;
                                        }
                                        last_bucket = ord >> 9;
                                        for tok in tokens {
                                            // A list has room for four at first.
                                            taken += 12;
                                            let len = tok.len();
                                            by_token.entry(tok).or_insert_with(|| {
                                                taken += len + 100;
                                                vec![]
                                            }).push(ord);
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
                if !parts.is_spilled() {
                    return self.flush_gin_token_map(by_token, lsn, true);
                }
                self.spill_gin(by_token, &mut parts)?;
                self.keys_change();
                parts.in_order(&mut |list| {
                    let entries = list.iter().map(|(entry, _)| {
                        let (entry, len) = entry.split_at(entry.len() - 2);
                        entry.split_at(u16::from_le_bytes([len[0], len[1]]) as usize)
                    });
                    self.tree.insert_batch(entries, lsn, true)
                })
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
                let mut keys = KeyList::default();
                let mut row_keys: Vec<Vec<u8>> = Vec::new();
                let mut last_mark = None;
                let mut err_opt: Option<DovetailError> = None;
                table_tree.scan_range(None, None, |k, bytes| {
                    if k.len() == 8 {
                        if let Ok(view) = RowView::new(bytes, schema) {
                            if is_visible(view.xmin(), view.xmax()) {
                                let mut pk_be = [0u8; 8];
                                pk_be.copy_from_slice(k);
                                row_keys.clear();
                                let found = self.extract_keys_for_row(schema, &pk_be, bytes, &mut row_keys).and_then(|has_null| {
                                    let mark = if row_keys.is_empty() { self.null_mark_for(schema, &pk_be, bytes)? } else { None };
                                    Ok((mark, has_null))
                                });
                                match found {
                                    Ok((mark, has_null)) => {
                                        if let Some(key) = mark.filter(|_| mark != last_mark) {
                                            keys.push(&key, true);
                                            last_mark = mark;
                                        }
                                        for rk in row_keys.drain(..) {
                                            keys.push(&rk, has_null);
                                        }
                                        if let Err(e) = keys.limit() {
                                            err_opt = Some(e);
                                            return false;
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
                self.insert_sorted_keys(keys, allow_duplicates, lsn)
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
                let tokens = self.gin_tokens(schema, row_bytes)?;
                out.extend(tokens.iter().map(|t| with_pk([&[GIN_BUCKET_TAG], t, &[0]])));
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
                out.extend(self.null_mark_for(schema, pk_be, row_bytes)?.map(|mark| mark.to_vec()));
            }
        }
        Ok(())
    }

}

impl IndexKeys<'_> {
    pub(crate) fn scan_range(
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

    /// The rows with keys in a range, in the order of the keys.
    pub(crate) fn rows_between(self, start: &[u8], end: Option<&[u8]>) -> Result<Vec<i64>> {
        let mut pks = Vec::new();
        self.scan_range(Some(start), end, |k, _| {
            pks.push(decode_i64_key(&k[k.len() - 8..]));
            true
        })?;
        Ok(pks)
    }

    /// The rows whose keys start with `prefix`.
    pub(crate) fn rows_with(self, prefix: &[u8]) -> Result<Vec<i64>> {
        self.rows_between(prefix, prefix_upper_bound(prefix).as_deref())
    }

    /// The rows that a query on a `tsvector` may find, sorted. `None` if that can be any row.
    pub(crate) fn lookup_lexemes(self, query: &TsQuery) -> Result<Option<Vec<i64>>> {
        query.candidates(&mut |operand| {
            let token = lexeme_token(&operand.text);
            // Longer lexemes share their token with others.
            if !operand.prefix {
                return self.scan_gin_token(token);
            }
            let start = [&[GIN_BUCKET_TAG], token].concat();
            let end = prefix_upper_bound(&start);
            let mut pks = vec![];
            self.scan_range(Some(&start), end.as_deref(), |k, v| {
                match self {
                    IndexKeys::Old(_) => pks.push(decode_i64_key(&k[k.len() - 8..])),
                    IndexKeys::Current(_) => decode_gin_bucket_pks(decode_bucket_hi_7(&k[k.len() - 7..]), v, &mut pks),
                }
                true
            })?;
            pks.sort_unstable();
            pks.dedup();
            Ok(pks)
        })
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

    /// The documents for which `? key` is true: objects with this key, arrays with this text and the text
    /// itself.
    pub(crate) fn lookup_gin_key(self, key: &str, dict: &JsonKeyDict) -> Result<Vec<i64>> {
        let mut pks = self.lookup_gin_key_exists(key, dict)?;
        pks.extend(self.scan_gin_token(&[&[0x03], key.as_bytes()].concat())?);
        let text = dovetail_json::build_string(key);
        for token in extract_gin_doc_tokens(DjbRef::new(&text)?) {
            pks.extend(self.scan_gin_token(&token)?);
        }
        Ok(pks)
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
