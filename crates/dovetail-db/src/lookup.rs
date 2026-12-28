//! Searches in JSON documents and texts without SQL.

use std::collections::HashMap;

use dovetail_common::{DovetailError, Result, TableId, Value};
use dovetail_json::{compile_json_path, op_contains, parse_json_to_djb, DjbRef};
use dovetail_storage::{decode_i64_key, encode_i64_key, RowView};

use crate::catalog::TableEntry;
use crate::json_index::{self, IndexKeys, JsonIndex, JsonIndexKind};
use crate::{fts, Database};

impl Database {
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
        let idx = entry.index(index_name).cloned()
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

    /// O(log N) lookup using a JSON Path Expression B+Tree index for `doc->>'$.path' = target`.
    pub fn query_json_path_eq_str(
        &self,
        table_id: TableId,
        index_name: &str,
        target: &str,
    ) -> Result<Vec<i64>> {
        let _op = self.ops.enter();
        let entry = self.get_table(table_id)?;
        let idx = entry.index(index_name).cloned()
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
            |keys| keys.rows_with(&idx.key_prefix(&[Value::Text(target.to_owned())])),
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
        let idx = entry.index(index_name).cloned()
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
        let idx = entry.index(index_name).cloned()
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
}
