//! Reads the rows of a table for queries.
//!
//! Rows are read in chunks. While pages are locked only filters run that cannot call back into the
//! database; the rows found are given out after the locks are released.

use std::collections::HashSet;

use dovetail_common::{check_query_canceled, DataType, DovetailError, Result, SqlType, Value, ValueRef};
use dovetail_common::timezone::Zone;
use dovetail_json::{DjbRef, JsonKeyDict};
use dovetail_query::array::Array;
use dovetail_query::by_index::{is_in, IndexGroup, IndexStep, NullRows};
use dovetail_query::cast::Names;
use dovetail_query::checks::Check;
use dovetail_query::eval::{Database as QueryDatabase, Emit, ScanRequest};
use dovetail_query::fulltext::TsQuery;
use dovetail_query::plan::{Access, Limit, Relation, Row, Table};
use dovetail_query::totals::{Condition, Totals, TotalsRequest};
use dovetail_storage::{BTreeScanCursor, decode_i64_key, encode_i64_key, row_xmin_xmax, RowView};
use dovetail_txn::Snapshot;

use crate::catalog::TableEntry;
use crate::json_index::{may_be_json_container, IndexKeys, JsonIndex, JsonIndexKind, MARKED_ROWS};
use crate::Database;

/// Pages that a scan reads at once, after it has started with a single one.
const MAX_LEAVES: usize = 16;
/// Rows that a scan keeps before it gives them out. A query with a LIMIT often needs only the first ones.
const MAX_ROWS: usize = 4096;
const FIRST_ROWS: usize = 16;
/// About as many bytes as these rows may have together.
const MAX_BYTES: usize = 1 << 20;
/// Memory for the first rows.
const FIRST_BYTES: usize = 8 << 10;
/// All values in an index but NULL begin with this byte or a higher one.
const BEHIND_NULL: u8 = 0x01;
/// Rows that are looked up at once.
const LOOKUP_ROWS: usize = 256;

type Filter<'a> = &'a mut dyn FnMut(&Row) -> Result<bool>;

/// Writes a value into a slot, whose memory is used again.
#[inline(always)]
pub(crate) fn set(slot: &mut Value, value: ValueRef) {
    match (slot, value) {
        (Value::Int64(old), ValueRef::Int64(new)) => *old = new,
        (slot, value) => set_other(slot, value),
    }
}

#[inline(never)]
fn set_other(slot: &mut Value, value: ValueRef) {
    match (slot, value) {
        (Value::Text(old), ValueRef::Text(new)) => new.clone_into(old),
        (Value::Blob(old), ValueRef::Blob(new))
        | (Value::Jsonb(old), ValueRef::Jsonb(new))
        | (Value::Array(old), ValueRef::Array(new)) => new.clone_into(old),
        (slot, new) => *slot = new.to_owned(),
    }
}

enum Found {
    /// Its bytes are the next ones in [`Reader::bytes`], up to this place.
    Row(i64, usize),
    /// The snapshot may see an older version of the row, which must be looked up.
    Older(i64),
}

struct Reader<'r> {
    db: &'r Database,
    entry: &'r TableEntry,
    snapshot: &'r Snapshot,
    request: &'r ScanRequest<'r>,
    /// Those of the request that are still worth it.
    checks: &'r [Check],
    found: Vec<Found>,
    bytes: Vec<u8>,
    /// How many rows are kept at once.
    room: usize,
    /// No more rows are wanted.
    is_done: bool,
    /// All rows that an index has found match, except for these, which others have changed.
    unsure: Option<HashSet<i64>>,
}

impl Reader<'_> {
    fn load(&self, view: &RowView, columns: &[usize], row: &mut Row) {
        for c in columns {
            set(&mut row[self.request.offset + c], view.get_value(*c));
        }
    }

    /// If the conditions that need only the stored bytes hold, or `None` if the filter must tell.
    /// Not a part of [`Reader::keep`], which is faster without it for the many scans that have none.
    #[inline(never)]
    fn check(&self, view: &RowView) -> Result<Option<bool>> {
        for check in self.checks {
            match check.holds(&view.get_value(check.column))? {
                Some(true) => {}
                Some(false) => {
                    self.request.removed.set(self.request.removed.get() + 1);
                    return Ok(Some(false));
                }
                None => return Ok(None),
            }
        }
        Ok(Some(true))
    }

    /// Keeps a row, if the filter accepts it or cannot run yet, or gives it out at once.
    #[inline]
    fn keep(&mut self, key: i64, view: &RowView, bytes: &[u8], row: &mut Row, filter: Filter, emit: Emit) -> Result<()> {
        let (first, rest) = self.request.columns.split_at(self.request.filter_columns);
        // A version that is not in the tree is always checked.
        let mut is_sure = self.unsure.as_ref().is_some_and(|unsure| !unsure.contains(&key));
        if !self.checks.is_empty() {
            match self.check(view)? {
                Some(false) => return Ok(()),
                holds => is_sure = holds.is_some(),
            }
        }
        self.request.is_sure.set(is_sure);
        // Rows behind an older version, which must be looked up first, have to wait for it.
        if self.request.in_place && self.found.is_empty() {
            self.load(view, first, row);
            if !self.request.has_filter || filter(row)? {
                self.load(view, rest, row);
                if let Some(slot) = self.request.key_slot {
                    row[slot] = Value::Int64(key);
                }
                self.is_done = !emit(row)?;
            }
            return Ok(());
        }
        if self.request.filter_is_pure {
            self.load(view, first, row);
            if self.request.has_filter && !filter(row)? {
                return Ok(());
            }
        }
        if self.bytes.capacity() == 0 {
            // Room for the first rows at once, instead of growing with each of them.
            self.bytes.reserve((self.room * (bytes.len() + 8)).min(FIRST_BYTES).max(bytes.len()));
            self.found.reserve(self.room);
        }
        self.bytes.extend_from_slice(bytes);
        self.found.push(Found::Row(key, self.bytes.len()));
        Ok(())
    }

    fn is_full(&self) -> bool {
        self.found.len() >= self.room || self.bytes.len() >= MAX_BYTES
    }

    /// Gives out the rows that were kept. Returns false if no more are wanted.
    fn give_out(&mut self, row: &mut Row, filter: Filter, emit: Emit) -> Result<bool> {
        self.room = (self.room * 4).min(MAX_ROWS);
        let (mut found, mut bytes) = (std::mem::take(&mut self.found), std::mem::take(&mut self.bytes));
        let mut start = 0;
        for item in found.drain(..) {
            let (key, is_checked) = match item {
                Found::Row(key, end) => {
                    self.load(&RowView::new(&bytes[start..end], &self.entry.schema)?, self.request.columns, row);
                    start = end;
                    (key, self.request.filter_is_pure)
                }
                Found::Older(key) => {
                    let Some(old) = self.db.find_older_version(self.entry, &encode_i64_key(key), self.snapshot)? else {
                        continue;
                    };
                    self.load(&RowView::new(&old, &self.entry.schema)?, self.request.columns, row);
                    (key, false)
                }
            };
            if let Some(slot) = self.request.key_slot {
                row[slot] = Value::Int64(key);
            }
            // Unknown for the rows that waited.
            self.request.is_sure.set(false);
            if (is_checked || !self.request.has_filter || filter(row)?) && !emit(row)? {
                return Ok(false);
            }
        }
        // Their memory is used again.
        bytes.clear();
        (self.found, self.bytes) = (found, if bytes.capacity() > 2 * MAX_BYTES { vec![] } else { bytes });
        Ok(true)
    }

    /// Reads all rows with keys in a range, in the order that the request asks for, else in that of the keys.
    fn scan(&mut self, start: Option<&[u8]>, end: Option<&[u8]>, row: &mut Row, filter: Filter, emit: Emit) -> Result<()> {
        if self.request.order.is_some_and(|order| order.descending) {
            return self.scan_back(start, end, row, filter, emit);
        }
        let (db, entry) = (self.db, self.entry);
        let mut cursor = BTreeScanCursor::with_range(start, end);
        let mut leaves = 1;
        // Neighbours are often from the same transaction. What a snapshot sees of it never changes.
        let mut visible = None;
        while !cursor.done {
            check_query_canceled()?;
            if let Some((_, others)) = self.checks.split_last().filter(|(last, _)| last.is_useless()) {
                self.checks = others;
            }
            let mut result = Ok(());
            {
                let vis = db.txn_mgr.visibility_guard();
                entry.tree.scan_next_chunk(&mut cursor, leaves, |key, bytes| {
                    let key = decode_i64_key(key);
                    result = RowView::new(bytes, &entry.schema).and_then(|view| {
                        if view.xmax() == 0 && visible == Some(view.xmin()) {
                            return self.keep(key, &view, bytes, row, filter, emit);
                        }
                        if vis.is_visible(view.xmin(), view.xmax(), self.snapshot) {
                            visible = Some(view.xmin());
                            return self.keep(key, &view, bytes, row, filter, emit);
                        }
                        if vis.may_have_older_version(view.xmin(), self.snapshot) {
                            self.found.push(Found::Older(key));
                        }
                        Ok(())
                    });
                    result.is_ok() && !self.is_done && !self.is_full()
                })?;
            }
            result?;
            if self.is_done || !self.give_out(row, filter, emit)? {
                return Ok(());
            }
            leaves = (leaves * 2).min(MAX_LEAVES);
        }
        Ok(())
    }

    /// Like [`Reader::scan`], from the last key to the first one.
    fn scan_back(&mut self, start: Option<&[u8]>, end: Option<&[u8]>, row: &mut Row, filter: Filter, emit: Emit) -> Result<()> {
        let (db, entry) = (self.db, self.entry);
        let mut end = end.map(<[u8]>::to_vec);
        let mut leaves = 1;
        loop {
            check_query_canceled()?;
            let (mut result, mut is_done) = (Ok(()), false);
            {
                let vis = db.txn_mgr.visibility_guard();
                end = entry.tree.scan_chunk_back(end.as_deref(), leaves, |key, bytes| {
                    if start.is_some_and(|start| key < start) {
                        is_done = true;
                        return false;
                    }
                    let key = decode_i64_key(key);
                    result = RowView::new(bytes, &entry.schema).and_then(|view| {
                        if vis.is_visible(view.xmin(), view.xmax(), self.snapshot) {
                            return self.keep(key, &view, bytes, row, filter, emit);
                        }
                        if vis.may_have_older_version(view.xmin(), self.snapshot) {
                            self.found.push(Found::Older(key));
                        }
                        Ok(())
                    });
                    result.is_ok() && !self.is_done && !self.is_full()
                })?;
            }
            result?;
            if self.is_done || !self.give_out(row, filter, emit)? || is_done || end.is_none() {
                return Ok(());
            }
            leaves = (leaves * 2).min(MAX_LEAVES);
        }
    }

    /// Reads single rows, each of them once. Those that do not exist are left out.
    fn look_up(&mut self, mut keys: Vec<i64>, row: &mut Row, filter: Filter, emit: Emit) -> Result<()> {
        let (db, entry) = (self.db, self.entry);
        // Neighbours are often on the same page.
        keys.sort_unstable();
        keys.dedup();
        let mut keys = &keys[..];
        while !keys.is_empty() {
            let (now, later) = keys.split_at(keys.len().min(self.room.min(LOOKUP_ROWS)));
            keys = later;
            check_query_canceled()?;
            let mut result = Ok(());
            {
                let vis = db.txn_mgr.visibility_guard();
                entry.tree.get_many(now.iter().map(|key| encode_i64_key(*key)), |i, bytes| {
                    let key = now[i];
                    let Some(bytes) = bytes else {
                        self.found.push(Found::Older(key));
                        return true;
                    };
                    result = RowView::new(bytes, &entry.schema).and_then(|view| {
                        if vis.is_visible(view.xmin(), view.xmax(), self.snapshot) {
                            return self.keep(key, &view, bytes, row, filter, emit);
                        }
                        if vis.may_have_older_version(view.xmin(), self.snapshot) {
                            self.found.push(Found::Older(key));
                        }
                        Ok(())
                    });
                    result.is_ok() && !self.is_done
                })?;
            }
            result?;
            if self.is_done || !self.give_out(row, filter, emit)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// The rows that an index has for a condition, and some that do not match.
    fn candidates(&self, index: usize, lookup: impl FnMut(IndexKeys<'_>, &JsonIndex) -> Result<Vec<i64>>) -> Result<Vec<i64>> {
        let index = &self.entry.indexes[index];
        let mut lookup = lookup;
        self.db.unchecked_candidates(self.entry, index, self.snapshot, |keys| lookup(keys, index))
    }

    /// Gives out the rows of a range in an index from its keys alone, without reading the table. Returns
    /// false, and has done nothing, if that is not possible.
    #[allow(clippy::too_many_arguments)]
    fn from_keys(&self, index: usize, equal: &[Value], low: &Limit<Value>, high: &Limit<Value>, row: &mut Row, filter: Filter, emit: Emit) -> Result<bool> {
        /// More keys than this are not kept in memory.
        const MOST_BYTES: usize = 8 << 20;
        let (request, schema, index) = (self.request, &self.entry.schema, &self.entry.indexes[index]);
        let is_key = |c: usize| request.table.key == Some(c);
        let (wanted, has_filter) = request.by_keys.as_ref().map_or((request.columns, request.has_filter), |k| (k.columns, k.has_filter));
        if request.order.is_some() || !wanted.iter().all(|c| is_key(*c) || index.has_value_of(schema, *c)) {
            return Ok(false);
        }
        let Some(settled) = index.settled_keys(self.snapshot, &self.db.txn_mgr) else { return Ok(false) };
        let mut columns = index.columns();
        let (mut start, end) = index.key_range(equal, limit(low), limit(high));
        if low.is_none() && high.is_none() {
            let len = start.len();
            // In the place of the id.
            start.extend_from_slice(&[0; 8]);
            // A value that is too long for a key may stand for others, too.
            let is_text = |c: usize| schema.layouts.get(c).is_some_and(|layout| layout.data_type == DataType::Text);
            let is_whole = |(value, c): (&Value, &usize)| matches!(value, Value::Text(text) if is_text(*c) && index.has_room_for(text));
            if equal.iter().zip(&columns).all(is_whole) || index.has_whole_values(schema, &columns[..equal.len()], &start) {
                // All keys have the values that they are looked for with.
                columns.truncate(columns.iter().rposition(|c| wanted.contains(c) && !is_key(*c)).map_or(0, |last| last + 1));
            }
            start.truncate(len);
        }
        // Numbers and times are always whole.
        let is_plain = |c: &usize| index.has_value_of(schema, *c) && schema.layouts[*c].data_type != DataType::Text;
        let is_plain = columns.iter().all(is_plain);
        if is_plain && !columns.iter().any(|c| wanted.contains(c) && !is_key(*c)) {
            columns.clear();
        }
        let (mut bytes, mut ends, mut is_whole) = (vec![], vec![], true);
        index.current_keys().scan_range(Some(&start), end.as_deref(), |key, _| {
            is_whole = bytes.len() < MOST_BYTES && (is_plain || index.has_whole_values(schema, &columns, key));
            // Often only the id is needed.
            bytes.extend_from_slice(if columns.is_empty() { &key[key.len() - 8..] } else { key });
            ends.push(bytes.len());
            is_whole
        })?;
        // Others may have changed keys meanwhile.
        if !is_whole || !index.keys_unchanged(settled) {
            return Ok(false);
        }
        let is_wanted: Vec<bool> = (0..schema.columns.len()).map(|c| wanted.contains(&c)).collect();
        let id_column = request.table.key.filter(|c| is_wanted[*c]);
        if let Some(by_keys) = &request.by_keys {
            by_keys.is_used.set(true);
        }
        let mut start = 0;
        for (i, end) in ends.into_iter().enumerate() {
            if i % MAX_ROWS == 0 {
                check_query_canceled()?;
            }
            let key = &bytes[start..end];
            start = end;
            let id = decode_i64_key(&key[key.len() - 8..]);
            if !columns.is_empty() {
                index.values_of_key(schema, &columns, key, |c, value| {
                    if is_wanted.get(c) == Some(&true) {
                        set(&mut row[request.offset + c], value);
                    }
                });
            }
            if let Some(c) = id_column {
                row[request.offset + c] = Value::Int64(id);
            }
            if let Some(slot) = request.key_slot {
                row[slot] = Value::Int64(id);
            }
            request.is_sure.set(false);
            if (!has_filter || filter(row)?) && !emit(row)? {
                break;
            }
        }
        Ok(true)
    }

    /// Rows whose value in an index is one of several.
    fn with_values(&self, index: usize, values: &[Value]) -> Result<Vec<i64>> {
        self.candidates(index, |keys, index| {
            let mut found = vec![];
            for value in values.iter().filter(|v| **v != Value::Null) {
                found.extend(keys.rows_with(&index.key_prefix(std::slice::from_ref(value)))?);
            }
            Ok(found)
        })
    }
}

/// The values of an index on `char(n)` columns have blanks up to that length, but those that are looked for
/// have none. The rows that this finds may include some that do not match. `None` if nothing changes.
fn with_blanks(table: &Table, access: &Access<Value>) -> Result<Option<Access<Value>>> {
    let (Access::Index { index, .. } | Access::IndexKeys { index, .. } | Access::IndexArray { index, .. }) = access else { return Ok(None) };
    let columns = &table.indexes[*index].columns;
    let length = |at: usize| match columns.get(at).map(|c| table.type_of(*c)) {
        Some(SqlType::Char(n)) => *n,
        _ => None,
    };
    if (0..columns.len()).all(|at| length(at).is_none()) {
        return Ok(None);
    }
    let pad = |value: &Value, at: usize| match (value, length(at)) {
        (Value::Text(s), Some(n)) => Value::Text(format!("{s:<0$}", n as usize)),
        _ => value.clone(),
    };
    Ok(Some(match access {
        Access::Index { index, equal, low, high } => {
            let next = equal.len();
            let is_char = length(next).is_some();
            // Blanks make a text larger, so the low end needs none. The high end does, up to the first
            // character that is smaller than a blank.
            let low = low.as_ref().map(|(value, inclusive)| (value.clone(), *inclusive || is_char));
            let high = high.as_ref().map(|(value, inclusive)| match value {
                Value::Text(s) if is_char => (pad(&Value::Text(s.split(|c| c < ' ').next().unwrap_or_default().to_owned()), next), true),
                value => (value.clone(), *inclusive),
            });
            let equal = equal.iter().enumerate().map(|(at, value)| pad(value, at)).collect();
            Access::Index { index: *index, equal, low, high }
        }
        Access::IndexKeys { index, values } => Access::IndexKeys { index: *index, values: values.iter().map(|v| pad(v, 0)).collect() },
        Access::IndexArray { index, array } => {
            let values = items_of(array, &SqlType::Text)?.iter().map(|v| pad(v, 0)).collect();
            Access::IndexKeys { index: *index, values }
        }
        _ => return Ok(None),
    }))
}

fn items_of(array: &Value, item: &SqlType) -> Result<Vec<Value>> {
    match array {
        Value::Array(bytes) => Ok(Array::read(bytes, item)?.items),
        _ => Ok(vec![]),
    }
}

pub(crate) fn int(value: &Value) -> Option<i64> {
    match value {
        Value::Int64(n) => Some(*n),
        _ => None,
    }
}

fn has_null<'v>(mut values: impl Iterator<Item = &'v Value>) -> bool {
    values.any(|v| *v == Value::Null)
}

/// A path index has no objects and arrays, whose text can only be found by reading all rows.
fn is_missing_in(index: &JsonIndex, equal: &[Value]) -> bool {
    let is_path = matches!(index.kind, JsonIndexKind::PathExpression { .. });
    is_path && equal.iter().any(|v| matches!(v, Value::Text(text) if may_be_json_container(text)))
}

/// An end of a range as it is given to an index.
fn limit(limit: &Limit<Value>) -> Option<(&Value, bool)> {
    limit.as_ref().map(|(value, inclusive)| (value, *inclusive))
}

/// The first key and the end of a range in storage. `None` if it has no rows at all.
#[allow(clippy::type_complexity)]
fn key_range(low: &Limit<Value>, high: &Limit<Value>) -> Option<(Option<Vec<u8>>, Option<Vec<u8>>)> {
    let bytes = |n: i64| encode_i64_key(n).to_vec();
    let start = match low {
        // Comparisons with NULL are never true.
        Some((value, inclusive)) => Some(bytes(int(value)?.checked_add(!inclusive as i64)?)),
        None => None,
    };
    let end = match high {
        // There is no key after the last one.
        Some((value, true)) => int(value)?.checked_add(1).map(bytes),
        Some((value, false)) => Some(bytes(int(value)?)),
        None => None,
    };
    Some((start, end))
}

/// Goes through the rows of a table in the order of their keys, for statements that change them.
pub(crate) struct Walk {
    cursor: BTreeScanCursor,
    leaves: usize,
}

impl Walk {
    /// Nothing if there are no such rows, or `access` is not a range of keys.
    pub fn new(access: &Access<Value>) -> Option<Walk> {
        let (start, end) = match access {
            Access::All => (None, None),
            Access::KeyRange { low, high } => key_range(low, high)?,
            _ => return None,
        };
        Some(Walk { cursor: BTreeScanCursor::with_range(start.as_deref(), end.as_deref()), leaves: 1 })
    }

    /// Calls `visit` for the next rows until it returns false or some pages are done. It must not use the
    /// database, because pages are locked. Returns false if there are no more rows.
    pub fn next(
        &mut self,
        db: &Database,
        entry: &TableEntry,
        snapshot: &Snapshot,
        mut visit: impl FnMut(i64, &[u8]) -> Result<bool>,
    ) -> Result<bool> {
        if self.cursor.done {
            return Ok(false);
        }
        check_query_canceled()?;
        let mut older = vec![];
        let mut error = None;
        {
            let vis = db.txn_mgr.visibility_guard();
            let mut visible = None;
            entry.tree.scan_next_chunk(&mut self.cursor, self.leaves, |key, bytes| {
                let key = decode_i64_key(key);
                let result = match row_xmin_xmax(bytes) {
                    Some((xmin, 0)) if visible == Some(xmin) => visit(key, bytes),
                    Some((xmin, xmax)) if vis.is_visible(xmin, xmax, snapshot) => {
                        visible = Some(xmin);
                        visit(key, bytes)
                    }
                    Some((xmin, _)) => {
                        if vis.may_have_older_version(xmin, snapshot) {
                            older.push(key);
                        }
                        Ok(true)
                    }
                    // Tells what is wrong.
                    None => RowView::new(bytes, &entry.schema).map(|_| true),
                };
                result.unwrap_or_else(|e| {
                    error = Some(e);
                    false
                })
            })?;
        }
        if let Some(e) = error {
            return Err(e);
        }
        for key in older {
            if let Some(old) = db.find_older_version(entry, &encode_i64_key(key), snapshot)? {
                visit(key, &old)?;
            }
        }
        self.leaves = (self.leaves * 2).min(MAX_LEAVES);
        Ok(true)
    }
}

/// Rows of a table between two keys, for a thread of its own.
pub(crate) struct Part<'p> {
    pub db: &'p Database,
    pub entry: &'p TableEntry,
    pub snapshot: &'p Snapshot,
    pub zone: Zone,
    pub now: i64,
    pub start: Option<Vec<u8>>,
    pub end: Option<Vec<u8>>,
}

const ONLY_ROWS: &str = "internal error: a part of a table was asked for more than its rows";

impl Names for Part<'_> {
    fn zone(&self) -> &Zone {
        &self.zone
    }

    fn now(&self) -> i64 {
        self.now
    }

    fn dict(&self) -> &JsonKeyDict {
        &self.db.json_dict
    }

    fn name_of(&self, _: &SqlType, oid: i64) -> String {
        debug_assert!(false, "{ONLY_ROWS}");
        oid.to_string()
    }

    fn oid_of(&self, _: &SqlType, _: &str) -> Result<i64> {
        Err(DovetailError::sql("XX000", ONLY_ROWS))
    }
}

impl QueryDatabase for Part<'_> {
    fn relation(&self, _: &str) -> Result<Option<Relation>> {
        Err(DovetailError::sql("XX000", ONLY_ROWS))
    }

    fn scan(&self, request: &ScanRequest, row: &mut Row, filter: Filter, emit: Emit) -> Result<()> {
        let mut reader = Reader { db: self.db, entry: self.entry, snapshot: self.snapshot, request, checks: request.checks, found: vec![], bytes: vec![], room: request.wanted.map_or(FIRST_ROWS, |n| n.clamp(1, FIRST_ROWS)), is_done: false, unsure: None };
        reader.scan(self.start.as_deref(), self.end.as_deref(), row, filter, emit)
    }

    fn add_up(&self, request: &TotalsRequest, totals: &mut [Totals]) -> Result<Option<i64>> {
        self.db.add_up_range(self.entry, self.snapshot, self.start.as_deref(), self.end.as_deref(), request.conditions, totals)
    }

    fn system(&self, _: &str, _: &[Value]) -> Result<Value> {
        Err(DovetailError::sql("XX000", ONLY_ROWS))
    }

    fn transaction_time(&self) -> i64 {
        self.now
    }
}

impl Database {
    /// Up to `count` ranges of keys with about the same number of pages, or none if there are few.
    #[allow(clippy::type_complexity)]
    pub(crate) fn split_table(&self, entry: &TableEntry, access: &Access<Value>, count: usize) -> Result<Vec<(Option<Vec<u8>>, Option<Vec<u8>>)>> {
        /// Pages that a thread should have at least.
        const MIN_PAGES: usize = 16;
        let range = match access {
            Access::All => Some((None, None)),
            Access::KeyRange { low, high } => key_range(low, high),
            _ => None,
        };
        let Some((start, end)) = range else { return Ok(vec![]) };
        let points = entry.tree.split_points(start.as_deref(), end.as_deref())?;
        let count = count.min(points.len() / MIN_PAGES);
        if count < 2 {
            return Ok(vec![]);
        }
        let mut ends: Vec<_> = (1..count).map(|i| Some(points[i * points.len() / count].clone())).collect();
        ends.push(end);
        let mut from = start;
        Ok(ends.into_iter().map(|to| (std::mem::replace(&mut from, to.clone()), to)).collect())
    }

    /// See [`dovetail_query::eval::Database::add_up`].
    pub(crate) fn add_up(&self, entry: &TableEntry, snapshot: &Snapshot, request: &TotalsRequest, totals: &mut [Totals]) -> Result<Option<i64>> {
        let (start, end) = match request.access {
            Access::All => (None, None),
            Access::KeyRange { low, high } => match key_range(low, high) {
                Some(range) => range,
                None => return Ok(Some(0)),
            },
            _ => return Ok(None),
        };
        self.add_up_range(entry, snapshot, start.as_deref(), end.as_deref(), request.conditions, totals)
    }

    fn add_up_range(
        &self,
        entry: &TableEntry,
        snapshot: &Snapshot,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        conditions: &[Condition],
        totals: &mut [Totals],
    ) -> Result<Option<i64>> {
        let mut columns = conditions.iter().map(|c| c.column).chain(totals.iter().map(|t| t.column));
        if !columns.all(|c| entry.schema.layouts.get(c).is_some_and(|l| l.data_type == DataType::Int64)) {
            return Ok(None);
        }
        let needs_values = !conditions.is_empty() || !totals.is_empty();
        let mut rows = 0;
        let mut add = |bytes: &[u8]| -> Result<()> {
            if needs_values {
                let view = RowView::new(bytes, &entry.schema)?;
                if !conditions.iter().all(|c| view.get_i64(c.column).is_some_and(|n| c.holds(n))) {
                    return Ok(());
                }
                for total in totals.iter_mut() {
                    if let Some(n) = view.get_i64(total.column) {
                        total.add(n);
                    }
                }
            }
            rows += 1;
            Ok(())
        };
        let mut cursor = BTreeScanCursor::with_range(start, end);
        let mut leaves = 1;
        let mut older = vec![];
        // See `Reader::scan`.
        let mut visible = None;
        while !cursor.done {
            check_query_canceled()?;
            let mut result = Ok(());
            {
                let vis = self.txn_mgr.visibility_guard();
                entry.tree.scan_next_chunk(&mut cursor, leaves, |key, bytes| {
                    result = match row_xmin_xmax(bytes) {
                        Some((xmin, 0)) if visible == Some(xmin) => add(bytes),
                        Some((xmin, xmax)) if vis.is_visible(xmin, xmax, snapshot) => {
                            visible = Some(xmin);
                            add(bytes)
                        }
                        Some((xmin, _)) => {
                            if vis.may_have_older_version(xmin, snapshot) {
                                older.push(decode_i64_key(key));
                            }
                            Ok(())
                        }
                        // Tells what is wrong.
                        None => RowView::new(bytes, &entry.schema).map(|_| ()),
                    };
                    result.is_ok() && older.len() < MAX_ROWS
                })?;
            }
            result?;
            for key in older.drain(..) {
                if let Some(old) = self.find_older_version(entry, &encode_i64_key(key), snapshot)? {
                    add(&old)?;
                }
            }
            leaves = (leaves * 2).min(MAX_LEAVES);
        }
        Ok(Some(rows))
    }

    /// See [`QueryDatabase::next_in_index`]. This looks at the entries as they are now. Which value it chooses
    /// only decides how large the group is, so it need not be one that the snapshot sees.
    pub(crate) fn next_in_index(&self, entry: &TableEntry, group: &IndexGroup, count: usize, most: usize) -> Result<IndexStep> {
        /// Rows that others have just deleted or changed are passed over.
        const TRIES: usize = 16;
        let index = &entry.indexes[group.index];
        let range = |low: &Limit<Value>, high: &Limit<Value>| {
            let (mut start, end) = index.key_range(group.equal, limit(low), limit(high));
            if low.is_none() && high.is_none() {
                start = [index.key_prefix(group.equal), vec![BEHIND_NULL]].concat();
            }
            (start, end)
        };
        let (start, end) = range(&group.low, &group.high);
        let mut keys = vec![];
        if group.descending {
            let mut end = end;
            let mut is_done = false;
            while !is_done && keys.len() < count {
                end = index.tree.scan_chunk_back(end.as_deref(), 1, |key, _| {
                    is_done = key < &start[..];
                    if !is_done {
                        keys.push(decode_i64_key(&key[key.len() - 8..]));
                    }
                    !is_done && keys.len() < count
                })?;
                is_done |= end.is_none();
            }
        } else {
            index.current_keys().scan_range(Some(&start), end.as_deref(), |key, _| {
                keys.push(decode_i64_key(&key[key.len() - 8..]));
                keys.len() < count
            })?;
        }
        if keys.len() < count {
            return Ok(IndexStep::Rest(keys.len()));
        }
        for key in keys.iter().rev().take(TRIES) {
            let value = entry.tree.get_with(&encode_i64_key(*key), |bytes| {
                RowView::new(bytes, &entry.schema).map(|view| view.get_value(group.column).to_owned())
            })?;
            let Some(value) = value.transpose()? else { continue };
            // The next group must be smaller than this one.
            if !is_in(&value, &group.low, &group.high) {
                continue;
            }
            let end = Some((value.clone(), true));
            let (start, end) = if group.descending { range(&end, &group.high) } else { range(&group.low, &end) };
            let mut rows = 0;
            index.current_keys().scan_range(Some(&start), end.as_deref(), |_, _| {
                rows += 1;
                rows <= most
            })?;
            return Ok(if rows > most { IndexStep::TooMany } else { IndexStep::UpTo(value, rows) });
        }
        Ok(IndexStep::TooMany)
    }

    /// See [`QueryDatabase::groups_in_index`].
    pub(crate) fn groups_in_index(
        &self,
        table: &Table,
        entry: &TableEntry,
        snapshot: &Snapshot,
        index: usize,
        count: usize,
        give: &mut dyn FnMut(&[Value], i64) -> Result<()>,
    ) -> Result<bool> {
        /// The keys of more groups than this are not kept in memory.
        const MOST_BYTES: usize = 8 << 20;
        /// Reading the table is faster for groups with fewer rows, which is looked at after so many groups.
        const FEW_ROWS: usize = 4;
        const FIRST_GROUPS: usize = 1024;
        const ROWS_PER_CHECK: usize = 1 << 16;
        let (schema, index) = (&entry.schema, &entry.indexes[index]);
        let columns = &index.columns()[..count];
        // One on a single column has no keys for rows with NULL. It can only tell that there are none.
        let has_nulls = matches!(index.kind, JsonIndexKind::CompositeBTree { .. });
        let may_be_null = !has_nulls && columns.iter().any(|c| table.columns[*c].nullable);
        if !columns.iter().all(|c| index.has_value_of(schema, *c)) || (may_be_null && !index.has_null_marks()) {
            return Ok(false);
        }
        let Some(settled) = index.settled_keys(snapshot, &self.txn_mgr) else { return Ok(false) };
        // Every row that the snapshot sees with NULL has got its mark before.
        if may_be_null && index.has_any_null_mark()? {
            return Ok(false);
        }
        let (start, end) = index.key_range(&[], None, None);
        // The part of the keys that each group has in common, one after the other, with their ends.
        let (mut bytes, mut groups, mut last) = (Vec::<u8>::new(), Vec::<(usize, i64)>::new(), 0);
        let (mut is_whole, mut rows, mut canceled) = (true, 0, Ok(()));
        index.current_keys().scan_range(Some(&start), end.as_deref(), |key, _| {
            rows += 1;
            if rows % ROWS_PER_CHECK == 0 {
                canceled = check_query_canceled();
            }
            // Everything that belongs to a value tells where it ends.
            if last < bytes.len() && key.starts_with(&bytes[last..]) {
                if let Some(group) = groups.last_mut() {
                    group.1 += 1;
                }
                return canceled.is_ok();
            }
            let Some(own) = index.values_of_key(schema, columns, key, |_, _| {}) else {
                is_whole = false;
                return false;
            };
            last = bytes.len();
            bytes.extend_from_slice(&key[..own]);
            groups.push((bytes.len(), 1));
            is_whole = bytes.len() < MOST_BYTES && (groups.len() != FIRST_GROUPS || rows >= FIRST_GROUPS * FEW_ROWS);
            is_whole && canceled.is_ok()
        })?;
        canceled?;
        // Others may have changed keys meanwhile.
        if !is_whole || !index.keys_unchanged(settled) {
            return Ok(false);
        }
        let (mut start, mut values, mut key) = (0, vec![Value::Null; count], vec![]);
        for (end, rows) in groups {
            key.clear();
            key.extend_from_slice(&bytes[start..end]);
            // In place of the key of a row.
            key.extend_from_slice(&[0; 8]);
            start = end;
            let mut values_of = values.iter_mut();
            index.values_of_key(schema, columns, &key, |_, value| {
                if let Some(slot) = values_of.next() {
                    set(slot, value);
                }
            });
            give(&values, rows)?;
        }
        Ok(true)
    }

    /// See [`QueryDatabase::nulls_in_index`].
    pub(crate) fn nulls_in_index(
        &self,
        table: &Table,
        entry: &TableEntry,
        snapshot: &Snapshot,
        index: usize,
        equal: &[Value],
        end: Option<&[u8]>,
        count: usize,
    ) -> Result<Option<NullRows>> {
        let index = &entry.indexes[index];
        let has_marks = index.has_null_marks();
        if !has_marks && !matches!(index.kind, JsonIndexKind::CompositeBTree { .. }) {
            // One of an older file, on a single column.
            return Ok((!table.columns[index.json_col_idx].nullable).then(NullRows::default));
        }
        let mut start = index.key_prefix(equal);
        let end = end.map_or_else(|| [&start[..], &[BEHIND_NULL]].concat(), <[u8]>::to_vec);
        // From the last row down, because new ones are more likely to have NULL still.
        let (mut rows, mut next, mut below) = (0, None, Some(end.clone()));
        while let (Some(end), None) = (&below, &next) {
            check_query_canceled()?;
            let mut is_done = false;
            let last = index.tree.scan_chunk_back(Some(end), 1, |key, _| {
                is_done = key < &start[..];
                rows += !is_done as usize;
                if rows == count {
                    next = Some(key.to_vec());
                }
                !is_done && next.is_none()
            })?;
            below = last.filter(|_| !is_done);
        }
        if let Some(next) = &next {
            start.clone_from(next);
        }
        // An entry that others add or remove meanwhile is in one of the ranges, wherever they end.
        let mut keys = self.unchecked_candidates(entry, index, snapshot, |keys| keys.rows_between(&start, Some(&end)))?;
        if has_marks {
            keys.iter_mut().for_each(|key| *key &= !(MARKED_ROWS - 1));
        }
        Ok(Some(NullRows { keys, next, together: if has_marks { MARKED_ROWS } else { 1 } }))
    }

    /// See [`dovetail_query::eval::Database::scan`].
    pub(crate) fn scan_table(
        &self,
        entry: &TableEntry,
        snapshot: &Snapshot,
        request: &ScanRequest,
        row: &mut Row,
        filter: Filter,
        emit: Emit,
    ) -> Result<()> {
        let mut reader = Reader { db: self, entry, snapshot, request, checks: request.checks, found: vec![], bytes: vec![], room: request.wanted.map_or(FIRST_ROWS, |n| n.clamp(1, FIRST_ROWS)), is_done: false, unsure: None };
        let type_of = |column: usize| request.table.type_of(column);
        let padded = with_blanks(request.table, request.access)?;
        let keys = match padded.as_ref().unwrap_or(request.access) {
            Access::All => return reader.scan(None, None, row, filter, emit),
            // Comparisons with NULL are never true.
            Access::Index { equal, low, high, .. }
                if has_null(equal.iter().chain([low, high].into_iter().flatten().map(|l| &l.0))) =>
            {
                return Ok(());
            }
            Access::KeyRange { low, high } => {
                let Some((start, end)) = key_range(low, high) else { return Ok(()) };
                return reader.scan(start.as_deref(), end.as_deref(), row, filter, emit);
            }
            Access::Keys(keys) => keys.iter().filter_map(int).collect(),
            Access::KeyArray(array) => {
                let ty = request.table.key.map_or(&SqlType::Int8, type_of);
                items_of(array, ty)?.iter().filter_map(int).collect()
            }
            Access::Index { index, equal, .. } if is_missing_in(&entry.indexes[*index], equal) => {
                return reader.scan(None, None, row, filter, emit);
            }
            Access::Index { index, equal, low, high } if reader.from_keys(*index, equal, low, high, row, filter, emit)? => return Ok(()),
            Access::Index { index, equal, low, high } => reader.candidates(*index, |keys, index| {
                let (start, end) = index.key_range(equal, limit(low), limit(high));
                keys.rows_between(&start, end.as_deref())
            })?,
            Access::IndexKeys { index, values } => reader.with_values(*index, values)?,
            Access::IndexArray { index, array } => {
                let ty = request.table.type_of(request.table.indexes[*index].columns[0]);
                reader.with_values(*index, &items_of(array, ty)?)?
            }
            Access::Contains { value: Value::Jsonb(probe), index } => {
                let probe = DjbRef::new(probe)?;
                if dovetail_json::extract_gin_contains_query_tokens(probe).is_empty() {
                    // The index cannot tell which documents contain `{}` or a single value.
                    return reader.scan(None, None, row, filter, emit);
                }
                reader.candidates(*index, |keys, _| keys.lookup_gin_contains_candidates(probe))?
            }
            Access::HasKeys { index, keys: wanted, all } => {
                let wanted = match wanted {
                    Value::Null => return Ok(()),
                    Value::Text(key) => vec![Value::Text(key.clone())],
                    array => items_of(array, &SqlType::Text)?,
                };
                let wanted: Vec<&str> = wanted.iter().filter_map(|key| if let Value::Text(key) = key { Some(&key[..]) } else { None }).collect();
                if *all && wanted.is_empty() {
                    // Every document has all of no keys.
                    return reader.scan(None, None, row, filter, emit);
                }
                // One of the keys is enough to find the rows; the filter checks the others.
                let wanted = if *all { &wanted[..1] } else { &wanted[..] };
                reader.candidates(*index, |keys, _| {
                    let mut found = vec![];
                    for key in wanted {
                        found.extend(keys.lookup_gin_key(key, &self.json_dict)?);
                    }
                    Ok(found)
                })?
            }
            Access::Search { index, query: Value::Text(query) } if matches!(entry.indexes[*index].kind, JsonIndexKind::Gin) => {
                let query = TsQuery::parse(query, None)?;
                if query.needs_all_rows() {
                    return reader.scan(None, None, row, filter, emit);
                }
                let index = &entry.indexes[*index];
                let found = self.index_candidates(entry, index, |keys| Ok(keys.lookup_lexemes(&query)?.unwrap_or_default()))?;
                reader.unsure = query.is_exact().then_some(found.changed);
                found.pks
            }
            Access::Search { index, query: Value::Text(query) } => reader.candidates(*index, |keys, _| {
                Ok(keys.lookup_fts(query)?.0.into_iter().map(|(key, _)| key).collect())
            })?,
            Access::Contains { .. } | Access::Search { .. } => return Ok(()),
        };
        reader.look_up(keys, row, filter, emit)
    }
}
