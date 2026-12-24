//! Runs INSERT, UPDATE and DELETE: constraints, foreign keys and triggers.
//!
//! The rows are found before the first one is written, so that a statement does not see its own changes.
//! Foreign keys are checked at the end of a statement, and what they and AFTER triggers change is done by
//! the same functions as the statement itself. All of it waits in one queue, as in PostgreSQL.

use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

use dovetail_common::stack;
use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_query::analyze::write::{Arbiter, Delete, Insert, OnConflict, Returning, Update};
use dovetail_query::analyze::{Analyzer, Query};
use dovetail_query::eval::{eval_owned, Env, Scope};
use dovetail_query::exec::{collect, run};
use dovetail_query::plan::{Expr, Plan, Row, SubqueryKind, Table};
use dovetail_sql::lexer::{tokenize, tokens_to_sql, Token};
use dovetail_sql::{parse_sql, At, BinaryOp, DeleteStmt, Expr as Ast, ForeignKeyAction, Statement, TriggerEvent, TriggerTiming};
use dovetail_storage::{decode_i64_key, encode_i64_key, encode_row, row_xmin_xmax, RowView};
use dovetail_txn::lock_manager::{lock_block, note_blocker, Blocker};
use dovetail_txn::Snapshot;

use crate::catalog::{ConstraintKind, ForeignKey, TableEntry, Trigger};
use crate::rules::{key_text, storage_of, target, violation, Rules};
use crate::session::{split_name, Context};
use crate::tx::{conflict, Key, Put, Tx};

/// Triggers that run because of others.
const MAX_DEPTH: usize = 16;
/// Rows that are written at once if nothing else has to be done for them.
const CHUNK: usize = 4096;

#[derive(Debug, Clone)]
pub(crate) enum Planned {
    Select(Query),
    Insert(Insert),
    Update(Update),
    Delete(Delete),
}

impl Planned {
    /// Names and types of the rows that the statement returns.
    pub fn columns(&self) -> &[(String, SqlType)] {
        let returning = match self {
            Planned::Select(query) => return &query.columns,
            Planned::Insert(i) => &i.returning,
            Planned::Update(u) => &u.returning,
            Planned::Delete(d) => &d.returning,
        };
        returning.as_ref().map_or(&[], |r| &r.columns)
    }

    /// What finds the rows.
    pub fn plan(&self) -> &Plan {
        match self {
            Planned::Select(query) => &query.plan,
            Planned::Insert(i) => &i.plan,
            Planned::Update(u) => &u.plan,
            Planned::Delete(d) => &d.plan,
        }
    }

    pub fn is_write(&self) -> bool {
        !matches!(self, Planned::Select(_))
    }
}

/// Makes the plan of a query or a statement that changes rows, and finds the types of its parameters.
pub(crate) fn plan(cx: &Context, stmt: &Statement, types: Vec<SqlType>) -> Result<(Planned, Vec<SqlType>)> {
    let analyzer = Analyzer::new(cx, types);
    let name = match stmt {
        Statement::Select(select) => {
            let query = analyzer.select(select)?;
            return Ok((Planned::Select(query), analyzer.param_types()));
        }
        Statement::Insert(s) => &s.table_name,
        Statement::Update(s) => &s.table_name,
        Statement::Delete(s) => &s.table_name,
        _ => return Err(DovetailError::unsupported("this statement here")),
    };
    let entry = cx.table(name)?;
    let (table, rules) = (cx.plan_table(entry), cx.rules(entry)?);
    let target = target(entry, &table, &rules);
    let planned = match stmt {
        Statement::Insert(s) => Planned::Insert(analyzer.insert(s, target)?),
        Statement::Update(s) => Planned::Update(analyzer.update(s, target)?),
        Statement::Delete(s) => Planned::Delete(analyzer.delete(s, target)?),
        _ => return Err(DovetailError::unsupported("this statement here")),
    };
    Ok((planned, analyzer.param_types()))
}

pub(crate) struct Written {
    pub affected: u64,
    /// What RETURNING gives.
    pub rows: Vec<Row>,
}

/// What happens at the end of a statement.
enum Event {
    /// Rows refer to another one, which must exist.
    Needs { child: Arc<TableEntry>, constraint: usize, keys: Vec<Key>, values: Vec<Value> },
    /// The row that others may refer to is gone or has other values.
    Lost { child: Arc<TableEntry>, constraint: usize, parent: Arc<TableEntry>, old: Vec<Value>, new: Option<Vec<Value>> },
    After { table: Arc<TableEntry>, event: TriggerEvent, old: Option<Rc<Row>>, new: Option<Rc<Row>> },
}

/// A statement in a trigger, with the columns of NEW (`true`) and OLD that are its parameters.
struct Body {
    statement: Statement,
    params: Vec<(bool, usize)>,
    types: Vec<SqlType>,
}

fn compile(entry: &TableEntry, trigger: &Trigger) -> Result<Vec<Body>> {
    let mut bodies = vec![];
    for sql in &trigger.bodies {
        let mut tokens = tokenize(sql)?;
        let mut params: Vec<(bool, usize)> = vec![];
        let mut i = 0;
        while i + 2 < tokens.len() {
            let (is_new, column) = match &tokens[i..i + 3] {
                [Token::Ident(row), Token::Dot, Token::Ident(column) | Token::Quoted(column)]
                    if row.eq_ignore_ascii_case("new") || row.eq_ignore_ascii_case("old") =>
                {
                    (row.eq_ignore_ascii_case("new"), column)
                }
                _ => {
                    i += 1;
                    continue;
                }
            };
            let row = if is_new { "new" } else { "old" };
            if trigger.event == if is_new { TriggerEvent::Delete } else { TriggerEvent::Insert } {
                let event = if is_new { "DELETE" } else { "INSERT" };
                return Err(DovetailError::sql("42P01", format!("there is no row \"{row}\" in a trigger for {event}")));
            }
            let Some(at) = entry.schema.column_index(column) else {
                return Err(DovetailError::sql("42703", format!("record \"{row}\" has no field \"{column}\"")));
            };
            let known = params.iter().position(|p| *p == (is_new, at));
            let number = known.unwrap_or_else(|| {
                params.push((is_new, at));
                params.len() - 1
            });
            tokens.splice(i..i + 3, [Token::Param(number + 1)]);
            i += 1;
        }
        let statement = parse_sql(&tokens_to_sql(&tokens))?;
        if !matches!(statement, Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)) {
            return Err(DovetailError::unsupported("a trigger with other statements than SELECT, INSERT, UPDATE and DELETE"));
        }
        let types = params.iter().map(|(_, column)| entry.columns[*column].ty.clone()).collect();
        bodies.push(Body { statement, params, types });
    }
    Ok(bodies)
}

/// Checks the statements of a new trigger as far as that is possible without a row.
pub(crate) fn check_trigger(entry: &TableEntry, trigger: &Trigger) -> Result<()> {
    compile(entry, trigger).map(|_| ())
}

/// If a subquery in one of the expressions reads the table.
fn reads(e: &Expr, table: &Table) -> bool {
    e.any(&mut |e, _| matches!(e, Expr::Subquery(q) if plan_reads(&q.plan, table)))
}

fn plan_reads(plan: &Plan, table: &Table) -> bool {
    use dovetail_query::plan::Source;
    fn in_source(source: &Source, table: &Table) -> bool {
        if stack::is_low() {
            return stack::grow(|| in_source(source, table));
        }
        match source {
            Source::Scan(scan) => scan.table.oid == table.oid,
            Source::Join(join) => in_source(&join.left, table) || in_source(&join.right, table),
            Source::Lookup { source, .. } | Source::Filter { source, .. } => in_source(source, table),
            // `any` finds those.
            _ => false,
        }
    }
    plan.any(&mut |p| matches!(p, Plan::Source { source, .. } if in_source(source, table)))
}

/// Subqueries that stand next to the rows a statement writes must see the table as it was before. Their
/// results are kept, so it is enough to run them first.
fn run_subqueries_first<'e>(exprs: impl Iterator<Item = &'e Expr>, table: &Table, env: &Env) -> Result<()> {
    for e in exprs.filter(|e| reads(e, table)) {
        let mut result = Ok(());
        e.any(&mut |e, _| {
            let Expr::Subquery(q) = e else { return false };
            if !plan_reads(&q.plan, table) {
                return false;
            }
            let is_kept = q.cached && q.outer.is_empty();
            if !is_kept || !matches!(q.kind, SubqueryKind::Scalar | SubqueryKind::Exists | SubqueryKind::Array { .. }) {
                result = Err(DovetailError::unsupported("a subquery on the table that is written to, here"));
                return true;
            }
            // An error counts only if the value is needed.
            let _ = eval_owned(e, &Scope::new(&[], None), env);
            false
        });
        result?;
    }
    Ok(())
}

fn exprs_of(returning: &Option<Returning>) -> impl Iterator<Item = &Expr> {
    returning.iter().flat_map(|r| &r.exprs)
}

fn pick(row: &[Value], columns: &[usize]) -> Vec<Value> {
    columns.iter().map(|c| row[*c].clone()).collect()
}

fn has_null(values: &[Value]) -> bool {
    values.iter().any(|v| *v == Value::Null)
}

fn key_in(row: &Row) -> Result<Key> {
    match row.first() {
        Some(Value::Int64(n)) => Ok(encode_i64_key(*n)),
        _ => Err(DovetailError::sql("XX000", "the plan gives no key")),
    }
}

pub(crate) struct Writer<'w> {
    cx: &'w Context<'w>,
    tx: &'w mut Tx,
    queue: VecDeque<Event>,
    depth: usize,
    bodies: HashMap<u32, Rc<Vec<Body>>>,
    /// How to find rows by the values of some columns, by the definition of the table.
    lookups: HashMap<(u64, Vec<usize>, Vec<SqlType>), Rc<Plan>>,
}

impl<'w> Writer<'w> {
    /// After an error the caller must undo everything since the start of the statement.
    pub fn run(cx: &'w Context<'w>, tx: &'w mut Tx, planned: &Planned, params: &[Value]) -> Result<Written> {
        Writer::new(cx, tx, 0).statement(planned, params)
    }

    /// Runs an INSERT for each of many sets of parameters as one statement. Returns the number of rows.
    pub fn run_many(
        cx: &'w Context<'w>,
        tx: &'w mut Tx,
        planned: &Planned,
        next: &mut dyn FnMut() -> Result<Option<Vec<Value>>>,
    ) -> Result<u64> {
        let Planned::Insert(insert) = planned else { return Err(DovetailError::sql("XX000", "not an INSERT")) };
        let mut writer = Writer::new(cx, tx, 0);
        let mut affected = 0;
        while let Some(params) = next()? {
            affected += writer.insert(insert, &Env::new(cx, &params))?.affected;
        }
        writer.finish()?;
        Ok(affected)
    }

    fn new(cx: &'w Context<'w>, tx: &'w mut Tx, depth: usize) -> Self {
        Writer { cx, tx, queue: VecDeque::new(), depth, bodies: HashMap::new(), lookups: HashMap::new() }
    }

    fn statement(&mut self, planned: &Planned, params: &[Value]) -> Result<Written> {
        // Queries may use indexes that are not up to date yet.
        self.tx.flush_deltas(self.cx.db)?;
        let env = Env::new(self.cx, params);
        let written = match planned {
            Planned::Select(query) => {
                let rows = collect(&query.plan, None, &env)?;
                Written { affected: rows.len() as u64, rows }
            }
            Planned::Insert(insert) => self.insert(insert, &env)?,
            Planned::Update(update) => self.update(update, &env)?,
            Planned::Delete(delete) => self.delete(delete, &env)?,
        };
        self.finish()?;
        Ok(written)
    }

    fn entry(&self, table: &Table) -> Result<Arc<TableEntry>> {
        debug_assert_ne!(storage_of(table), 0);
        self.cx.entry_of(table).cloned()
    }

    // -----------------------------------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------------------------------

    fn insert(&mut self, insert: &Insert, env: &Env) -> Result<Written> {
        let entry = self.entry(&insert.table)?;
        let rules = self.cx.rules(&entry)?;
        self.tx.write_to(self.cx.db, &entry)?;
        let update = insert.on_conflict.as_ref().and_then(|c| c.update.as_ref());
        let of_update = update.iter().flat_map(|u| u.values.iter().chain(&u.filter));
        run_subqueries_first(exprs_of(&insert.returning).chain(of_update), &insert.table, env)?;
        let mut written = Written { affected: 0, rows: vec![] };
        // Rows that this statement has inserted or updated.
        let mut touched = HashSet::new();
        let has_triggers = self.cx.catalog.triggers.keys().any(|(table, _)| *table == entry.id);
        if has_triggers || plan_reads(&insert.plan, &insert.table) || insert.or_replace {
            for row in collect(&insert.plan, None, env)? {
                self.insert_one(insert, &entry, &rules, row, env, &mut touched, &mut written)?;
            }
        } else {
            run(&insert.plan, None, env, true, &mut |row| {
                self.insert_one(insert, &entry, &rules, std::mem::take(row), env, &mut touched, &mut written)?;
                Ok(true)
            })?;
        }
        Ok(written)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_one(
        &mut self,
        insert: &Insert,
        entry: &Arc<TableEntry>,
        rules: &Rules,
        mut row: Row,
        env: &Env,
        touched: &mut HashSet<Key>,
        written: &mut Written,
    ) -> Result<()> {
        let db = self.cx.db;
        self.fire(entry, TriggerTiming::Before, TriggerEvent::Insert, None, Some(&row))?;
        rules.generate(&mut row, env)?;
        rules.check(entry, &row, env)?;
        let key = loop {
            let key = self.new_key(entry, &row)?;
            let (index, other) = match self.tx.put(db, entry, key, &row, false)? {
                Put::Done => break key,
                // The counter of a table without a key column was behind.
                Put::Conflict { index: None, .. } if entry.key.is_none() => continue,
                Put::Conflict { index, row } => (index, row),
            };
            if insert.or_replace {
                self.delete_row(entry, other, true)?;
                continue;
            }
            let Some(rule) = &insert.on_conflict else { return Err(self.duplicate(entry, index, &row)) };
            let Some(other) = self.arbitrated(entry, rule, index, other, key, &row)? else {
                return Err(self.duplicate(entry, index, &row));
            };
            let Some(update) = &rule.update else { return Ok(()) };
            if touched.contains(&other) {
                return Err(DovetailError::sql("21000", "ON CONFLICT DO UPDATE command cannot affect row a second time"));
            }
            self.tx.lock_row(db, entry, other)?;
            let Some(old) = self.read(entry, other)? else { return Err(conflict()) };
            let mut both = old.clone();
            both.extend(row);
            let scope = Scope::new(&both, None);
            if let Some(filter) = &update.filter {
                if filter.test(&scope, env)? != Some(true) {
                    return Ok(());
                }
            }
            let mut new = old.clone();
            for (column, value) in update.columns.iter().zip(&update.values) {
                new[*column] = eval_owned(value, &scope, env)?;
            }
            let Some((key, new)) = self.update_row(entry, rules, other, &old, new, env)? else { return Ok(()) };
            touched.insert(key);
            written.affected += 1;
            return self.give(&insert.returning, &new, &old, &[], env, written);
        };
        if insert.on_conflict.as_ref().is_some_and(|c| c.update.is_some()) {
            touched.insert(key);
        }
        written.affected += 1;
        if insert.returning.is_some() {
            let nothing = vec![Value::Null; row.len()];
            self.give(&insert.returning, &row, &nothing, &[], env, written)?;
        }
        self.refers(entry, key, None, &row);
        self.after(entry, TriggerEvent::Insert, None, Some(&row));
        Ok(())
    }

    fn give(&self, returning: &Option<Returning>, new: &[Value], old: &[Value], others: &[Value], env: &Env, written: &mut Written) -> Result<()> {
        if let Some(returning) = returning {
            let row = [new, old, others].concat();
            let scope = Scope::new(&row, None);
            written.rows.push(returning.exprs.iter().map(|e| eval_owned(e, &scope, env)).collect::<Result<_>>()?);
        }
        Ok(())
    }

    /// The plans of UPDATE and DELETE may give a row several times. Only the first one counts.
    fn target_rows(&self, plan: &Plan, env: &Env) -> Result<Vec<(Key, Row)>> {
        let mut rows = vec![];
        run(plan, None, env, true, &mut |row| {
            rows.push((key_in(row)?, std::mem::take(row)));
            Ok(true)
        })?;
        if !rows.windows(2).all(|w| w[0].0 < w[1].0) {
            let mut seen = HashSet::new();
            rows.retain(|(key, _)| seen.insert(*key));
        }
        Ok(rows)
    }

    /// If nothing but the row itself has to be changed.
    fn is_plain(&self, entry: &TableEntry) -> bool {
        entry.indexes.is_empty()
            && self.cx.catalog.triggers.keys().all(|(table, _)| *table != entry.id)
            && entry.foreign_keys().next().is_none()
            && self.cx.catalog.references_to(entry.id).is_empty()
    }

    fn update(&mut self, update: &Update, env: &Env) -> Result<Written> {
        let entry = self.entry(&update.table)?;
        let rules = self.cx.rules(&entry)?;
        run_subqueries_first(exprs_of(&update.returning), &update.table, env)?;
        self.tx.write_to(self.cx.db, &entry)?;
        let mut written = Written { affected: 0, rows: vec![] };
        let rows = self.target_rows(&update.plan, env)?;
        let count = update.columns.len();
        let changed = |old: &Row, row: &Row| {
            let mut new = old.clone();
            update.columns.iter().zip(&row[1..]).for_each(|(c, v)| new[*c] = v.clone());
            new
        };
        if rows.len() > 1 && update.returning.is_none() && self.is_plain(&entry) && !entry.key.is_some_and(|k| update.columns.contains(&k)) {
            for chunk in rows.chunks(CHUNK) {
                let (mut keys, mut bytes, mut ends) = (vec![], vec![], vec![]);
                let mut encoded = vec![];
                for (key, row) in chunk {
                    let Some(old) = self.read(&entry, *key)? else { continue };
                    let mut new = changed(&old, row);
                    rules.generate(&mut new, env)?;
                    rules.check(&entry, &new, env)?;
                    encode_row(&entry.schema, self.tx.id(), 0, &new, &mut encoded)?;
                    bytes.extend_from_slice(&encoded);
                    ends.push(bytes.len());
                    keys.push(*key);
                }
                written.affected += self.tx.write_many(self.cx.db, &entry, &keys, Some((&bytes, &ends)))?;
            }
            return Ok(written);
        }
        for (key, row) in rows {
            // A trigger or a foreign key may have deleted it since.
            let Some(old) = self.read(&entry, key)? else { continue };
            let new = changed(&old, &row);
            let Some((_, new)) = self.update_row(&entry, &rules, key, &old, new, env)? else { continue };
            written.affected += 1;
            self.give(&update.returning, &new, &old, &row[count + 1..], env, &mut written)?;
        }
        Ok(written)
    }

    fn delete(&mut self, delete: &Delete, env: &Env) -> Result<Written> {
        let entry = self.entry(&delete.table)?;
        run_subqueries_first(exprs_of(&delete.returning), &delete.table, env)?;
        self.tx.write_to(self.cx.db, &entry)?;
        let mut written = Written { affected: 0, rows: vec![] };
        let rows = self.target_rows(&delete.plan, env)?;
        if rows.len() > 1 && delete.returning.is_none() && self.is_plain(&entry) {
            let keys: Vec<Key> = rows.into_iter().map(|(key, _)| key).collect();
            written.affected = self.tx.write_many(self.cx.db, &entry, &keys, None)?;
            return Ok(written);
        }
        let needs_old = delete.returning.is_some();
        for (key, row) in rows {
            let Some(old) = self.delete_row(&entry, key, needs_old)? else { continue };
            written.affected += 1;
            if needs_old {
                let nothing = vec![Value::Null; old.len()];
                self.give(&delete.returning, &nothing, &old, &row[1..], env, &mut written)?;
            }
        }
        Ok(written)
    }

    // -----------------------------------------------------------------------------------------
    // Rows
    // -----------------------------------------------------------------------------------------

    fn read(&self, entry: &TableEntry, key: Key) -> Result<Option<Row>> {
        self.cx.db.read_row(entry, &key, &self.tx.snapshot, |row| row.decode_all())
    }

    fn new_key(&self, entry: &TableEntry, row: &[Value]) -> Result<Key> {
        Ok(encode_i64_key(match entry.key {
            Some(column) => match row[column] {
                Value::Int64(n) => n,
                _ => return Err(DovetailError::sql("XX000", "the key of a row is not an integer")),
            },
            None => entry.state.next_key.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }))
    }

    /// Another row has the same value in a unique index, or the same key.
    fn duplicate(&self, entry: &TableEntry, index: Option<usize>, row: &[Value]) -> DovetailError {
        let (name, columns) = match index {
            Some(i) => (entry.indexes[i].name.clone(), entry.indexes[i].columns()),
            None => entry.primary_key().map_or((String::new(), vec![]), |(c, columns)| (c.name.clone(), columns.to_vec())),
        };
        let name = split_name(&name).1;
        let detail = format!("{} already exists.", key_text(entry, &columns, &pick(row, &columns), self.cx));
        let message = format!("duplicate key value violates unique constraint \"{name}\"");
        DovetailError::Violation(Box::new(violation("23505", message, detail, entry, name)))
    }

    /// The row that ON CONFLICT is about, if one of its indexes has the conflict.
    fn arbitrated(&self, entry: &TableEntry, rule: &OnConflict, index: Option<usize>, other: Key, key: Key, row: &[Value]) -> Result<Option<Key>> {
        let Some(arbiters) = &rule.arbiters else { return Ok(Some(other)) };
        let found = index.map_or(Arbiter::Key, Arbiter::Index);
        if arbiters.contains(&found) {
            return Ok(Some(other));
        }
        // Another index has a conflict too, but those of the clause come first.
        let mut bytes = vec![];
        encode_row(&entry.schema, self.tx.id(), 0, row, &mut bytes)?;
        for arbiter in arbiters {
            let other = match arbiter {
                Arbiter::Key => {
                    let is_live = entry.tree.get_with(&key, |r| row_xmin_xmax(r).is_some_and(|(_, xmax)| xmax == 0))?;
                    (is_live == Some(true)).then_some(key)
                }
                Arbiter::Index(i) => match entry.indexes[*i].unique_key(&entry.schema, &bytes)? {
                    Some(value) => entry.indexes[*i].other_row_with(&value, &key)?,
                    None => None,
                },
            };
            if other.is_some() {
                return Ok(other);
            }
        }
        Ok(None)
    }

    /// Replaces a row and returns the new one with its key, or nothing if a trigger has deleted the old one.
    fn update_row(&mut self, entry: &Arc<TableEntry>, rules: &Rules, key: Key, old: &Row, mut new: Row, env: &Env) -> Result<Option<(Key, Row)>> {
        let db = self.cx.db;
        if self.fire(entry, TriggerTiming::Before, TriggerEvent::Update, Some(old), Some(&new))? && self.read(entry, key)?.as_ref() != Some(old) {
            let message = "tuple to be updated was already modified by an operation triggered by the current command";
            return Err(DovetailError::sql("27000", message));
        }
        rules.generate(&mut new, env)?;
        rules.check(entry, &new, env)?;
        let new_key = if entry.key.is_some() { self.new_key(entry, &new)? } else { key };
        if new_key != key && !self.tx.delete(db, entry, key)? {
            return Ok(None);
        }
        if let Put::Conflict { index, .. } = self.tx.put(db, entry, new_key, &new, new_key == key)? {
            return Err(self.duplicate(entry, index, &new));
        }
        self.refers(entry, new_key, Some(old), &new);
        self.lose(entry, key, old, Some(&new))?;
        self.after(entry, TriggerEvent::Update, Some(old), Some(&new));
        Ok(Some((new_key, new)))
    }

    /// Deletes a row and returns it, or an empty one unless `needs_old`. The result is `None` if there is
    /// no such row anymore.
    fn delete_row(&mut self, entry: &Arc<TableEntry>, key: Key, needs_old: bool) -> Result<Option<Row>> {
        let has_triggers = self.cx.catalog.triggers.keys().any(|(table, _)| *table == entry.id);
        if !needs_old && !has_triggers && self.cx.catalog.references_to(entry.id).is_empty() {
            return Ok(self.tx.delete(self.cx.db, entry, key)?.then(Row::new));
        }
        let Some(old) = self.read(entry, key)? else { return Ok(None) };
        self.fire(entry, TriggerTiming::Before, TriggerEvent::Delete, Some(&old), None)?;
        if !self.tx.delete(self.cx.db, entry, key)? {
            return Ok(None);
        }
        self.lose(entry, key, &old, None)?;
        self.after(entry, TriggerEvent::Delete, Some(&old), None);
        Ok(Some(old))
    }

    // -----------------------------------------------------------------------------------------
    // Triggers
    // -----------------------------------------------------------------------------------------

    fn triggers(&self, entry: &TableEntry, timing: TriggerTiming, event: TriggerEvent) -> Vec<Arc<Trigger>> {
        if self.cx.catalog.triggers.is_empty() {
            return vec![];
        }
        let all = self.cx.catalog.triggers.range((entry.id, String::new())..).take_while(|((table, _), _)| *table == entry.id);
        all.map(|(_, t)| t).filter(|t| t.timing == timing && t.event == event).cloned().collect()
    }

    /// Runs the triggers for a row and returns if there were any.
    fn fire(&mut self, entry: &Arc<TableEntry>, timing: TriggerTiming, event: TriggerEvent, old: Option<&Row>, new: Option<&Row>) -> Result<bool> {
        let triggers = self.triggers(entry, timing, event);
        for trigger in &triggers {
            if self.depth >= MAX_DEPTH {
                return Err(DovetailError::sql("54001", format!("triggers call each other more than {MAX_DEPTH} times")));
            }
            let bodies = match self.bodies.get(&trigger.id) {
                Some(bodies) => bodies.clone(),
                None => {
                    let bodies = Rc::new(compile(entry, trigger)?);
                    self.bodies.insert(trigger.id, bodies.clone());
                    bodies
                }
            };
            for body in &*bodies {
                let value = |(is_new, column): &(bool, usize)| {
                    let row = if *is_new { new } else { old };
                    row.map_or(Value::Null, |row| row[*column].clone())
                };
                let params: Vec<Value> = body.params.iter().map(value).collect();
                let (planned, _) = plan(self.cx, &body.statement, body.types.clone())?;
                Writer::new(self.cx, self.tx, self.depth + 1).statement(&planned, &params)?;
            }
        }
        Ok(!triggers.is_empty())
    }

    fn after(&mut self, entry: &Arc<TableEntry>, event: TriggerEvent, old: Option<&Row>, new: Option<&Row>) {
        if !self.triggers(entry, TriggerTiming::After, event).is_empty() {
            let copy = |row: Option<&Row>| row.map(|r| Rc::new(r.clone()));
            self.queue.push_back(Event::After { table: entry.clone(), event, old: copy(old), new: copy(new) });
        }
    }

    // -----------------------------------------------------------------------------------------
    // Foreign keys
    // -----------------------------------------------------------------------------------------

    /// The row may refer to others.
    fn refers(&mut self, entry: &Arc<TableEntry>, key: Key, old: Option<&Row>, new: &Row) {
        for (i, constraint) in entry.constraints.iter().enumerate() {
            let ConstraintKind::ForeignKey(foreign) = &constraint.kind else { continue };
            let values = pick(new, &foreign.columns);
            if has_null(&values) || old.is_some_and(|old| pick(old, &foreign.columns) == values) {
                continue;
            }
            // Many rows after each other often refer to the same one.
            if let Some(Event::Needs { child, constraint, values: last, keys }) = self.queue.back_mut() {
                if *constraint == i && *last == values && Arc::ptr_eq(child, entry) {
                    keys.push(key);
                    continue;
                }
            }
            self.queue.push_back(Event::Needs { child: entry.clone(), constraint: i, keys: vec![key], values });
        }
    }

    /// Others may refer to the old values of the row, which has been changed already.
    fn lose(&mut self, entry: &Arc<TableEntry>, key: Key, old: &Row, new: Option<&Row>) -> Result<()> {
        for (child, constraint) in self.cx.catalog.references_to(entry.id) {
            let foreign = foreign_key(&child, constraint)?;
            let values = pick(old, &foreign.ref_columns);
            let new = new.map(|new| pick(new, &foreign.ref_columns));
            if has_null(&values) || new.as_ref() == Some(&values) {
                continue;
            }
            if self.tx.is_shared(self.cx.db, entry, key) {
                return Err(conflict());
            }
            self.queue.push_back(Event::Lost { child, constraint, parent: entry.clone(), old: values, new });
        }
        Ok(())
    }

    /// Everything that was put off until the end of the statement.
    fn finish(&mut self) -> Result<()> {
        while let Some(event) = self.queue.pop_front() {
            match event {
                Event::Needs { child, constraint, keys, values } => self.check_parent(&child, constraint, &keys, &values)?,
                Event::Lost { child, constraint, parent, old, new } => self.follow(&child, constraint, &parent, &old, new)?,
                Event::After { table, event, old, new } => {
                    self.fire(&table, TriggerTiming::After, event, old.as_deref(), new.as_deref())?;
                }
            }
        }
        Ok(())
    }

    /// The keys of rows with these values in the columns, as they are committed now or in this
    /// transaction. `types` are those of the values.
    fn find(&mut self, entry: &Arc<TableEntry>, columns: &[usize], values: &[Value], types: Vec<SqlType>) -> Result<Vec<Key>> {
        let db = self.cx.db;
        self.tx.flush_deltas(db)?;
        // Older versions of rows are kept for the snapshot of the transaction, which is older than this one.
        let snapshot = Snapshot { txn_id: self.tx.id(), read_ts: db.txn_mgr.current_commit_ts() };
        let latest = Context::new(db, self.cx.session, self.cx.catalog.clone(), snapshot, self.cx.now);
        let id = (entry.definition, columns.to_vec(), types);
        let plan = match self.lookups.get(&id) {
            Some(plan) => plan.clone(),
            None => {
                let equal = columns.iter().enumerate().map(|(i, c)| Ast::BinaryOp {
                    left: Box::new(Ast::Column { table: None, name: entry.schema.columns[*c].name.clone(), at: At::NOWHERE }),
                    op: BinaryOp::Eq,
                    right: Box::new(Ast::Param(i + 1)),
                });
                let all = equal.reduce(|a, b| Ast::BinaryOp { left: Box::new(a), op: BinaryOp::And, right: Box::new(b) });
                let stmt = DeleteStmt {
                    ctes: vec![],
                    table_name: entry.name().to_owned(),
                    alias: None,
                    using: None,
                    joins: vec![],
                    where_clause: all,
                    returning: None,
                };
                let (table, rules) = (latest.plan_table(entry), latest.rules(entry)?);
                let plan = Analyzer::new(&latest, id.2.clone()).delete(&stmt, target(entry, &table, &rules))?.plan;
                let plan = Rc::new(plan);
                self.lookups.insert(id, plan.clone());
                plan
            }
        };
        collect(&plan, None, &Env::new(&latest, values))?.iter().map(key_in).collect()
    }

    fn check_parent(&mut self, child: &Arc<TableEntry>, constraint: usize, keys: &[Key], values: &[Value]) -> Result<()> {
        let foreign = foreign_key(child, constraint)?;
        let Some(parent) = self.cx.catalog.table_with_id(foreign.table).cloned() else {
            return Err(DovetailError::sql("XX000", "the table of a foreign key is missing"));
        };
        let types = foreign.columns.iter().map(|c| child.columns[*c].ty.clone()).collect::<Vec<_>>();
        if let Some(row) = self.find(&parent, &foreign.ref_columns, values, types)?.first() {
            self.tx.share_row(self.cx.db, &parent, *row);
            let owners = self.cx.db.exclusive.owners(parent.table_id(), *row);
            if let Some(holder) = owners.into_iter().find(|id| *id != self.tx.id()) {
                let (block, keys) = lock_block(*row);
                note_blocker(Blocker { table: parent.table_id(), block, keys, holder, is_share: false });
                return Err(conflict());
            }
            // Whoever changes the row from now on finds the share. Somebody may have done it just before.
            let expected = self.latest_values(&parent, *row, &foreign.ref_columns)?;
            let current = parent.tree.get_with(row, |bytes| {
                let view = RowView::new(bytes, &parent.schema).ok()?;
                (view.xmax() == 0).then(|| pick(&view.decode_all(), &foreign.ref_columns))
            })?;
            return if current.flatten() == expected { Ok(()) } else { Err(conflict()) };
        }
        // It does not matter anymore if the rows have changed since.
        let mut is_needed = false;
        for key in keys {
            is_needed = is_needed || self.latest_values(child, *key, &foreign.columns)?.as_deref() == Some(values);
        }
        if !is_needed {
            return Ok(());
        }
        let (table, name) = (split_name(child.name()).1, &child.constraints[constraint].name);
        let message = format!("insert or update on table \"{table}\" violates foreign key constraint \"{name}\"");
        let detail = format!("{} is not present in table \"{}\".", key_text(child, &foreign.columns, values, self.cx), split_name(parent.name()).1);
        Err(DovetailError::Violation(Box::new(violation("23503", message, detail, child, name))))
    }

    fn latest_values(&self, entry: &TableEntry, key: Key, columns: &[usize]) -> Result<Option<Vec<Value>>> {
        let db = self.cx.db;
        let snapshot = Snapshot { txn_id: self.tx.id(), read_ts: db.txn_mgr.current_commit_ts() };
        db.read_row(entry, &key, &snapshot, |row| pick(&row.decode_all(), columns))
    }

    /// Does what a foreign key wants after the row that it refers to has changed or gone.
    fn follow(&mut self, child: &Arc<TableEntry>, constraint: usize, parent: &Arc<TableEntry>, old: &[Value], new: Option<Vec<Value>>) -> Result<()> {
        let foreign = foreign_key(child, constraint)?.clone();
        let types: Vec<SqlType> = foreign.ref_columns.iter().map(|c| parent.columns[*c].ty.clone()).collect();
        let action = if new.is_some() { foreign.on_update } else { foreign.on_delete };
        if action == ForeignKeyAction::NoAction && !self.find(parent, &foreign.ref_columns, old, types.clone())?.is_empty() {
            // Another row has taken the place.
            return Ok(());
        }
        let rows = self.find(child, &foreign.columns, old, types.clone())?;
        if rows.is_empty() {
            return Ok(());
        }
        let name = &child.constraints[constraint].name;
        let refuse = |code, what: &str, still: &str| {
            let (table, other) = (split_name(parent.name()).1, split_name(child.name()).1);
            let message = format!("update or delete on table \"{table}\" violates {what}foreign key constraint \"{name}\" on table \"{other}\"");
            let detail = format!("{} is {still}referenced from table \"{other}\".", key_text(parent, &foreign.ref_columns, old, self.cx));
            Err(DovetailError::Violation(Box::new(violation(code, message, detail, child, name))))
        };
        match action {
            ForeignKeyAction::NoAction => return refuse("23503", "", "still "),
            ForeignKeyAction::Restrict => return refuse("23001", "RESTRICT setting of ", ""),
            _ => {}
        }
        let (rules, plan_table) = (self.cx.rules(child)?, self.cx.plan_table(child));
        let env = Env::new(self.cx, &[]);
        for key in rows {
            if let (ForeignKeyAction::Cascade, None) = (action, &new) {
                self.delete_row(child, key, false)?;
                continue;
            }
            // Fails if only others see the row as it is now.
            let Some(before) = self.read(child, key)? else { return Err(conflict()) };
            let mut after = before.clone();
            for (i, column) in foreign.columns.iter().enumerate() {
                let to = &plan_table.columns[*column];
                after[*column] = match (action, &new) {
                    (ForeignKeyAction::Cascade, Some(new)) => {
                        // The columns may have different types.
                        dovetail_query::cast::cast(new[i].clone(), &types[i], &to.ty, false, self.cx)?
                    }
                    (ForeignKeyAction::SetDefault, _) => match &rules.columns[*column].default {
                        Some(default) => {
                            let value = Analyzer::new(self.cx, vec![]).default_value(default, &to.name, &to.ty)?;
                            eval_owned(&value, &Scope::new(&[], None), &env)?
                        }
                        None => Value::Null,
                    },
                    _ => Value::Null,
                };
            }
            self.update_row(child, &rules, key, &before, after, &env)?;
        }
        Ok(())
    }
}

fn foreign_key(entry: &TableEntry, constraint: usize) -> Result<&ForeignKey> {
    match entry.constraints.get(constraint).map(|c| &c.kind) {
        Some(ConstraintKind::ForeignKey(key)) => Ok(key),
        _ => Err(DovetailError::sql("XX000", "the constraint is not a foreign key")),
    }
}

/// The key of a row as a number, for messages and system columns.
pub(crate) fn key_number(key: &Key) -> i64 {
    decode_i64_key(key)
}
