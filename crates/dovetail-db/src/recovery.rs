//! Brings a database back to its last commit when it is opened: reads the catalog of the last checkpoint
//! and applies what the log has after it, changes of rows and of the catalog in their order.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use dovetail_common::{ColumnDef, DataType, DovetailError, Lsn, PageId, Result, TableId, TableSchema, INVALID_PAGE_ID};
use dovetail_json::JsonKeyDict;
use dovetail_storage::{decode_i64_key, encode_row, row_xmin_xmax, BTree, BTreeScanCursor, BufferPool, RowView};
use dovetail_wal::BorrowedWalPayload;

use crate::catalog::{self, Catalog, Change, Position, TableEntry, CATALOG_TABLE, DICT_KEY};
use crate::json_index::{index_catalog_key, JsonIndex, INDEX_CATALOG_PREFIX};

/// Rows of a table without indexes that are applied at once.
const BATCH: usize = 4096;
/// Shorter runs of rows are collected over several transactions first.
const DIRECT_RUN: usize = 64;

/// Rows that have not been applied yet: ranges of keys and values in `arena`.
#[derive(Default)]
struct Pending {
    table: Option<TableId>,
    lsn: Lsn,
    arena: Vec<u8>,
    rows: Vec<(usize, usize, usize)>,
}

struct Replayed {
    entry: Arc<TableEntry>,
    /// Those that follow the rows; the others are built at the end.
    indexes: Vec<Arc<JsonIndex>>,
}

pub(crate) struct Recovery {
    pool: Arc<BufferPool>,
    pub dict: Arc<JsonKeyDict>,
    entries: BTreeMap<Vec<u8>, Vec<u8>>,
    /// By the key of the table or index in the catalog.
    trees: HashMap<Vec<u8>, Arc<BTree>>,
    /// Indexes that are built at the end.
    rebuild: BTreeSet<Vec<u8>>,
    /// Sequences that have moved since the entries were written.
    positions: HashMap<u32, Position>,
    pub catalog: Catalog,
    tables: HashMap<TableId, Replayed>,
    /// `entries` have changed since `catalog` was made.
    is_stale: bool,
    pending: Pending,
    touched: HashSet<TableId>,
    /// Trees whose pages can be given back.
    pub dropped: Vec<Arc<BTree>>,
    /// The file is in the format of an earlier version.
    pub is_old: bool,
    old_times: Vec<String>,
    old_counters: Vec<(u32, usize, i64)>,
}

impl Recovery {
    pub fn new(pool: Arc<BufferPool>, stored: &BTree) -> Result<Recovery> {
        let mut entries = BTreeMap::new();
        stored.scan_range(None, None, |key, value| {
            entries.insert(key.to_vec(), value.to_vec());
            true
        })?;
        let dict = match entries.remove(&DICT_KEY[..]) {
            Some(bytes) => JsonKeyDict::decode(&bytes)?,
            None => JsonKeyDict::new(),
        };
        let mut recovery = Recovery {
            pool,
            dict: Arc::new(dict),
            entries,
            trees: HashMap::new(),
            rebuild: BTreeSet::new(),
            positions: HashMap::new(),
            catalog: Catalog::default(),
            tables: HashMap::new(),
            is_stale: true,
            pending: Pending::default(),
            touched: HashSet::new(),
            dropped: vec![],
            is_old: false,
            old_times: vec![],
            old_counters: vec![],
        };
        recovery.load()?;
        Ok(recovery)
    }

    /// Makes the catalog from its entries.
    fn load(&mut self) -> Result<()> {
        if !std::mem::take(&mut self.is_stale) {
            return Ok(());
        }
        let Recovery { pool, trees, .. } = self;
        let mut tree = |key: &[u8], root: PageId| -> Result<Arc<BTree>> {
            if let Some(tree) = trees.get(key) {
                return Ok(tree.clone());
            }
            let tree = match root {
                INVALID_PAGE_ID => BTree::create(pool.clone())?,
                root => BTree::open(pool.clone(), root),
            };
            let tree = Arc::new(tree);
            trees.insert(key.to_vec(), tree.clone());
            Ok(tree)
        };
        let loaded = catalog::load(&self.entries, &self.dict, &mut tree)?;
        self.catalog = loaded.catalog;
        self.is_old |= loaded.is_old;
        self.old_times = loaded.old_times;
        self.old_counters = loaded.old_counters;
        self.rebuild.extend(loaded.rebuild.iter().map(|(table, name)| index_catalog_key(*table, name)));
        for sequence in self.catalog.sequences.values() {
            if let Some(at) = self.positions.get(&sequence.id) {
                *sequence.state.lock().unwrap() = *at;
            }
        }
        self.tables.clear();
        for (id, entry) in &self.catalog.by_id {
            let is_built = |i: &&Arc<JsonIndex>| !self.rebuild.contains(&index_catalog_key(*id, &i.name));
            let indexes = entry.indexes.iter().filter(is_built).cloned().collect();
            self.tables.insert(*id, Replayed { entry: entry.clone(), indexes });
        }
        Ok(())
    }

    /// Applies a part of a committed transaction.
    pub fn apply(&mut self, lsn: Lsn, ops: &[BorrowedWalPayload<'_>]) -> Result<()> {
        let mut rest = ops;
        while let [op, ..] = rest {
            let table = match *op {
                BorrowedWalPayload::PutRow { table_id: CATALOG_TABLE, value, .. } => {
                    self.apply_pending()?;
                    self.change(Change::decode(value)?)?;
                    rest = &rest[1..];
                    continue;
                }
                BorrowedWalPayload::PutRow { table_id, .. } => table_id,
                BorrowedWalPayload::DeleteRow { table_id, key } => {
                    self.apply_pending()?;
                    self.load()?;
                    self.delete(table_id, key, lsn)?;
                    rest = &rest[1..];
                    continue;
                }
            };
            self.load()?;
            let same = |o: &&BorrowedWalPayload| matches!(o, BorrowedWalPayload::PutRow { table_id, .. } if *table_id == table);
            let (run, after) = rest.split_at(rest.iter().take_while(same).count());
            rest = after;
            // Rows of tables that were dropped or rewritten later in the same transaction.
            let Some(replayed) = self.tables.get(&table) else { continue };
            self.touched.insert(table);
            let puts = run.iter().filter_map(|op| match *op {
                BorrowedWalPayload::PutRow { key, value, .. } => Some((key, value)),
                BorrowedWalPayload::DeleteRow { .. } => None,
            });
            if run.len() >= DIRECT_RUN || !replayed.indexes.is_empty() {
                let rows: Vec<(&[u8], &[u8])> = puts.collect();
                self.apply_pending()?;
                self.tables[&table].put(&rows, lsn)?;
                continue;
            }
            for (key, value) in puts {
                if self.pending.table != Some(table) || self.pending.rows.len() >= BATCH {
                    self.apply_pending()?;
                }
                let pending = &mut self.pending;
                pending.table = Some(table);
                pending.lsn = lsn;
                let start = pending.arena.len();
                pending.arena.extend_from_slice(key);
                let middle = pending.arena.len();
                pending.arena.extend_from_slice(value);
                pending.rows.push((start, middle, pending.arena.len()));
            }
        }
        Ok(())
    }

    fn apply_pending(&mut self) -> Result<()> {
        let pending = &mut self.pending;
        if let Some(replayed) = pending.table.take().and_then(|t| self.tables.get(&t)) {
            let arena = &pending.arena;
            let rows = pending.rows.iter().map(|&(start, middle, end)| (&arena[start..middle], &arena[middle..end]));
            replayed.entry.tree.insert_batch(rows, pending.lsn, true)?;
        }
        pending.rows.clear();
        pending.arena.clear();
        Ok(())
    }

    fn delete(&mut self, table: TableId, key: &[u8], lsn: Lsn) -> Result<()> {
        let Some(Replayed { entry, indexes }) = self.tables.get(&table) else { return Ok(()) };
        self.touched.insert(table);
        if let (false, Ok(row_key)) = (indexes.is_empty(), <&[u8; 8]>::try_from(key)) {
            if let Some(old) = entry.tree.get(key)?.filter(|row| is_live(row)) {
                for index in indexes {
                    index.unindex_row(&entry.schema, row_key, &old, lsn)?;
                }
            }
        }
        entry.tree.delete(key, lsn)?;
        Ok(())
    }

    fn change(&mut self, change: Change) -> Result<()> {
        match change {
            Change::Put { key, value } => {
                self.is_stale = true;
                if key.starts_with(&INDEX_CATALOG_PREFIX) {
                    self.dropped.extend(self.trees.remove(key));
                    self.rebuild.insert(key.to_vec());
                }
                let has_tree = key.starts_with(&INDEX_CATALOG_PREFIX) || catalog::is_table_key(key);
                if has_tree && !self.trees.contains_key(key) {
                    self.trees.insert(key.to_vec(), Arc::new(BTree::create(self.pool.clone())?));
                }
                if let Some(id) = catalog::sequence_id(key, value) {
                    self.positions.remove(&id);
                }
                self.entries.insert(key.to_vec(), value.to_vec());
            }
            Change::Delete { key } => {
                self.is_stale = true;
                self.dropped.extend(self.trees.remove(key));
                self.rebuild.remove(key);
                self.entries.remove(key);
            }
            Change::Sequence { id, last, is_called } => {
                self.load()?;
                // Sequences of transactions that were not committed are not there.
                if let Some(sequence) = self.catalog.sequences.values().find(|s| s.id == id) {
                    let at = Position { last, is_called, logged: 0, batch: 0 };
                    *sequence.state.lock().unwrap() = at;
                    self.positions.insert(id, at);
                }
            }
            Change::Keys { first, names } => {
                for (i, name) in names.iter().enumerate() {
                    if self.dict.intern(name) as usize != first + i {
                        return Err(DovetailError::Corruption("The names of JSON keys in the log do not fit".into()));
                    }
                }
            }
        }
        Ok(())
    }

    /// Builds what was not kept up to date and sets the counters.
    pub fn finish(&mut self, lsn: Lsn) -> Result<()> {
        self.apply_pending()?;
        self.load()?;
        self.convert_times(lsn)?;
        for entry in self.catalog.tables.values() {
            for index in &entry.indexes {
                if self.rebuild.contains(&index_catalog_key(entry.table_id(), &index.name)) {
                    // Everything recovered is committed; only deleted rows are left out.
                    index.backfill_streaming(&entry.tree, &entry.schema, |_, xmax| xmax == 0, true, lsn)?;
                }
            }
            if self.touched.contains(&entry.table_id()) {
                entry.state.rows.store(entry.tree.estimated_len()? as i64, Ordering::Relaxed);
            }
            if entry.key.is_none() {
                let mut last = 0;
                entry.tree.scan_chunk_back(None, 1, |key, _| {
                    last = decode_i64_key(key);
                    false
                })?;
                entry.state.next_key.store(last.max(0) + 1, Ordering::Relaxed);
            }
        }
        self.rebuild.clear();
        self.count_old_columns()
    }

    /// Earlier versions did not write every value that a column gave out.
    fn count_old_columns(&self) -> Result<()> {
        for &(id, column, _) in &self.old_counters {
            let Some(entry) = self.catalog.table_with_id(id) else { continue };
            let Some(sequence) = self.catalog.sequences.values().find(|s| s.owner == Some((id, column))) else { continue };
            let mut max = 0;
            entry.tree.scan_range(None, None, |_, row| {
                if let Ok(view) = RowView::new(row, &entry.schema) {
                    max = max.max(view.get_i64(column).unwrap_or(0));
                }
                true
            })?;
            let mut at = sequence.state.lock().unwrap();
            if !at.is_called && max >= at.last {
                *at = Position { last: max, is_called: true, logged: 0, batch: 0 };
            }
        }
        Ok(())
    }

    /// Tables of the first versions store timestamps in seconds.
    fn convert_times(&mut self, lsn: Lsn) -> Result<()> {
        for name in std::mem::take(&mut self.old_times) {
            let Some(old) = self.catalog.tables.get(&name).cloned() else { continue };
            let columns = old.schema.columns.iter().map(|c| {
                let data_type = match c.data_type {
                    DataType::TimestampSecs => DataType::Timestamp,
                    DataType::TimestampTzSecs => DataType::TimestampTz,
                    other => other,
                };
                ColumnDef::new(c.name.clone(), data_type, c.nullable)
            });
            let schema = TableSchema::new(old.table_id(), name, columns.collect::<Vec<_>>(), old.schema.primary_key_col)?;
            let tree = Arc::new(BTree::create(self.pool.clone())?);
            let mut cursor = BTreeScanCursor::with_range(None, None);
            while !cursor.done {
                let mut rows: Vec<(Vec<u8>, Vec<u8>)> = vec![];
                let mut error = None;
                old.tree.scan_next_chunk(&mut cursor, 16, |key, row| {
                    let mut converted = vec![];
                    let result = RowView::new(row, &old.schema)
                        .and_then(|view| encode_row(&schema, view.xmin(), view.xmax(), &view.decode_all(), &mut converted));
                    error = result.err();
                    rows.push((key.to_vec(), converted));
                    error.is_none()
                })?;
                if let Some(e) = error {
                    return Err(e);
                }
                tree.insert_batch(rows.iter().map(|(k, v)| (&k[..], &v[..])), lsn, true)?;
            }
            let mut entry = old.copy();
            entry.schema = Arc::new(schema);
            self.dropped.push(std::mem::replace(&mut entry.tree, tree));
            for index in &mut entry.indexes {
                let fresh = Arc::new(BTree::create(self.pool.clone())?);
                self.dropped.push(index.tree.clone());
                self.rebuild.insert(index_catalog_key(old.table_id(), &index.name));
                let mut rebuilt = index.rebuilt(fresh, |column| column);
                rebuilt.predicate = index.predicate.clone();
                *index = Arc::new(rebuilt);
            }
            entry.state.current.store(entry.definition, Ordering::Relaxed);
            self.catalog.replace_table(&old, entry);
        }
        Ok(())
    }
}

fn is_live(row: &[u8]) -> bool {
    row_xmin_xmax(row).map_or(true, |(_, xmax)| xmax == 0)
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

impl Replayed {
    fn put(&self, rows: &[(&[u8], &[u8])], lsn: Lsn) -> Result<()> {
        let Replayed { entry, indexes } = self;
        if indexes.is_empty() {
            return entry.tree.insert_batch(rows.iter().copied(), lsn, true);
        }
        let mut rest = rows;
        while !rest.is_empty() {
            // The indexes need the version of each row before this batch, so no key may come twice.
            let (batch, after) = rest.split_at(distinct_keys(rest));
            rest = after;
            let min_key = batch.iter().map(|(k, _)| *k).min().unwrap_or_default();
            let mut old_rows: Vec<(&[u8; 8], Vec<u8>)> = vec![];
            if !entry.tree.is_strictly_after_max(min_key)? {
                for &(key, _) in batch {
                    let Ok(row_key) = <&[u8; 8]>::try_from(key) else { continue };
                    old_rows.extend(entry.tree.get(key)?.filter(|row| is_live(row)).map(|old| (row_key, old)));
                }
            }
            entry.tree.insert_batch(batch.iter().copied(), lsn, true)?;
            for index in indexes {
                for (key, old) in &old_rows {
                    index.unindex_row(&entry.schema, key, old, lsn)?;
                }
                let new_rows = batch.iter().filter(|(_, row)| is_live(row));
                let new_rows = new_rows.filter_map(|&(k, row)| Some((<&[u8; 8]>::try_from(k).ok()?, row)));
                index.index_batch(&entry.schema, new_rows, lsn)?;
            }
        }
        Ok(())
    }
}
