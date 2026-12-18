use std::sync::Arc;

use dovetail_common::{DataType, DovetailError, PageId, Result, TableId, TableSchema};
use dovetail_json::{
    compile_json_path, extract_gin_contains_query_tokens, extract_gin_doc_tokens,
    gin_key_exists_token, op_contains, CompiledPathStep, DjbRef, DjbTag, JsonKeyDict,
};
use dovetail_storage::{decode_i64_key, encode_i64_key, BTree, RowView};

/// Secondary index kind backed by DovetailDB's 16KB Hinted B+Tree.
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

/// Encodes a B+Tree key for a GIN inverted posting entry: `[ token_bytes | 0x00 | pk_be(8) ]`.
pub fn encode_gin_posting_key(token: &[u8], pk_be: &[u8; 8]) -> Vec<u8> {
    let mut k = Vec::with_capacity(token.len() + 1 + 8);
    k.extend_from_slice(token);
    k.push(0x00);
    k.extend_from_slice(pk_be);
    k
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
    pub kind_tag: u8, // 1=ScalarBTree, 2=PathExpression, 3=Gin, 4=Fts, 5=CompositeBTree
    pub table_id: TableId,
    pub col_idx: usize,
    pub root_page_id: PageId,
    pub name: String,
    pub path_str: String,
    pub predicate_sql: Option<String>,
    pub unique: bool,
}

pub fn encode_index_catalog_entry(table_id: TableId, idx: &JsonIndex) -> Vec<u8> {
    let (kind_tag, path_owned): (u8, String) = match &idx.kind {
        JsonIndexKind::ScalarBTree => (1, String::new()),
        JsonIndexKind::PathExpression { path_str, .. } => (2, path_str.clone()),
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
                    dovetail_common::Value::Text(s) => self.lookup_expr_str(s),
                    dovetail_common::Value::Int64(n)
                    | dovetail_common::Value::Timestamp(n)
                    | dovetail_common::Value::Time(n) => self.lookup_expr_i64(*n),
                    dovetail_common::Value::Date(d) => self.lookup_expr_i64(*d as i64),
                    dovetail_common::Value::Bool(b) => self.lookup_bool(*b),
                    dovetail_common::Value::Float64(f) => self.lookup_f64(*f),
                    dovetail_common::Value::Uuid(u) => {
                        self.lookup_expr_str(&dovetail_common::format_uuid(u))
                    }
                    dovetail_common::Value::Decimal(d) => {
                        self.lookup_expr_str(&d.normalize().to_string())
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
                self.lookup_composite_prefix(&key_vals)
            }
            JsonIndexKind::PathExpression { compiled_path, .. } => {
                if let dovetail_common::Value::Jsonb(ref bytes) = values[self.json_col_idx] {
                    let doc = DjbRef::new(bytes)?;
                    if let Some(target) = doc.extract_compiled_path(compiled_path) {
                        return match target.tag() {
                            DjbTag::String => self.lookup_expr_str(target.as_str().unwrap()),
                            DjbTag::Int64 => self.lookup_expr_i64(target.as_i64().unwrap()),
                            _ => Ok(Vec::new()),
                        };
                    }
                }
                Ok(Vec::new())
            }
            _ => Ok(Vec::new()),
        }
    }

    /// Extracts all B+Tree index key(s) produced by `row_bytes` for this index.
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
                    DataType::Int64 | DataType::Timestamp | DataType::Time => {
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
                if let Some(target) = doc.extract_compiled_path(compiled_path) {
                    match target.tag() {
                        DjbTag::String => {
                            out.push(encode_expr_str_key(target.as_str().unwrap(), pk_be));
                        }
                        DjbTag::Int64 => {
                            out.push(encode_expr_i64_key(target.as_i64().unwrap(), pk_be).to_vec());
                        }
                        _ => {}
                    }
                }
            }
            JsonIndexKind::Gin => {
                let Some(djb_bytes) = view.get_bytes(self.json_col_idx) else {
                    return Ok(());
                };
                let doc = DjbRef::new(djb_bytes)?;
                for tok in extract_gin_doc_tokens(doc) {
                    out.push(encode_gin_posting_key(&tok, pk_be));
                }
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
                        DataType::Int64 | DataType::Timestamp | DataType::Time => {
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

    /// Inserts index entries for a single row.
    pub fn index_row(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        row_bytes: &[u8],
        lsn: u64,
    ) -> Result<()> {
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
        keys_to_insert.sort_unstable_by(|a, b| a.0.cmp(&b.0));
        keys_to_insert.dedup_by(|a, b| a.0 == b.0);
        if self.unique {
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

    /// O(log N) Full-Text Search inverted index lookup returning `(pk, bm25_score)` pairs sorted by `pk`.
    pub fn lookup_fts(&self, query: &str) -> Result<(Vec<(i64, f64)>, bool)> {
        crate::fts::fts_query_index(&self.tree, query)
    }

    /// O(log N) Multi-column Composite B+Tree lookup on any non-empty leading prefix of indexed columns!
    pub fn lookup_composite_prefix(&self, prefix_values: &[dovetail_common::Value]) -> Result<Vec<i64>> {
        let mut prefix = Vec::with_capacity(32);
        prefix.push(0x05);
        for v in prefix_values {
            match v {
                dovetail_common::Value::Null => prefix.push(0x00),
                dovetail_common::Value::Int64(n)
                | dovetail_common::Value::Timestamp(n)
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
        self.tree
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() >= prefix.len() + 8 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[k.len() - 8..]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_str` (ScalarBTree TEXT or JSON PathExpression).
    pub fn lookup_expr_str(&self, target: &str) -> Result<Vec<i64>> {
        let mut prefix = Vec::with_capacity(1 + target.len() + 1);
        prefix.push(0x02);
        prefix.extend_from_slice(target.as_bytes());
        prefix.push(0x00);
        let upper = prefix_upper_bound(&prefix);

        let mut pks = Vec::new();
        self.tree
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == prefix.len() + 8 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[prefix.len()..]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_i64` (ScalarBTree BIGINT or JSON PathExpression).
    pub fn lookup_expr_i64(&self, target: i64) -> Result<Vec<i64>> {
        let mut prefix = [0u8; 9];
        prefix[0] = 0x01;
        prefix[1..9].copy_from_slice(&encode_i64_key(target));
        let upper = prefix_upper_bound(&prefix);

        let mut pks = Vec::new();
        self.tree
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
    pub fn range_scan_i64(
        &self,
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
        self.tree
            .scan_range(Some(&start), Some(&end_exclusive), |k, _| {
                if k.len() == 17 && k[0] == 0x01 {
                    pks.push(decode_i64_key(&k[9..17]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_bool` on a ScalarBTree BOOL index.
    pub fn lookup_bool(&self, target: bool) -> Result<Vec<i64>> {
        let prefix = [0x03u8, target as u8];
        let upper = prefix_upper_bound(&prefix);
        let mut pks = Vec::new();
        self.tree
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == 10 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[2..10]));
                }
                true
            })?;
        Ok(pks)
    }

    /// O(log N) lookup for `col = target_f64` on a ScalarBTree DOUBLE index.
    pub fn lookup_f64(&self, target: f64) -> Result<Vec<i64>> {
        let mut prefix = [0u8; 9];
        prefix[0] = 0x04;
        prefix[1..9].copy_from_slice(&encode_f64_key(target));
        let upper = prefix_upper_bound(&prefix);
        let mut pks = Vec::new();
        self.tree
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == 17 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[9..17]));
                }
                true
            })?;
        Ok(pks)
    }

    fn scan_gin_token(&self, token: &[u8]) -> Result<Vec<i64>> {
        let mut prefix = Vec::with_capacity(token.len() + 1);
        prefix.extend_from_slice(token);
        prefix.push(0x00);
        let upper = prefix_upper_bound(&prefix);

        let mut pks = Vec::new();
        self.tree
            .scan_range(Some(&prefix), upper.as_deref(), |k, _| {
                if k.len() == prefix.len() + 8 && k.starts_with(&prefix) {
                    pks.push(decode_i64_key(&k[prefix.len()..]));
                }
                true
            })?;
        Ok(pks)
    }

    pub fn lookup_gin_key_exists(&self, key: &str, dict: &JsonKeyDict) -> Result<Vec<i64>> {
        let Some(kid) = dict.lookup(key) else {
            return Ok(Vec::new());
        };
        let tok = gin_key_exists_token(kid);
        self.scan_gin_token(&tok)
    }

    pub fn lookup_gin_contains_candidates(&self, probe: DjbRef<'_>) -> Result<Vec<i64>> {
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
