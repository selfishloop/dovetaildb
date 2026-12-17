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
}

pub struct JsonIndex {
    pub name: String,
    pub json_col_idx: usize,
    pub kind: JsonIndexKind,
    pub tree: Arc<BTree>,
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

pub fn index_catalog_key(table_id: TableId, index_name: &str) -> Vec<u8> {
    let nb = index_name.as_bytes();
    let mut k = Vec::with_capacity(6 + nb.len());
    k.extend_from_slice(&INDEX_CATALOG_PREFIX);
    k.extend_from_slice(&table_id.to_be_bytes());
    k.extend_from_slice(nb);
    k
}

pub struct PersistedIndexMeta {
    pub kind_tag: u8, // 1=ScalarBTree, 2=PathExpression, 3=Gin
    pub table_id: TableId,
    pub col_idx: usize,
    pub root_page_id: PageId,
    pub name: String,
    pub path_str: String,
}

pub fn encode_index_catalog_entry(table_id: TableId, idx: &JsonIndex) -> Vec<u8> {
    let (kind_tag, path_str): (u8, &str) = match &idx.kind {
        JsonIndexKind::ScalarBTree => (1, ""),
        JsonIndexKind::PathExpression { path_str, .. } => (2, path_str.as_str()),
        JsonIndexKind::Gin => (3, ""),
        JsonIndexKind::Fts => (4, ""),
    };
    let nb = idx.name.as_bytes();
    let pb = path_str.as_bytes();
    let mut out = Vec::with_capacity(17 + nb.len() + pb.len());
    out.push(kind_tag);
    out.extend_from_slice(&table_id.to_le_bytes());
    out.extend_from_slice(&(idx.json_col_idx as u32).to_le_bytes());
    out.extend_from_slice(&idx.tree.root_page_id().to_le_bytes());
    out.extend_from_slice(&(nb.len() as u16).to_le_bytes());
    out.extend_from_slice(nb);
    out.extend_from_slice(&(pb.len() as u16).to_le_bytes());
    out.extend_from_slice(pb);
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

    Ok(PersistedIndexMeta {
        kind_tag,
        table_id,
        col_idx,
        root_page_id,
        name,
        path_str,
    })
}

impl JsonIndex {
    /// Extracts all B+Tree index key(s) produced by `row_bytes` for this index.
    fn extract_keys_for_row(
        &self,
        schema: &TableSchema,
        pk_be: &[u8; 8],
        row_bytes: &[u8],
        out: &mut Vec<Vec<u8>>,
    ) -> Result<()> {
        let view = RowView::new(row_bytes, schema)?;
        match &self.kind {
            JsonIndexKind::ScalarBTree => {
                if view.is_null(self.json_col_idx) {
                    return Ok(());
                }
                match schema.columns[self.json_col_idx].data_type {
                    DataType::Int64 | DataType::Timestamp => {
                        if let Some(v) = view.get_i64(self.json_col_idx) {
                            out.push(encode_expr_i64_key(v, pk_be).to_vec());
                        }
                    }
                    DataType::Text => {
                        if let Some(s) = view.get_str(self.json_col_idx) {
                            out.push(encode_expr_str_key(s, pk_be));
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
                let view = RowView::new(row_bytes, schema)?;
                if !view.is_null(self.json_col_idx) {
                    if let Some(text) = view.get_str(self.json_col_idx) {
                        docs.push((pk_be, text));
                    }
                }
            }
            return crate::fts::fts_index_batch(&self.tree, docs, lsn);
        }
        let mut keys_to_insert: Vec<Vec<u8>> = Vec::new();
        for (pk_be, row_bytes) in rows {
            self.extract_keys_for_row(schema, pk_be, row_bytes, &mut keys_to_insert)?;
        }
        keys_to_insert.sort_unstable();
        keys_to_insert.dedup();
        self.tree.insert_batch(
            keys_to_insert.iter().map(|k| (k.as_slice(), &[][..])),
            lsn,
            true,
        )?;
        Ok(())
    }

    /// O(log N) Full-Text Search inverted index lookup returning `(pk, bm25_score)` pairs sorted by `pk`.
    pub fn lookup_fts(&self, query: &str) -> Result<(Vec<(i64, f64)>, bool)> {
        crate::fts::fts_query_index(&self.tree, query)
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
