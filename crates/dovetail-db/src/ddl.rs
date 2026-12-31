//! Statements that change the schema.
//!
//! A statement works on a copy of the catalog, which replaces that of the transaction when everything has
//! succeeded. Rows are never changed in place: a table whose rows change gets new storage, so that others
//! go on reading the old one until the commit, and a rollback only has to forget the new one.

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use dovetail_common::sql_type::{EnumType, LABEL_STEP, PINNED_TYPE};
use dovetail_common::{ColumnDef, DovetailError, Result, SqlType, TableSchema, Value};
use dovetail_query::analyze::{Analyzer, Notes, Query};
use dovetail_query::cast::{cast_kind, CastKind};
use dovetail_query::eval::{eval_owned, Database as _, Env, ScanRequest, Scope};
use dovetail_query::exec::{collect, run};
use dovetail_query::func::quote_ident;
use dovetail_query::plan::{Access, Expr, Row, EXPRESSION};
use dovetail_sql::lexer::{tokenize, tokens_to_sql, Token};
use dovetail_sql::{
    parse_expr_sql, parse_sql, pin_types, rename_column_in_expr, replace_literals, AlterTableOp, AlterTypeOp, CheckOption, CommentTarget, ConstraintFlags, ConstraintKind as AstKind, CreateIndexStmt,
    CreateTableStmt, CreateTriggerStmt, Expr as Ast, IndexItem, IndexMethod, IndexTarget, RelationKind, SelectStmt, SequenceOptions,
    SqlColumnDef, Statement, StoredExpr, TableConstraint, TriggerChoice, TriggerFiring,
};
use dovetail_storage::{decode_i64_key, encode_i64_key, encode_row, BTree};
use dovetail_txn::Snapshot;

use crate::catalog::{
    new_version, nextval, quote_name, shown_type, written, Catalog, Column, Constraint, ConstraintKind, ForeignKey, Materialized, Position, Sequence, TableEntry,
    TableState, Trigger, View, FIRST_OID,
};
use crate::definitions::different_names;
use crate::json_index::{compile_or_intern_json_path, JsonIndex, JsonIndexKind, MAX_EXPRESSION};
use crate::rules::{index_key_text, key_text, plan_table, violation, KeyExpression, Predicate};
use crate::session::{full_name, is_temporary, no_relation, parse_name, rewritten_tables, split_name, Context, Session, TEMPORARY};
use crate::tx::{Key, Put, Tx};
use crate::{system, Database};

const MAX_NAME: usize = 63;
const MAX_COLUMNS: usize = 1600;
const MAX_KEY_COLUMNS: usize = 32;
/// Rows that are written at once.
const CHUNK: usize = 2048;

fn error<T>(code: &'static str, message: impl Into<String>) -> Result<T> {
    Err(DovetailError::sql(code, message))
}

fn short(name: &str) -> &str {
    split_name(name).1
}

/// `first_second_label`, with the parts cut so that it is not too long, as PostgreSQL does it.
fn object_name(first: &str, second: Option<&str>, label: &str) -> String {
    let (mut a, mut b) = (first.len(), second.map_or(0, str::len));
    let room = MAX_NAME - label.len() - 1 - second.is_some() as usize;
    while a + b > room {
        if a > b { a -= 1 } else { b -= 1 }
    }
    let cut = |s: &str, mut end: usize| {
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s[..end].to_owned()
    };
    match second {
        Some(second) => format!("{}_{}_{label}", cut(first, a), cut(second, b)),
        None => format!("{}_{label}", cut(first, a)),
    }
}

fn name_token(name: &str) -> Token {
    if quote_name(name) == name { Token::Ident(name.to_owned()) } else { Token::Quoted(name.to_owned()) }
}

/// The names of sequences in `nextval('name')` and the like.
fn sequence_literals(tokens: &[Token]) -> Vec<usize> {
    let is_function = |t: &Token| matches!(t, Token::Ident(f) if ["nextval", "currval", "setval"].iter().any(|n| f.eq_ignore_ascii_case(n)));
    let calls = tokens.windows(3).enumerate().filter(|(_, w)| is_function(&w[0]) && w[1] == Token::LParen);
    calls.filter(|(_, w)| matches!(w[2], Token::String(_))).map(|(i, _)| i + 2).collect()
}

/// An index that is still to be built.
struct IndexPlan {
    name: String,
    columns: Vec<usize>,
    kind: JsonIndexKind,
    unique: bool,
    nulls_not_distinct: bool,
    is_deferrable: bool,
    predicate: Option<String>,
    /// What the numbers in `columns` from `EXPRESSION` on stand for.
    expressions: Vec<String>,
    include: Vec<usize>,
    orders: Vec<u8>,
}

impl IndexPlan {
    fn unique(name: String, columns: &[usize], nulls_not_distinct: bool, is_deferrable: bool) -> IndexPlan {
        let kind = btree_kind(columns, nulls_not_distinct);
        IndexPlan { name, columns: columns.to_vec(), kind, unique: true, nulls_not_distinct, is_deferrable, predicate: None, expressions: vec![], include: vec![], orders: vec![] }
    }

    fn of(index: &JsonIndex) -> IndexPlan {
        IndexPlan {
            name: index.name.clone(),
            columns: index.columns(),
            kind: index.kind.clone(),
            unique: index.unique,
            nulls_not_distinct: index.nulls_not_distinct,
            is_deferrable: index.is_deferrable,
            predicate: index.predicate.as_ref().map(|p| p.sql.clone()),
            expressions: index.expressions.iter().map(|e| e.sql.clone()).collect(),
            include: index.include.clone(),
            orders: index.orders.clone(),
        }
    }
}

fn btree_kind(columns: &[usize], nulls_not_distinct: bool) -> JsonIndexKind {
    match columns {
        [c] if !nulls_not_distinct && *c < EXPRESSION => JsonIndexKind::ScalarBTree,
        _ => JsonIndexKind::CompositeBTree { col_indices: columns.to_vec() },
    }
}

/// A view that uses something, with what the names in its text stand for.
struct Use {
    view: Arc<View>,
    notes: Notes,
    /// The names in the catalog of the tables and views.
    relations: BTreeMap<usize, String>,
}

/// Replaces `len` tokens from `at` on.
struct Edit {
    at: usize,
    len: usize,
    tokens: Vec<Token>,
}

fn apply(sql: &str, mut edits: Vec<Edit>) -> Result<String> {
    let mut tokens = tokenize(sql)?;
    edits.sort_by_key(|e| std::cmp::Reverse(e.at));
    for edit in edits {
        tokens.splice(edit.at..edit.at + edit.len, edit.tokens);
    }
    Ok(tokens_to_sql(&tokens))
}

/// How many tokens a name with its schema has.
fn name_length(tokens: &[Token], at: usize) -> usize {
    let mut len = 1;
    while tokens.get(at + len) == Some(&Token::Dot) {
        len += 2;
    }
    len
}

fn parse_view(sql: &str) -> Result<SelectStmt> {
    match parse_sql(sql)? {
        Statement::Select(select) => Ok(select),
        _ => error("XX000", "the text of a view is not a query"),
    }
}

/// Whether this statement is one of those here.
pub(crate) fn changes_schema(stmt: &Statement) -> bool {
    use Statement::*;
    matches!(
        stmt,
        CreateSchema { .. } | DropSchema { .. } | CreateSequence { .. } | AlterSequence { .. } | DropSequence { .. } | Rename { .. }
            | Comment { .. } | CreateTable(_) | DropTable { .. } | AlterTable { .. } | TruncateTable { .. } | CreateIndex(_)
            | DropIndex { .. } | Reindex { .. } | CreateView { .. } | DropView { .. } | CreateTrigger(_) | DropTrigger { .. }
            | AlterMaterialized { .. } | DropMaterialized { .. } | Refresh { .. }
            | CreateExtension { .. } | DropExtension { .. } | CreateType { .. } | AlterType { .. } | DropType { .. }
    )
}

/// Runs a statement that changes the schema. Returns how many rows `CREATE TABLE AS` has written. After an
/// error the caller must undo everything since the start of the statement.
pub(crate) fn execute(db: &Database, session: &Session, tx: &mut Tx, now: i64, stmt: &Statement) -> Result<u64> {
    tx.flush_deltas(db)?;
    let catalog = tx.change_schema(db)?;
    let mut ddl = Ddl { db, session, tx, catalog, now, made: vec![] };
    let result = ddl.statement(stmt);
    let Ddl { catalog, made, tx, .. } = ddl;
    // Storage that the statement has made and not kept.
    let kept: HashSet<_> = if result.is_ok() { catalog.trees().map(Arc::as_ptr).collect() } else { HashSet::new() };
    db.dropped.lock().unwrap().extend(made.into_iter().filter(|t| !kept.contains(&Arc::as_ptr(t))));
    let affected = result?;
    tx.set_catalog(catalog);
    Ok(affected)
}

struct Ddl<'d> {
    db: &'d Database,
    session: &'d Session,
    tx: &'d mut Tx,
    catalog: Catalog,
    now: i64,
    made: Vec<Arc<BTree>>,
}

impl<'d> Ddl<'d> {
    /// The database with what the statement has changed so far, and with everything that is committed.
    fn cx(&self) -> Context<'d> {
        let snapshot = Snapshot { txn_id: self.tx.id(), read_ts: self.db.txn_mgr.current_commit_ts() };
        Context::new(self.db, self.session, Arc::new(self.catalog.clone()), snapshot, self.now)
    }

    fn statement(&mut self, stmt: &Statement) -> Result<u64> {
        match stmt {
            Statement::CreateSchema { name, if_not_exists } => self.create_schema(name, *if_not_exists)?,
            Statement::CreateExtension { name, if_not_exists, schema } => self.create_extension(name, *if_not_exists, schema.as_deref())?,
            Statement::DropExtension { names, if_exists } => {
                for name in names {
                    if self.catalog.extensions.remove(name).is_none() {
                        if !if_exists {
                            return error("42704", format!("extension \"{name}\" does not exist"));
                        }
                        self.skip(format_args!("extension \"{name}\""));
                    }
                }
            }
            Statement::DropSchema { names, if_exists, cascade } => {
                for name in names {
                    self.drop_schema(name, *if_exists, *cascade)?;
                }
            }
            Statement::CreateSequence { name, if_not_exists, temporary, options } => {
                let name = self.new_name(name, *temporary)?;
                if !self.is_taken(&name, *if_not_exists)? {
                    let sequence = self.sequence(name, SqlType::Int8, options)?;
                    self.catalog.sequences.insert(sequence.name.clone(), Arc::new(sequence));
                }
            }
            Statement::AlterSequence { name, if_exists, options } => self.alter_sequence(name, *if_exists, options)?,
            Statement::DropSequence { names, if_exists, cascade } => {
                for name in names {
                    match self.cx().sequence(name).map(|s| s.name.clone()) {
                        Some(name) => self.drop_sequence(&name, *cascade, None)?,
                        None => self.missing(name, "sequence", *if_exists)?,
                    }
                }
            }
            Statement::Rename { kind, name, if_exists, new_name } => self.rename(*kind, name, *if_exists, new_name)?,
            Statement::Comment { target, text } => self.comment(target, text.as_deref())?,
            Statement::CreateTable(create) => return self.create_table(create),
            Statement::DropTable { names, if_exists, cascade } => {
                for name in names {
                    self.check_materialized(name, false, "table")?;
                }
                self.drop_tables(names, *if_exists, *cascade)?;
            }
            Statement::DropMaterialized { names, if_exists, cascade } => {
                let mut found = vec![];
                for name in names {
                    self.check_materialized(name, true, "materialized view")?;
                    match self.cx().find_table(name) {
                        Some(_) => found.push(name.clone()),
                        None => self.missing(name, "materialized view", *if_exists)?,
                    }
                }
                self.drop_tables(&found, false, *cascade)?;
            }
            Statement::Refresh { name, concurrently, with_data } => self.refresh(name, *concurrently, *with_data)?,
            Statement::AlterTable { name, if_exists, ops } | Statement::AlterMaterialized { name, if_exists, ops } => {
                if matches!(stmt, Statement::AlterMaterialized { .. }) {
                    self.check_materialized(name, true, "materialized view")?;
                }
                let Some(mut entry) = self.cx().find_table(name).cloned() else {
                    if *if_exists && self.cx().resolve(name, &|n| self.catalog.has_relation(n)).is_none() {
                        self.skip(format_args!("relation \"{}\"", short(name)));
                        return Ok(0);
                    }
                    return self.cx().stored(name).map(|_| 0);
                };
                self.tx.lock_table(self.db, &entry)?;
                self.check_unused(&entry, "ALTER TABLE")?;
                let id = entry.id;
                for op in ops {
                    self.alter_table(entry, op)?;
                    entry = self.table_with_id(id)?;
                }
            }
            Statement::TruncateTable { names, restart_identity, cascade } => self.truncate(names, *restart_identity, *cascade)?,
            Statement::CreateIndex(create) => self.create_index(create)?,
            Statement::Reindex { is_index, name } => self.reindex(*is_index, name)?,
            Statement::DropIndex { names, if_exists } => {
                for name in names {
                    self.drop_index(name, *if_exists)?;
                }
            }
            Statement::CreateView { name, or_replace, columns, sql, check, .. } => self.create_view(name, *or_replace, columns, sql, *check)?,
            Statement::DropView { names, if_exists, cascade } => {
                for name in names {
                    match self.cx().resolve(name, &|n| self.catalog.views.contains_key(n)) {
                        Some(name) => self.drop_view(&name, *cascade)?,
                        None => self.missing(name, "view", *if_exists)?,
                    }
                }
            }
            Statement::CreateType { name, labels } => self.create_type(name, labels)?,
            Statement::AlterType { name, op } => self.alter_type(name, op)?,
            Statement::DropType { names, if_exists, cascade } => {
                for name in names {
                    self.drop_type(name, *if_exists, *cascade)?;
                }
            }
            Statement::CreateTrigger(create) => self.create_trigger(create)?,
            Statement::DropTrigger { name, table, if_exists } => self.drop_trigger(name, table.as_deref(), *if_exists)?,
            _ => return error("XX000", "not a statement that changes the schema"),
        }
        Ok(0)
    }

    // -----------------------------------------------------------------------------------------
    // Names
    // -----------------------------------------------------------------------------------------

    /// The name in the catalog of something new.
    fn new_name(&self, name: &str, temporary: bool) -> Result<String> {
        let own = self.session.temporary_schema();
        let (schema, name) = match name.split_once('.') {
            Some(("pg_temp", name)) => (own, name),
            Some((schema, name)) if !temporary => (schema.to_owned(), name),
            Some(_) => return error("42P16", "cannot create temporary relation in non-temporary schema"),
            None if temporary => (own, name),
            None => (self.cx().creation_schema()?, name),
        };
        if schema == "pg_catalog" || schema == "information_schema" {
            return error("42501", format!("permission denied to create \"{schema}.{name}\""));
        }
        if schema != "public" && !is_temporary(&schema) && !self.catalog.schemas.contains_key(&schema) {
            return error("3F000", format!("schema \"{schema}\" does not exist"));
        }
        if name.contains('.') {
            return Err(DovetailError::unsupported("a name with a dot in it"));
        }
        Ok(full_name(&schema, name))
    }

    /// Whether a relation with this name exists, which is an error unless `is_allowed`.
    fn is_taken(&self, name: &str, is_allowed: bool) -> Result<bool> {
        match self.catalog.has_relation(name) {
            true if !is_allowed => error("42P07", format!("relation \"{}\" already exists", short(name))),
            true => {
                self.session.notice("42P07", format!("relation \"{}\" already exists, skipping", short(name)));
                Ok(true)
            }
            false => Ok(false),
        }
    }

    /// Tables and views are types too.
    fn check_type_name(&self, name: &str) -> Result<()> {
        match self.catalog.types.contains(name) {
            true => error("42710", format!("type \"{}\" already exists", short(name))),
            false => Ok(()),
        }
    }

    /// What a type in a statement stands for.
    fn known(&self, ty: &SqlType) -> Result<SqlType> {
        self.cx().known_type(ty)
    }

    /// A text for the catalog, with the numbers of the types that somebody has made.
    fn pin(&self, sql: &str, is_query: bool) -> Result<String> {
        let cx = self.cx();
        pin_types(sql, is_query, &|name| match cx.type_named(name) {
            Ok(ty) => Ok(ty.enumeration().map(|own| (own.oid, ty.item().is_some()))),
            // `NULL::a_table`
            Err(_) if cx.find_table(name).is_some() => Ok(None),
            Err(e) => Err(e),
        })
    }

    /// Tells that there is nothing to drop or change.
    fn skip(&self, what: std::fmt::Arguments) {
        self.session.notice("00000", format!("{what} does not exist, skipping"));
    }

    /// What to say if there is no `kind` with this name.
    fn missing(&self, name: &str, kind: &str, if_exists: bool) -> Result<()> {
        let other = self.cx().resolve(name, &|n| self.catalog.has_relation(n));
        if other.is_some() || system::relation(&self.cx(), name)?.is_some() {
            let article = if kind == "index" { "an" } else { "a" };
            return error("42809", format!("\"{}\" is not {article} {kind}", short(name)));
        }
        if if_exists {
            self.skip(format_args!("{kind} \"{}\"", short(name)));
            return Ok(());
        }
        let code = if kind == "index" { "42704" } else { "42P01" };
        error(code, format!("{kind} \"{}\" does not exist", name.strip_prefix("public.").unwrap_or(name)))
    }

    /// `name`, or `name1`, `name2` and so on, that nothing in the schema has.
    fn free_name(&self, schema: &str, first: &str, second: Option<&str>, label: &str) -> String {
        let in_schema = |t: &&Arc<TableEntry>| split_name(t.name()).0 == schema;
        let constraints: HashSet<&str> =
            self.catalog.tables.values().filter(in_schema).flat_map(|t| &t.constraints).map(|c| &c.name[..]).collect();
        let labels = std::iter::once(label.to_owned()).chain((1..).map(|i| format!("{label}{i}")));
        let mut names = labels.map(|label| object_name(first, second, &label));
        names.find(|n| !constraints.contains(&n[..]) && !self.catalog.has_relation(&full_name(schema, n))).unwrap_or_default()
    }

    /// Checks that wait must find the table as it was.
    fn check_unused(&self, entry: &TableEntry, what: &str) -> Result<()> {
        match self.tx.deferred.concerns(entry.id) {
            true => error("55006", format!("cannot {what} \"{}\" because it has pending trigger events", short(entry.name()))),
            false => Ok(()),
        }
    }

    fn table_with_id(&self, id: u32) -> Result<Arc<TableEntry>> {
        self.catalog.table_with_id(id).cloned().ok_or_else(|| DovetailError::sql("XX000", "a table is gone"))
    }

    fn column_of(entry: &TableEntry, name: &str) -> Result<usize> {
        entry.schema.column_index(name).ok_or_else(|| {
            DovetailError::sql("42703", format!("column \"{name}\" of relation \"{}\" does not exist", short(entry.name())))
        })
    }

    // -----------------------------------------------------------------------------------------
    // Rows
    // -----------------------------------------------------------------------------------------

    /// Changes the definition of a table that keeps its rows.
    fn change(&mut self, entry: &Arc<TableEntry>, change: impl FnOnce(&mut TableEntry)) -> Result<Arc<TableEntry>> {
        self.tx.lock_table(self.db, entry)?;
        let mut new = entry.copy();
        change(&mut new);
        Ok(self.catalog.replace_table(entry, new))
    }

    fn new_tree(&mut self) -> Result<Arc<BTree>> {
        let tree = Arc::new(BTree::create(self.db.pool.clone())?);
        self.made.push(tree.clone());
        Ok(tree)
    }

    /// Calls `f` with the key and the values of every row.
    fn each_row(&self, entry: &Arc<TableEntry>, mut f: impl FnMut(i64, &mut Row) -> Result<()>) -> Result<()> {
        let table = plan_table(entry);
        let width = table.columns.len();
        let columns: Vec<usize> = (0..width).collect();
        let request = ScanRequest {
            table: &table,
            access: &Access::All,
            order: None,
            columns: &columns,
            filter_columns: 0,
            offset: 0,
            key_slot: Some(width),
            has_filter: true,
            filter_is_pure: true,
            in_place: false,
            checks: &[],
            removed: &Cell::new(0),
            is_sure: &Cell::new(false),
            by_keys: None,
            wanted: None,
        };
        let snapshot = self.cx().snapshot;
        let mut row = vec![Value::Null; width + 1];
        self.db.scan_table(entry, &snapshot, &request, &mut row, &mut |_| Ok(true), &mut |row| {
            dovetail_common::check_query_canceled()?;
            let Some(Value::Int64(key)) = row.get(width).cloned() else { return error("XX000", "a row has no key") };
            row.truncate(width);
            f(key, row)?;
            row.resize(width + 1, Value::Null);
            Ok(true)
        })
    }

    /// Gives a table new storage. `new` has its new definition, except for the indexes, which are built
    /// from `indexes`. `value` changes the rows, and `None` leaves them out. NOT NULL and the constraints in
    /// `checks` are checked.
    fn rewrite(
        &mut self,
        old: &Arc<TableEntry>,
        mut new: TableEntry,
        indexes: Vec<IndexPlan>,
        checks: &[String],
        value: Option<&dyn Fn(&mut Row, &Env) -> Result<()>>,
    ) -> Result<Arc<TableEntry>> {
        self.tx.lock_table(self.db, old)?;
        new.schema = Arc::new(TableSchema::new(self.db.new_id(), new.name(), new.schema.columns.clone(), new.key.unwrap_or(0))?);
        new.tree = self.new_tree()?;
        let state = TableState::default();
        state.next_key.store(self.next_key(old)?, Ordering::Relaxed);
        new.state = Arc::new(state);
        new.indexes.clear();
        self.tx.lock_table(self.db, &new)?;
        let entry = self.catalog.replace_table(old, new);
        if let Some(value) = value {
            let cx = self.cx();
            let env = Env::new(&cx, &[]);
            let rules = cx.rules(&entry)?;
            let checks: Vec<_> = rules.checks.iter().filter(|(name, _)| checks.contains(name)).collect();
            let mut rows = Filler::new(self.db, &entry);
            // The transaction is needed for writing, and nothing in the scan uses it.
            let mut chunks: Vec<(i64, Row)> = vec![];
            let mut from = None;
            loop {
                chunks.clear();
                self.chunk(old, from, &mut chunks)?;
                let Some((last, _)) = chunks.last() else { break };
                from = Some(*last);
                for (key, mut row) in chunks.drain(..) {
                    value(&mut row, &env)?;
                    check_row(&entry, &row, &checks, &env)?;
                    rows.push(self.tx, key, &row)?;
                }
            }
            rows.finish(self.tx)?;
        }
        self.build_indexes(&entry, indexes)
    }

    /// The next rows after a key, in the order of their keys.
    fn chunk(&self, entry: &Arc<TableEntry>, after: Option<i64>, out: &mut Vec<(i64, Row)>) -> Result<()> {
        let table = plan_table(entry);
        let width = table.columns.len();
        let columns: Vec<usize> = (0..width).collect();
        let access = Access::KeyRange { low: after.map(|n| (Value::Int64(n), false)), high: None };
        let request = ScanRequest {
            table: &table,
            access: &access,
            order: None,
            columns: &columns,
            filter_columns: 0,
            offset: 0,
            key_slot: Some(width),
            has_filter: true,
            filter_is_pure: true,
            in_place: false,
            checks: &[],
            removed: &Cell::new(0),
            is_sure: &Cell::new(false),
            by_keys: None,
            wanted: None,
        };
        let snapshot = self.cx().snapshot;
        let mut row = vec![Value::Null; width + 1];
        self.db.scan_table(entry, &snapshot, &request, &mut row, &mut |_| Ok(true), &mut |row| {
            dovetail_common::check_query_canceled()?;
            let Some(Value::Int64(key)) = row.get(width) else { return error("XX000", "a row has no key") };
            out.push((*key, row[..width].to_vec()));
            Ok(out.len() < CHUNK)
        })
    }

    /// The key for the next row if the table does not have a column for it.
    fn next_key(&self, entry: &TableEntry) -> Result<i64> {
        if entry.key.is_none() {
            return Ok(entry.state.next_key.load(Ordering::Relaxed));
        }
        let mut last = 0;
        entry.tree.scan_chunk_back(None, 1, |key, _| {
            last = decode_i64_key(key);
            false
        })?;
        last.max(0).checked_add(1).ok_or_else(|| DovetailError::unsupported("removing a primary key with the largest value"))
    }

    fn build_indexes(&mut self, entry: &Arc<TableEntry>, plans: Vec<IndexPlan>) -> Result<Arc<TableEntry>> {
        if plans.is_empty() {
            return Ok(entry.clone());
        }
        self.tx.lock_table(self.db, entry)?;
        let built = plans.into_iter().map(|plan| self.build_index(entry, plan)).collect::<Result<Vec<_>>>()?;
        self.change(entry, |t| t.indexes.extend(built))
    }

    /// The table must be locked.
    fn build_index(&mut self, entry: &Arc<TableEntry>, plan: IndexPlan) -> Result<Arc<JsonIndex>> {
        let first = plan.columns.iter().copied().find(|c| *c < EXPRESSION).unwrap_or(0);
        let mut index = JsonIndex::new(plan.name, first, plan.kind, self.new_tree()?, plan.unique);
        index.nulls_not_distinct = plan.nulls_not_distinct;
        index.is_deferrable = plan.is_deferrable;
        if let Some(sql) = plan.predicate {
            index.predicate = Some(Predicate::new(sql, &entry.schema, &entry.columns, &self.db.json_dict, &self.catalog.types)?);
        }
        let compile = |sql| KeyExpression::new(sql, &entry.schema, &entry.columns, &self.db.json_dict, &self.catalog.types);
        let expressions: Vec<_> = plan.expressions.into_iter().map(compile).collect::<Result<_>>()?;
        expressions.iter().try_for_each(|e| Self::check_key_type(&e.ty))?;
        index.expressions = Arc::new(expressions);
        index.include = plan.include;
        index.orders = plan.orders;
        index.set_types(&entry.columns);
        index.shorten_values();
        index.add_null_marks();
        let lsn = self.db.wal.current_lsn();
        // Nobody else has open changes; rows that are deleted have an `xmax`.
        match index.backfill_streaming(&entry.tree, &entry.schema, |_, xmax| xmax == 0, false, lsn) {
            Err(DovetailError::DuplicateKey) => return Err(self.duplicates(entry, &index)),
            result => result?,
        }
        Ok(Arc::new(index))
    }

    /// `REINDEX TABLE` and `REINDEX INDEX`
    fn reindex(&mut self, is_index: bool, name: &str) -> Result<()> {
        let relation = self.cx().resolve(name, &|n| self.catalog.has_relation(n));
        let missing = || match relation {
            Some(_) if is_index => error("42809", format!("\"{}\" is not an index", short(name))),
            Some(_) => error("42809", format!("\"{}\" is not a table or materialized view", short(name))),
            None => match split_name(name).0 {
                schema if name.contains('.') && system::schema_oid(&self.cx(), schema).is_none() => {
                    error("3F000", format!("schema \"{schema}\" does not exist"))
                }
                _ => self.cx().stored(name).map(|_| ()),
            },
        };
        let (entry, index) = if is_index {
            let Some(index) = self.cx().resolve(name, &|n| self.catalog.table_with_index(n).is_some()) else { return missing() };
            (self.catalog.table_with_index(&index).cloned(), Some(index))
        } else {
            (self.cx().find_table(name).cloned(), None)
        };
        let Some(entry) = entry else { return missing() };
        self.tx.lock_table(self.db, &entry)?;
        let mut indexes = entry.indexes.clone();
        // The key of the rows in storage is in no list. There is nothing to build for it.
        for own in indexes.iter_mut().filter(|i| index.as_ref().is_none_or(|name| i.name == *name)) {
            *own = self.build_index(&entry, IndexPlan::of(own))?;
        }
        self.change(&entry, |t| t.indexes = indexes).map(|_| ())
    }

    fn duplicates(&self, entry: &Arc<TableEntry>, index: &JsonIndex) -> DovetailError {
        let mut detail = String::new();
        // Only for the message.
        let name = |c: usize| match (index.expression(c), &index.kind) {
            (Some(e), _) => format!("({})", e.sql),
            (None, JsonIndexKind::PathExpression { path_str, .. }) => {
                crate::definitions::json_path(&quote_name(&entry.schema.columns[c].name), path_str)
            }
            (None, _) => quote_name(&entry.schema.columns[c].name),
        };
        let names: Vec<_> = index.columns().into_iter().map(name).collect();
        let names = names.join(", ");
        let filter = index.predicate.as_ref().map_or(String::new(), |p| format!(" WHERE {}", p.sql));
        let sql = format!("SELECT {names} FROM {}{filter} GROUP BY {names} HAVING count(*) > 1 LIMIT 1", written(entry.name()));
        if let Ok(rows) = self.query(&sql) {
            if let Some(row) = rows.first() {
                detail = format!("{} is duplicated.", index_key_text(entry, index, row, &self.cx()));
            }
        }
        let name = short(&index.name);
        let message = format!("could not create unique index \"{name}\"");
        DovetailError::Violation(Box::new(violation("23505", message, detail, entry, name)))
    }

    /// Runs a query over everything that is committed or was changed by the transaction.
    fn query(&self, sql: &str) -> Result<Vec<Row>> {
        let cx = self.cx();
        let query = Analyzer::new(&cx, vec![]).select(&parse_view(sql)?)?;
        collect(&query.plan, None, &Env::new(&cx, &[]))
    }

    // -----------------------------------------------------------------------------------------
    // CREATE TABLE
    // -----------------------------------------------------------------------------------------

    fn create_table(&mut self, create: &CreateTableStmt) -> Result<u64> {
        let name = match (self.new_name(&create.name, create.temporary), &create.as_query) {
            // Errors in the query come first.
            (Err(e), Some(select)) => {
                Analyzer::new(&self.cx(), vec![]).select(select)?;
                return Err(e);
            }
            (name, _) => name?,
        };
        if self.is_taken(&name, create.if_not_exists)? {
            return Ok(0);
        }
        let (expanded, indexes) = if create.like.is_empty() { (None, vec![]) } else { self.expand_like(create).map(|(c, i)| (Some(c), i))? };
        let create = expanded.as_ref().unwrap_or(create);
        let materialized = match &create.materialized {
            Some(sql) => {
                let cx = self.cx();
                let analyzer = Analyzer::new(&cx, vec![]);
                analyzer.select(&parse_view(sql)?)?;
                if !analyzer.param_types().is_empty() {
                    return error("0A000", "materialized views may not be defined using bound parameters");
                }
                let sql = self.pinned(sql)?;
                Some(Materialized { query: Arc::new(parse_view(&sql)?), sql, populated: create.with_data })
            }
            None => None,
        };
        let query = match &create.as_query {
            Some(select) => {
                // The rows are those that the statement sees.
                let catalog = Arc::new(self.catalog.clone());
                let cx = Context::new(self.db, self.session, catalog, self.tx.snapshot, self.now);
                let query = Analyzer::new(&cx, vec![]).select(select)?;
                Some((cx, query))
            }
            None => None,
        };
        let columns = match &query {
            Some((_, query)) => {
                if create.as_columns.len() > query.columns.len() {
                    return error("42601", "too many column names were specified");
                }
                let mut columns = vec![];
                for (i, (name, ty)) in query.columns.iter().enumerate() {
                    columns.push(SqlColumnDef {
                        name: create.as_columns.get(i).unwrap_or(name).clone(),
                        ty: if *ty == SqlType::Unknown { SqlType::Text } else { ty.clone() },
                        nullable: true,
                        auto_increment: false,
                        identity_always: false,
                        identity: None,
                        default: None,
                        generated: None,
                    });
                }
                columns
            }
            None => {
                let mut columns = create.columns.clone();
                for column in &mut columns {
                    column.ty = self.known(&column.ty)?;
                }
                columns
            }
        };
        self.check_type_name(&name)?;
        if columns.is_empty() {
            return Err(DovetailError::unsupported("a table without columns"));
        }
        if columns.len() > MAX_COLUMNS {
            return error("54011", format!("tables can have at most {MAX_COLUMNS} columns"));
        }
        for (i, c) in columns.iter().enumerate() {
            if columns[..i].iter().any(|other| other.name == c.name) {
                return error("42701", format!("column \"{}\" specified more than once", c.name));
            }
            check_column(c)?;
        }

        // The primary key comes first, because it decides how the rows are stored.
        let mut constraints: Vec<&TableConstraint> = create.constraints.iter().collect();
        let is_key = |c: &&TableConstraint| matches!(c.kind, AstKind::PrimaryKey(_));
        if constraints.iter().filter(|c| is_key(c)).count() > 1 {
            return error("42P16", format!("multiple primary keys for table \"{}\" are not allowed", short(&name)));
        }
        let mut defs: Vec<ColumnDef> = columns.iter().map(|c| ColumnDef::new(&c.name, c.ty.storage(), c.nullable)).collect();
        let mut key = None;
        if let Some(AstKind::PrimaryKey(names)) = constraints.iter().find(|c| is_key(c)).map(|c| &c.kind) {
            for name in names {
                if let Some(at) = columns.iter().position(|c| c.name == *name) {
                    defs[at].nullable = false;
                    key = (names.len() == 1 && columns[at].ty.is_integer()).then_some(at);
                }
            }
        }
        let id = self.db.new_id();
        let state = TableState::default();
        state.next_key.store(1, Ordering::Relaxed);
        let entry = TableEntry {
            definition: new_version(),
            id,
            schema: Arc::new(TableSchema::new(id, &name, defs, key.unwrap_or(0))?),
            tree: self.new_tree()?,
            columns: columns.iter().map(|c| Column::new(c.ty.clone())).collect(),
            constraints: vec![],
            indexes: vec![],
            key,
            temporary: is_temporary(&name),
            materialized,
            state: Arc::new(state),
            plan: Default::default(),
            rules: Default::default(),
        };
        self.tx.lock_table(self.db, &entry)?;
        self.catalog.put_table(entry);
        for (i, column) in columns.iter().enumerate() {
            self.add_values(id, i, column)?;
        }
        // PostgreSQL makes the indexes after the checks and before the foreign keys.
        constraints.sort_by_key(|c| match c.kind {
            AstKind::Check(_) => 0,
            AstKind::PrimaryKey(_) => 1,
            AstKind::Unique { .. } => 2,
            AstKind::ForeignKey { .. } => 3,
        });
        for constraint in constraints {
            let entry = self.table_with_id(id)?;
            // There are no rows that would have to be checked.
            let flags = ConstraintFlags { not_valid: false, ..constraint.flags };
            self.add_constraint(&entry, &TableConstraint { flags, ..constraint.clone() })?;
        }
        for index in &indexes {
            self.create_index(&CreateIndexStmt { table_name: name.clone(), ..index.clone() })?;
        }
        if create.drop_on_commit {
            self.tx.deferred.drops.push(id);
        }
        let entry = self.table_with_id(id)?;
        self.cx().rules(&entry)?;

        let Some((cx, query)) = query.filter(|_| create.with_data) else { return Ok(0) };
        self.fill(&entry, &cx, &query)
    }

    /// Writes the rows of a query into an empty table. Returns how many.
    fn fill(&mut self, entry: &Arc<TableEntry>, cx: &Context, query: &Query) -> Result<u64> {
        let mut rows = Filler::new(self.db, entry);
        let (mut count, tx) = (0, &mut *self.tx);
        run(&query.plan, None, &Env::new(cx, &[]), false, &mut |row| {
            count += 1;
            rows.push(tx, count, row)?;
            Ok(true)
        })?;
        rows.finish(self.tx)?;
        entry.state.next_key.store(count + 1, Ordering::Relaxed);
        Ok(count as u64)
    }

    /// `REFRESH MATERIALIZED VIEW`. Others read the old rows until it is committed, also without CONCURRENTLY.
    fn refresh(&mut self, name: &str, concurrently: bool, with_data: bool) -> Result<()> {
        let found = self.cx().find_table(name).cloned();
        let Some((entry, own)) = found.and_then(|t| Some((t.clone(), t.materialized.clone()?))) else {
            if self.cx().find_table(name).is_some() || system::relation(&self.cx(), name)?.is_some() {
                return error("0A000", format!("\"{}\" is not a materialized view", short(name)));
            }
            if self.cx().resolve(name, &|n| self.catalog.has_relation(n)).is_some() {
                return error("42809", format!("\"{}\" is not a table or materialized view", short(name)));
            }
            return no_relation(name);
        };
        if concurrently {
            if !own.populated {
                return error("0A000", "CONCURRENTLY cannot be used when the materialized view is not populated");
            }
            if !entry.indexes.iter().any(|i| i.unique && i.predicate.is_none() && i.expressions.is_empty()) {
                return error("55000", format!("cannot refresh materialized view \"{}\" concurrently", entry.name()));
            }
        }
        self.check_unused(&entry, "REFRESH MATERIALIZED VIEW")?;
        // The rows are those that the statement sees.
        let cx = Context::new(self.db, self.session, Arc::new(self.catalog.clone()), self.tx.snapshot, self.now);
        let query = Analyzer::new(&cx, vec![]).select(&own.query)?;
        let indexes = entry.indexes.iter().map(|i| IndexPlan::of(i)).collect();
        let mut new = entry.copy();
        new.materialized = Some(Materialized { populated: with_data, ..own });
        let entry = self.rewrite(&entry, new, vec![], &[], None)?;
        if with_data {
            self.fill(&entry, &cx, &query)?;
        }
        self.build_indexes(&entry, indexes).map(|_| ())
    }

    /// An error if the name is that of a table and this must be a materialized view, or the other way round.
    fn check_materialized(&self, name: &str, wanted: bool, kind: &str) -> Result<()> {
        match self.cx().find_table(name) {
            Some(entry) if entry.materialized.is_some() != wanted => error("42809", format!("\"{}\" is not a {kind}", short(name))),
            _ => Ok(()),
        }
    }

    /// Puts the columns and more of other tables in the place of `LIKE`. Returns also the indexes to make.
    fn expand_like(&self, create: &CreateTableStmt) -> Result<(CreateTableStmt, Vec<CreateIndexStmt>)> {
        let (mut create, mut indexes) = (create.clone(), vec![]);
        // From the last one on, so that the places of the others stay the same.
        for like in std::mem::take(&mut create.like).iter().rev() {
            let entry = self.cx().stored(&like.table)?.clone();
            let schema = split_name(entry.name()).0;
            let stored = |sql: &String| Ok::<_, DovetailError>(StoredExpr { expr: parse_expr_sql(sql)?, sql: sql.clone() });
            let names = |columns: &[usize]| columns.iter().map(|c| entry.schema.columns[*c].name.clone()).collect::<Vec<_>>();
            let mut columns = vec![];
            for (column, own) in entry.schema.columns.iter().zip(&entry.columns) {
                let identity = match own.identity.is_some() && like.identity {
                    true => Some(self.identity(&entry, &column.name)?),
                    false => None,
                };
                let default = own.default.as_ref().filter(|_| like.defaults && own.identity.is_none());
                columns.push(SqlColumnDef {
                    name: column.name.clone(),
                    ty: own.ty.clone(),
                    nullable: column.nullable,
                    auto_increment: identity.is_some(),
                    identity_always: own.identity == Some(true),
                    identity: identity.map(|s| SequenceOptions {
                        start: Some(s.start),
                        increment: Some(s.increment),
                        min: Some(Some(s.min)),
                        max: Some(Some(s.max)),
                        cycle: Some(s.cycle),
                        ..Default::default()
                    }),
                    default: default.map(stored).transpose()?,
                    generated: own.generated.as_ref().filter(|_| like.generated).map(stored).transpose()?,
                });
            }
            create.columns.splice(like.at..like.at, columns);
            for constraint in &entry.constraints {
                let (name, kind) = match &constraint.kind {
                    ConstraintKind::Check(sql) if like.constraints => (Some(constraint.name.clone()), AstKind::Check(stored(sql)?)),
                    ConstraintKind::PrimaryKey(columns) if like.indexes => (None, AstKind::PrimaryKey(names(columns))),
                    ConstraintKind::Unique { columns, nulls_not_distinct } if like.indexes => {
                        (None, AstKind::Unique { columns: names(columns), nulls_not_distinct: *nulls_not_distinct })
                    }
                    _ => continue,
                };
                create.constraints.push(TableConstraint { name, kind, flags: constraint.flags });
            }
            let of_constraint = |index: &JsonIndex| entry.constraints.iter().any(|c| full_name(schema, &c.name) == index.name);
            for index in entry.indexes.iter().filter(|i| like.indexes && !of_constraint(i)) {
                let item = |c: usize| match index.expression(c) {
                    Some(e) => IndexItem::Expression(StoredExpr { expr: e.ast.clone(), sql: e.sql.clone() }),
                    None => IndexItem::Column(entry.schema.columns[c].name.clone()),
                };
                let items = IndexTarget::Items(index.columns().into_iter().map(item).collect());
                let (method, target) = match &index.kind {
                    JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. } => (IndexMethod::BTree, items),
                    JsonIndexKind::PathExpression { path_str, .. } => {
                        let column = entry.schema.columns[index.json_col_idx].name.clone();
                        (IndexMethod::BTree, IndexTarget::JsonPathExpr { column, path: path_str.clone() })
                    }
                    JsonIndexKind::Gin => (IndexMethod::Gin, items),
                    JsonIndexKind::Fts => (IndexMethod::Fts, items),
                };
                indexes.push(CreateIndexStmt {
                    name: None,
                    if_not_exists: false,
                    table_name: String::new(),
                    unique: index.unique,
                    method,
                    nulls_not_distinct: index.nulls_not_distinct,
                    target,
                    orders: index.orders.clone(),
                    include: names(&index.include),
                    predicate: index.predicate.as_ref().map(|p| stored(&p.sql)).transpose()?,
                });
            }
        }
        Ok((create, indexes))
    }

    /// Sets the default of a new column, or how it is generated.
    fn add_values(&mut self, id: u32, at: usize, column: &SqlColumnDef) -> Result<()> {
        let entry = self.table_with_id(id)?;
        let given = [column.default.is_some(), column.generated.is_some(), column.auto_increment];
        if given.iter().filter(|g| **g).count() > 1 {
            let (table, name) = (short(entry.name()), &column.name);
            let what = match given {
                [true, true, _] => "both default and generation expression",
                [true, _, _] if column.identity.is_some() => "both default and identity",
                [true, _, _] => "multiple default values",
                _ => "both identity and generation expression",
            };
            return error("42601", format!("{what} specified for column \"{name}\" of table \"{table}\""));
        }
        let mut own = entry.columns[at].clone();
        if column.auto_increment {
            if !column.ty.is_integer() {
                return error("22023", "identity column type must be smallint, integer, or bigint");
            }
            let options = column.identity.clone().unwrap_or_default();
            own.default = Some(nextval(&self.own_sequence(&entry, at, &options)?));
            own.identity = column.identity.is_some().then_some(column.identity_always);
        }
        if let Some(default) = &column.default {
            own.default = Some(self.default_sql(&entry, at, &column.ty, default)?);
        }
        own.generated = column.generated.as_ref().map(|e| self.pin(&e.sql, false)).transpose()?;
        if let Some(e) = &column.generated {
            let cx = self.cx();
            if !Analyzer::new(&cx, vec![]).over_table(&plan_table(&entry), &e.expr, "column generation expressions")?.expr.is_immutable() {
                return error("42P17", "generation expression is not immutable");
            }
        }
        let uses_generated = |sql: &StoredExpr| {
            let generated = |c: &Column| c.generated.is_some();
            entry.schema.columns.iter().zip(&entry.columns).any(|(c, own)| (generated(own) || c.name == column.name) && sql.expr.uses_column(&c.name))
        };
        if column.generated.as_ref().is_some_and(uses_generated) {
            return error("42P17", "cannot use generated column in column generation expression");
        }
        self.change(&entry, |t| t.columns[at] = own)?;
        Ok(())
    }

    /// Checks a default and returns its text, in which the names of sequences are complete.
    fn default_sql(&self, entry: &TableEntry, at: usize, ty: &SqlType, default: &StoredExpr) -> Result<String> {
        let cx = self.cx();
        match Analyzer::new(&cx, vec![]).default_value(&default.expr, &entry.schema.columns[at].name, ty) {
            // Only the type has to be right. A value that is too long fails when it is used.
            Err(e) if e.sqlstate() == "22001" => {}
            checked => drop(checked?),
        }
        let mut tokens = tokenize(&self.pin(&default.sql, false)?)?;
        for i in sequence_literals(&tokens) {
            let Token::String(name) = &tokens[i] else { continue };
            match cx.sequence(&parse_name(name)?) {
                Some(sequence) if is_temporary(&sequence.name) && !entry.temporary => {
                    return Err(DovetailError::unsupported("a temporary sequence as the default of a permanent table"));
                }
                Some(sequence) => tokens[i] = Token::String(written(&sequence.name)),
                None => return no_relation(name),
            }
        }
        Ok(tokens_to_sql(&tokens))
    }

    fn own_sequence(&mut self, entry: &TableEntry, at: usize, options: &SequenceOptions) -> Result<String> {
        let (schema, table) = split_name(entry.name());
        let name = full_name(schema, &self.free_name(schema, table, Some(&entry.schema.columns[at].name), "seq"));
        let mut sequence = self.sequence(name, entry.columns[at].ty.base(), options)?;
        sequence.owner = Some((entry.id, at));
        let name = sequence.name.clone();
        self.catalog.sequences.insert(name.clone(), Arc::new(sequence));
        Ok(name)
    }

    // -----------------------------------------------------------------------------------------
    // Constraints
    // -----------------------------------------------------------------------------------------

    /// The numbers of columns in a key.
    fn key_columns(entry: &TableEntry, names: &[String]) -> Result<Vec<usize>> {
        let mut columns = vec![];
        for name in names {
            let Some(at) = entry.schema.column_index(name) else {
                return error("42703", format!("column \"{name}\" named in key does not exist"));
            };
            if columns.contains(&at) {
                return error("42701", format!("column \"{name}\" appears twice in key constraint"));
            }
            columns.push(at);
        }
        Self::check_key_types(entry, &columns)?;
        Ok(columns)
    }

    fn check_key_types(entry: &TableEntry, columns: &[usize]) -> Result<()> {
        if columns.len() > MAX_KEY_COLUMNS {
            return error("54011", format!("cannot use more than {MAX_KEY_COLUMNS} columns in an index"));
        }
        columns.iter().try_for_each(|c| Self::check_key_type(&entry.columns[*c].ty))
    }

    fn check_key_type(ty: &SqlType) -> Result<()> {
        let item = if let SqlType::Array(item) = ty { item } else { ty };
        match item {
            SqlType::Json => error("42704", format!("data type {ty} has no default operator class for access method \"btree\"")),
            // Equal values may have another number of blanks at the end, so they would be different keys.
            SqlType::Char(None) if item != ty => Err(DovetailError::unsupported("an index on arrays of type character without a length")),
            SqlType::Record | SqlType::Row(_) | SqlType::Void => error("42P16", format!("an index cannot have pseudo-type {ty}")),
            _ => Ok(()),
        }
    }

    fn joined(entry: &TableEntry, columns: &[usize]) -> String {
        columns.iter().map(|c| &entry.schema.columns[*c].name[..]).collect::<Vec<_>>().join("_")
    }

    fn add_constraint(&mut self, entry: &Arc<TableEntry>, constraint: &TableConstraint) -> Result<()> {
        let (schema, table) = split_name(entry.name());
        let flags = constraint.flags;
        let name = |first: &str, second: Option<&str>, label: &str| -> Result<String> {
            let Some(name) = &constraint.name else { return Ok(self.free_name(schema, first, second, label)) };
            if entry.constraints.iter().any(|c| c.name == *name) {
                return error("42710", format!("constraint \"{name}\" for relation \"{table}\" already exists"));
            }
            Ok(name.clone())
        };
        match &constraint.kind {
            AstKind::PrimaryKey(names) => {
                if entry.primary_key().is_some() {
                    return error("42P16", format!("multiple primary keys for table \"{table}\" are not allowed"));
                }
                let columns = Self::key_columns(entry, names)?;
                let name = name(table, None, "pkey")?;
                self.is_taken(&full_name(schema, &name), false)?;
                let full = full_name(schema, &name);
                let mut new = entry.copy();
                new.constraints.insert(0, Constraint { name, kind: ConstraintKind::PrimaryKey(columns.clone()), flags });
                let mut defs = entry.schema.columns.clone();
                let was_nullable = columns.iter().any(|c| std::mem::take(&mut defs[*c].nullable));
                let key = match columns[..] {
                    // The key in storage can never be there twice.
                    [c] if entry.columns[c].ty.is_integer() && !flags.deferrable => Some(c),
                    _ => None,
                };
                if key == entry.key && !was_nullable {
                    self.tx.lock_table(self.db, entry)?;
                    let entry = self.catalog.replace_table(entry, new);
                    if key.is_none() {
                        self.build_indexes(&entry, vec![IndexPlan::unique(full, &columns, false, flags.deferrable)])?;
                    }
                    return Ok(());
                }
                new.key = key;
                new.schema = Arc::new(TableSchema::new(entry.table_id(), entry.name(), defs, key.unwrap_or(0))?);
                if key.is_none() {
                    self.check_not_null(entry, &columns)?;
                    self.tx.lock_table(self.db, entry)?;
                    let entry = self.catalog.replace_table(entry, new);
                    self.build_indexes(&entry, vec![IndexPlan::unique(full, &columns, false, flags.deferrable)])?;
                    return Ok(());
                }
                let indexes = entry.indexes.iter().map(|i| IndexPlan::of(i)).collect();
                match self.rewrite(entry, new, indexes, &[], Some(&|_, _| Ok(()))) {
                    Err(DovetailError::DuplicateKey) => {
                        let index = JsonIndex::new(full, columns[0], JsonIndexKind::ScalarBTree, entry.tree.clone(), true);
                        Err(self.duplicates(entry, &index))
                    }
                    result => result.map(|_| ()),
                }
            }
            AstKind::Unique { columns, nulls_not_distinct } => {
                let columns = Self::key_columns(entry, columns)?;
                let is_same = |c: &Constraint| match &c.kind {
                    ConstraintKind::PrimaryKey(own) => *own == columns,
                    ConstraintKind::Unique { columns: own, nulls_not_distinct: nulls } => *own == columns && nulls == nulls_not_distinct,
                    _ => false,
                };
                // In CREATE TABLE, a second index on the same columns is left out.
                if constraint.name.is_none() && !self.catalog_has_committed(entry) && entry.constraints.iter().any(|c| c.flags == flags && is_same(c)) {
                    return Ok(());
                }
                let name = name(table, Some(&Self::joined(entry, &columns)), "key")?;
                let full = full_name(schema, &name);
                self.is_taken(&full, false)?;
                let plan = IndexPlan::unique(full, &columns, *nulls_not_distinct, flags.deferrable);
                let kind = ConstraintKind::Unique { columns, nulls_not_distinct: *nulls_not_distinct };
                let entry = self.change(entry, |t| t.constraints.push(Constraint { name, kind, flags }))?;
                self.build_indexes(&entry, vec![plan]).map(|_| ())
            }
            AstKind::Check(check) => {
                let used: Vec<_> = entry.schema.columns.iter().filter(|c| check.expr.uses_column(&c.name)).collect();
                let column = if let [one] = used[..] { Some(&one.name[..]) } else { None };
                let name = name(table, column, "check")?;
                let kind = ConstraintKind::Check(self.pin(&check.sql, false)?);
                let entry = self.change(entry, |t| t.constraints.push(Constraint { name: name.clone(), kind, flags }))?;
                if flags.not_valid { Ok(()) } else { self.check_rows(&entry, &[name]) }
            }
            AstKind::ForeignKey { columns, ref_table, ref_columns, on_delete, on_update } => {
                let missing = |name: &str| error("42703", format!("column \"{name}\" referenced in foreign key constraint does not exist"));
                let numbers = |entry: &TableEntry, names: &[String]| {
                    let mut found = vec![];
                    for name in names {
                        match entry.schema.column_index(name) {
                            Some(at) => found.push(at),
                            None => return missing(name),
                        }
                    }
                    Ok(found)
                };
                let cx = self.cx();
                let Some(parent) = cx.find_table(ref_table).cloned() else {
                    self.missing(ref_table, "table", false)?;
                    return no_relation(ref_table);
                };
                if parent.materialized.is_some() {
                    return error("42809", format!("referenced relation \"{}\" is not a table", short(ref_table)));
                }
                let what = "constraints on permanent tables may reference only permanent tables";
                if parent.temporary && !entry.temporary {
                    return error("42P16", what);
                }
                if entry.temporary && !parent.temporary {
                    return error("42P16", "constraints on temporary tables may reference only temporary tables");
                }
                let columns = numbers(entry, columns)?;
                let other = short(parent.name());
                let ref_columns = match ref_columns.is_empty() {
                    false => numbers(&parent, ref_columns)?,
                    true => match parent.primary_key() {
                        Some((own, _)) if own.flags.deferrable => {
                            return error("55000", format!("cannot use a deferrable primary key for referenced table \"{other}\""));
                        }
                        Some((_, key)) => key.to_vec(),
                        None => return error("42704", format!("there is no primary key for referenced table \"{other}\"")),
                    },
                };
                if ref_columns.len() != columns.len() {
                    return error("42830", "number of referencing and referenced columns for foreign key disagree");
                }
                if !is_unique(&parent, &ref_columns) {
                    if parent.indexes.iter().any(|i| i.is_deferrable && same_columns(&i.columns(), &ref_columns)) {
                        return error("55000", format!("cannot use a deferrable unique constraint for referenced table \"{other}\""));
                    }
                    return error("42830", format!("there is no unique constraint matching given keys for referenced table \"{other}\""));
                }
                for c in &columns {
                    use dovetail_sql::ForeignKeyAction::{Cascade, SetDefault, SetNull};
                    if entry.columns[*c].generated.is_some() {
                        if matches!(on_update, Cascade | SetNull | SetDefault) {
                            return error("42601", "invalid ON UPDATE action for foreign key constraint containing generated column");
                        }
                        if matches!(on_delete, SetNull | SetDefault) {
                            return error("42601", "invalid ON DELETE action for foreign key constraint containing generated column");
                        }
                    }
                }
                let name = name(table, Some(&Self::joined(entry, &columns)), "fkey")?;
                let key = ForeignKey { columns, table: parent.id, ref_columns, on_delete: *on_delete, on_update: *on_update };
                let own = Constraint { name: name.clone(), kind: ConstraintKind::ForeignKey(key.clone()), flags };
                let entry = self.change(entry, |t| t.constraints.push(own))?;
                if parent.id != entry.id {
                    self.tx.lock_table(self.db, &parent)?;
                }
                self.check_foreign_key(&entry, &name, &key, !flags.not_valid)
            }
        }
    }

    /// Whether a table existed before this statement.
    fn catalog_has_committed(&self, entry: &TableEntry) -> bool {
        let before = self.tx.catalog.clone().unwrap_or_else(|| self.db.catalog());
        before.table_with_id(entry.id).is_some()
    }

    /// Checks the rows of a table for constraints that are new.
    fn check_rows(&self, entry: &Arc<TableEntry>, names: &[String]) -> Result<()> {
        let cx = self.cx();
        let env = Env::new(&cx, &[]);
        let rules = cx.rules(entry)?;
        let checks: Vec<_> = rules.checks.iter().filter(|(name, _)| names.contains(name)).collect();
        self.each_row(entry, |_, row| check_row(entry, row, &checks, &env))
    }

    /// Fails if one of the columns contains NULL.
    fn check_not_null(&self, entry: &Arc<TableEntry>, columns: &[usize]) -> Result<()> {
        self.each_row(entry, |_, row| match columns.iter().find(|c| row[**c] == Value::Null) {
            Some(c) => Err(contains_null(entry, *c)),
            None => Ok(()),
        })
    }

    /// Checks that a foreign key can be compared, and with `rows` also what is in the table.
    fn check_foreign_key(&self, entry: &Arc<TableEntry>, name: &str, key: &ForeignKey, rows: bool) -> Result<()> {
        let parent = self.table_with_id(key.table)?;
        let column = |entry: &TableEntry, c: usize| quote_name(&entry.schema.columns[c].name);
        let own: Vec<_> = key.columns.iter().map(|c| format!("c.{}", column(entry, *c))).collect();
        let pairs: Vec<_> = own.iter().zip(&key.ref_columns).map(|(c, r)| format!("p.{} = {c}", column(&parent, *r))).collect();
        let not_null: Vec<_> = own.iter().map(|c| format!("{c} IS NOT NULL")).collect();
        let sql = format!(
            "SELECT {} FROM {} c WHERE {} AND NOT EXISTS (SELECT 1 FROM {} p WHERE {}) LIMIT {}",
            own.join(", "),
            written(entry.name()),
            not_null.join(" AND "),
            written(parent.name()),
            pairs.join(" AND "),
            rows as u8
        );
        let rows = match self.query(&sql) {
            Err(e) if e.sqlstate() == "42883" => {
                return error("42804", format!("foreign key constraint \"{name}\" cannot be implemented"));
            }
            rows => rows?,
        };
        let Some(row) = rows.first() else { return Ok(()) };
        let (table, other) = (short(entry.name()), short(parent.name()));
        let message = format!("insert or update on table \"{table}\" violates foreign key constraint \"{name}\"");
        let detail = format!("{} is not present in table \"{other}\".", key_text(entry, &key.columns, row, &self.cx()));
        Err(DovetailError::Violation(Box::new(violation("23503", message, detail, entry, name))))
    }

    /// Checks all foreign keys from and to a table again, because types have changed.
    fn check_foreign_keys_of(&self, id: u32, column: usize) -> Result<()> {
        let entry = self.table_with_id(id)?;
        for (name, key) in entry.foreign_keys().filter(|(_, k)| k.columns.contains(&column)) {
            self.check_foreign_key(&entry, name, key, true)?;
        }
        for (child, at) in self.catalog.references_to(id) {
            if let ConstraintKind::ForeignKey(key) = &child.constraints[at].kind {
                if key.ref_columns.contains(&column) {
                    self.check_foreign_key(&child, &child.constraints[at].name, key, true)?;
                }
            }
        }
        Ok(())
    }

    /// Removes foreign keys that use this unique key of a table, or fails if there are any.
    fn drop_references(&mut self, entry: &TableEntry, columns: &[usize], what: &str, cascade: bool) -> Result<()> {
        // Another unique key on the same columns is as good.
        if is_unique(&*self.table_with_id(entry.id)?, columns) {
            return Ok(());
        }
        let same = |key: &ForeignKey| key.table == entry.id && key.ref_columns.iter().collect::<HashSet<_>>() == columns.iter().collect();
        for (child, _) in self.catalog.references_to(entry.id) {
            let child = self.table_with_id(child.id)?;
            if !child.foreign_keys().any(|(_, k)| same(k)) {
                continue;
            }
            if !cascade {
                return error("2BP01", format!("cannot drop {what} because other objects depend on it"));
            }
            self.change(&child, |t| t.constraints.retain(|c| !matches!(&c.kind, ConstraintKind::ForeignKey(k) if same(k))))?;
        }
        Ok(())
    }

    fn drop_constraint(&mut self, entry: &Arc<TableEntry>, name: &str, if_exists: bool, cascade: bool) -> Result<()> {
        let table = short(entry.name()).to_owned();
        let Some(at) = entry.constraints.iter().position(|c| c.name == name) else {
            let is_not_null = |c: &usize| !entry.schema.columns[*c].nullable && name == format!("{table}_{}_not_null", entry.schema.columns[*c].name);
            if let Some(column) = (0..entry.columns.len()).find(is_not_null) {
                return self.set_nullable(entry, column, true);
            }
            if if_exists {
                self.skip(format_args!("constraint \"{name}\" of relation \"{table}\""));
                return Ok(());
            }
            return error("42704", format!("constraint \"{name}\" of relation \"{table}\" does not exist"));
        };
        let what = format!("constraint {name} on table {table}");
        let index = full_name(split_name(entry.name()).0, name);
        match entry.constraints[at].kind.clone() {
            ConstraintKind::PrimaryKey(columns) => {
                let next = self.next_key(entry)?;
                let defs = entry.schema.columns.clone();
                let schema = Arc::new(TableSchema::new(entry.table_id(), entry.name(), defs, 0)?);
                let new = self.change(entry, |t| {
                    t.constraints.remove(at);
                    t.indexes.retain(|i| i.name != index);
                    t.key = None;
                    t.schema = schema;
                    t.state.next_key.store(next, Ordering::Relaxed);
                })?;
                self.drop_references(&new, &columns, &what, cascade)
            }
            ConstraintKind::Unique { columns, .. } => {
                let new = self.change(entry, |t| {
                    t.constraints.remove(at);
                    t.indexes.retain(|i| i.name != index);
                })?;
                self.drop_references(&new, &columns, &what, cascade)
            }
            _ => self.change(entry, |t| _ = t.constraints.remove(at)).map(|_| ()),
        }
    }

    // -----------------------------------------------------------------------------------------
    // ALTER TABLE
    // -----------------------------------------------------------------------------------------

    fn alter_table(&mut self, entry: Arc<TableEntry>, op: &AlterTableOp) -> Result<()> {
        let table = short(entry.name()).to_owned();
        let is_free = match op {
            AlterTableOp::RenameTable(_) | AlterTableOp::RenameColumn { .. } | AlterTableOp::SetSchema(_) => true,
            AlterTableOp::OwnerTo(_) | AlterTableOp::Nothing { .. } => true,
            _ => entry.materialized.is_none(),
        };
        if !is_free {
            return error("42809", format!("this ALTER action cannot be performed on relation \"{table}\""));
        }
        match op {
            AlterTableOp::AddColumn { column, constraints, if_not_exists } => {
                if entry.schema.column_index(&column.name).is_some() {
                    if *if_not_exists {
                        self.session.notice("42701", format!("column \"{}\" of relation \"{table}\" already exists, skipping", column.name));
                        return Ok(());
                    }
                    return error("42701", format!("column \"{}\" of relation \"{table}\" already exists", column.name));
                }
                self.add_column(&entry, column, constraints)
            }
            AlterTableOp::DropColumn { name, if_exists, cascade } => match entry.schema.column_index(name) {
                Some(at) => self.drop_column(&entry, at, *cascade),
                None if *if_exists => {
                    self.skip(format_args!("column \"{name}\" of relation \"{table}\""));
                    Ok(())
                }
                None => Self::column_of(&entry, name).map(|_| ()),
            },
            AlterTableOp::RenameTable(name) => {
                let new = full_name(split_name(entry.name()).0, name);
                self.is_taken(&new, false)?;
                self.check_type_name(&new)?;
                self.move_table(&entry, &new)
            }
            AlterTableOp::RenameColumn { old_name, new_name } => self.rename_column(&entry, old_name, new_name),
            AlterTableOp::RenameConstraint { old_name, new_name } => {
                let Some(at) = entry.constraints.iter().position(|c| c.name == *old_name) else {
                    return error("42704", format!("constraint \"{old_name}\" for table \"{table}\" does not exist"));
                };
                self.rename_constraint(&entry, at, new_name)
            }
            AlterTableOp::SetDefault { column, default } => {
                let at = Self::column_of(&entry, column)?;
                let own = &entry.columns[at];
                if own.identity.is_some() {
                    return error("42601", format!("column \"{column}\" of relation \"{table}\" is an identity column"));
                }
                if own.generated.is_some() {
                    return error("42601", format!("column \"{column}\" of relation \"{table}\" is a generated column"));
                }
                let default = default.as_ref().map(|d| self.default_sql(&entry, at, &own.ty, d)).transpose()?;
                self.change(&entry, |t| t.columns[at].default = default).map(|_| ())
            }
            AlterTableOp::SetNullable { column, nullable } => {
                let at = Self::column_of(&entry, column)?;
                self.set_nullable(&entry, at, *nullable)
            }
            AlterTableOp::SetType { column, ty, using } => {
                let at = Self::column_of(&entry, column)?;
                self.set_type(&entry, at, &self.known(ty)?, using.as_ref())
            }
            AlterTableOp::AddConstraint(constraint) => self.add_constraint(&entry, constraint),
            AlterTableOp::ValidateConstraint(name) => {
                let Some(at) = entry.constraints.iter().position(|c| c.name == *name) else {
                    return error("42704", format!("constraint \"{name}\" of relation \"{table}\" does not exist"));
                };
                match &entry.constraints[at].kind {
                    _ if !entry.constraints[at].flags.not_valid => {}
                    ConstraintKind::Check(_) => self.check_rows(&entry, &[name.clone()])?,
                    ConstraintKind::ForeignKey(key) => {
                        self.tx.lock_table(self.db, &*self.table_with_id(key.table)?)?;
                        self.check_foreign_key(&entry, name, key, true)?;
                    }
                    _ => {}
                }
                if matches!(entry.constraints[at].kind, ConstraintKind::PrimaryKey(_) | ConstraintKind::Unique { .. }) {
                    let what = "is not a foreign key, check, or not-null constraint";
                    return error("42809", format!("constraint \"{name}\" of relation \"{table}\" {what}"));
                }
                self.change(&entry, |t| t.constraints[at].flags.not_valid = false).map(|_| ())
            }
            AlterTableOp::AlterConstraint { name, flags } => {
                let Some(at) = entry.constraints.iter().position(|c| c.name == *name) else {
                    return error("42704", format!("constraint \"{name}\" of relation \"{table}\" does not exist"));
                };
                if !matches!(entry.constraints[at].kind, ConstraintKind::ForeignKey(_)) {
                    return error("42809", format!("constraint \"{name}\" of relation \"{table}\" is not a foreign key constraint"));
                }
                self.change(&entry, |t| {
                    let own = &mut t.constraints[at].flags;
                    (own.deferrable, own.deferred) = (flags.deferrable, flags.deferred);
                }).map(|_| ())
            }
            AlterTableOp::SetTrigger { which, firing } => self.set_trigger(&entry, which, *firing),
            AlterTableOp::DropConstraint { name, if_exists, cascade } => self.drop_constraint(&entry, name, *if_exists, *cascade),
            AlterTableOp::AddIdentity { column, always, options } => {
                let at = Self::column_of(&entry, column)?;
                let own = &entry.columns[at];
                let name = format!("column \"{column}\" of relation \"{table}\"");
                if !own.ty.is_integer() {
                    return error("22023", "identity column type must be smallint, integer, or bigint");
                }
                if entry.schema.columns[at].nullable {
                    return error("55000", format!("{name} must be declared NOT NULL before identity can be added"));
                }
                if own.identity.is_some() {
                    return error("55000", format!("{name} is already an identity column"));
                }
                if own.default.is_some() || own.generated.is_some() {
                    return error("55000", format!("{name} already has a default value"));
                }
                let sequence = self.own_sequence(&entry, at, options)?;
                let set = |t: &mut TableEntry| {
                    t.columns[at].default = Some(nextval(&sequence));
                    t.columns[at].identity = Some(*always);
                };
                self.change(&entry, set).map(|_| ())
            }
            AlterTableOp::SetIdentity { column, always, options } => {
                let sequence = self.identity(&entry, column)?;
                let at = Self::column_of(&entry, column)?;
                if let Some(always) = always {
                    self.change(&entry, |t| t.columns[at].identity = Some(*always))?;
                }
                self.set_sequence(&sequence, options)
            }
            AlterTableOp::DropIdentity { column, if_exists } => {
                let at = Self::column_of(&entry, column)?;
                if entry.columns[at].identity.is_none() && *if_exists {
                    let message = format!("column \"{column}\" of relation \"{table}\" is not an identity column, skipping");
                    self.session.notice("00000", message);
                    return Ok(());
                }
                let sequence = self.identity(&entry, column)?;
                let clear = |t: &mut TableEntry| (t.columns[at].default, t.columns[at].identity) = (None, None);
                self.change(&entry, clear)?;
                self.catalog.sequences.remove(&sequence.name);
                Ok(())
            }
            AlterTableOp::SetSchema(schema) => {
                if schema != "public" && !self.catalog.schemas.contains_key(schema) {
                    return error("3F000", format!("schema \"{schema}\" does not exist"));
                }
                if entry.temporary {
                    return error("0A000", "cannot move objects into or out of temporary schemas");
                }
                let new = full_name(schema, &table);
                if new == entry.name() {
                    return Ok(());
                }
                self.is_taken(&new, false)?;
                self.check_type_name(&new)?;
                self.move_table(&entry, &new)
            }
            AlterTableOp::OwnerTo(role) => match role {
                role if *role == self.session.user || role.eq_ignore_ascii_case("current_user") || role.eq_ignore_ascii_case("session_user") => Ok(()),
                role => error("42704", format!("role \"{role}\" does not exist")),
            },
            AlterTableOp::Nothing { column: Some(column) } => Self::column_of(&entry, column).map(|_| ()),
            AlterTableOp::Nothing { column: None } => Ok(()),
        }
    }

    fn identity(&self, entry: &TableEntry, column: &str) -> Result<Arc<Sequence>> {
        let at = Self::column_of(entry, column)?;
        let own = self.catalog.sequences.values().find(|s| s.owner == Some((entry.id, at)));
        match own.filter(|_| entry.columns[at].identity.is_some()) {
            Some(sequence) => Ok(sequence.clone()),
            None => error("55000", format!("column \"{column}\" of relation \"{}\" is not an identity column", short(entry.name()))),
        }
    }

    fn add_column(&mut self, entry: &Arc<TableEntry>, column: &SqlColumnDef, constraints: &[TableConstraint]) -> Result<()> {
        let column = &SqlColumnDef { ty: self.known(&column.ty)?, ..column.clone() };
        check_column(column)?;
        if entry.columns.len() >= MAX_COLUMNS {
            return error("54011", format!("tables can have at most {MAX_COLUMNS} columns"));
        }
        self.pin_views(entry.oid())?;
        let at = entry.columns.len();
        let mut new = entry.copy();
        let mut defs = entry.schema.columns.clone();
        // The rows do not have a value yet when the table is made.
        defs.push(ColumnDef::new(&column.name, column.ty.storage(), true));
        new.columns.push(Column::new(column.ty.clone()));
        new.schema = Arc::new(TableSchema::new(entry.table_id(), entry.name(), defs, entry.key.unwrap_or(0))?);
        self.tx.lock_table(self.db, entry)?;
        self.catalog.replace_table(entry, new);
        self.add_values(entry.id, at, column)?;

        let changed = self.table_with_id(entry.id)?;
        let mut new = changed.copy();
        let mut defs = changed.schema.columns.clone();
        defs[at].nullable = column.nullable;
        new.schema = Arc::new(TableSchema::new(changed.table_id(), changed.name(), defs, changed.key.unwrap_or(0))?);
        let own = changed.columns[at].clone();
        let cx = self.cx();
        let value = match (&own.generated, &own.default) {
            (Some(sql), _) => Some(Analyzer::new(&cx, vec![]).generated_value(&plan_table(&changed), &parse_expr_sql(sql)?, at)?),
            (_, Some(sql)) => Some(Analyzer::new(&cx, vec![]).default_value(&parse_expr_sql(sql)?, &column.name, &own.ty)?),
            _ => None,
        };
        // `old` has the storage and the columns before.
        let old = entry.clone();
        let indexes = entry.indexes.iter().map(|i| IndexPlan::of(i)).collect();
        let add = move |row: &mut Row, env: &Env| {
            row.push(Value::Null);
            if let Some(value) = &value {
                row[at] = eval_owned(value, &Scope::new(row, None), env)?;
            }
            Ok(())
        };
        self.rewrite(&old, new, indexes, &[], Some(&add))?;
        for constraint in constraints {
            let entry = self.table_with_id(entry.id)?;
            self.add_constraint(&entry, constraint)?;
        }
        Ok(())
    }

    fn drop_column(&mut self, entry: &Arc<TableEntry>, at: usize, cascade: bool) -> Result<()> {
        let name = entry.schema.columns[at].name.clone();
        if entry.columns.len() == 1 {
            return Err(DovetailError::unsupported("a table without columns"));
        }
        let what = format!("column {name} of table {}", short(entry.name()));
        let depends = || error("2BP01", format!("cannot drop {what} because other objects depend on it"));
        self.pin_views(entry.oid())?;
        for used in self.views_using(entry.name()) {
            if used.notes.columns.values().any(|c| *c == (entry.oid(), at)) {
                if !cascade {
                    return depends();
                }
                self.drop_view_if_there(&used.view.name)?;
            }
        }
        let uses = |sql: &str| parse_expr_sql(sql).is_ok_and(|e| e.uses_column(&name));
        let generated: Vec<String> = (0..entry.columns.len())
            .filter(|c| *c != at && entry.columns[*c].generated.as_deref().is_some_and(uses))
            .map(|c| entry.schema.columns[c].name.clone())
            .collect();
        if !generated.is_empty() {
            if !cascade {
                return depends();
            }
            for column in generated {
                let entry = self.table_with_id(entry.id)?;
                let c = Self::column_of(&entry, &column)?;
                self.drop_column(&entry, c, true)?;
            }
            let entry = self.table_with_id(entry.id)?;
            let at = Self::column_of(&entry, &name)?;
            return self.drop_column(&entry, at, true);
        }
        // Constraints and indexes on the column go with it.
        let involved: Vec<String> = entry.constraints.iter().filter(|c| match &c.kind {
            ConstraintKind::PrimaryKey(columns) | ConstraintKind::Unique { columns, .. } => columns.contains(&at),
            ConstraintKind::Check(sql) => uses(sql),
            ConstraintKind::ForeignKey(key) => key.columns.contains(&at) || (key.table == entry.id && key.ref_columns.contains(&at)),
        }).map(|c| c.name.clone()).collect();
        for constraint in involved {
            let entry = self.table_with_id(entry.id)?;
            // One foreign key may have gone with the key that it refers to.
            match self.drop_constraint(&entry, &constraint, true, cascade) {
                Err(e) if e.sqlstate() == "2BP01" => return depends(),
                result => result?,
            }
        }
        let entry = self.table_with_id(entry.id)?;
        let is_gone = |i: &JsonIndex| {
            let has_column = i.columns().contains(&at) || i.include.contains(&at);
            has_column || i.predicate.as_ref().is_some_and(|p| uses(&p.sql)) || i.expressions.iter().any(|e| uses(&e.sql))
        };
        let unique: Vec<Vec<usize>> = entry.indexes.iter().filter(|i| i.unique && is_gone(i)).map(|i| i.columns()).collect();
        let entry = self.change(&entry, |t| t.indexes.retain(|i| !is_gone(i)))?;
        for columns in unique {
            self.drop_references(&entry, &columns, &what, cascade)?;
        }
        let owned: Vec<_> = self.catalog.sequences.values().filter(|s| s.owner == Some((entry.id, at))).map(|s| s.name.clone()).collect();
        for sequence in owned {
            self.drop_sequence(&sequence, cascade, Some((entry.id, at)))?;
        }

        let entry = self.table_with_id(entry.id)?;
        let moved = |c: usize| if c > at && c < EXPRESSION { c - 1 } else { c };
        let mut new = entry.copy();
        let mut defs = entry.schema.columns.clone();
        defs.remove(at);
        new.columns.remove(at);
        new.key = entry.key.map(moved);
        for constraint in &mut new.constraints {
            match &mut constraint.kind {
                ConstraintKind::PrimaryKey(columns) | ConstraintKind::Unique { columns, .. } => columns.iter_mut().for_each(|c| *c = moved(*c)),
                ConstraintKind::ForeignKey(key) => {
                    key.columns.iter_mut().for_each(|c| *c = moved(*c));
                    if key.table == entry.id {
                        key.ref_columns.iter_mut().for_each(|c| *c = moved(*c));
                    }
                }
                ConstraintKind::Check(_) => {}
            }
        }
        new.schema = Arc::new(TableSchema::new(entry.table_id(), entry.name(), defs, new.key.unwrap_or(0))?);
        let indexes = entry.indexes.iter().map(|i| {
            let mut plan = IndexPlan::of(i);
            plan.columns.iter_mut().chain(&mut plan.include).for_each(|c| *c = moved(*c));
            if let JsonIndexKind::CompositeBTree { col_indices } = &mut plan.kind {
                col_indices.clone_from(&plan.columns);
            }
            plan
        }).collect();
        self.rewrite(&entry, new, indexes, &[], Some(&|row, _| {
            row.remove(at);
            Ok(())
        }))?;
        for (child, _) in self.catalog.references_to(entry.id) {
            let child = self.table_with_id(child.id)?;
            if child.id == entry.id {
                continue;
            }
            let is_affected = |k: &ForeignKey| k.table == entry.id && k.ref_columns.iter().any(|c| *c > at);
            if child.foreign_keys().any(|(_, k)| is_affected(k)) {
                self.change(&child, |t| {
                    for c in &mut t.constraints {
                        if let ConstraintKind::ForeignKey(key) = &mut c.kind {
                            if key.table == entry.id {
                                key.ref_columns.iter_mut().for_each(|c| *c = moved(*c));
                            }
                        }
                    }
                })?;
            }
        }
        for sequence in self.catalog.sequences.values_mut() {
            if let Some((id, column)) = sequence.owner.filter(|(id, column)| *id == entry.id && *column > at) {
                let mut new = (**sequence).clone();
                new.owner = Some((id, column - 1));
                *sequence = Arc::new(new);
            }
        }
        let number = |c: i64| if c > at as i64 + 1 { c - 1 } else { c };
        let comments = std::mem::take(&mut self.catalog.comments);
        let kept = comments.into_iter().filter(|((oid, c), _)| *oid != entry.oid() || *c != at as i64 + 1);
        self.catalog.comments = kept.map(|((oid, c), text)| ((oid, if oid == entry.oid() { number(c) } else { c }), text)).collect();
        self.check_triggers(entry.id, &what)
    }

    /// Fails if a trigger of a table uses something that is gone.
    fn check_triggers(&self, id: u32, what: &str) -> Result<()> {
        let entry = self.table_with_id(id)?;
        for trigger in self.catalog.triggers.values().filter(|t| t.table == id) {
            if crate::write::check_trigger(&entry, trigger).is_err() {
                return error("2BP01", format!("cannot change {what} because trigger {} on table {} depends on it", trigger.name, short(entry.name())));
            }
        }
        Ok(())
    }

    fn set_nullable(&mut self, entry: &Arc<TableEntry>, at: usize, nullable: bool) -> Result<()> {
        let name = &entry.schema.columns[at].name;
        if entry.schema.columns[at].nullable == nullable {
            return Ok(());
        }
        if nullable {
            if entry.primary_key().is_some_and(|(_, columns)| columns.contains(&at)) {
                return error("42P16", format!("column \"{name}\" is in a primary key"));
            }
            if entry.columns[at].identity.is_some() {
                return error("42601", format!("column \"{name}\" of relation \"{}\" is an identity column", short(entry.name())));
            }
        } else {
            self.tx.lock_table(self.db, entry)?;
            self.check_not_null(entry, &[at])?;
        }
        let mut defs = entry.schema.columns.clone();
        defs[at].nullable = nullable;
        let schema = Arc::new(TableSchema::new(entry.table_id(), entry.name(), defs, entry.key.unwrap_or(0))?);
        self.change(entry, |t| t.schema = schema).map(|_| ())
    }

    fn set_type(&mut self, entry: &Arc<TableEntry>, at: usize, ty: &SqlType, using: Option<&Ast>) -> Result<()> {
        let name = entry.schema.columns[at].name.clone();
        let old_type = entry.columns[at].ty.clone();
        if old_type == *ty && using.is_none() {
            return Ok(());
        }
        check_type(&name, ty)?;
        self.pin_views(entry.oid())?;
        if self.views_using(entry.name()).iter().any(|u| u.notes.columns.values().any(|c| *c == (entry.oid(), at))) {
            return error("0A000", "cannot alter type of a column used by a view or rule");
        }
        let mut triggers = self.catalog.triggers.values().filter(|t| t.table == entry.id);
        if triggers.any(|t| crate::write::is_in_definition(entry, t, at)) {
            return error("0A000", "cannot alter type of a column used in a trigger definition");
        }
        let uses = |sql: &str| parse_expr_sql(sql).is_ok_and(|e| e.uses_column(&name));
        if entry.columns.iter().any(|c| c.generated.as_deref().is_some_and(uses)) {
            return error("0A000", "cannot alter type of a column used by a generated column");
        }
        let own = &entry.columns[at];
        if own.generated.is_some() && using.is_some() {
            return error("42611", "cannot specify USING when altering type of generated column");
        }
        if own.identity.is_some() && !ty.is_integer() {
            return error("22023", "identity column type must be smallint, integer, or bigint");
        }
        let mut new = entry.copy();
        let mut defs = entry.schema.columns.clone();
        defs[at] = ColumnDef::new(&name, ty.storage(), defs[at].nullable);
        new.columns[at].ty = ty.clone();
        let is_key = matches!(entry.primary_key(), Some((_, [c])) if *c == at);
        let key_index = entry.primary_key().map(|(c, _)| full_name(split_name(entry.name()).0, &c.name));
        let mut indexes: Vec<IndexPlan> = entry.indexes.iter().map(|i| IndexPlan::of(i)).collect();
        let is_deferrable = entry.primary_key().is_some_and(|(c, _)| c.flags.deferrable);
        if is_key && !is_deferrable {
            // Only integers are keys in storage.
            new.key = ty.is_integer().then_some(at);
            indexes.retain(|i| Some(&i.name) != key_index.as_ref());
            if new.key.is_none() {
                indexes.insert(0, IndexPlan::unique(key_index.unwrap_or_default(), &[at], false, false));
            }
        }
        for index in entry.indexes.iter().filter(|i| i.columns().contains(&at)) {
            match index.kind {
                JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. } => Self::check_key_types(&with_type(entry, at, ty)?, &[at])?,
                _ => return error("0A000", format!("index \"{}\" does not fit type {ty}", short(&index.name))),
            }
        }
        new.schema = Arc::new(TableSchema::new(entry.table_id(), entry.name(), defs, new.key.unwrap_or(0))?);

        let cx = self.cx();
        let table = plan_table(entry);
        let analyzer = Analyzer::new(&cx, vec![]);
        let column = Ast::Column { table: None, name: name.clone(), at: dovetail_sql::At::NOWHERE };
        let generated = own.generated.as_deref().map(parse_expr_sql).transpose()?;
        let source = using.or(generated.as_ref()).unwrap_or(&column);
        let typed = analyzer.over_table(&table, source, "transform expressions")?;
        let kind = cast_kind(&typed.ty, ty).filter(|k| *k <= CastKind::Assignment);
        let Some(kind) = kind else {
            let what = if using.is_some() { "result of USING clause for column" } else { "column" };
            let message = format!("{what} \"{name}\" cannot be cast automatically to type {ty}");
            let hint = match using {
                Some(_) => "You might need to add an explicit cast.".into(),
                None if generated.is_some() => return error("42804", message),
                None => format!("You might need to specify \"USING {}::{ty}\".", quote_ident(&name)),
            };
            return Err(DovetailError::Hinted { code: "42804", message, hint });
        };
        let value: Expr = analyzer.cast(typed, ty, kind)?;
        if let Some(sql) = &own.default {
            if analyzer.default_value(&parse_expr_sql(sql)?, &name, ty).is_err() {
                return error("42804", format!("default for column \"{name}\" cannot be cast automatically to type {ty}"));
            }
        }
        let checks: Vec<String> = entry.constraints.iter().filter(|c| matches!(&c.kind, ConstraintKind::Check(sql) if uses(sql))).map(|c| c.name.clone()).collect();
        let convert = move |row: &mut Row, env: &Env| {
            row[at] = eval_owned(&value, &Scope::new(row, None), env)?;
            Ok(())
        };
        match self.rewrite(entry, new, indexes, &checks, Some(&convert)) {
            Err(DovetailError::DuplicateKey) => {
                let name = entry.primary_key().map_or("", |(c, _)| &c.name);
                return error("23505", format!("could not create unique index \"{name}\""));
            }
            result => result?,
        };
        self.check_foreign_keys_of(entry.id, at)?;
        self.check_triggers(entry.id, &format!("the type of column {name}"))
    }

    fn rename_column(&mut self, entry: &Arc<TableEntry>, old: &str, new: &str) -> Result<()> {
        let Some(at) = entry.schema.column_index(old) else {
            return error("42703", format!("column \"{old}\" does not exist"));
        };
        let table = short(entry.name()).to_owned();
        if entry.schema.column_index(new).is_some() {
            return error("42701", format!("column \"{new}\" of relation \"{table}\" already exists"));
        }
        check_column_name(new)?;
        self.pin_views(entry.oid())?;
        let views = self.views_using(entry.name());
        let mut defs = entry.schema.columns.clone();
        defs[at].name = new.to_owned();
        let mut copy = entry.copy();
        copy.schema = Arc::new(TableSchema::new(entry.table_id(), entry.name(), defs, entry.key.unwrap_or(0))?);
        for constraint in &mut copy.constraints {
            if let ConstraintKind::Check(sql) = &mut constraint.kind {
                *sql = rename_column_in_expr(sql, old, new)?;
            }
        }
        for column in &mut copy.columns {
            if let Some(sql) = &mut column.generated {
                *sql = rename_column_in_expr(sql, old, new)?;
            }
        }
        for index in &mut copy.indexes {
            if index.predicate.is_none() && index.expressions.is_empty() {
                continue;
            }
            let mut renamed = index.renamed(&index.name);
            if let Some(predicate) = &index.predicate {
                let sql = rename_column_in_expr(&predicate.sql, old, new)?;
                renamed.predicate = Some(Predicate::new(sql, &copy.schema, &copy.columns, &self.db.json_dict, &self.catalog.types)?);
            }
            let rename = |e: &KeyExpression| {
                KeyExpression::new(rename_column_in_expr(&e.sql, old, new)?, &copy.schema, &copy.columns, &self.db.json_dict, &self.catalog.types)
            };
            renamed.expressions = Arc::new(index.expressions.iter().map(rename).collect::<Result<_>>()?);
            *index = Arc::new(renamed);
        }
        self.tx.lock_table(self.db, entry)?;
        self.catalog.replace_table(entry, copy);
        for used in views {
            let mut edits = vec![];
            for (place, _) in used.notes.columns.iter().filter(|(_, c)| **c == (entry.oid(), at)) {
                let mut tokens = vec![name_token(new)];
                if used.notes.names.contains(place) {
                    tokens.extend([Token::Ident("AS".into()), Token::Quoted(old.to_owned())]);
                }
                edits.push(Edit { at: *place, len: 1, tokens });
            }
            self.edit_view(&used.view, edits)?;
        }
        // NEW.column and OLD.column in its triggers.
        let own: Vec<_> = self.catalog.triggers.iter().filter(|(_, t)| t.table == entry.id).map(|(k, t)| (k.clone(), t.clone())).collect();
        for (key, trigger) in own {
            let mut changed = (*trigger).clone();
            changed.columns.iter_mut().filter(|c| *c == old).for_each(|c| *c = new.to_owned());
            for body in changed.bodies.iter_mut().chain(&mut changed.condition) {
                let mut tokens = tokenize(body)?;
                for i in 2..tokens.len() {
                    let is_row = matches!(&tokens[i - 2], Token::Ident(r) if r.eq_ignore_ascii_case("new") || r.eq_ignore_ascii_case("old"));
                    let is_column = matches!(&tokens[i], Token::Ident(c) | Token::Quoted(c) if c == old);
                    if is_row && tokens[i - 1] == Token::Dot && is_column {
                        tokens[i] = name_token(new);
                    }
                }
                *body = tokens_to_sql(&tokens).trim().to_owned();
            }
            self.catalog.triggers.insert(key, Arc::new(changed));
        }
        Ok(())
    }

    fn rename_constraint(&mut self, entry: &Arc<TableEntry>, at: usize, new: &str) -> Result<()> {
        let constraint = &entry.constraints[at];
        if entry.constraints.iter().any(|c| c.name == new) {
            return error("42710", format!("constraint \"{new}\" for relation \"{}\" already exists", short(entry.name())));
        }
        let schema = split_name(entry.name()).0;
        let (old_index, new_index) = (full_name(schema, &constraint.name), full_name(schema, new));
        if let ConstraintKind::PrimaryKey(_) | ConstraintKind::Unique { .. } = constraint.kind {
            self.is_taken(&new_index, false)?;
        }
        self.change(entry, |t| {
            t.constraints[at].name = new.to_owned();
            for index in t.indexes.iter_mut().filter(|i| i.name == old_index) {
                *index = Arc::new(index.renamed(&new_index));
            }
        }).map(|_| ())
    }

    /// Gives a table another name or schema.
    fn move_table(&mut self, entry: &Arc<TableEntry>, new: &str) -> Result<()> {
        let views = self.views_using(entry.name());
        let (from, to) = (split_name(entry.name()).0.to_owned(), split_name(new).0.to_owned());
        let mut copy = entry.with_schema(entry.table_id(), new, entry.schema.columns.clone())?;
        if from != to {
            for index in &mut copy.indexes {
                let name = full_name(&to, short(&index.name));
                self.is_taken(&name, false)?;
                *index = Arc::new(index.renamed(&name));
            }
        }
        self.tx.lock_table(self.db, entry)?;
        self.catalog.replace_table(entry, copy);
        if from != to {
            let owned: Vec<_> = self.catalog.sequences.values().filter(|s| s.owner.is_some_and(|o| o.0 == entry.id)).cloned().collect();
            for sequence in owned {
                let name = full_name(&to, short(&sequence.name));
                self.is_taken(&name, false)?;
                self.move_sequence(&sequence, &name)?;
            }
        }
        self.rename_in_views(views, entry.name(), new)
    }

    // -----------------------------------------------------------------------------------------
    // DROP TABLE, TRUNCATE
    // -----------------------------------------------------------------------------------------

    fn drop_tables(&mut self, names: &[String], if_exists: bool, cascade: bool) -> Result<()> {
        let mut entries: Vec<Arc<TableEntry>> = vec![];
        for name in names {
            match self.cx().find_table(name) {
                Some(entry) if entries.iter().any(|e| e.id == entry.id) => {}
                Some(entry) => entries.push(entry.clone()),
                None => self.missing(name, "table", if_exists)?,
            }
        }
        let ids: Vec<u32> = entries.iter().map(|e| e.id).collect();
        for entry in &entries {
            self.tx.lock_table(self.db, entry)?;
            self.check_unused(entry, "DROP TABLE")?;
            let kind = if entry.materialized.is_some() { "materialized view" } else { "table" };
            let depends = || error("2BP01", format!("cannot drop {kind} {} because other objects depend on it", short(entry.name())));
            for (child, _) in self.catalog.references_to(entry.id) {
                if ids.contains(&child.id) {
                    continue;
                }
                if !cascade {
                    return depends();
                }
                let child = self.table_with_id(child.id)?;
                self.change(&child, |t| t.constraints.retain(|c| !matches!(&c.kind, ConstraintKind::ForeignKey(k) if k.table == entry.id)))?;
            }
            for used in self.views_using(entry.name()) {
                if ids.contains(&used.view.id) {
                    continue;
                }
                if !cascade {
                    return depends();
                }
                self.drop_view_if_there(&used.view.name)?;
            }
        }
        for id in ids {
            // What depends on it can have been a materialized view that is in the list too.
            let Some(entry) = self.catalog.table_with_id(id).cloned() else { continue };
            let owned: Vec<_> = self.catalog.sequences.values().filter(|s| s.owner.is_some_and(|o| o.0 == id)).map(|s| s.name.clone()).collect();
            self.catalog.remove_table(&entry);
            for sequence in owned {
                self.drop_sequence(&sequence, cascade, None)?;
            }
        }
        Ok(())
    }

    fn truncate(&mut self, names: &[String], restart_identity: bool, cascade: bool) -> Result<()> {
        let mut entries: Vec<Arc<TableEntry>> = vec![];
        for name in names {
            let entry = match self.cx().table(name) {
                Err(e) if matches!(e.sqlstate(), "55000" | "42809") => return error("42809", format!("\"{}\" is not a table", split_name(name).1)),
                found => found?.clone(),
            };
            if !entries.iter().any(|e| e.id == entry.id) {
                entries.push(entry);
            }
        }
        let mut i = 0;
        while i < entries.len() {
            for (child, _) in self.catalog.references_to(entries[i].id) {
                if entries.iter().any(|e| e.id == child.id) {
                    continue;
                }
                if !cascade {
                    return error("0A000", "cannot truncate a table referenced in a foreign key constraint");
                }
                entries.push(child);
            }
            i += 1;
        }
        for entry in entries {
            self.check_unused(&entry, "TRUNCATE")?;
            let indexes = entry.indexes.iter().map(|i| IndexPlan::of(i)).collect();
            self.rewrite(&entry, entry.copy(), indexes, &[], None)?;
            if restart_identity {
                let owned: Vec<_> = self.catalog.sequences.values().filter(|s| s.owner.is_some_and(|o| o.0 == entry.id)).cloned().collect();
                for sequence in owned {
                    self.set_sequence(&sequence, &SequenceOptions { restart: Some(None), ..Default::default() })?;
                }
            }
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Indexes
    // -----------------------------------------------------------------------------------------

    fn create_index(&mut self, create: &CreateIndexStmt) -> Result<()> {
        let cx = self.cx();
        let Some(entry) = cx.find_table(&create.table_name).cloned() else {
            if let Some(view) = cx.resolve(&create.table_name, &|n| self.catalog.views.contains_key(n)) {
                return error("42809", format!("cannot create index on relation \"{}\"", short(&view)));
            }
            return cx.stored(&create.table_name).map(|_| ());
        };
        self.check_unused(&entry, "CREATE INDEX")?;
        let schema = split_name(entry.name()).0.to_owned();
        let column = |name: &String| match entry.schema.column_index(name) {
            Some(at) => Ok(at),
            None => error("42703", format!("column \"{name}\" does not exist")),
        };
        let too_long = |sql: &str| match sql.len() > MAX_EXPRESSION {
            true => error("54000", format!("an expression of an index can have at most {MAX_EXPRESSION} bytes")),
            false => Ok(()),
        };
        let compile = |sql: String| {
            too_long(&sql)?;
            let expression = KeyExpression::new(self.pin(&sql, false)?, &entry.schema, &entry.columns, &self.db.json_dict, &self.catalog.types)?;
            expression.check_immutable()?;
            Self::check_key_type(&expression.ty)?;
            Ok::<_, DovetailError>(expression)
        };
        let (mut columns, mut path, mut expressions) = (vec![], None, vec![]);
        match &create.target {
            IndexTarget::Items(items) => {
                for item in items {
                    columns.push(match item {
                        IndexItem::Column(name) => column(name)?,
                        IndexItem::Expression(e) => {
                            expressions.push(compile(e.sql.clone())?);
                            EXPRESSION + expressions.len() - 1
                        }
                    });
                }
            }
            IndexTarget::JsonPathExpr { column: name, path: own } => {
                let at = column(name)?;
                if entry.columns[at].ty == SqlType::Json {
                    expressions.push(compile(crate::definitions::json_path(&quote_name(name), own))?);
                    columns.push(EXPRESSION);
                } else {
                    path = Some(own);
                    columns.push(at);
                }
            }
        }
        let include = create.include.iter().map(column).collect::<Result<Vec<_>>>()?;
        if columns.len() + include.len() > MAX_KEY_COLUMNS {
            return error("54011", format!("cannot use more than {MAX_KEY_COLUMNS} columns in an index"));
        }
        let name = match &create.name {
            Some(name) if name.contains('.') => return error("42601", format!("syntax error at or near \".\" in \"{name}\"")),
            Some(name) => full_name(&schema, name),
            None => {
                let names = columns.iter().chain(&include).map(|c| match c.checked_sub(EXPRESSION) {
                    Some(i) => expressions[i].name(),
                    None if path.is_some() && *c == columns[0] => "expr",
                    None => &entry.schema.columns[*c].name[..],
                });
                let what = different_names(names).join("_");
                full_name(&schema, &self.free_name(&schema, short(entry.name()), Some(&what), "idx"))
            }
        };
        if self.is_taken(&name, create.if_not_exists)? {
            return Ok(());
        }
        let ty = columns[0].checked_sub(EXPRESSION).map_or_else(|| &entry.columns[columns[0]].ty, |i| &expressions[i].ty);
        let no_class = |method: &str| error("42704", format!("data type {ty} has no default operator class for access method \"{method}\""));
        if create.method == IndexMethod::Hash {
            let no = |what: &str| error("0A000", format!("access method \"hash\" does not support {what}"));
            if create.unique {
                return no("unique indexes");
            }
            if !include.is_empty() {
                return no("included columns");
            }
            if columns.len() > 1 {
                return no("multicolumn indexes");
            }
        }
        let kind = match create.method {
            IndexMethod::BTree | IndexMethod::Hash => match path {
                Some(path) if matches!(ty, SqlType::Jsonb) => JsonIndexKind::PathExpression {
                    compiled_path: compile_or_intern_json_path(path, &self.db.json_dict),
                    path_str: path.clone(),
                },
                Some(_) => return Err(DovetailError::unsupported("an index on an expression over anything but jsonb")),
                None => {
                    let own: Vec<usize> = columns.iter().copied().filter(|c| *c < EXPRESSION).collect();
                    Self::check_key_types(&entry, &own)?;
                    btree_kind(&columns, create.nulls_not_distinct)
                }
            },
            IndexMethod::Gin | IndexMethod::Fts => {
                let method = if create.method == IndexMethod::Gin { "gin" } else { "fts" };
                if create.unique {
                    return error("0A000", format!("access method \"{method}\" does not support unique indexes"));
                }
                if !include.is_empty() {
                    return error("0A000", format!("access method \"{method}\" does not support included columns"));
                }
                let is_search = create.method == IndexMethod::Gin && *ty == SqlType::TsVector;
                if columns.len() > 1 || !expressions.is_empty() && !is_search || path.is_some() || create.predicate.is_some() {
                    return Err(DovetailError::unsupported(format!("a {method} index on more than one whole column")));
                }
                match (create.method, ty.base()) {
                    (IndexMethod::Gin, SqlType::Jsonb | SqlType::TsVector) => JsonIndexKind::Gin,
                    (IndexMethod::Gin, SqlType::Array(_)) => return Err(DovetailError::unsupported("a gin index on an array")),
                    (IndexMethod::Fts, SqlType::Text | SqlType::Varchar(_)) => JsonIndexKind::Fts,
                    _ => return no_class(method),
                }
            }
        };
        let predicate = create.predicate.as_ref().map(|p| self.pin(&p.sql, false)).transpose()?;
        if let Some(sql) = &predicate {
            too_long(sql)?;
            Predicate::new(sql.clone(), &entry.schema, &entry.columns, &self.db.json_dict, &self.catalog.types)?.check_immutable()?;
        }
        let expressions = expressions.into_iter().map(|e| e.sql).collect();
        let (unique, nulls_not_distinct) = (create.unique, create.unique && create.nulls_not_distinct);
        let plan = IndexPlan { name, columns, kind, unique, nulls_not_distinct, is_deferrable: false, predicate, expressions, include, orders: create.orders.clone() };
        self.build_indexes(&entry, vec![plan]).map(|_| ())
    }

    fn drop_index(&mut self, name: &str, if_exists: bool) -> Result<()> {
        let exists = |n: &str| self.catalog.table_with_index(n).is_some();
        let Some(name) = self.cx().resolve(name, &exists) else { return self.missing(name, "index", if_exists) };
        let Some(entry) = self.catalog.table_with_index(&name).cloned() else { return Ok(()) };
        let short_name = short(&name);
        let is_own = |c: &&Constraint| c.name == short_name && matches!(c.kind, ConstraintKind::PrimaryKey(_) | ConstraintKind::Unique { .. });
        if entry.constraints.iter().any(|c| is_own(&c)) {
            let table = short(entry.name());
            let message = format!("cannot drop index {short_name} because constraint {short_name} on table {table} requires it");
            return error("2BP01", message);
        }
        let columns = entry.index(&name).filter(|i| i.unique).map(|i| i.columns());
        let new = self.change(&entry, |t| t.indexes.retain(|i| i.name != name))?;
        match columns {
            Some(columns) => self.drop_references(&new, &columns, &format!("index {short_name}"), false),
            None => Ok(()),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Views
    // -----------------------------------------------------------------------------------------

    /// What the names in a view stand for. `None` if it does not work anymore.
    fn use_of(&self, view: &Arc<View>) -> Option<Use> {
        let cx = self.cx();
        let (_, notes) = Analyzer::notes(&cx, &view.query).ok()?;
        let exists = |n: &str| self.catalog.tables.contains_key(n) || self.catalog.views.contains_key(n);
        let relations = notes.relations.iter().filter_map(|(at, (name, _))| Some((*at, cx.resolve(name, &exists)?))).collect();
        Some(Use { view: view.clone(), notes, relations })
    }

    fn views_using(&self, name: &str) -> Vec<Use> {
        let all = self.catalog.all_views().filter_map(|v| self.use_of(&v));
        all.filter(|u| u.relations.values().any(|r| r == name)).collect()
    }

    /// The text of a query with every `*` written out and complete names of tables, so that it means the
    /// same after changes of these tables and in other sessions.
    fn pinned(&self, sql: &str) -> Result<String> {
        let cx = self.cx();
        let query = parse_view(sql)?;
        let (_, notes) = Analyzer::notes(&cx, &query)?;
        let tokens = tokenize(sql)?;
        let mut edits = vec![];
        for (at, columns) in &notes.stars {
            let mut list = vec![];
            for (table, column) in columns {
                if !list.is_empty() {
                    list.push(Token::Comma);
                }
                if let Some(table) = table {
                    list.extend([name_token(table), Token::Dot]);
                }
                list.push(name_token(column));
            }
            if matches!(tokens.get(*at), Some(Token::Ident(word)) if word.eq_ignore_ascii_case("table")) && tokens.get(at + 1) != Some(&Token::Dot) {
                list.insert(0, Token::Ident("SELECT".into()));
                list.push(Token::Ident("FROM".into()));
                edits.push(Edit { at: *at, len: 1, tokens: list });
                continue;
            }
            let len = tokens[*at..].iter().position(|t| *t == Token::Op("*")).map_or(1, |n| n + 1);
            edits.push(Edit { at: *at, len, tokens: list });
        }
        let exists = |n: &str| self.catalog.tables.contains_key(n) || self.catalog.views.contains_key(n);
        for (at, (name, _)) in &notes.relations {
            let Some(name) = cx.resolve(name, &exists) else { continue };
            if is_temporary(&name) {
                return Err(DovetailError::unsupported("a view of a temporary table"));
            }
            let (schema, short) = split_name(&name);
            let full = vec![name_token(schema), Token::Dot, name_token(short)];
            edits.push(Edit { at: *at, len: name_length(&tokens, *at), tokens: full });
        }
        let new = self.pin(&apply(sql, edits)?, true)?;
        // The name of a type can be that of a column.
        if new.contains(PINNED_TYPE) && Analyzer::notes(&cx, &parse_view(&new)?).is_err() {
            return Err(DovetailError::unsupported("a view that uses the name of a type in this way"));
        }
        Ok(new)
    }

    /// Views of earlier versions may have `*` in their text.
    fn pin_views(&mut self, oid: i64) -> Result<()> {
        let Some(name) = self.catalog.tables.values().find(|t| t.oid() == oid).map(|t| t.name().to_owned()) else { return Ok(()) };
        for used in self.views_using(&name) {
            if !used.notes.stars.is_empty() {
                let sql = self.pinned(&used.view.sql)?;
                self.set_view_sql(&used.view, sql)?;
            }
        }
        Ok(())
    }

    fn set_view_sql(&mut self, view: &View, sql: String) -> Result<()> {
        let query = Arc::new(parse_view(&sql)?);
        if let Some(entry) = self.catalog.tables.get(&view.name).cloned() {
            return self.change(&entry, |t| {
                if let Some(own) = &mut t.materialized {
                    (own.query, own.sql) = (query, sql);
                }
            }).map(|_| ());
        }
        let new = View { name: view.name.clone(), id: view.id, columns: view.columns.clone(), query, sql, check: view.check };
        self.catalog.views.insert(view.name.clone(), Arc::new(new));
        Ok(())
    }

    /// Changes names in a view. Its columns must stay the same.
    fn edit_view(&mut self, view: &Arc<View>, edits: Vec<Edit>) -> Result<()> {
        if edits.is_empty() {
            return Ok(());
        }
        let sql = apply(&view.sql, edits)?;
        self.set_view_sql(view, sql)?;
        let works = self.catalog.view(&view.name).and_then(|v| Analyzer::new(&self.cx(), vec![]).select(&v.query).ok());
        if works.is_none_or(|q| q.columns.len() < view.columns.len()) {
            return Err(DovetailError::unsupported(format!("renaming something that view \"{}\" uses in this way", short(&view.name))));
        }
        Ok(())
    }

    fn rename_in_views(&mut self, views: Vec<Use>, old: &str, new: &str) -> Result<()> {
        for used in views {
            let tokens = tokenize(&used.view.sql)?;
            let mut edits = vec![];
            for (at, _) in used.relations.iter().filter(|(_, name)| *name == old) {
                let (schema, name) = split_name(new);
                let mut to = vec![name_token(schema), Token::Dot, name_token(name)];
                let has_alias = used.notes.relations.get(at).is_some_and(|r| r.1);
                if !has_alias && name != short(old) {
                    to.extend([Token::Ident("AS".into()), Token::Quoted(short(old).to_owned())]);
                }
                edits.push(Edit { at: *at, len: name_length(&tokens, *at), tokens: to });
            }
            self.edit_view(&used.view, edits)?;
        }
        Ok(())
    }

    fn create_view(&mut self, name: &str, or_replace: bool, columns: &[String], sql: &str, check: Option<CheckOption>) -> Result<()> {
        let analyze = |select: &SelectStmt| {
            let cx = self.cx();
            let analyzer = Analyzer::new(&cx, vec![]);
            let query = analyzer.select(select)?;
            if !analyzer.param_types().is_empty() {
                return error("42P02", "there is no parameter $1");
            }
            Ok(query.columns)
        };
        let mut found = analyze(&parse_view(sql)?)?;
        if columns.len() > found.len() {
            return error("42601", "CREATE VIEW specifies more column names than columns");
        }
        let name = self.new_name(name, false)?;
        let old = self.catalog.views.get(&name).cloned();
        if old.is_none() || !or_replace {
            if or_replace && self.catalog.has_relation(&name) {
                return error("42809", format!("\"{}\" is not a view", short(&name)));
            }
            self.is_taken(&name, false)?;
            self.check_type_name(&name)?;
        }
        found.iter_mut().zip(columns).for_each(|(c, name)| c.0.clone_from(name));
        for (i, (column, _)) in found.iter().enumerate() {
            if found[..i].iter().any(|c| c.0 == *column) {
                return error("42701", format!("column \"{column}\" specified more than once"));
            }
        }
        if let Some(old) = &old {
            if self.view_depends_on(sql, &name)? {
                return error("42P17", format!("infinite recursion detected in rules for relation \"{}\"", short(&name)));
            }
            let before = analyze(&old.query)?;
            if found.len() < old.columns.len() {
                return error("42P16", "cannot drop columns from view");
            }
            for ((name, new), (was, (_, ty))) in found.iter().zip(old.columns.iter().zip(&before)) {
                if name != was {
                    return error("42P16", format!("cannot change name of view column \"{was}\" to \"{name}\""));
                }
                if new != ty {
                    return error("42P16", format!("cannot change data type of view column \"{was}\" from {ty} to {new}"));
                }
            }
        }
        let sql = self.pinned(sql)?;
        let id = old.map_or_else(|| self.db.new_id(), |v| v.id);
        let columns = found.into_iter().map(|c| c.0).collect();
        let view = View { name: name.clone(), id, columns, query: Arc::new(parse_view(&sql)?), sql, check };
        self.catalog.views.insert(name.clone(), Arc::new(view));
        if check.is_some() {
            let cx = self.cx();
            if !Analyzer::new(&cx, vec![]).view_columns(&name).is_ok_and(|c| c.contains(&true)) {
                return error("0A000", "WITH CHECK OPTION is supported only on automatically updatable views");
            }
        }
        Ok(())
    }

    /// Whether a query uses a view, also through others.
    fn view_depends_on(&self, sql: &str, name: &str) -> Result<bool> {
        let query = Arc::new(parse_view(sql)?);
        let first = View { name: String::new(), id: 0, columns: vec![], query, sql: String::new(), check: None };
        let mut open = vec![Arc::new(first)];
        let mut seen = HashSet::new();
        while let Some(view) = open.pop() {
            for used in self.use_of(&view).into_iter().flat_map(|u| u.relations.into_values()) {
                if used == name {
                    return Ok(true);
                }
                if seen.insert(used.clone()) {
                    open.extend(self.catalog.view(&used));
                }
            }
        }
        Ok(false)
    }

    fn drop_view_if_there(&mut self, name: &str) -> Result<()> {
        match self.catalog.tables.get(name) {
            Some(entry) if entry.materialized.is_some() => self.drop_tables(&[written_plain(name)], true, true),
            _ if self.catalog.views.contains_key(name) => self.drop_view(name, true),
            _ => Ok(()),
        }
    }

    fn drop_view(&mut self, name: &str, cascade: bool) -> Result<()> {
        for used in self.views_using(name) {
            if !cascade {
                return error("2BP01", format!("cannot drop view {} because other objects depend on it", short(name)));
            }
            self.drop_view_if_there(&used.view.name)?;
        }
        if let Some(view) = self.catalog.views.remove(name) {
            let own = FIRST_OID + view.id as i64;
            self.catalog.comments.retain(|(oid, _), _| *oid != own);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Sequences
    // -----------------------------------------------------------------------------------------

    fn sequence(&self, name: String, ty: SqlType, options: &SequenceOptions) -> Result<Sequence> {
        let ty = options.ty.as_ref().map_or(Ok(ty), |ty| self.known(ty))?;
        if !ty.is_integer() {
            return error("22023", "sequence type must be smallint, integer, or bigint");
        }
        let mut sequence = Sequence::new(name, self.db.new_id(), ty);
        self.set_options(&mut sequence, options, true)?;
        Ok(sequence)
    }

    fn set_options(&self, s: &mut Sequence, options: &SequenceOptions, is_new: bool) -> Result<()> {
        let limits = |ty: &SqlType| match ty {
            SqlType::Int2 => (i16::MIN as i64, i16::MAX as i64),
            SqlType::Int4 => (i32::MIN as i64, i32::MAX as i64),
            _ => (i64::MIN, i64::MAX),
        };
        let old = limits(&s.ty);
        if let Some(ty) = &options.ty {
            if !ty.is_integer() {
                return error("22023", "sequence type must be smallint, integer, or bigint");
            }
            s.ty = ty.clone();
        }
        let (lowest, highest) = limits(&s.ty);
        s.increment = options.increment.unwrap_or(s.increment);
        if s.increment == 0 {
            return error("22023", "INCREMENT must not be zero");
        }
        let goes_up = s.increment > 0;
        // A limit that was that of the old type becomes that of the new one.
        let follows = |set: bool, now: i64, was: i64| is_new || set || (options.ty.is_some() && now == was);
        s.max = match options.max {
            Some(Some(n)) => n,
            set if follows(set.is_some(), s.max, old.1) => if goes_up { highest } else { -1 },
            _ => s.max,
        };
        s.min = match options.min {
            Some(Some(n)) => n,
            set if follows(set.is_some(), s.min, old.0) => if goes_up { 1 } else { lowest },
            _ => s.min,
        };
        for (n, what) in [(s.max, "MAXVALUE"), (s.min, "MINVALUE")] {
            if !(lowest..=highest).contains(&n) {
                return error("22023", format!("{what} ({n}) is out of range for sequence data type {}", s.ty));
            }
        }
        if s.min >= s.max {
            return error("22023", format!("MINVALUE ({}) must be less than MAXVALUE ({})", s.min, s.max));
        }
        s.start = match options.start {
            Some(n) => n,
            None if is_new => if goes_up { s.min } else { s.max },
            None => s.start,
        };
        s.cycle = options.cycle.unwrap_or(s.cycle);
        let mut at = *s.state.lock().unwrap();
        if is_new {
            at = Position { last: s.start, is_called: false, logged: 0, batch: 0 };
        }
        if let Some(restart) = options.restart {
            if is_new {
                return error("42601", "conflicting or redundant options");
            }
            at = Position { last: restart.unwrap_or(s.start), is_called: false, logged: 0, batch: 0 };
        }
        for (n, what) in [(s.start, "START"), (at.last, "RESTART")] {
            if n < s.min {
                return error("22023", format!("{what} value ({n}) cannot be less than MINVALUE ({})", s.min));
            }
            if n > s.max {
                return error("22023", format!("{what} value ({n}) cannot be greater than MAXVALUE ({})", s.max));
            }
        }
        (at.logged, at.batch) = (0, 0);
        s.state = Arc::new(Mutex::new(at));
        match &options.owner {
            Some(Some((table, column))) => {
                let cx = self.cx();
                let entry = cx.table(table)?;
                let Some(at) = entry.schema.column_index(column) else {
                    return error("42703", format!("column \"{column}\" of relation \"{}\" does not exist", short(entry.name())));
                };
                if split_name(entry.name()).0 != split_name(&s.name).0 {
                    return error("55000", "sequence must be in same schema as table it is linked to");
                }
                s.owner = Some((entry.id, at));
            }
            Some(None) => s.owner = None,
            None => {}
        }
        Ok(())
    }

    fn set_sequence(&mut self, sequence: &Sequence, options: &SequenceOptions) -> Result<()> {
        if *options == SequenceOptions::default() {
            return Ok(());
        }
        let mut new = sequence.clone();
        self.set_options(&mut new, options, false)?;
        self.catalog.sequences.insert(new.name.clone(), Arc::new(new));
        Ok(())
    }

    fn is_identity(&self, sequence: &Sequence) -> bool {
        let of = |(id, column): (u32, usize)| Some(self.catalog.table_with_id(id)?.columns.get(column)?.identity.is_some());
        sequence.owner.and_then(of).unwrap_or(false)
    }

    fn alter_sequence(&mut self, name: &str, if_exists: bool, options: &SequenceOptions) -> Result<()> {
        let Some(sequence) = self.cx().sequence(name).cloned() else { return self.missing(name, "sequence", if_exists) };
        if options.owner.is_some() && self.is_identity(&sequence) {
            return error("0A000", "cannot change ownership of identity sequence");
        }
        self.set_sequence(&sequence, options)
    }

    /// Columns whose default uses a sequence.
    fn defaults_with(&self, sequence: &str) -> Vec<(u32, usize)> {
        let cx = self.cx();
        let mut found = vec![];
        for table in self.catalog.tables.values() {
            for (i, column) in table.columns.iter().enumerate() {
                let Some(tokens) = column.default.as_deref().and_then(|sql| tokenize(sql).ok()) else { continue };
                let is_same = |at: &usize| match &tokens[*at] {
                    Token::String(name) => parse_name(name).ok().and_then(|n| Some(cx.sequence(&n)?.name == sequence)).unwrap_or(false),
                    _ => false,
                };
                if sequence_literals(&tokens).iter().any(is_same) {
                    found.push((table.id, i));
                }
            }
        }
        found
    }

    /// `without` is a column that is dropped together with the sequence.
    fn drop_sequence(&mut self, name: &str, cascade: bool, without: Option<(u32, usize)>) -> Result<()> {
        let Some(sequence) = self.catalog.sequences.get(name).cloned() else { return Ok(()) };
        if without.is_none() && self.is_identity(&sequence) {
            return error("2BP01", format!("cannot drop sequence {} because an identity column requires it", short(name)));
        }
        for (id, column) in self.defaults_with(name) {
            if without == Some((id, column)) {
                continue;
            }
            if !cascade {
                return error("2BP01", format!("cannot drop sequence {} because other objects depend on it", short(name)));
            }
            let entry = self.table_with_id(id)?;
            self.change(&entry, |t| t.columns[column].default = None)?;
        }
        self.catalog.sequences.remove(name);
        self.catalog.comments.retain(|(oid, _), _| *oid != sequence.oid());
        Ok(())
    }

    /// Gives a sequence another name, also in defaults.
    fn move_sequence(&mut self, sequence: &Arc<Sequence>, new: &str) -> Result<()> {
        let users = self.defaults_with(&sequence.name);
        let mut renamed = (**sequence).clone();
        renamed.name = new.to_owned();
        for (id, column) in users {
            let entry = self.table_with_id(id)?;
            let mut tokens = tokenize(entry.columns[column].default.as_deref().unwrap_or_default())?;
            for i in sequence_literals(&tokens) {
                let is_same = |name: &String| parse_name(name).ok().and_then(|n| Some(self.cx().sequence(&n)?.name == sequence.name)).unwrap_or(false);
                if matches!(&tokens[i], Token::String(name) if is_same(name)) {
                    tokens[i] = Token::String(written(new));
                }
            }
            self.change(&entry, |t| t.columns[column].default = Some(tokens_to_sql(&tokens)))?;
        }
        self.catalog.sequences.remove(&sequence.name);
        self.catalog.sequences.insert(new.to_owned(), Arc::new(renamed));
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Others
    // -----------------------------------------------------------------------------------------

    fn rename(&mut self, kind: RelationKind, name: &str, if_exists: bool, new: &str) -> Result<()> {
        let cx = self.cx();
        let target = |found: &str| full_name(split_name(found).0, new);
        match kind {
            RelationKind::Index => {
                let Some(found) = cx.resolve(name, &|n| self.catalog.table_with_index(n).is_some()) else {
                    return match self.missing(name, "index", if_exists) {
                        Err(e) if e.sqlstate() == "42704" => no_relation(name),
                        result => result,
                    };
                };
                let Some(entry) = self.catalog.table_with_index(&found).cloned() else { return Ok(()) };
                let is_own = |c: &Constraint| c.name == short(&found) && !matches!(c.kind, ConstraintKind::Check(_) | ConstraintKind::ForeignKey(_));
                if let Some(at) = entry.constraints.iter().position(is_own) {
                    return self.rename_constraint(&entry, at, new);
                }
                let new = target(&found);
                self.is_taken(&new, false)?;
                self.change(&entry, |t| {
                    for index in t.indexes.iter_mut().filter(|i| i.name == found) {
                        *index = Arc::new(index.renamed(&new));
                    }
                }).map(|_| ())
            }
            RelationKind::View => {
                let Some(found) = cx.resolve(name, &|n| self.catalog.views.contains_key(n)) else {
                    return match self.missing(name, "view", if_exists) {
                        Err(e) if e.sqlstate() == "42P01" => no_relation(name),
                        result => result,
                    };
                };
                let new = target(&found);
                self.is_taken(&new, false)?;
                self.check_type_name(&new)?;
                let views = self.views_using(&found);
                if let Some(view) = self.catalog.views.remove(&found) {
                    let columns = view.columns.clone();
                    let view = View { name: new.clone(), id: view.id, columns, query: view.query.clone(), sql: view.sql.clone(), check: view.check };
                    self.catalog.views.insert(new.clone(), Arc::new(view));
                }
                self.rename_in_views(views, &found, &new)
            }
            RelationKind::Sequence => {
                let Some(sequence) = cx.sequence(name).cloned() else {
                    return match self.missing(name, "sequence", if_exists) {
                        Err(e) if e.sqlstate() == "42P01" => no_relation(name),
                        result => result,
                    };
                };
                let new = target(&sequence.name);
                self.is_taken(&new, false)?;
                self.move_sequence(&sequence, &new)
            }
        }
    }

    fn comment(&mut self, target: &CommentTarget, text: Option<&str>) -> Result<()> {
        let cx = self.cx();
        let relation = |name: &str| {
            let user = cx.resolve(name, &|n| self.catalog.has_relation(n)).and_then(|n| system::relation_oid(&cx, &written_plain(&n)));
            user.map_or_else(|| no_relation(name), Ok)
        };
        let key = match target {
            CommentTarget::Relation(name) => (relation(name)?, 0),
            CommentTarget::Column { table, column } => {
                let oid = relation(table)?;
                let at = match cx.find_table(table) {
                    Some(entry) => entry.schema.column_index(column),
                    None => {
                        let view = cx.resolve(table, &|n| self.catalog.views.contains_key(n)).and_then(|n| self.catalog.views.get(&n));
                        view.and_then(|v| v.columns.iter().position(|c| c == column))
                    }
                };
                match at {
                    Some(at) => (oid, at as i64 + 1),
                    None => return error("42703", format!("column \"{column}\" of relation \"{}\" does not exist", short(table))),
                }
            }
            CommentTarget::Schema(name) => match system::schema_oid(&cx, name) {
                Some(oid) => (oid, 0),
                None => return error("3F000", format!("schema \"{name}\" does not exist")),
            },
            CommentTarget::Type(name) => match self.find_type(name) {
                Some(ty) => (ty.oid as i64, 0),
                None => return error("42704", format!("type \"{name}\" does not exist")),
            },
            CommentTarget::Constraint { .. } => return Err(DovetailError::unsupported("COMMENT ON CONSTRAINT")),
        };
        match text {
            Some(text) => self.catalog.comments.insert(key, text.to_owned()),
            None => self.catalog.comments.remove(&key),
        };
        Ok(())
    }

    fn create_schema(&mut self, name: &str, if_not_exists: bool) -> Result<()> {
        if name.starts_with("pg_") {
            return error("42939", format!("unacceptable schema name \"{name}\""));
        }
        if name.contains('.') {
            return Err(DovetailError::unsupported("a name with a dot in it"));
        }
        if self.catalog.schemas.contains_key(name) || name == "public" || name == "information_schema" {
            if if_not_exists {
                self.session.notice("42P06", format!("schema \"{name}\" already exists, skipping"));
                return Ok(());
            }
            return error("42P06", format!("schema \"{name}\" already exists"));
        }
        self.catalog.schemas.insert(name.to_owned(), self.db.new_id());
        Ok(())
    }

    /// The functions of the extensions that exist are always there.
    fn create_extension(&mut self, name: &str, if_not_exists: bool, schema: Option<&str>) -> Result<()> {
        if name == "plpgsql" && if_not_exists {
            // Schemas of Rails and old dumps begin with it.
            self.session.notice("0A000", "there is no language PL/pgSQL in DovetailDB, so extension \"plpgsql\" is skipped");
            return Ok(());
        }
        if !system::EXTENSIONS.iter().any(|e| e.0 == name) {
            return error("0A000", format!("extension \"{name}\" is not available"));
        }
        if self.catalog.extensions.contains_key(name) {
            let message = format!("extension \"{name}\" already exists");
            if !if_not_exists {
                return error("42710", message);
            }
            self.session.notice("42710", format!("{message}, skipping"));
            return Ok(());
        }
        let cx = self.cx();
        let schema = match schema {
            Some(schema) if system::schema_oid(&cx, schema).is_none() => return error("3F000", format!("schema \"{schema}\" does not exist")),
            Some(schema) => schema.to_owned(),
            None => cx.creation_schema()?,
        };
        self.catalog.extensions.insert(name.to_owned(), schema);
        Ok(())
    }

    fn drop_schema(&mut self, name: &str, if_exists: bool, cascade: bool) -> Result<()> {
        if !self.catalog.schemas.contains_key(name) {
            return match name {
                "public" => Err(DovetailError::unsupported("DROP SCHEMA public")),
                "pg_catalog" | "information_schema" => error("2BP01", format!("cannot drop schema {name} because it is required by the database system")),
                _ if if_exists => {
                    self.skip(format_args!("schema \"{name}\""));
                    Ok(())
                }
                _ => error("3F000", format!("schema \"{name}\" does not exist")),
            };
        }
        let is_in = |n: &&String| split_name(n).0 == name;
        let tables: Vec<String> = self.catalog.tables.keys().filter(is_in).cloned().collect();
        let views: Vec<String> = self.catalog.views.keys().filter(is_in).cloned().collect();
        let sequences: Vec<String> = self.catalog.sequences.keys().filter(is_in).cloned().collect();
        let types: Vec<String> = self.catalog.types.iter().map(|t| t.name.clone()).filter(|n| is_in(&n)).collect();
        if !cascade && tables.len() + views.len() + sequences.len() + types.len() > 0 {
            return error("2BP01", format!("cannot drop schema {name} because other objects depend on it"));
        }
        for view in views {
            self.drop_view_if_there(&view)?;
        }
        // Materialized views can be gone with a view.
        let tables: Vec<String> = tables.into_iter().filter(|t| self.catalog.tables.contains_key(t)).collect();
        self.drop_tables(&tables, false, true)?;
        for sequence in sequences {
            self.drop_sequence(&sequence, true, None)?;
        }
        for ty in types {
            self.drop_type(&ty, true, true)?;
        }
        if let Some(id) = self.catalog.schemas.remove(name) {
            self.catalog.comments.retain(|(oid, _), _| *oid != FIRST_OID + id as i64);
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Types
    // -----------------------------------------------------------------------------------------

    fn find_type(&self, name: &str) -> Option<Arc<EnumType>> {
        let found = self.cx().resolve(name, &|n| self.catalog.types.contains(n))?;
        self.catalog.types.get(&found).cloned()
    }

    fn check_new_type(&self, name: &str) -> Result<()> {
        self.check_type_name(name)?;
        if self.catalog.tables.contains_key(name) || self.catalog.views.contains_key(name) {
            return error("42710", format!("type \"{}\" already exists", short(name)));
        }
        if is_temporary(name) {
            return Err(DovetailError::unsupported("a temporary type"));
        }
        // It would never be found, or not everywhere.
        if short(name).starts_with(PINNED_TYPE) || !matches!(dovetail_sql::parse_type_sql(&quote_name(short(name))), Ok(SqlType::Named(_))) {
            return Err(DovetailError::unsupported(format!("a type with the name \"{}\"", short(name))));
        }
        Ok(())
    }

    fn check_label(label: &str) -> Result<()> {
        if label.len() > MAX_NAME {
            return error("42602", format!("invalid enum label \"{label}\""));
        }
        Ok(())
    }

    fn create_type(&mut self, name: &str, labels: &[String]) -> Result<()> {
        let name = self.new_name(name, false)?;
        self.check_new_type(&name)?;
        for (i, label) in labels.iter().enumerate() {
            Self::check_label(label)?;
            if labels[..i].contains(label) {
                return error("23505", "duplicate key value violates unique constraint \"pg_enum_typid_label_index\"");
            }
        }
        let labels = labels.iter().enumerate().map(|(i, label)| ((i as i64 + 1) * LABEL_STEP, label.clone())).collect();
        let oid = || FIRST_OID as i32 + self.db.new_id() as i32;
        let (oid, array_oid) = (oid(), oid());
        self.catalog.types.put(EnumType { oid, array_oid, shown: shown_type(&name), name, labels });
        Ok(())
    }

    fn alter_type(&mut self, name: &str, op: &AlterTypeOp) -> Result<()> {
        let Some(old) = self.find_type(name) else {
            // Tables are types whose columns are the parts.
            let what = match self.cx().find_table(name) {
                Some(_) => return error("42809", format!("\"{}\" is not an enum", short(name))),
                None => name.strip_prefix("public.").unwrap_or(name),
            };
            return error("42704", format!("type \"{what}\" does not exist"));
        };
        let mut new = (*old).clone();
        match op {
            AlterTypeOp::AddValue { label, if_not_exists, near } => {
                Self::check_label(label)?;
                if old.number(label).is_some() {
                    let message = format!("enum label \"{label}\" already exists");
                    if !if_not_exists {
                        return error("42710", message);
                    }
                    self.session.notice("42710", format!("{message}, skipping"));
                    return Ok(());
                }
                let at = match near {
                    None => new.labels.len(),
                    Some((before, near)) => match new.labels.iter().position(|l| l.1 == *near) {
                        Some(at) => at + !before as usize,
                        None => return error("22023", format!("\"{near}\" is not an existing enum label")),
                    },
                };
                let number = match (at.checked_sub(1).map(|i| new.labels[i].0), new.labels.get(at).map(|l| l.0)) {
                    (None, None) => Some(LABEL_STEP),
                    (Some(last), None) => last.checked_add(LABEL_STEP),
                    (None, Some(first)) => first.checked_sub(LABEL_STEP),
                    (Some(a), Some(b)) => Some(a + (b - a) / 2).filter(|n| *n > a),
                };
                let Some(number) = number else {
                    return Err(DovetailError::unsupported("more values between these two; add them at another place"));
                };
                new.labels.insert(at, (number, label.clone()));
            }
            AlterTypeOp::RenameValue { old: from, new: to } => {
                Self::check_label(to)?;
                let Some(at) = new.labels.iter().position(|l| l.1 == *from) else {
                    return error("22023", format!("\"{from}\" is not an existing enum label"));
                };
                if old.number(to).is_some() {
                    return error("42710", format!("enum label \"{to}\" already exists"));
                }
                new.labels[at].1.clone_from(to);
                return self.rename_label(&old, new, from, to);
            }
            AlterTypeOp::RenameTo(to) => new.name = full_name(split_name(&old.name).0, to),
            AlterTypeOp::SetSchema(schema) => {
                if schema != "public" && !self.catalog.schemas.contains_key(schema) {
                    return error("3F000", format!("schema \"{schema}\" does not exist"));
                }
                new.name = full_name(schema, short(&old.name));
                if new.name == old.name {
                    return Ok(());
                }
            }
            AlterTypeOp::OwnerTo(role) => return match role {
                role if *role == self.session.user || role.eq_ignore_ascii_case("current_user") || role.eq_ignore_ascii_case("session_user") => Ok(()),
                role => error("42704", format!("role \"{role}\" does not exist")),
            },
        }
        if new.name != old.name {
            if new.name.matches('.').count() > (split_name(&new.name).0 != "public") as usize {
                return Err(DovetailError::unsupported("a name with a dot in it"));
            }
            self.check_new_type(&new.name)?;
            new.shown = shown_type(&new.name);
        }
        self.replace_type(&old, new, BTreeMap::new())
    }

    /// Gives a type other labels or another name, also in the tables that use it. Their rows stay as they
    /// are, and so does what others are writing. `texts` are new ones for some indexes of tables: that of the
    /// condition and those of the expressions.
    fn replace_type(&mut self, old: &EnumType, new: EnumType, mut texts: BTreeMap<(u32, usize), (Option<String>, Vec<String>)>) -> Result<()> {
        self.catalog.types.remove(&old.name);
        let new = self.catalog.types.put(new);
        let is_own = |ty: &SqlType| ty.enumeration().is_some_and(|own| own.oid == new.oid);
        let users: Vec<_> = self.catalog.tables.values().cloned().collect();
        for entry in users {
            // The labels are in messages about its keys.
            let is_key = entry.indexes.iter().any(|i| i.expressions.iter().any(|e| is_own(&e.ty)));
            let is_changed = is_key || texts.keys().any(|(id, _)| *id == entry.id);
            if !is_changed && !entry.columns.iter().any(|c| is_own(&c.ty)) {
                continue;
            }
            let mut copy = entry.copy();
            for column in copy.columns.iter_mut().filter(|c| is_own(&c.ty)) {
                let item = SqlType::Enum(new.clone());
                column.ty = if column.ty.item().is_some() { SqlType::Array(Box::new(item)) } else { item };
            }
            if is_changed {
                let (schema, columns, dict, types) = (&copy.schema, &copy.columns, &self.db.json_dict, &self.catalog.types);
                for (i, index) in copy.indexes.iter_mut().enumerate() {
                    let own = || (index.predicate.as_ref().map(|p| p.sql.clone()), index.expressions.iter().map(|e| e.sql.clone()).collect());
                    let (predicate, expressions) = texts.remove(&(entry.id, i)).unwrap_or_else(own);
                    let mut changed = index.renamed(&index.name);
                    changed.predicate = predicate.map(|sql| Predicate::new(sql, schema, columns, dict, types)).transpose()?;
                    let compile = |sql| KeyExpression::new(sql, schema, columns, dict, types);
                    changed.expressions = Arc::new(expressions.into_iter().map(compile).collect::<Result<_>>()?);
                    *index = Arc::new(changed);
                }
                self.tx.lock_table(self.db, &entry)?;
            } else {
                copy.definition = entry.definition;
            }
            self.catalog.replace_table(&entry, copy);
        }
        Ok(())
    }

    /// Changes a label also where a stored text has it as a literal of this type.
    fn rename_label(&mut self, old: &EnumType, new: EnumType, from: &str, to: &str) -> Result<()> {
        // A literal is one of this type if the text does not work anymore with something else in it.
        let wrong = std::iter::once("?".to_owned()).chain((0..).map(|i| format!("?{i}"))).find(|l| old.number(l).is_none()).unwrap_or_default();
        let message = format!("invalid input value for enum {}: \"{wrong}\"", old.shown);
        let list = SqlType::Array(Box::new(SqlType::Enum(Arc::new(old.clone()))));
        let new_list = SqlType::Array(Box::new(SqlType::Enum(Arc::new(new.clone()))));
        let cx = self.cx();
        let change = |sql: &str, check: &dyn Fn(&str) -> Result<()>| -> Result<String> {
            replace_literals(sql, &|text, with| {
                let is_own = |text: &str| check(&with(text)).is_err_and(|e| e.sqlstate() == "22P02" && e.to_string().contains(&message));
                if text == from && is_own(&wrong) {
                    return Ok(Some(to.to_owned()));
                }
                if text.contains(from) && text.trim_start().starts_with(['{', '[']) && is_own(&format!("{{{wrong}}}")) {
                    if let Ok(items) = dovetail_query::cast::parse(text, &list, false, &cx) {
                        return Ok(Some(dovetail_query::cast::value_text(&items, &new_list, &cx)));
                    }
                }
                Ok(None)
            })
        };
        let analyzer = || Analyzer::new(&cx, vec![]);
        let uses = |sql: &str| sql.contains(from) || sql.contains(&from.replace('\'', "''"));
        let (mut tables, mut texts) = (vec![], BTreeMap::new());
        for entry in self.catalog.tables.values() {
            let table = plan_table(entry);
            let over = |sql: &str| analyzer().over_table(&table, &parse_expr_sql(sql)?, "expressions").map(|_| ());
            let mut copy = entry.copy();
            let mut is_changed = false;
            let mut set = |own: &mut String, new: String| {
                is_changed |= *own != new;
                *own = new;
            };
            for (i, column) in copy.columns.iter_mut().enumerate() {
                let name = &entry.schema.columns[i].name;
                if let Some(sql) = column.default.as_mut().filter(|sql| uses(sql)) {
                    let check = |sql: &str| analyzer().default_value(&parse_expr_sql(sql)?, name, &entry.columns[i].ty).map(|_| ());
                    let new = change(sql, &check)?;
                    set(sql, new);
                }
                if let Some(sql) = column.generated.as_mut().filter(|sql| uses(sql)) {
                    let check = |sql: &str| analyzer().generated_value(&table, &parse_expr_sql(sql)?, i).map(|_| ());
                    let new = change(sql, &check)?;
                    set(sql, new);
                }
            }
            for constraint in &mut copy.constraints {
                if let ConstraintKind::Check(sql) = &mut constraint.kind {
                    if uses(sql) {
                        let new = change(sql, &over)?;
                        set(sql, new);
                    }
                }
            }
            for (i, index) in entry.indexes.iter().enumerate() {
                let predicate = index.predicate.as_ref().map(|p| &p.sql);
                if !index.expressions.iter().map(|e| &e.sql).chain(predicate).any(|sql| uses(sql)) {
                    continue;
                }
                let predicate = predicate.map(|sql| change(sql, &over)).transpose()?;
                let expressions = index.expressions.iter().map(|e| change(&e.sql, &over)).collect::<Result<Vec<_>>>()?;
                texts.insert((entry.id, i), (predicate, expressions));
            }
            if is_changed {
                tables.push((entry.clone(), copy));
            }
        }
        let mut views = vec![];
        for view in self.catalog.all_views().filter(|v| uses(&v.sql)) {
            let sql = change(&view.sql, &|sql| analyzer().select(&parse_view(sql)?).map(|_| ()))?;
            views.push((view.clone(), sql));
        }
        for (entry, copy) in tables {
            self.tx.lock_table(self.db, &entry)?;
            self.catalog.replace_table(&entry, copy);
        }
        self.replace_type(old, new, texts)?;
        for (view, sql) in views {
            self.set_view_sql(&view, sql)?;
        }
        Ok(())
    }

    fn drop_type(&mut self, name: &str, if_exists: bool, cascade: bool) -> Result<()> {
        let Some(ty) = self.find_type(name) else {
            if self.cx().find_table(name).is_some() {
                return error("2BP01", format!("cannot drop type {0} because table {0} requires it", short(name)));
            }
            let name = name.strip_prefix("public.").unwrap_or(name);
            if if_exists {
                self.skip(format_args!("type \"{name}\""));
                return Ok(());
            }
            return error("42704", format!("type \"{name}\" does not exist"));
        };
        let mark = format!("\"{PINNED_TYPE}{}\"", ty.oid);
        let is_own = |t: &SqlType| t.enumeration().is_some_and(|own| own.oid == ty.oid);
        let depends = || error("2BP01", format!("cannot drop type {} because other objects depend on it", ty.shown));
        let views: Vec<_> = self.catalog.all_views().filter(|v| v.sql.contains(&mark)).map(|v| v.name.clone()).collect();
        let uses = |sql: &String| sql.contains(&mark);
        let has_type = |i: &JsonIndex| i.predicate.as_ref().is_some_and(|p| uses(&p.sql)) || i.expressions.iter().any(|e| uses(&e.sql) || is_own(&e.ty));
        let is_check = |c: &Constraint| matches!(&c.kind, ConstraintKind::Check(sql) if uses(sql));
        let is_used = |t: &TableEntry| {
            // These have the type from a table or from their own text.
            if t.materialized.is_some() {
                return false;
            }
            let columns = t.columns.iter().any(|c| is_own(&c.ty) || c.default.as_ref().is_some_and(uses) || c.generated.as_ref().is_some_and(uses));
            columns || t.constraints.iter().any(is_check) || t.indexes.iter().any(|i| has_type(i))
        };
        let tables: Vec<_> = self.catalog.tables.values().filter(|t| is_used(t)).map(|t| t.id).collect();
        if !cascade && views.len() + tables.len() > 0 {
            return depends();
        }
        for view in views {
            self.drop_view_if_there(&view)?;
        }
        for id in tables {
            let entry = self.table_with_id(id)?;
            self.check_unused(&entry, "DROP TYPE")?;
            let mut entry = self.change(&entry, |t| {
                t.columns.iter_mut().filter(|c| c.default.as_ref().is_some_and(uses)).for_each(|c| c.default = None);
                t.constraints.retain(|c| !is_check(c));
                t.indexes.retain(|i| !has_type(i));
            })?;
            let is_gone = |c: &Column| is_own(&c.ty) || c.generated.as_ref().is_some_and(uses);
            while let Some(at) = entry.columns.iter().position(is_gone) {
                self.drop_column(&entry, at, true)?;
                entry = self.table_with_id(id)?;
            }
        }
        self.catalog.types.remove(&ty.name);
        self.catalog.comments.retain(|(oid, _), _| *oid != ty.oid as i64);
        Ok(())
    }

    fn create_trigger(&mut self, create: &CreateTriggerStmt) -> Result<()> {
        let entry = self.cx().table(&create.table_name)?.clone();
        let key = (entry.id, create.name.clone());
        if self.catalog.triggers.contains_key(&key) {
            if create.if_not_exists {
                return Ok(());
            }
            let table = short(entry.name());
            return error("42710", format!("trigger \"{}\" for relation \"{table}\" already exists", create.name));
        }
        let trigger = Trigger {
            name: create.name.clone(),
            id: self.db.new_id(),
            table: entry.id,
            timing: create.timing,
            events: create.events.clone(),
            columns: create.columns.clone(),
            condition: create.condition.clone(),
            bodies: create.body_sqls.clone(),
            firing: TriggerFiring::Usual,
        };
        if let Some(twice) = trigger.columns.iter().enumerate().find(|(i, c)| trigger.columns[..*i].contains(c)) {
            return error("42701", format!("column \"{}\" specified more than once", twice.1));
        }
        crate::write::check_trigger(&entry, &trigger)?;
        crate::write::check_condition(&self.cx(), &entry, &trigger)?;
        // Statements that are running must not miss it.
        self.change(&entry, |_| {})?;
        self.catalog.triggers.insert(key, Arc::new(trigger));
        Ok(())
    }

    fn set_trigger(&mut self, entry: &Arc<TableEntry>, which: &TriggerChoice, firing: TriggerFiring) -> Result<()> {
        // Statements that are running go on with what they have.
        self.change(entry, |_| {})?;
        let is_meant = |name: &str| if let TriggerChoice::Name(own) = which { own == name } else { true };
        let found: Vec<_> = self.catalog.triggers.values().filter(|t| t.table == entry.id && is_meant(&t.name)).cloned().collect();
        if let (TriggerChoice::Name(name), []) = (which, &found[..]) {
            return error("42704", format!("trigger \"{name}\" for table \"{}\" does not exist", short(entry.name())));
        }
        for trigger in found {
            let new = Trigger { firing, ..(*trigger).clone() };
            self.catalog.triggers.insert((entry.id, new.name.clone()), Arc::new(new));
        }
        if *which != TriggerChoice::All {
            return Ok(());
        }
        // In PostgreSQL, foreign keys are triggers of both tables.
        let is_off = firing == TriggerFiring::Never;
        self.change(&self.table_with_id(entry.id)?, |t| {
            let own = t.constraints.iter_mut().filter(|c| matches!(c.kind, ConstraintKind::ForeignKey(_)));
            own.for_each(|c| c.flags.child_off = is_off);
        })?;
        for (child, at) in self.catalog.references_to(entry.id) {
            self.change(&self.table_with_id(child.id)?, |t| t.constraints[at].flags.parent_off = is_off)?;
        }
        Ok(())
    }

    fn drop_trigger(&mut self, name: &str, table: Option<&str>, if_exists: bool) -> Result<()> {
        let id = match table {
            Some(table) => match self.cx().find_table(table) {
                Some(entry) => Some(entry.id),
                None if if_exists => {
                    self.skip(format_args!("relation \"{}\"", short(table)));
                    return Ok(());
                }
                None => return no_relation(table),
            },
            None => None,
        };
        let found: Vec<_> = self.catalog.triggers.keys().filter(|(t, n)| n == name && id.is_none_or(|id| id == *t)).cloned().collect();
        match &found[..] {
            [] if if_exists => {
                self.skip(format_args!("trigger \"{name}\""));
                Ok(())
            }
            [] => match table {
                Some(table) => error("42704", format!("trigger \"{name}\" for table \"{}\" does not exist", short(table))),
                None => error("42704", format!("trigger \"{name}\" does not exist")),
            },
            [key] => {
                let entry = self.table_with_id(key.0)?;
                self.change(&entry, |_| {})?;
                self.catalog.triggers.remove(key);
                Ok(())
            }
            _ => error("42725", format!("several tables have a trigger \"{name}\"; use DROP TRIGGER {name} ON table")),
        }
    }
}

/// Collects rows for a table without indexes.
struct Filler<'f> {
    db: &'f Database,
    entry: &'f Arc<TableEntry>,
    keys: Vec<Key>,
    bytes: Vec<u8>,
    ends: Vec<usize>,
    row: Vec<u8>,
}

impl<'f> Filler<'f> {
    fn new(db: &'f Database, entry: &'f Arc<TableEntry>) -> Self {
        Filler { db, entry, keys: vec![], bytes: vec![], ends: vec![], row: vec![] }
    }

    /// `key` is that of the row if the table does not have a column for it.
    fn push(&mut self, tx: &mut Tx, key: i64, row: &[Value]) -> Result<()> {
        if let Some(column) = self.entry.key {
            let Value::Int64(key) = row[column] else { return Err(contains_null(self.entry, column)) };
            // Two rows may have the same.
            return match tx.put(self.db, self.entry, encode_i64_key(key), row, false)? {
                Put::Done(same) if same.is_empty() => Ok(()),
                _ => Err(DovetailError::DuplicateKey),
            };
        }
        self.row.clear();
        encode_row(&self.entry.schema, tx.id(), 0, row, &mut self.row)?;
        self.bytes.extend_from_slice(&self.row);
        self.ends.push(self.bytes.len());
        self.keys.push(encode_i64_key(key));
        if self.keys.len() >= CHUNK { self.finish(tx) } else { Ok(()) }
    }

    fn finish(&mut self, tx: &mut Tx) -> Result<()> {
        tx.add_many(self.db, self.entry, &self.keys, &self.bytes, &self.ends)?;
        self.keys.clear();
        self.bytes.clear();
        self.ends.clear();
        Ok(())
    }
}

/// A name with its schema as the parser gives it.
fn written_plain(name: &str) -> String {
    let (schema, short) = split_name(name);
    format!("{schema}.{short}")
}

fn contains_null(entry: &TableEntry, column: usize) -> DovetailError {
    let name = entry.schema.columns[column].name.clone();
    let message = format!("column \"{name}\" of relation \"{}\" contains null values", short(entry.name()));
    let mut violation = violation("23502", message, String::new(), entry, "");
    violation.column = name;
    DovetailError::Violation(Box::new(violation))
}

fn check_row(entry: &TableEntry, row: &Row, checks: &[&(String, Expr)], env: &Env) -> Result<()> {
    if let Some(c) = (0..row.len()).find(|c| row[*c] == Value::Null && !entry.schema.columns[*c].nullable) {
        return Err(contains_null(entry, c));
    }
    for (name, condition) in checks {
        if condition.test(&Scope::new(row, None), env)? == Some(false) {
            let message = format!("check constraint \"{name}\" of relation \"{}\" is violated by some row", short(entry.name()));
            return Err(DovetailError::Violation(Box::new(violation("23514", message, String::new(), entry, name))));
        }
    }
    Ok(())
}

fn with_type(entry: &TableEntry, at: usize, ty: &SqlType) -> Result<TableEntry> {
    let mut entry = entry.copy();
    entry.columns[at].ty = ty.clone();
    Ok(entry)
}

/// The same columns in any order.
fn same_columns(a: &[usize], b: &[usize]) -> bool {
    a.len() == b.len() && a.iter().collect::<HashSet<_>>() == b.iter().collect::<HashSet<_>>()
}

/// Whether a foreign key can refer to these columns.
fn is_unique(entry: &TableEntry, columns: &[usize]) -> bool {
    let is_plain = |i: &JsonIndex| matches!(i.kind, JsonIndexKind::ScalarBTree | JsonIndexKind::CompositeBTree { .. });
    entry.primary_key().is_some_and(|(c, own)| !c.flags.deferrable && same_columns(own, columns))
        || entry.indexes.iter().any(|i| i.unique && !i.is_deferrable && i.predicate.is_none() && is_plain(i) && same_columns(&i.columns(), columns))
}

fn check_column_name(name: &str) -> Result<()> {
    if ["tableoid", "xmin", "cmin", "xmax", "cmax", "ctid"].contains(&name) {
        return error("42701", format!("column name \"{name}\" conflicts with a system column name"));
    }
    Ok(())
}

fn check_type(name: &str, ty: &SqlType) -> Result<()> {
    let item = if let SqlType::Array(item) = ty { item } else { ty };
    if matches!(item, SqlType::Unknown | SqlType::Record | SqlType::Row(_) | SqlType::Void) {
        return error("42P16", format!("column \"{name}\" has pseudo-type {ty}"));
    }
    Ok(())
}

fn check_column(column: &SqlColumnDef) -> Result<()> {
    check_column_name(&column.name)?;
    check_type(&column.name, &column.ty)
}

/// Whether other transactions have given tables new storage since this one began, so that it would undo
/// their work.
pub(crate) fn is_outdated(db: &Database, begun_with: &Catalog) -> bool {
    !rewritten_tables(begun_with, &db.catalog()).is_empty()
}

/// Drops the temporary tables of a session.
pub(crate) fn drop_temporary(db: &Database, session: &Session) -> Result<()> {
    let own = format!("{}.", session.temporary_schema());
    debug_assert!(own.starts_with(TEMPORARY));
    let is_own = |n: &&String| n.starts_with(&own);
    let catalog = db.catalog();
    if !catalog.tables.keys().chain(catalog.sequences.keys()).any(|n| is_own(&n)) {
        return Ok(());
    }
    let mut tx = Tx::begin(db);
    let result = tx.change_schema(db).and_then(|mut catalog| {
        let tables: Vec<_> = catalog.tables.values().filter(|t| is_own(&&t.name().to_owned())).cloned().collect();
        for table in tables {
            tx.lock_table(db, &table)?;
            catalog.remove_table(&table);
        }
        catalog.sequences.retain(|n, _| !is_own(&n));
        tx.set_catalog(catalog);
        Ok(())
    });
    match result {
        Ok(()) => tx.commit(db),
        Err(e) => {
            tx.rollback(db);
            Err(e)
        }
    }
}
