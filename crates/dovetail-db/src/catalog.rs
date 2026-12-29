//! Tables, views, sequences and triggers, and how they are stored.
//!
//! A [`Catalog`] never changes: a statement that changes the schema makes a new one. A transaction
//! works with its own until it commits, so that a rollback only has to forget it. Every change goes to
//! the log together with the rows of the transaction.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

use dovetail_common::sql_type::{EnumType, PINNED_TYPE};
use dovetail_common::{ColumnDef, DataType, Decimal, DovetailError, PageId, Result, SqlType, TableId, TableSchema, Value, INVALID_PAGE_ID};
use dovetail_query::plan::Table;
use dovetail_sql::{CheckOption, ConstraintFlags, ForeignKeyAction, SelectStmt, Statement, TriggerEvent, TriggerFiring, TriggerTiming};
use dovetail_storage::BTree;

use crate::fx::FxHashMap;
use crate::json_index::{self, JsonIndex, JsonIndexKind};
use crate::rules::{KeyExpression, Predicate, Rules};
use crate::session::{is_temporary, split_name};

pub(crate) const DICT_KEY: [u8; 4] = u32::MAX.to_be_bytes();
const VIEW_PREFIX: [u8; 2] = [0xFE, 0x02];
const TRIGGER_PREFIX: [u8; 2] = [0xFE, 0x03];
/// Written by earlier versions: an index whose pages may not be on disk.
const UNBUILT_PREFIX: [u8; 2] = [0xFE, 0x04];
const SEQUENCE_PREFIX: [u8; 2] = [0xFE, 0x05];
const SCHEMA_PREFIX: [u8; 2] = [0xFE, 0x06];
const COMMENT_PREFIX: [u8; 2] = [0xFE, 0x07];
const EXTENSION_PREFIX: [u8; 2] = [0xFE, 0x08];
const TYPE_PREFIX: [u8; 2] = [0xFE, 0x09];

/// In the log, changes of the catalog are rows of this table.
pub(crate) const CATALOG_TABLE: TableId = u32::MAX;
/// Temporary tables have numbers from here on.
pub(crate) const FIRST_TEMPORARY: TableId = 1 << 30;
/// PostgreSQL gives smaller OIDs only to objects of the system.
pub(crate) const FIRST_OID: i64 = 16384;

// ---------------------------------------------------------------------------------------------
// Objects
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Column {
    pub ty: SqlType,
    /// An expression as SQL text.
    pub default: Option<String>,
    /// `GENERATED ALWAYS AS (..) STORED`
    pub generated: Option<String>,
    /// `GENERATED .. AS IDENTITY`, and if it is `ALWAYS`.
    pub identity: Option<bool>,
}

impl Column {
    pub fn new(ty: SqlType) -> Column {
        Column { ty, default: None, generated: None, identity: None }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Constraint {
    pub name: String,
    pub kind: ConstraintKind,
    pub flags: ConstraintFlags,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ConstraintKind {
    PrimaryKey(Vec<usize>),
    Unique { columns: Vec<usize>, nulls_not_distinct: bool },
    Check(String),
    ForeignKey(ForeignKey),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ForeignKey {
    pub columns: Vec<usize>,
    /// [`TableEntry::id`] of the other table.
    pub table: u32,
    pub ref_columns: Vec<usize>,
    pub on_delete: ForeignKeyAction,
    pub on_update: ForeignKeyAction,
}

/// What all versions of a table with the same rows share.
#[derive(Default)]
pub(crate) struct TableState {
    /// About how many rows there are.
    pub rows: AtomicI64,
    /// The key of the next row, if the table does not have a column for it.
    pub next_key: AtomicI64,
    /// Open transactions that have changed rows.
    pub writers: AtomicUsize,
    /// The transaction that changes the definition of the table, or 0.
    pub changing: AtomicU64,
    /// [`TableEntry::definition`] of the committed definition; [`GONE`] if the rows are not used anymore.
    pub current: AtomicU64,
    /// When a serializable transaction has changed rows last.
    pub last_commit: AtomicU64,
}

pub(crate) const GONE: u64 = u64::MAX;

pub(crate) struct TableEntry {
    /// Different for every definition of a table.
    pub definition: u64,
    /// Stays the same when the rows are rewritten, which changes `schema.table_id`.
    pub id: u32,
    pub schema: Arc<TableSchema>,
    pub tree: Arc<BTree>,
    pub columns: Vec<Column>,
    pub constraints: Vec<Constraint>,
    pub indexes: Vec<Arc<JsonIndex>>,
    /// The column that is the key of the rows in storage.
    pub key: Option<usize>,
    pub temporary: bool,
    /// If it is a materialized view, where its rows come from.
    pub materialized: Option<Materialized>,
    pub state: Arc<TableState>,
    /// The table as queries see it.
    pub plan: RwLock<Option<Arc<Table>>>,
    /// Compiled constraints and defaults.
    pub rules: OnceLock<Arc<Rules>>,
}

impl TableEntry {
    pub fn name(&self) -> &str {
        &self.schema.name
    }

    pub fn oid(&self) -> i64 {
        FIRST_OID + self.id as i64
    }

    pub fn table_id(&self) -> TableId {
        self.schema.table_id
    }

    /// What it would be if it were not materialized.
    pub fn as_view(&self) -> Option<View> {
        let own = self.materialized.as_ref()?;
        let columns = self.schema.columns.iter().map(|c| c.name.clone()).collect();
        Some(View { name: self.name().to_owned(), id: self.id, columns, query: own.query.clone(), sql: own.sql.clone(), check: None })
    }

    pub fn has_unique_index(&self) -> bool {
        self.indexes.iter().any(|i| i.unique)
    }

    pub fn index(&self, name: &str) -> Option<&Arc<JsonIndex>> {
        self.indexes.iter().find(|i| i.name == name)
    }

    pub fn primary_key(&self) -> Option<(&Constraint, &[usize])> {
        self.constraints.iter().find_map(|c| match &c.kind {
            ConstraintKind::PrimaryKey(columns) => Some((c, &columns[..])),
            _ => None,
        })
    }

    pub fn foreign_keys(&self) -> impl Iterator<Item = (&str, &ForeignKey)> {
        self.constraints.iter().filter_map(|c| match &c.kind {
            ConstraintKind::ForeignKey(key) => Some((&c.name[..], key)),
            _ => None,
        })
    }

    /// A copy to be changed.
    pub fn copy(&self) -> TableEntry {
        TableEntry {
            definition: new_version(),
            id: self.id,
            schema: self.schema.clone(),
            tree: self.tree.clone(),
            columns: self.columns.clone(),
            constraints: self.constraints.clone(),
            indexes: self.indexes.clone(),
            key: self.key,
            temporary: self.temporary,
            materialized: self.materialized.clone(),
            state: self.state.clone(),
            plan: RwLock::default(),
            rules: OnceLock::new(),
        }
    }

    pub fn with_schema(&self, table_id: TableId, name: &str, columns: Vec<ColumnDef>) -> Result<TableEntry> {
        let mut entry = self.copy();
        entry.schema = Arc::new(TableSchema::new(table_id, name, columns, self.key.unwrap_or(0))?);
        Ok(entry)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Materialized {
    pub query: Arc<SelectStmt>,
    /// The text of the query.
    pub sql: String,
    /// If it has been filled. Until then it cannot be read.
    pub populated: bool,
}

#[derive(Debug)]
pub(crate) struct View {
    pub name: String,
    pub id: u32,
    pub columns: Vec<String>,
    pub query: Arc<SelectStmt>,
    /// The text of the query.
    pub sql: String,
    pub check: Option<CheckOption>,
}

#[derive(Debug, Clone)]
pub(crate) struct Sequence {
    pub name: String,
    pub id: u32,
    pub ty: SqlType,
    pub start: i64,
    pub increment: i64,
    pub min: i64,
    pub max: i64,
    pub cycle: bool,
    /// The table and column that it belongs to.
    pub owner: Option<(u32, usize)>,
    pub state: Arc<Mutex<Position>>,
}

/// Where a sequence is. Rollbacks do not change it back.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Position {
    pub last: i64,
    /// `last` has been given out.
    pub is_called: bool,
    /// How many further values the log already covers.
    pub logged: i64,
    /// How many values the last record of the log covered.
    pub batch: i64,
}

/// Values of a sequence that are written to the log at once.
pub(crate) const SEQUENCE_LOG_VALUES: i64 = 32;

impl Sequence {
    pub fn oid(&self) -> i64 {
        FIRST_OID + self.id as i64
    }

    pub fn new(name: String, id: u32, ty: SqlType) -> Sequence {
        let max = match ty {
            SqlType::Int2 => i16::MAX as i64,
            SqlType::Int4 => i32::MAX as i64,
            _ => i64::MAX,
        };
        let state = Arc::new(Mutex::new(Position { last: 1, is_called: false, logged: 0, batch: 0 }));
        Sequence { name, id, ty, start: 1, increment: 1, min: 1, max, cycle: false, owner: None, state }
    }

    /// Where the sequence goes on after a crash.
    pub fn covered(&self, at: &Position) -> Position {
        let last = at.last.saturating_add(self.increment.saturating_mul(at.logged)).clamp(self.min, self.max);
        Position { last, is_called: at.is_called || at.logged > 0, logged: 0, batch: 0 }
    }

    /// The value after `at`.
    pub fn next(&self, at: &Position) -> Result<i64> {
        if !at.is_called {
            return Ok(at.last);
        }
        match at.last.checked_add(self.increment).filter(|n| (self.min..=self.max).contains(n)) {
            Some(n) => Ok(n),
            None if self.cycle => Ok(if self.increment > 0 { self.min } else { self.max }),
            None => {
                let (what, limit) = if self.increment > 0 { ("maximum", self.max) } else { ("minimum", self.min) };
                let message = format!("nextval: reached {what} value of sequence \"{}\" ({limit})", self.name);
                Err(DovetailError::sql("2200H", message))
            }
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Trigger {
    pub name: String,
    pub id: u32,
    pub table: u32,
    pub timing: TriggerTiming,
    pub events: Vec<TriggerEvent>,
    /// Only if an UPDATE sets one of these, unless there are none.
    pub columns: Vec<String>,
    /// Only for rows for which this is true.
    pub condition: Option<String>,
    pub bodies: Vec<String>,
    pub firing: TriggerFiring,
}

// ---------------------------------------------------------------------------------------------
// The catalog
// ---------------------------------------------------------------------------------------------

#[derive(Clone, Default)]
pub(crate) struct Catalog {
    /// Different for every catalog, so that plans know if they are still right.
    pub version: u64,
    pub tables: BTreeMap<String, Arc<TableEntry>>,
    pub by_id: FxHashMap<TableId, Arc<TableEntry>>,
    pub views: BTreeMap<String, Arc<View>>,
    pub sequences: BTreeMap<String, Arc<Sequence>>,
    /// By the number of the table and the name.
    pub triggers: BTreeMap<(u32, String), Arc<Trigger>>,
    pub schemas: BTreeMap<String, u32>,
    /// By OID and number of the column, 0 for the object itself.
    pub comments: BTreeMap<(i64, i64), String>,
    /// With their schemas
    pub extensions: BTreeMap<String, String>,
    pub types: Types,
}

/// The types of `CREATE TYPE` by their names.
#[derive(Debug, Clone, Default)]
pub(crate) struct Types(Arc<BTreeMap<String, Arc<EnumType>>>);

impl Types {
    pub fn get(&self, name: &str) -> Option<&Arc<EnumType>> {
        self.0.get(name)
    }

    pub fn contains(&self, name: &str) -> bool {
        self.0.contains_key(name)
    }

    pub fn iter(&self) -> impl Iterator<Item = &Arc<EnumType>> {
        self.0.values()
    }

    pub fn put(&mut self, ty: EnumType) -> Arc<EnumType> {
        let ty = Arc::new(ty);
        Arc::make_mut(&mut self.0).insert(ty.name.clone(), ty.clone());
        ty
    }

    pub fn remove(&mut self, name: &str) {
        Arc::make_mut(&mut self.0).remove(name);
    }

    /// The type with this OID, which may be that of the array.
    pub fn with_oid(&self, oid: i32) -> Option<SqlType> {
        let ty = self.iter().find(|t| t.oid == oid || t.array_oid == oid)?;
        let item = SqlType::Enum(ty.clone());
        Some(if ty.oid == oid { item } else { SqlType::Array(Box::new(item)) })
    }

    /// What the name of a type in a stored text stands for.
    pub fn pinned(&self, name: &str) -> Option<SqlType> {
        self.with_oid(name.strip_prefix(PINNED_TYPE)?.parse().ok()?)
    }

    /// A stored text with the names that the types have now.
    pub fn shown(&self, sql: &str) -> String {
        let mark = format!("\"{PINNED_TYPE}");
        let mut out = String::new();
        let mut rest = sql;
        while let Some((before, after)) = rest.split_once(&mark) {
            out.push_str(before);
            let name = after.split_once('"').and_then(|(oid, tail)| Some((self.with_oid(oid.parse().ok()?)?, tail)));
            match name {
                Some((ty, tail)) => {
                    out.push_str(&ty.to_string());
                    rest = tail;
                }
                None => {
                    out.push_str(&mark);
                    rest = after;
                }
            }
        }
        out + rest
    }
}

/// How SQL texts write the name of a type.
pub(crate) fn shown_type(name: &str) -> String {
    match split_name(name) {
        ("public", short) => quote_name(short),
        _ => written(name),
    }
}

static NEXT_VERSION: AtomicU64 = AtomicU64::new(1);

pub(crate) fn new_version() -> u64 {
    NEXT_VERSION.fetch_add(1, Ordering::Relaxed)
}

impl Catalog {
    pub fn changed(&mut self) {
        self.version = new_version();
    }

    pub fn put_table(&mut self, entry: TableEntry) -> Arc<TableEntry> {
        let entry = Arc::new(entry);
        self.by_id.insert(entry.table_id(), entry.clone());
        self.tables.insert(entry.name().to_owned(), entry.clone());
        self.changed();
        entry
    }

    /// Replaces a table, whose name and storage may be others now.
    pub fn replace_table(&mut self, old: &TableEntry, new: TableEntry) -> Arc<TableEntry> {
        self.tables.remove(old.name());
        self.by_id.remove(&old.table_id());
        self.put_table(new)
    }

    pub fn remove_table(&mut self, entry: &TableEntry) {
        self.tables.remove(entry.name());
        self.by_id.remove(&entry.table_id());
        self.triggers.retain(|(table, _), _| *table != entry.id);
        self.comments.retain(|(oid, _), _| *oid != entry.oid());
        self.changed();
    }

    pub fn table_with_id(&self, id: u32) -> Option<&Arc<TableEntry>> {
        // Most tables were never rewritten.
        let same = self.by_id.get(&id).filter(|t| t.id == id);
        same.or_else(|| self.tables.values().find(|t| t.id == id))
    }

    pub fn table_with_index(&self, index: &str) -> Option<&Arc<TableEntry>> {
        let (schema, short) = split_name(index);
        let is_key = |t: &TableEntry| split_name(t.name()).0 == schema && t.primary_key().is_some_and(|k| k.0.name == short);
        self.tables.values().find(|t| t.index(index).is_some() || is_key(t))
    }

    /// Foreign keys that refer to the table: the other table and the number of its constraint.
    pub fn references_to(&self, id: u32) -> Vec<(Arc<TableEntry>, usize)> {
        let mut found = vec![];
        for table in self.tables.values() {
            for (i, c) in table.constraints.iter().enumerate() {
                if matches!(&c.kind, ConstraintKind::ForeignKey(key) if key.table == id) {
                    found.push((table.clone(), i));
                }
            }
        }
        // PostgreSQL follows them in the order in which they were made.
        found.sort_by_key(|(table, constraint)| (table.id, *constraint));
        found
    }

    /// All views, with the materialized ones.
    pub fn all_views(&self) -> impl Iterator<Item = Arc<View>> + '_ {
        self.views.values().cloned().chain(self.tables.values().filter_map(|t| t.as_view()).map(Arc::new))
    }

    /// A view, materialized or not.
    pub fn view(&self, name: &str) -> Option<Arc<View>> {
        self.views.get(name).cloned().or_else(|| self.tables.get(name)?.as_view().map(Arc::new))
    }

    /// Whether something has this name: tables, views, sequences and indexes share names.
    pub fn has_relation(&self, name: &str) -> bool {
        self.tables.contains_key(name)
            || self.views.contains_key(name)
            || self.sequences.contains_key(name)
            || self.table_with_index(name).is_some()
    }

    /// A name that nothing has yet: `name`, `name1`, `name2` and so on.
    pub fn free_name(&self, name: &str) -> String {
        let mut names = std::iter::once(name.to_owned()).chain((1..).map(|i| format!("{name}{i}")));
        names.find(|n| !self.has_relation(n)).unwrap_or_default()
    }

    pub fn next_id(&self) -> u32 {
        let tables = self.tables.values().flat_map(|t| [t.id, t.table_id()]);
        let others = self.views.values().map(|v| v.id).chain(self.sequences.values().map(|s| s.id));
        let rest = self.triggers.values().map(|t| t.id).chain(self.schemas.values().copied());
        let types = self.types.iter().flat_map(|t| [t.oid, t.array_oid]).map(|oid| (oid as i64 - FIRST_OID) as u32);
        tables.chain(others).chain(rest).chain(types).max().map_or(1, |id| id + 1)
    }

    pub fn has_temporary(&self) -> bool {
        let start = crate::session::TEMPORARY;
        // Names are in order.
        let first = |name: Option<&String>| name.is_some_and(|n| is_temporary(n));
        first(self.tables.range(start.to_owned()..).next().map(|e| e.0)) || first(self.sequences.range(start.to_owned()..).next().map(|e| e.0))
    }

    /// What is written to the log and the file.
    pub fn without_temporary(&self) -> Catalog {
        let mut kept = self.clone();
        for table in self.tables.values().filter(|t| t.temporary) {
            kept.remove_table(table);
        }
        kept.sequences.retain(|name, _| !is_temporary(name));
        kept
    }

    /// Trees of all tables and indexes.
    pub fn trees(&self) -> impl Iterator<Item = &Arc<BTree>> {
        self.tables.values().flat_map(|t| std::iter::once(&t.tree).chain(t.indexes.iter().map(|i| &i.tree)))
    }

    /// All entries as a checkpoint stores them. The log is empty after it, so sequences must write to it
    /// again. The caller keeps them from doing that now.
    pub fn encode(&self) -> BTreeMap<Vec<u8>, Vec<u8>> {
        if self.has_temporary() {
            return self.without_temporary().encode();
        }
        let mut all = BTreeMap::new();
        for table in self.tables.values() {
            all.insert(table.table_id().to_be_bytes().to_vec(), encode_table(table));
            for index in &table.indexes {
                let key = json_index::index_catalog_key(table.table_id(), &index.name);
                all.insert(key, json_index::encode_index_catalog_entry(table.table_id(), index));
            }
        }
        for view in self.views.values() {
            all.insert(named_key(VIEW_PREFIX, &view.name), encode_view(view));
        }
        for sequence in self.sequences.values() {
            let mut at = sequence.state.lock().unwrap();
            at.logged = 0;
            all.insert(sequence_key(&sequence.name), encode_sequence(sequence, &at));
        }
        for (key, trigger) in &self.triggers {
            all.insert(trigger_key(key), encode_trigger(trigger));
        }
        for (name, id) in &self.schemas {
            all.insert(named_key(SCHEMA_PREFIX, name), id.to_le_bytes().to_vec());
        }
        for (key, text) in &self.comments {
            all.insert(comment_key(key), text.as_bytes().to_vec());
        }
        for (name, schema) in &self.extensions {
            all.insert(named_key(EXTENSION_PREFIX, name), schema.as_bytes().to_vec());
        }
        for ty in self.types.iter() {
            all.insert(named_key(TYPE_PREFIX, &ty.name), encode_type(ty));
        }
        all
    }
}

pub(crate) fn is_table_key(key: &[u8]) -> bool {
    key.len() == 4 && key[0] != 0xFE && key != DICT_KEY
}

/// The number of a sequence, if this is the entry of one.
pub(crate) fn sequence_id(key: &[u8], value: &[u8]) -> Option<u32> {
    key.starts_with(&SEQUENCE_PREFIX).then(|| In(value).u32().ok()).flatten()
}

pub(crate) fn sequence_key(name: &str) -> Vec<u8> {
    [&SEQUENCE_PREFIX[..], name.as_bytes()].concat()
}

/// A change of the catalog in the log.
pub(crate) enum Change<'a> {
    Put { key: &'a [u8], value: &'a [u8] },
    Delete { key: &'a [u8] },
    /// Where a sequence is, as in [`Position`].
    Sequence { id: u32, last: i64, is_called: bool },
    /// Names of JSON keys, from the one with this number on.
    Keys { first: usize, names: Vec<String> },
}

impl<'a> Change<'a> {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = Out::default();
        match self {
            Change::Put { key, value } => {
                out.u8(0);
                out.u32(key.len() as u32);
                out.0.extend_from_slice(key);
                out.0.extend_from_slice(value);
            }
            Change::Delete { key } => {
                out.u8(1);
                out.0.extend_from_slice(key);
            }
            Change::Sequence { id, last, is_called } => {
                out.u8(2);
                out.u32(*id);
                out.i64(*last);
                out.u8(*is_called as u8);
            }
            Change::Keys { first, names } => {
                out.u8(3);
                out.u32(*first as u32);
                out.u32(names.len() as u32);
                names.iter().for_each(|n| out.text(n));
            }
        }
        out.0
    }

    pub fn decode(bytes: &'a [u8]) -> Result<Change<'a>> {
        let mut input = In(bytes);
        Ok(match input.u8()? {
            0 => {
                let len = input.u32()? as usize;
                Change::Put { key: input.take(len)?, value: input.0 }
            }
            1 => Change::Delete { key: input.0 },
            2 => Change::Sequence { id: input.u32()?, last: input.i64()?, is_called: input.u8()? != 0 },
            3 => {
                let first = input.u32()? as usize;
                Change::Keys { first, names: (0..input.u32()?).map(|_| input.text()).collect::<Result<_>>()? }
            }
            _ => return Err(corrupt("change")),
        })
    }
}

/// What a transaction that replaces `old` by `new` writes to the log, encoded. Roots of trees are not
/// right in it, because only a checkpoint writes the pages that they refer to: a table keeps the tree that
/// its number has, and every index in it must be built again.
pub(crate) fn difference(old: &Catalog, new: &Catalog) -> Vec<Vec<u8>> {
    if old.has_temporary() || new.has_temporary() {
        return difference(&old.without_temporary(), &new.without_temporary());
    }
    let mut changes = vec![];
    let put = |key: Vec<u8>, value: Vec<u8>| Change::Put { key: &key, value: &value }.encode();
    let delete = |key: Vec<u8>| Change::Delete { key: &key }.encode();
    let index_key = |t: &TableEntry, i: &JsonIndex| json_index::index_catalog_key(t.table_id(), &i.name);
    // Everything that is gone comes first, because its name may be in use again.
    for table in old.by_id.values() {
        let after = new.by_id.get(&table.table_id());
        if after.is_none() {
            changes.push(delete(table.table_id().to_be_bytes().to_vec()));
        }
        for index in &table.indexes {
            if after.and_then(|t| t.index(&index.name)).is_none() {
                changes.push(delete(index_key(table, index)));
            }
        }
    }
    let gone = old.sequences.keys().filter(|n| !new.sequences.contains_key(*n));
    changes.extend(gone.map(|n| delete(sequence_key(n))));
    let gone = old.views.keys().filter(|n| !new.views.contains_key(*n));
    changes.extend(gone.map(|n| delete(named_key(VIEW_PREFIX, n))));
    let gone = old.triggers.keys().filter(|k| !new.triggers.contains_key(*k));
    changes.extend(gone.map(|k| delete(trigger_key(k))));
    let gone = old.schemas.keys().filter(|n| !new.schemas.contains_key(*n));
    changes.extend(gone.map(|n| delete(named_key(SCHEMA_PREFIX, n))));
    let gone = old.comments.keys().filter(|k| !new.comments.contains_key(*k));
    changes.extend(gone.map(|k| delete(comment_key(k))));
    let gone = old.extensions.keys().filter(|n| !new.extensions.contains_key(*n));
    changes.extend(gone.map(|n| delete(named_key(EXTENSION_PREFIX, n))));
    let gone = old.types.iter().filter(|t| !new.types.contains(&t.name));
    changes.extend(gone.map(|t| delete(named_key(TYPE_PREFIX, &t.name))));

    for (id, table) in &new.by_id {
        let before = old.by_id.get(id);
        if before.is_some_and(|b| Arc::ptr_eq(b, table)) {
            continue;
        }
        changes.push(put(id.to_be_bytes().to_vec(), encode_table(table)));
        for index in &table.indexes {
            let same = before.and_then(|t| t.index(&index.name)).is_some_and(|b| Arc::ptr_eq(b, index));
            if !same {
                changes.push(put(index_key(table, index), json_index::encode_index_catalog_entry(*id, index)));
            }
        }
    }
    for (name, sequence) in &new.sequences {
        if !old.sequences.get(name).is_some_and(|b| Arc::ptr_eq(b, sequence)) {
            let at = sequence.state.lock().unwrap();
            changes.push(put(sequence_key(name), encode_sequence(sequence, &sequence.covered(&at))));
        }
    }
    for (name, view) in &new.views {
        if !old.views.get(name).is_some_and(|b| Arc::ptr_eq(b, view)) {
            changes.push(put(named_key(VIEW_PREFIX, name), encode_view(view)));
        }
    }
    for (key, trigger) in &new.triggers {
        if !old.triggers.get(key).is_some_and(|b| Arc::ptr_eq(b, trigger)) {
            changes.push(put(trigger_key(key), encode_trigger(trigger)));
        }
    }
    for (name, id) in new.schemas.iter().filter(|(n, id)| old.schemas.get(*n) != Some(id)) {
        changes.push(put(named_key(SCHEMA_PREFIX, name), id.to_le_bytes().to_vec()));
    }
    for (key, text) in new.comments.iter().filter(|(k, t)| old.comments.get(*k) != Some(t)) {
        changes.push(put(comment_key(key), text.as_bytes().to_vec()));
    }
    for (name, schema) in new.extensions.iter().filter(|(n, s)| old.extensions.get(*n) != Some(s)) {
        changes.push(put(named_key(EXTENSION_PREFIX, name), schema.as_bytes().to_vec()));
    }
    for ty in new.types.iter().filter(|t| !old.types.get(&t.name).is_some_and(|b| Arc::ptr_eq(b, t))) {
        changes.push(put(named_key(TYPE_PREFIX, &ty.name), encode_type(ty)));
    }
    changes
}

fn named_key(prefix: [u8; 2], name: &str) -> Vec<u8> {
    [&prefix[..], name.as_bytes()].concat()
}

fn trigger_key((table, name): &(u32, String)) -> Vec<u8> {
    [&TRIGGER_PREFIX[..], &table.to_be_bytes(), name.as_bytes()].concat()
}

fn comment_key((oid, column): &(i64, i64)) -> Vec<u8> {
    [&COMMENT_PREFIX[..], &oid.to_be_bytes(), &column.to_be_bytes()].concat()
}

// ---------------------------------------------------------------------------------------------
// Encoding
// ---------------------------------------------------------------------------------------------

/// Follows the columns of a table in the format of this version.
const TABLE_MARK: u8 = 0xD0;
const VIEW_MARK: u8 = 0xD1;
const MATERIALIZED_MARK: u8 = 0xD3;
const TRIGGER_MARK: u8 = 0xD2;

#[derive(Default)]
struct Out(Vec<u8>);

impl Out {
    fn u8(&mut self, n: u8) {
        self.0.push(n);
    }

    fn u32(&mut self, n: u32) {
        self.0.extend(n.to_le_bytes());
    }

    fn i64(&mut self, n: i64) {
        self.0.extend(n.to_le_bytes());
    }

    fn text(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend(s.as_bytes());
    }

    fn optional(&mut self, s: &Option<String>) {
        self.u8(s.is_some() as u8);
        if let Some(s) = s {
            self.text(s);
        }
    }

    fn numbers(&mut self, columns: &[usize]) {
        self.u32(columns.len() as u32);
        columns.iter().for_each(|c| self.u32(*c as u32));
    }

    fn ty(&mut self, ty: &SqlType) {
        self.u32(ty.oid() as u32);
        self.u32(ty.typmod() as u32);
    }

    fn action(&mut self, action: ForeignKeyAction) {
        self.u8(ACTIONS.iter().position(|a| *a == action).unwrap_or(0) as u8);
    }
}

const ACTIONS: [ForeignKeyAction; 5] = [
    ForeignKeyAction::NoAction,
    ForeignKeyAction::Restrict,
    ForeignKeyAction::Cascade,
    ForeignKeyAction::SetNull,
    ForeignKeyAction::SetDefault,
];

struct In<'a>(&'a [u8]);

fn encode_type(ty: &EnumType) -> Vec<u8> {
    let mut out = Out::default();
    out.u32(ty.oid as u32);
    out.u32(ty.array_oid as u32);
    out.u32(ty.labels.len() as u32);
    for (number, label) in &ty.labels {
        out.i64(*number);
        out.text(label);
    }
    out.0
}

fn decode_type(name: String, bytes: &[u8]) -> Result<EnumType> {
    let mut input = In(bytes);
    let (oid, array_oid) = (input.u32()? as i32, input.u32()? as i32);
    let labels = (0..input.u32()?).map(|_| Ok((input.i64()?, input.text()?))).collect::<Result<_>>()?;
    Ok(EnumType { oid, array_oid, shown: shown_type(&name), name, labels })
}

fn corrupt(what: &str) -> DovetailError {
    DovetailError::Corruption(format!("Damaged catalog entry: {what}"))
}

impl<'a> In<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n).ok_or_else(|| corrupt("too short"))?;
        self.0 = rest;
        Ok(head)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N]> {
        self.take(N)?.try_into().map_err(|_| corrupt("too short"))
    }

    fn u8(&mut self) -> Result<u8> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> Result<usize> {
        Ok(u16::from_le_bytes(self.array()?) as usize)
    }

    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }

    fn string(&mut self, len: usize) -> Result<String> {
        String::from_utf8(self.take(len)?.to_vec()).map_err(|_| corrupt("text"))
    }

    fn text(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        self.string(len)
    }

    fn optional(&mut self) -> Result<Option<String>> {
        Ok(if self.u8()? != 0 { Some(self.text()?) } else { None })
    }

    fn numbers(&mut self) -> Result<Vec<usize>> {
        (0..self.u32()?).map(|_| Ok(self.u32()? as usize)).collect()
    }

    fn ty(&mut self, types: &Types) -> Result<SqlType> {
        let (oid, modifier) = (self.u32()? as i32, self.u32()? as i32);
        SqlType::from_oid(oid, modifier).or_else(|| types.with_oid(oid)).ok_or_else(|| corrupt("type"))
    }

    fn action(&mut self) -> Result<ForeignKeyAction> {
        ACTIONS.get(self.u8()? as usize).copied().ok_or_else(|| corrupt("action"))
    }
}

fn encode_table(table: &TableEntry) -> Vec<u8> {
    let mut out = Out::default();
    let schema = &table.schema;
    out.u32(schema.table_id);
    out.u32(table.tree.root_page_id());
    out.u32(schema.primary_key_col as u32);
    let short = |out: &mut Out, s: &str| {
        out.0.extend((s.len() as u16).to_le_bytes());
        out.0.extend(s.as_bytes());
    };
    short(&mut out, &schema.name);
    out.0.extend((schema.columns.len() as u16).to_le_bytes());
    for column in &schema.columns {
        short(&mut out, &column.name);
        out.u8(column.data_type as u8);
        out.u8(column.nullable as u8);
    }
    out.u8(TABLE_MARK);
    out.u32(table.id);
    out.u8(table.key.is_some() as u8);
    out.i64(table.state.rows.load(Ordering::Relaxed));
    for column in &table.columns {
        out.ty(&column.ty);
        out.optional(&column.default);
        out.optional(&column.generated);
        out.u8(column.identity.map_or(0, |always| 1 + always as u8));
    }
    out.u32(table.constraints.len() as u32);
    for constraint in &table.constraints {
        out.text(&constraint.name);
        let flags = constraint.flags;
        if flags != ConstraintFlags::default() {
            out.u8(5);
            let all = [flags.deferrable, flags.deferred, flags.not_valid, flags.no_inherit, flags.child_off, flags.parent_off];
            out.u8(all.iter().enumerate().map(|(i, on)| (*on as u8) << i).sum());
        }
        match &constraint.kind {
            ConstraintKind::PrimaryKey(columns) => {
                out.u8(0);
                out.numbers(columns);
            }
            ConstraintKind::Unique { columns, nulls_not_distinct } => {
                out.u8(1 + *nulls_not_distinct as u8);
                out.numbers(columns);
            }
            ConstraintKind::Check(sql) => {
                out.u8(3);
                out.text(sql);
            }
            ConstraintKind::ForeignKey(key) => {
                out.u8(4);
                out.numbers(&key.columns);
                out.u32(key.table);
                out.numbers(&key.ref_columns);
                out.action(key.on_delete);
                out.action(key.on_update);
            }
        }
    }
    // Other tables end here, so that older versions can read them. For those, this is a table.
    if let Some(own) = &table.materialized {
        out.u8(MATERIALIZED_MARK);
        out.u8(own.populated as u8);
        out.text(&own.sql);
    }
    out.0
}

fn encode_view(view: &View) -> Vec<u8> {
    let mut out = Out::default();
    out.u8(VIEW_MARK);
    out.u32(view.id);
    out.u32(view.columns.len() as u32);
    view.columns.iter().for_each(|c| out.text(c));
    out.text(&view.sql);
    // Views without it end here, so that older versions can read them.
    match view.check {
        Some(CheckOption::Local) => out.u8(1),
        Some(CheckOption::Cascaded) => out.u8(2),
        None => {}
    }
    out.0
}

pub(crate) fn encode_sequence(s: &Sequence, at: &Position) -> Vec<u8> {
    let mut out = Out::default();
    out.u32(s.id);
    out.ty(&s.ty);
    [s.start, s.increment, s.min, s.max].iter().for_each(|n| out.i64(*n));
    out.u8(s.cycle as u8);
    out.u8(s.owner.is_some() as u8);
    let (table, column) = s.owner.unwrap_or_default();
    out.u32(table);
    out.u32(column as u32);
    out.i64(at.last);
    out.u8(at.is_called as u8);
    out.0
}

fn encode_trigger(trigger: &Trigger) -> Vec<u8> {
    let mut out = Out::default();
    out.u8(TRIGGER_MARK);
    out.u32(trigger.id);
    out.u32(trigger.table);
    out.text(&trigger.name);
    out.u8(matches!(trigger.timing, TriggerTiming::After) as u8);
    // One event is its number, several are 8 and a bit for each.
    out.u8(match trigger.events[..] {
        [event] => event as u8,
        _ => trigger.events.iter().fold(8, |bits, e| bits | 1 << *e as u8),
    });
    out.u32(trigger.bodies.len() as u32);
    trigger.bodies.iter().for_each(|b| out.text(b));
    // Versions without these stop reading here, and have written nothing behind it.
    let has_firing = trigger.firing != TriggerFiring::Usual;
    if !trigger.columns.is_empty() || trigger.condition.is_some() || has_firing {
        out.u32(trigger.columns.len() as u32);
        trigger.columns.iter().for_each(|c| out.text(c));
        out.optional(&trigger.condition);
        if has_firing {
            out.u8(trigger.firing as u8);
        }
    }
    out.0
}

/// A table as it is stored.
struct StoredTable {
    is_old: bool,
    root: PageId,
    entry: TableEntryParts,
    /// Foreign keys of the old format: the constraint, the names of the table and the column.
    old_keys: Vec<(usize, String, String)>,
    /// Names of indexes in the old format, and those of the constraints that they belong to.
    old_indexes: Vec<(String, String)>,
    /// The column that counts, with its next value.
    old_counter: Option<(usize, i64)>,
}

struct TableEntryParts {
    id: u32,
    schema: TableSchema,
    columns: Vec<Column>,
    constraints: Vec<Constraint>,
    key: Option<usize>,
    rows: i64,
    materialized: Option<Materialized>,
}

fn decode_table(bytes: &[u8], types: &Types) -> Result<StoredTable> {
    let mut input = In(bytes);
    let (table_id, root, key) = (input.u32()?, input.u32()?, input.u32()? as usize);
    let len = input.u16()?;
    let name = input.string(len)?;
    let mut defs = vec![];
    for _ in 0..input.u16()? {
        let len = input.u16()?;
        let name = input.string(len)?;
        let data_type = DataType::from_u8(input.u8()?).ok_or_else(|| corrupt("type"))?;
        defs.push(ColumnDef::new(name, data_type, input.u8()? != 0));
    }
    let schema = TableSchema::new(table_id, name, defs, key)?;
    if input.0.first() != Some(&TABLE_MARK) {
        return decode_old_table(schema, root, input);
    }
    input.u8()?;
    let id = input.u32()?;
    let key = (input.u8()? != 0).then_some(key);
    let rows = input.i64()?;
    let mut columns = vec![];
    for _ in &schema.columns {
        let (ty, default, generated) = (input.ty(types)?, input.optional()?, input.optional()?);
        let identity = match input.u8()? {
            0 => None,
            n => Some(n == 2),
        };
        columns.push(Column { ty, default, generated, identity });
    }
    let mut constraints = vec![];
    for _ in 0..input.u32()? {
        let name = input.text()?;
        let (mut code, mut flags) = (input.u8()?, ConstraintFlags::default());
        if code == 5 {
            let bits = input.u8()?;
            let is_on = |i: u8| bits >> i & 1 == 1;
            flags = ConstraintFlags { deferrable: is_on(0), deferred: is_on(1), not_valid: is_on(2), no_inherit: is_on(3), child_off: is_on(4), parent_off: is_on(5) };
            code = input.u8()?;
        }
        let kind = match code {
            0 => ConstraintKind::PrimaryKey(input.numbers()?),
            n @ (1 | 2) => ConstraintKind::Unique { columns: input.numbers()?, nulls_not_distinct: n == 2 },
            3 => ConstraintKind::Check(input.text()?),
            4 => ConstraintKind::ForeignKey(ForeignKey {
                columns: input.numbers()?,
                table: input.u32()?,
                ref_columns: input.numbers()?,
                on_delete: input.action()?,
                on_update: input.action()?,
            }),
            _ => return Err(corrupt("constraint")),
        };
        constraints.push(Constraint { name, kind, flags });
    }
    let materialized = match input.0.first() {
        None => None,
        Some(&MATERIALIZED_MARK) => {
            input.u8()?;
            let (populated, sql) = (input.u8()? != 0, input.text()?);
            let Statement::Select(query) = dovetail_sql::parse_sql(&sql)? else { return Err(corrupt("materialized view")) };
            Some(Materialized { query: Arc::new(query), sql, populated })
        }
        Some(_) => return Err(corrupt("table")),
    };
    let entry = TableEntryParts { id, schema, columns, constraints, key, rows, materialized };
    Ok(StoredTable { is_old: false, root, entry, old_keys: vec![], old_indexes: vec![], old_counter: None })
}

/// The format up to version 0.2.0-beta.2.
fn decode_old_table(schema: TableSchema, root: PageId, mut input: In) -> Result<StoredTable> {
    let count = schema.columns.len();
    let mut columns: Vec<Column> = schema.columns.iter().map(|c| Column::new(SqlType::from_storage(c.data_type))).collect();
    let mut constraints: Vec<Constraint> = vec![];
    let table = schema.name.clone();
    let add = |constraints: &mut Vec<Constraint>, name: String, kind| -> String {
        let names = std::iter::once(name.clone()).chain((1..).map(|i| format!("{name}{i}")));
        let name = names.into_iter().find(|n| constraints.iter().all(|c| c.name != *n)).unwrap_or_default();
        constraints.push(Constraint { name: name.clone(), kind, flags: ConstraintFlags::default() });
        name
    };
    let (mut old_keys, mut old_indexes, mut old_counter, mut rows) = (vec![], vec![], None, 0);
    let mut synthetic = false;
    let mut unique: Vec<Vec<usize>> = vec![];
    if input.0.first() == Some(&0xC0) {
        input.u8()?;
        let counter = input.u32()?;
        let next = input.i64()?;
        rows = input.i64()?;
        if counter != u32::MAX {
            old_counter = Some((counter as usize, next.max(1)));
        }
        let singles = (0..input.u16()?).map(|_| input.u16()).collect::<Result<Vec<_>>>()?;
        unique.extend(singles.into_iter().map(|column| vec![column]));
        for i in 0..input.u16()? {
            let default = decode_old_default(&mut input)?;
            if let (Some(value), Some(column)) = (default, columns.get_mut(i)) {
                column.default = Some(old_default_sql(&value, &column.ty));
            }
        }
    }
    let mut groups = vec![];
    while let Some(mark) = input.0.first().copied() {
        input.u8()?;
        match mark {
            0xC1 => {
                for _ in 0..input.u16()? {
                    let column = input.u16()?;
                    let len = input.u16()?;
                    let other = input.string(len)?;
                    let len = input.u16()?;
                    let other_column = input.string(len)?;
                    let bits = input.u8()?;
                    let action = |bits: u8| match bits & 0x0f {
                        1 => ForeignKeyAction::Cascade,
                        2 => ForeignKeyAction::SetNull,
                        _ => ForeignKeyAction::NoAction,
                    };
                    let key = ForeignKey {
                        columns: vec![column],
                        table: 0,
                        ref_columns: vec![],
                        on_delete: action(bits),
                        on_update: action(bits >> 4),
                    };
                    let name = format!("{table}_{}_fkey", schema.columns[column].name);
                    add(&mut constraints, name, ConstraintKind::ForeignKey(key));
                    old_keys.push((constraints.len() - 1, other, other_column));
                }
            }
            0xC2 => {
                for _ in 0..input.u16()? {
                    let len = input.u16()?;
                    let sql = input.string(len)?;
                    add(&mut constraints, format!("{table}_check"), ConstraintKind::Check(sql));
                }
            }
            0xC3 => {
                for _ in 0..input.u16()? {
                    groups.push((0..input.u16()?).map(|_| input.u16()).collect::<Result<Vec<_>>>()?);
                }
            }
            0xC4 => synthetic = input.u8()? != 0,
            0xC5 => {
                for _ in 0..input.u16()? {
                    let (column, oid, _) = (input.u16()?, input.u32()? as i32, input.u16()?);
                    let ty = SqlType::from_oid(oid, -1);
                    if let (Some(ty), Some(column)) = (ty, columns.get_mut(column)) {
                        // The rows stay as they are, so the type must be stored in the same way.
                        if ty.storage() == column.ty.storage() {
                            column.ty = ty;
                        }
                    }
                }
            }
            _ => return Err(corrupt("unknown part")),
        }
    }
    let key = (!synthetic).then_some(schema.primary_key_col);
    let mut has_key = false;
    if let Some(key) = key {
        add(&mut constraints, format!("{table}_pkey"), ConstraintKind::PrimaryKey(vec![key]));
        has_key = true;
    }
    let singles = unique.into_iter().map(|c| (format!("__unique_{table}_{}", schema.columns[c[0]].name), c));
    let groups = groups.into_iter().enumerate().map(|(i, c)| (format!("__unique_grp_{table}_{i}"), c));
    // The primary key was not marked: it is the first group whose columns are all NOT NULL.
    let mut all: Vec<(String, Vec<usize>)> = groups.chain(singles).collect();
    all.retain(|(_, columns)| columns.iter().all(|c| *c < count));
    for (index, columns) in all {
        let is_key = !has_key && columns.iter().all(|c| !schema.columns[*c].nullable);
        let names: Vec<&str> = columns.iter().map(|c| &schema.columns[*c].name[..]).collect();
        let name = if is_key { format!("{table}_pkey") } else { format!("{table}_{}_key", names.join("_")) };
        has_key |= is_key;
        let kind = if is_key { ConstraintKind::PrimaryKey(columns) } else { ConstraintKind::Unique { columns, nulls_not_distinct: false } };
        let name = add(&mut constraints, name, kind);
        old_indexes.push((index, name));
    }
    let entry = TableEntryParts { id: schema.table_id, schema, columns, constraints, key, rows, materialized: None };
    Ok(StoredTable { is_old: true, root, entry, old_keys, old_indexes, old_counter })
}

fn decode_old_default(input: &mut In) -> Result<Option<Value>> {
    const MICROS: i64 = 1_000_000;
    Ok(Some(match input.u8()? {
        0 => return Ok(None),
        1 => Value::Null,
        2 => Value::Bool(input.u8()? != 0),
        3 => Value::Int64(input.i64()?),
        4 => Value::Float64(f64::from_le_bytes(input.array()?)),
        5 => Value::Timestamp(input.i64()?.saturating_mul(MICROS)),
        14 => Value::TimestampTz(input.i64()?.saturating_mul(MICROS)),
        6 => Value::Text(input.text()?),
        tag @ (7 | 8 | 13) => {
            let len = input.u32()? as usize;
            let bytes = input.take(len)?.to_vec();
            match tag {
                7 => Value::Blob(bytes),
                8 => Value::Jsonb(bytes),
                _ => Value::Array(bytes),
            }
        }
        9 => Value::Decimal(Decimal::from_bytes_16(&input.array::<16>()?)),
        10 => Value::Date(i32::from_le_bytes(input.array()?)),
        11 => Value::Time(input.i64()?),
        12 => Value::Uuid(input.array()?),
        _ => return Err(corrupt("default")),
    }))
}

/// JSON and arrays need the names of the keys, so their defaults are kept in hexadecimal digits.
fn old_default_sql(value: &Value, ty: &SqlType) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Int64(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        Value::Jsonb(b) | Value::Array(b) => format!("{OLD_BINARY}{}", b.iter().map(|b| format!("{b:02x}")).collect::<String>()),
        value => format!("{}::{ty}", quote(&dovetail_query::text::without_names(value, ty, &dovetail_json::JsonKeyDict::new()))),
    }
}

const OLD_BINARY: &str = "\0binary:";

pub(crate) fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A name as it must be written in SQL.
pub(crate) fn quote_name(name: &str) -> String {
    let is_plain = name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        && !dovetail_sql::is_reserved(name);
    if is_plain { name.to_owned() } else { format!("\"{}\"", name.replace('"', "\"\"")) }
}

// ---------------------------------------------------------------------------------------------
// Loading
// ---------------------------------------------------------------------------------------------

/// Reads the entries of a stored catalog. `tree` opens the tree of a table or index by its key in the
/// catalog and its root. Returns also what is not in the format of this version.
pub(crate) fn load(
    entries: &BTreeMap<Vec<u8>, Vec<u8>>,
    dict: &Arc<dovetail_json::JsonKeyDict>,
    tree: &mut dyn FnMut(&[u8], PageId) -> Result<Arc<BTree>>,
) -> Result<Loaded> {
    let mut catalog = Catalog::default();
    // Everything else may use them.
    for (key, value) in entries.range(TYPE_PREFIX.to_vec()..).take_while(|(key, _)| key.starts_with(&TYPE_PREFIX)) {
        let name = String::from_utf8(key[2..].to_vec()).map_err(|_| corrupt("name"))?;
        catalog.types.put(decode_type(name, value)?);
    }
    let mut loaded = Loaded::default();
    let mut tables: Vec<(StoredTable, Vec<Arc<JsonIndex>>, Arc<BTree>)> = vec![];
    let (mut old_views, mut old_triggers) = (vec![], vec![]);
    for (key, value) in entries {
        let name = |from: usize| String::from_utf8(key[from..].to_vec()).map_err(|_| corrupt("name"));
        match key.get(..2) {
            Some(_) if is_table_key(key) => {
                let table = decode_table(value, &catalog.types)?;
                loaded.is_old |= table.is_old;
                let root = tree(key, table.root)?;
                tables.push((table, vec![], root));
            }
            Some(p) if *p == VIEW_PREFIX => {
                if value.first() != Some(&VIEW_MARK) {
                    old_views.push((name(2)?, String::from_utf8(value.clone()).map_err(|_| corrupt("view"))?));
                    continue;
                }
                let mut input = In(&value[1..]);
                let id = input.u32()?;
                let columns = (0..input.u32()?).map(|_| input.text()).collect::<Result<_>>()?;
                let sql = input.text()?;
                let check = match input.0.first() {
                    None => None,
                    Some(1) => Some(CheckOption::Local),
                    Some(2) => Some(CheckOption::Cascaded),
                    Some(_) => return Err(corrupt("view")),
                };
                let Statement::Select(query) = dovetail_sql::parse_sql(&sql)? else { return Err(corrupt("view")) };
                catalog.views.insert(name(2)?, Arc::new(View { name: name(2)?, id, columns, query: Arc::new(query), sql, check }));
            }
            Some(p) if *p == TRIGGER_PREFIX => {
                if value.first() != Some(&TRIGGER_MARK) {
                    old_triggers.push(String::from_utf8(value.clone()).map_err(|_| corrupt("trigger"))?);
                    continue;
                }
                let mut input = In(&value[1..]);
                let (id, table, name) = (input.u32()?, input.u32()?, input.text()?);
                let timing = if input.u8()? != 0 { TriggerTiming::After } else { TriggerTiming::Before };
                let stored = input.u8()?;
                let mut events = vec![TriggerEvent::Insert, TriggerEvent::Update, TriggerEvent::Delete];
                events.retain(|e| if stored & 8 != 0 { stored & 1 << *e as u8 != 0 } else { stored == *e as u8 });
                if events.is_empty() {
                    return Err(corrupt("trigger"));
                }
                let bodies = (0..input.u32()?).map(|_| input.text()).collect::<Result<_>>()?;
                let (mut columns, mut condition) = (vec![], None);
                if !input.0.is_empty() {
                    columns = (0..input.u32()?).map(|_| input.text()).collect::<Result<_>>()?;
                    condition = input.optional()?;
                }
                let firing = match input.0.first() {
                    None => TriggerFiring::Usual,
                    Some(b'A') => TriggerFiring::Always,
                    Some(b'R') => TriggerFiring::Replica,
                    Some(b'D') => TriggerFiring::Never,
                    Some(_) => return Err(corrupt("trigger")),
                };
                let trigger = Trigger { name: name.clone(), id, table, timing, events, columns, condition, bodies, firing };
                catalog.triggers.insert((table, name), Arc::new(trigger));
            }
            Some(p) if *p == SEQUENCE_PREFIX => {
                let mut input = In(value);
                let (id, ty) = (input.u32()?, input.ty(&catalog.types)?);
                let (start, increment, min, max) = (input.i64()?, input.i64()?, input.i64()?, input.i64()?);
                let (cycle, owned) = (input.u8()? != 0, input.u8()? != 0);
                let owner = (input.u32()?, input.u32()? as usize);
                let at = Position { last: input.i64()?, is_called: input.u8()? != 0, logged: 0, batch: 0 };
                let owner = owned.then_some(owner);
                let state = Arc::new(Mutex::new(at));
                let sequence = Sequence { name: name(2)?, id, ty, start, increment, min, max, cycle, owner, state };
                catalog.sequences.insert(name(2)?, Arc::new(sequence));
            }
            Some(p) if *p == SCHEMA_PREFIX => {
                catalog.schemas.insert(name(2)?, In(value).u32()?);
            }
            Some(p) if *p == COMMENT_PREFIX => {
                let mut input = In(&key[2..]);
                let at = (i64::from_be_bytes(input.array()?), i64::from_be_bytes(input.array()?));
                catalog.comments.insert(at, String::from_utf8(value.clone()).map_err(|_| corrupt("comment"))?);
            }
            Some(p) if *p == EXTENSION_PREFIX => {
                let schema = String::from_utf8(value.clone()).map_err(|_| corrupt("extension"))?;
                catalog.extensions.insert(name(2)?, schema);
            }
            // The dictionary, and indexes, which need their tables first.
            _ => {}
        }
    }
    for (key, value) in entries.range(json_index::INDEX_CATALOG_PREFIX.to_vec()..VIEW_PREFIX.to_vec()) {
        let meta = json_index::decode_index_catalog_entry(value)?;
        let Some((table, indexes, _)) = tables.iter_mut().find(|t| t.0.entry.schema.table_id == meta.table_id) else { continue };
        let Some(kind) = meta.kind(dict)? else { continue };
        let is_old = meta.kind_tag == json_index::OLD_PATH_INDEX_TAG
            || entries.contains_key(&[&UNBUILT_PREFIX[..], &key[2..]].concat());
        // Files of early versions do not mark the indexes of UNIQUE constraints.
        let unique = meta.unique || meta.name.starts_with("__unique_");
        let name = match table.old_indexes.iter().find(|(old, _)| *old == meta.name) {
            Some((_, name)) => name.clone(),
            None => meta.name.clone(),
        };
        let mut index = JsonIndex::new(name, meta.col_idx, kind, tree(key, if is_old { INVALID_PAGE_ID } else { meta.root_page_id })?, unique);
        index.nulls_not_distinct = meta.nulls_not_distinct;
        index.is_deferrable = meta.is_deferrable;
        if let Some(sql) = meta.predicate_sql {
            let table = &table.entry;
            index.predicate = Some(Predicate::new(sql, &table.schema, &table.columns, dict, &catalog.types)?);
        }
        if !meta.expressions.is_empty() {
            let table = &table.entry;
            let compiled = meta.expressions.into_iter().map(|sql| KeyExpression::new(sql, &table.schema, &table.columns, dict, &catalog.types));
            index.expressions = Arc::new(compiled.collect::<Result<_>>()?);
        }
        index.include = meta.include;
        index.orders = meta.orders;
        index.set_types(&table.entry.columns);
        if meta.is_shortened {
            index.shorten_values();
        }
        if meta.with_nulls {
            index.add_null_marks();
        }
        let index = Arc::new(index);
        if is_old {
            loaded.rebuild.push((meta.table_id, index.name.clone()));
        }
        indexes.push(index);
    }
    let mut old_keys = vec![];
    for (table, indexes, tree) in tables {
        let TableEntryParts { id, schema, mut columns, constraints, key, rows, materialized } = table.entry;
        for column in &mut columns {
            if let Some(hex) = column.default.as_ref().and_then(|d| d.strip_prefix(OLD_BINARY)) {
                let digits = (0..hex.len()).step_by(2).filter_map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect();
                let value = if column.ty == SqlType::Jsonb { Value::Jsonb(digits) } else { Value::Array(digits) };
                let text = dovetail_query::text::without_names(&value, &column.ty, dict);
                column.default = Some(format!("{}::{}", quote(&text), column.ty));
            }
        }
        if schema.columns.iter().any(|c| matches!(c.data_type, DataType::TimestampSecs | DataType::TimestampTzSecs)) {
            loaded.old_times.push(schema.name.clone());
        }
        if let Some((column, next)) = table.old_counter {
            loaded.old_counters.push((id, column, next));
        }
        old_keys.extend(table.old_keys.into_iter().map(|(at, table, column)| (schema.name.clone(), at, table, column)));
        let state = TableState { rows: AtomicI64::new(rows), next_key: AtomicI64::new(1), ..TableState::default() };
        let definition = new_version();
        state.current.store(definition, Ordering::Relaxed);
        let entry = TableEntry {
            definition,
            id,
            schema: Arc::new(schema),
            tree,
            columns,
            constraints,
            indexes,
            key,
            temporary: false,
            materialized,
            state: Arc::new(state),
            plan: RwLock::default(),
            rules: OnceLock::new(),
        };
        catalog.put_table(entry);
    }
    let mut next_id = catalog.next_id();
    let mut new_id = || {
        next_id += 1;
        next_id - 1
    };
    for (name, at, other, column) in old_keys {
        let same = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let target = catalog.tables.values().find(|t| same(t.name(), &other));
        let target = target.and_then(|t| Some((t.id, t.schema.columns.iter().position(|c| same(&c.name, &column))?)));
        let table = catalog.tables[&name].clone();
        let mut changed = table.copy();
        match (&mut changed.constraints[at].kind, target) {
            (ConstraintKind::ForeignKey(key), Some((id, column))) => (key.table, key.ref_columns) = (id, vec![column]),
            _ => return Err(corrupt("foreign key")),
        }
        catalog.replace_table(&table, changed);
    }
    for (id, column, next) in &loaded.old_counters {
        let Some(table) = catalog.table_with_id(*id).cloned() else { continue };
        let name = catalog.free_name(&format!("{}_{}_seq", table.name(), table.schema.columns[*column].name));
        let mut sequence = Sequence::new(name.clone(), new_id(), table.columns[*column].ty.clone());
        sequence.owner = Some((*id, *column));
        sequence.state = Arc::new(Mutex::new(Position { last: *next, is_called: false, logged: 0, batch: 0 }));
        let mut changed = table.copy();
        changed.columns[*column].default = Some(nextval(&name));
        catalog.replace_table(&table, changed);
        catalog.sequences.insert(name, Arc::new(sequence));
    }
    loaded.is_old |= !old_views.is_empty() || !old_triggers.is_empty();
    for (name, sql) in old_views {
        let Ok(Statement::CreateView { columns, query, sql, .. }) = dovetail_sql::parse_sql(&sql) else {
            return Err(corrupt("view"));
        };
        let view = View { name: name.clone(), id: new_id(), columns, query: Arc::new(*query), sql, check: None };
        catalog.views.insert(name, Arc::new(view));
    }
    for sql in old_triggers {
        let Ok(Statement::CreateTrigger(t)) = dovetail_sql::parse_sql(&sql) else { return Err(corrupt("trigger")) };
        let Some(table) = catalog.tables.get(&t.table_name).map(|t| t.id) else { continue };
        let trigger = Trigger { name: t.name.clone(), id: new_id(), table, timing: t.timing, events: t.events, columns: t.columns, condition: t.condition, bodies: t.body_sqls, firing: TriggerFiring::Usual };
        catalog.triggers.insert((table, t.name), Arc::new(trigger));
    }
    catalog.changed();
    loaded.catalog = catalog;
    Ok(loaded)
}

/// A name with its schema as it is written in SQL.
pub(crate) fn written(name: &str) -> String {
    let (schema, short) = split_name(name);
    format!("{}.{}", quote_name(schema), quote_name(short))
}

/// The default of a column that counts.
pub(crate) fn nextval(sequence: &str) -> String {
    format!("nextval({}::regclass)", quote(&written(sequence)))
}

#[derive(Default)]
pub(crate) struct Loaded {
    pub catalog: Catalog,
    /// Indexes that must be built again: the number of the table and the name.
    pub rebuild: Vec<(TableId, String)>,
    /// Something is in the format of an earlier version.
    pub is_old: bool,
    /// Tables whose timestamps have no fractions of seconds.
    pub old_times: Vec<String>,
    /// Counters whose next value must be compared with the rows.
    pub old_counters: Vec<(u32, usize, i64)>,
}

impl json_index::PersistedIndexMeta {
    fn kind(&self, dict: &Arc<dovetail_json::JsonKeyDict>) -> Result<Option<JsonIndexKind>> {
        Ok(Some(match self.kind_tag {
            1 => JsonIndexKind::ScalarBTree,
            json_index::PATH_INDEX_TAG | json_index::OLD_PATH_INDEX_TAG => JsonIndexKind::PathExpression {
                compiled_path: json_index::compile_or_intern_json_path(&self.path_str, dict),
                path_str: self.path_str.clone(),
            },
            3 => JsonIndexKind::Gin,
            4 => JsonIndexKind::Fts,
            5 => {
                let columns = self.path_str.split(',').map(|s| s.trim().parse().map_err(|_| corrupt("index")));
                JsonIndexKind::CompositeBTree { col_indices: columns.collect::<Result<_>>()? }
            }
            _ => return Ok(None),
        }))
    }
}
