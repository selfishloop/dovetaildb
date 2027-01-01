//! Runs INSERT, UPDATE, DELETE and MERGE: constraints, foreign keys and triggers.
//!
//! The rows are found before the first one is written, so that a statement does not see its own changes.
//! Foreign keys are checked at the end of a statement, and what they and AFTER triggers change is done by
//! the same functions as the statement itself. All of it waits in one queue, as in PostgreSQL.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use dovetail_common::stack;
use dovetail_common::{ValueRef, check_query_canceled, DovetailError, Result, SqlType, TableId, Value};
use dovetail_query::analyze::write::{Arbiter, Change, Delete, Insert, Main, Merge, MergeStep, OnConflict, Returning, Update, Work};
use dovetail_query::analyze::view::ViewCheck;
use dovetail_query::analyze::{Analyzer, Query};
use dovetail_query::array::Array;
use dovetail_query::eval::{eval_owned, Env, Scope};
use dovetail_query::exec::{collect, run};
use dovetail_query::parallel::one_ahead;
use dovetail_query::plan::{ByKey, Expr, Plan, Row, SubqueryKind, Table};
use dovetail_query::profile::key as key_of;
use dovetail_sql::lexer::{tokenize, tokens_to_sql, Token};
use dovetail_sql::{parse_sql, At, BinaryOp, DeleteStmt, Expr as Ast, ForeignKeyAction, MergeWhen, Statement, TriggerEvent, TriggerFiring, TriggerTiming};
use dovetail_storage::{decode_i64_key, encode_i64_key, encode_row, row_xmin_xmax, RowView};
use dovetail_txn::lock_manager::{lock_block, note_blocker, Blocker, LockKind};
use dovetail_txn::Snapshot;

use crate::catalog::{Constraint, ConstraintKind, ForeignKey, TableEntry, Trigger};
use crate::deferred::{Check, ConstraintId};
use crate::read::{int, set, Walk};
use crate::rules::{index_key_text, key_text, storage_of, violation, Rules};
use crate::session::{are_current, split_name, Context, PlanSettings};
use crate::Database;
use crate::tx::{conflict, Key, Put, Rewrite, Tx};

/// Triggers that run because of others.
const MAX_DEPTH: usize = 16;
/// Rows that are written at once if nothing else has to be done for them.
const CHUNK: usize = 4096;
/// Rows that refer to one of so many others are looked for at once.
const LOST_ROWS: usize = 16384;

/// Names and types of the rows that a statement returns.
pub(crate) fn columns(work: &Work) -> &[(String, SqlType)] {
    match &work.main {
        Main::Select(query) => &query.columns,
        Main::Change(change) => change.returning().map_or(&[], |r| &r.columns),
    }
}

/// The query, if the statement is nothing else.
pub(crate) fn only_query(work: &Work) -> Option<&Query> {
    match &work.main {
        Main::Select(query) if work.first.is_empty() && work.last.is_empty() => Some(query),
        _ => None,
    }
}

/// For `EXPLAIN ANALYZE`: the rows of a plan were found without running its steps one by one.
fn note_joint(plan: &Plan, rows: u64, removed: Option<u64>, start: Option<Instant>, env: &Env) {
    if let (Some(profile), Some(start)) = (&env.profile, start) {
        profile.ran_jointly(key_of(plan), rows, removed, start);
    }
}

fn changes(work: &Work) -> impl Iterator<Item = &Change> {
    let main = match &work.main {
        Main::Select(_) => None,
        Main::Change(change) => Some(change),
    };
    work.first.iter().map(|(_, c)| c).chain(main).chain(work.last.iter().map(|(_, c)| c))
}

/// All plans of a statement.
pub(crate) fn plans(work: &Work) -> impl Iterator<Item = &Plan> {
    let query = match &work.main {
        Main::Select(query) => Some(&query.plan),
        Main::Change(_) => None,
    };
    changes(work).map(Change::plan).chain(query)
}

/// Makes the plan of a query or a statement that changes rows, and finds the types of its parameters.
pub(crate) fn plan(cx: &Context, stmt: &Statement, types: Vec<SqlType>) -> Result<(Work, Vec<SqlType>)> {
    let analyzer = Analyzer::new(cx, types);
    let work = analyzer.statement(stmt)?;
    Ok((work, analyzer.param_types()))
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
    /// The same for many rows and constraints on a single integer column, which together are much faster.
    NeedsIds { child: Arc<TableEntry>, rows: Vec<Reference> },
    /// The row that others may refer to has other values.
    Lost { child: Arc<TableEntry>, constraint: usize, parent: Arc<TableEntry>, old: Vec<Value>, new: Vec<Value> },
    /// Rows that others may refer to are gone. `old` has the values of all of them, one row after the other.
    Gone { child: Arc<TableEntry>, constraint: usize, parent: Arc<TableEntry>, old: Vec<Value> },
    /// Another row had the same unique key as this one.
    Same { table: Arc<TableEntry>, index: usize, key: Key },
    After { table: Arc<TableEntry>, triggers: Vec<Arc<Trigger>>, old: Option<Rc<Row>>, new: Option<Rc<Row>> },
}

/// Rows of an INSERT that are written together.
#[derive(Default)]
struct NewRows {
    keys: Vec<Key>,
    /// One row after the other, and where they end.
    bytes: Vec<u8>,
    ends: Vec<usize>,
    row: Vec<u8>,
}

impl NewRows {
    const MOST: usize = 256;
    const MOST_BYTES: usize = 64 << 10;
}

/// The row `key` refers to the row whose integer column has the value `id`.
struct Reference {
    constraint: u32,
    key: Key,
    id: i64,
}

/// From so many references on, a statement checks them before its end.
const MOST_REFERENCES: usize = 1 << 16;

/// A statement in a trigger, with the columns of NEW (`true`) and OLD that are its parameters.
struct Body {
    statement: Statement,
    params: Vec<(bool, usize)>,
    types: Vec<SqlType>,
    planned: Mutex<Option<Arc<Planned>>>,
}

/// The plan of a statement in a trigger and what it was made for.
struct Planned {
    work: Work,
    used: Vec<(u64, Arc<TableEntry>)>,
    settings: Arc<PlanSettings>,
}

impl Body {
    fn params(&self, old: Option<&Row>, new: Option<&Row>) -> Vec<Value> {
        let value = |(is_new, column): &(bool, usize)| {
            let row = if *is_new { new } else { old };
            row.map_or(Value::Null, |row| row[*column].clone())
        };
        self.params.iter().map(value).collect()
    }

    /// The plan: the last one if it is still good. The catalog stays the same for the whole statement.
    fn plan(&self, cx: &Context) -> Result<Arc<Planned>> {
        if let Some(planned) = &*self.planned.lock().unwrap() {
            if cx.session.has_plan_settings(&planned.settings) && are_current(&planned.used) {
                return Ok(planned.clone());
            }
        }
        let before = cx.used.borrow().len();
        let (work, _) = plan(cx, &self.statement, self.types.clone())?;
        let used = cx.used.borrow()[before..].to_vec();
        let planned = Arc::new(Planned { work, used, settings: cx.session.plan_settings() });
        *self.planned.lock().unwrap() = Some(planned.clone());
        Ok(planned)
    }

    /// Begins to use what an earlier statement has left.
    fn adopt(&self, cx: &Context) {
        let mut planned = self.planned.lock().unwrap();
        let is_same = |entry: &TableEntry| cx.catalog.by_id.get(&entry.table_id()).is_some_and(|e| e.definition == entry.definition);
        if !planned.as_ref().is_some_and(|p| p.used.iter().all(|(_, entry)| is_same(entry))) {
            *planned = None;
        } else if let (Some(planned), Some(reads)) = (&*planned, &cx.reads) {
            reads.borrow_mut().extend(planned.used.iter().map(|(_, entry)| entry.clone()));
        }
    }
}

/// A trigger that is ready to run.
pub(crate) struct Compiled {
    /// A query that gives a row if the condition is true.
    condition: Option<Body>,
    bodies: Vec<Body>,
}

/// What the last statements of a session have compiled, by the number of the trigger, with the version of the
/// catalog and the definition of the table.
pub(crate) type CompiledTriggers = HashMap<u32, (u64, u64, Arc<Compiled>)>;

/// How a session finds rows by the values of some columns, by the definition of the table, the columns and the
/// types of the values.
pub(crate) type KeptLookups = HashMap<(u64, Vec<usize>, Vec<SqlType>), Arc<Lookup>>;

/// More than so many are not kept.
const MOST_LOOKUPS: usize = 256;

pub(crate) struct Lookup {
    plan: Plan,
    used: Vec<(u64, Arc<TableEntry>)>,
    settings: Arc<PlanSettings>,
}

fn compile(entry: &TableEntry, trigger: &Trigger) -> Result<Compiled> {
    for column in &trigger.columns {
        if entry.schema.column_index(column).is_none() {
            let table = split_name(entry.name()).1;
            return Err(DovetailError::sql("42703", format!("column \"{column}\" of relation \"{table}\" does not exist")));
        }
    }
    let condition = trigger.condition.as_ref().map(|sql| compile_all(entry, trigger, &[format!("SELECT 1 WHERE ({sql})")]));
    let condition = condition.transpose()?.and_then(|mut one| one.pop());
    for (is_new, _) in condition.iter().flat_map(|c: &Body| &c.params) {
        let (without, event, row) = if *is_new { (TriggerEvent::Delete, "DELETE", "NEW") } else { (TriggerEvent::Insert, "INSERT", "OLD") };
        if trigger.events.contains(&without) {
            return Err(DovetailError::sql("42P17", format!("{event} trigger's WHEN condition cannot reference {row} values")));
        }
    }
    Ok(Compiled { condition, bodies: compile_all(entry, trigger, &trigger.bodies)? })
}

fn compile_all(entry: &TableEntry, trigger: &Trigger, statements: &[String]) -> Result<Vec<Body>> {
    let mut bodies = vec![];
    for sql in statements {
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
            // With several events all its columns are NULL for those that do not have it.
            if trigger.events == [if is_new { TriggerEvent::Delete } else { TriggerEvent::Insert }] {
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
        if !matches!(statement, Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)) {
            return Err(DovetailError::unsupported("a trigger with other statements than SELECT, INSERT, UPDATE, DELETE and MERGE"));
        }
        let types = params.iter().map(|(_, column)| entry.columns[*column].ty.clone()).collect();
        bodies.push(Body { statement, params, types, planned: Mutex::default() });
    }
    Ok(bodies)
}

/// Checks the statements of a new trigger as far as that is possible without a row.
pub(crate) fn check_trigger(entry: &TableEntry, trigger: &Trigger) -> Result<()> {
    compile(entry, trigger).map(|_| ())
}

fn plan_condition(cx: &Context, condition: &Body) -> Result<Arc<Planned>> {
    condition.plan(cx).map_err(|e| {
        let message = e.to_string();
        match message.find("argument of WHERE must") {
            Some(at) if e.sqlstate() == "42804" => DovetailError::sql("42804", message[at..].replacen("WHERE", "WHEN", 1)),
            _ => e,
        }
    })
}

/// Checks the names and types in the condition of a new trigger.
pub(crate) fn check_condition(cx: &Context, entry: &TableEntry, trigger: &Trigger) -> Result<()> {
    match compile(entry, trigger)?.condition {
        Some(condition) => plan_condition(cx, &condition).map(|_| ()),
        None => Ok(()),
    }
}

/// If a trigger names a column in front of its body.
pub(crate) fn is_in_definition(entry: &TableEntry, trigger: &Trigger, column: usize) -> bool {
    trigger.columns.contains(&entry.schema.columns[column].name)
        || compile(entry, trigger).is_ok_and(|t| t.condition.is_some_and(|c| c.params.iter().any(|(_, at)| *at == column)))
}

/// If a subquery in one of the expressions reads the table.
fn reads(e: &Expr, table: &Table) -> bool {
    e.any(&mut |e, _| matches!(e, Expr::Subquery(q) if plan_reads(&q.plan, table)))
}

fn plan_reads(plan: &Plan, table: &Table) -> bool {
    let mut found = false;
    read_tables(plan, &mut |read| found |= read.oid == table.oid);
    found
}

/// If a statement may look for something in a GIN or full-text index that waits for changes.
fn may_use_lists(tx: &Tx, work: &Work) -> bool {
    let mut found = false;
    let mut look = |plan: &Plan| read_tables(plan, &mut |table| found = found || !table.handle.is::<TableId>() || tx.has_deltas(storage_of(table)));
    if let Main::Select(query) = &work.main {
        look(&query.plan);
    }
    for change in changes(work) {
        let plan = change.plan();
        match plan.by_key() {
            // The row itself is found in the table.
            Some(by_key) => std::iter::once(by_key.key).chain(by_key.filter).chain(by_key.exprs).for_each(|e| e.each_subquery(&mut |q| look(&q.plan))),
            None => look(plan),
        }
        change.exprs().iter().for_each(|e| e.each_subquery(&mut |q| look(&q.plan)));
    }
    found
}

/// Calls `f` for the tables that a plan and the subqueries in it read.
fn read_tables(plan: &Plan, f: &mut dyn FnMut(&Arc<Table>)) {
    use dovetail_query::plan::Source;
    fn in_source(source: &Source, f: &mut dyn FnMut(&Arc<Table>)) {
        if stack::is_low() {
            return stack::grow(|| in_source(source, f));
        }
        match source {
            Source::Scan(scan) => f(&scan.table),
            Source::Join(join) => {
                in_source(&join.left, f);
                in_source(&join.right, f);
            }
            Source::Lookup { source, .. } | Source::Filter { source, .. } => in_source(source, f),
            // `any` finds those.
            _ => {}
        }
    }
    plan.any(&mut |p| {
        if let Plan::Source { source, .. } = p {
            in_source(source, f);
        }
        false
    });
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

fn conditions(checks: &[ViewCheck]) -> impl Iterator<Item = &Expr> {
    checks.iter().map(|c| &c.condition)
}

/// Checks a row that was written through views. As in PostgreSQL, this comes behind all constraints.
fn check_views(checks: &[ViewCheck], row: &Row, env: &Env) -> Result<()> {
    for check in checks {
        if check.condition.test(&Scope::new(row, None), env)? != Some(true) {
            return Err(DovetailError::sql("44000", format!("new row violates check option for view \"{}\"", check.view)));
        }
    }
    Ok(())
}

fn pick(row: &[Value], columns: &[usize]) -> Vec<Value> {
    columns.iter().map(|c| row[*c].clone()).collect()
}

/// The same from the bytes of a row, without the other values.
fn pick_from(row: &RowView, columns: &[usize]) -> Vec<Value> {
    columns.iter().map(|c| row.get_value(*c).to_owned()).collect()
}

fn has_null(values: &[Value]) -> bool {
    values.iter().any(|v| *v == Value::Null)
}

fn key_in(row: &[Value]) -> Result<Key> {
    match row.first() {
        Some(Value::Int64(n)) => Ok(encode_i64_key(*n)),
        _ => Err(DovetailError::sql("XX000", "the plan gives no key")),
    }
}

/// New rows in the form in which they are stored, with their keys.
#[derive(Default)]
struct Encoded {
    keys: Vec<Key>,
    bytes: Vec<u8>,
    ends: Vec<usize>,
    /// The row that [`Encoded::push`] adds
    last: Vec<u8>,
}

impl Encoded {
    fn push(&mut self, key: Key) {
        self.bytes.extend_from_slice(&self.last);
        self.ends.push(self.bytes.len());
        self.keys.push(key);
    }

    /// Replaces the rows of the table by these and forgets them.
    fn write(&mut self, tx: &mut Tx, db: &Database, entry: &Arc<TableEntry>) -> Result<u64> {
        let count = tx.write_many(db, entry, &self.keys, Some((&self.bytes, &self.ends)))?;
        self.clear();
        Ok(count)
    }

    fn clear(&mut self) {
        self.keys.clear();
        self.bytes.clear();
        self.ends.clear();
    }
}

/// What is known of a plan for a row by its key, and memory for the values of the row.
pub(crate) struct Room {
    is_pure: bool,
    /// The slots of the row that the filter and the results use.
    used: Vec<usize>,
    row: Row,
    values: Vec<Value>,
}

impl Room {
    pub fn new(plan: &ByKey) -> Room {
        let (mut is_pure, mut used) = (true, vec![]);
        for e in plan.filter.iter().chain(&plan.exprs[1..]) {
            is_pure &= e.is_pure();
            e.columns(&mut |c| if !used.contains(&c) { used.push(c) });
        }
        Room { is_pure, used, row: vec![], values: vec![] }
    }
}

/// Changes or deletes the row that a plan finds by its key, in a single visit. Only for a table where
/// nothing else has to be changed. Returns the number of rows, or nothing if it must be done step by
/// step, which also finds out why.
pub(crate) fn rewrite(db: &Database, tx: &mut Tx, entry: &Arc<TableEntry>, plan: &ByKey, update: Option<(&[usize], &Rules)>, env: &Env, room: &mut Room) -> Result<Option<u64>> {
    if update.is_some_and(|(columns, rules)| !rules.are_pure || entry.key.is_some_and(|k| columns.contains(&k))) || !room.is_pure {
        return Ok(None);
    }
    let Some(number) = int(&eval_owned(plan.key, &Scope::new(&[], None), env)?) else { return Ok(Some(0)) };
    let id = tx.id();
    let is_changed = tx.rewrite(db, entry, encode_i64_key(number), |old, out| {
        if plan.filter.is_none() && update.is_none() {
            return Ok(Rewrite::Delete);
        }
        let view = RowView::new(old, &entry.schema)?;
        if let Some((columns, _)) = update.filter(|(_, rules)| rules.allow_numbers()) {
            // Only the values that are used, and only the bytes that change.
            let (count, Room { used, row, values, .. }) = (entry.schema.columns.len(), &mut *room);
            row.resize(count + 1, Value::Null);
            used.iter().for_each(|c| set(&mut row[*c], if *c < count { view.get_value(*c) } else { ValueRef::Int64(number) }));
            let scope = Scope::new(row, None);
            if let Some(filter) = plan.filter {
                if filter.test(&scope, env)? != Some(true) {
                    return Ok(Rewrite::Nothing);
                }
            }
            values.clear();
            for e in &plan.exprs[1..] {
                values.push(eval_owned(e, &scope, env)?);
            }
            out.clear();
            if view.push_changed(id, columns.iter().copied().zip(&*values), out) {
                return Ok(Rewrite::Update);
            }
        }
        let mut row = Row::with_capacity(entry.schema.columns.len() + 1);
        row.extend((0..entry.schema.columns.len()).map(|i| view.get_value(i).to_owned()));
        row.push(Value::Int64(number));
        let scope = Scope::new(&row, None);
        if let Some(filter) = plan.filter {
            if filter.test(&scope, env)? != Some(true) {
                return Ok(Rewrite::Nothing);
            }
        }
        let Some((columns, rules)) = update else { return Ok(Rewrite::Delete) };
        let values = plan.exprs[1..].iter().map(|e| eval_owned(e, &scope, env)).collect::<Result<Vec<_>>>()?;
        row.pop();
        columns.iter().zip(values).for_each(|(c, v)| row[*c] = v);
        rules.generate(&mut row, env)?;
        rules.check(entry, &row, env)?;
        encode_row(&entry.schema, id, 0, &row, out)?;
        Ok(Rewrite::Update)
    })?;
    Ok(is_changed.map(u64::from))
}

/// What a statement and the triggers that it runs have prepared.
#[derive(Default)]
struct Known {
    compiled: RefCell<HashMap<u32, Arc<Compiled>>>,
    /// The foreign keys that refer to a table, by its number.
    references: RefCell<HashMap<u32, Rc<References>>>,
}

type References = (Vec<(Arc<TableEntry>, usize)>, bool);

pub(crate) struct Writer<'w> {
    cx: &'w Context<'w>,
    tx: &'w mut Tx,
    queue: VecDeque<Event>,
    depth: usize,
    known: Rc<Known>,
    /// The rows that the parts of a statement have changed, if it has several.
    changed: Option<HashSet<(u32, Key)>>,
}

impl<'w> Writer<'w> {
    /// After an error the caller must undo everything since the start of the statement.
    pub fn run(cx: &'w Context<'w>, tx: &'w mut Tx, work: &Work, params: &[Value]) -> Result<Written> {
        Writer::new(cx, tx).statement(work, params)
    }

    /// Runs an INSERT for each of many sets of parameters as one statement. Returns the number of rows.
    pub fn run_many(
        cx: &'w Context<'w>,
        tx: &'w mut Tx,
        work: &Work,
        next: &mut dyn FnMut() -> Result<Option<Vec<Value>>>,
    ) -> Result<u64> {
        let Main::Change(Change::Insert(insert)) = &work.main else { return Err(DovetailError::sql("XX000", "not an INSERT")) };
        let mut writer = Writer::new(cx, tx);
        let mut affected = 0;
        while let Some(params) = next()? {
            affected += writer.insert(insert, &Env::new(cx, &params))?.affected;
        }
        writer.finish()?;
        Ok(affected)
    }

    /// Does the checks that have waited, all of them or those of some constraints.
    pub fn run_waiting(cx: &'w Context<'w>, tx: &'w mut Tx, only: Option<&[ConstraintId]>) -> Result<()> {
        let mut writer = Writer::new(cx, tx);
        writer.tx.deferred.start();
        let mut from = 0;
        while let Some((at, waiting)) = writer.tx.deferred.next(from) {
            from = at + 1;
            if only.is_some_and(|only| !only.contains(&waiting.constraint)) {
                continue;
            }
            let ((child, name), table, check) = (waiting.constraint.clone(), waiting.table, waiting.check.clone());
            // Both tables may be gone.
            let child = cx.catalog.table_with_id(child).cloned();
            let found = child.and_then(|c| c.constraints.iter().position(|own| own.name == name).map(|at| (c, at)));
            if let (Some((child, constraint)), Some(table)) = (found, cx.catalog.table_with_id(table).cloned()) {
                match check {
                    Check::Needs { keys, values } => writer.check_parent(&child, constraint, &keys, &values)?,
                    Check::Lost { old, new } => writer.follow(&child, constraint, &table, &old, new)?,
                    Check::Same { key } => {
                        if let Some(index) = child.indexes.iter().position(|i| split_name(&i.name).1 == name) {
                            writer.check_same(&child, index, key)?;
                        }
                    }
                }
            }
            writer.tx.deferred.done(at);
        }
        Ok(())
    }

    /// If the check of a constraint has to wait for the end of the transaction.
    fn waits(&self, child: &TableEntry, constraint: &Constraint) -> bool {
        let flags = constraint.flags;
        flags.deferrable && self.tx.deferred.waits(child.id, &constraint.name, flags.deferred)
    }

    fn new(cx: &'w Context<'w>, tx: &'w mut Tx) -> Self {
        Writer { cx, tx, queue: VecDeque::new(), depth: 0, known: Rc::default(), changed: None }
    }

    /// For a statement in a trigger.
    fn inner(&mut self) -> Writer<'_> {
        Writer { cx: self.cx, tx: self.tx, queue: VecDeque::new(), depth: self.depth + 1, known: self.known.clone(), changed: None }
    }

    fn statement(&mut self, work: &Work, params: &[Value]) -> Result<Written> {
        // Queries may use indexes that are not up to date yet.
        match self.tx.has_any_deltas() && may_use_lists(self.tx, work) {
            true => self.tx.flush_deltas(self.cx.db)?,
            false => self.tx.flush_many_deltas(self.cx.db)?,
        }
        let env = Env::without_clock(self.cx, params);
        let is_single = work.first.is_empty() && work.last.is_empty();
        let by_key = match &work.main {
            Main::Change(Change::Update(update)) => update.plan.by_key(),
            Main::Change(Change::Delete(delete)) => delete.plan.by_key(),
            _ => None,
        };
        // These do it themselves if they need to.
        if !is_single || by_key.is_none() {
            env.start_clock();
        }
        if !work.first.is_empty() || !work.last.is_empty() {
            self.changed = Some(HashSet::new());
            self.freeze(work, &env)?;
        }
        for (id, change) in &work.first {
            let written = self.change(change, &env)?;
            env.keep(*id, written.rows);
        }
        let written = match &work.main {
            Main::Select(query) => {
                let rows = collect(&query.plan, None, &env)?;
                Written { affected: rows.len() as u64, rows }
            }
            Main::Change(change) => self.change(change, &env)?,
        };
        for (id, change) in &work.last {
            let written = self.change(change, &env)?;
            env.keep(*id, written.rows);
        }
        self.finish()?;
        Ok(written)
    }

    /// All parts of a statement see the tables as they are before the first of them has changed anything.
    fn freeze(&self, work: &Work, env: &Env) -> Result<()> {
        let query = match &work.main {
            Main::Select(query) => Some(&query.plan),
            Main::Change(_) => None,
        };
        let count = work.first.len();
        let mut written: Vec<&Arc<Table>> = vec![];
        let mut has_triggers = false;
        for (i, change) in changes(work).map(Some).chain([None]).enumerate() {
            // The query comes behind the first statements.
            for plan in query.iter().filter(|_| i == count) {
                self.freeze_for(&[], Some(*plan), &written, has_triggers, env)?;
            }
            let Some(change) = change else { break };
            self.freeze_for(&change.exprs(), Some(change.plan()), &written, has_triggers, env)?;
            written.push(change.table());
            let entry = self.entry(change.table())?;
            has_triggers |= self.cx.catalog.triggers.keys().any(|(table, _)| *table == entry.id);
        }
        Ok(())
    }

    /// `written` are the tables that others change before the plan and the expressions are used. Triggers
    /// may change any table.
    fn freeze_for(&self, exprs: &[&Expr], plan: Option<&Plan>, written: &[&Arc<Table>], any: bool, env: &Env) -> Result<()> {
        let mut tables = vec![];
        let mut add = |plan: &Plan| {
            read_tables(plan, &mut |table| {
                if any || written.iter().any(|w| w.oid == table.oid) {
                    tables.push(table.clone());
                }
            })
        };
        plan.into_iter().for_each(&mut add);
        for e in exprs {
            e.any(&mut |e, _| {
                if let Expr::Subquery(q) = e {
                    add(&q.plan);
                }
                false
            });
        }
        tables.iter().try_for_each(|table| env.freeze(table))
    }

    fn change(&mut self, change: &Change, env: &Env) -> Result<Written> {
        let start = env.profile.as_ref().map(|_| Instant::now());
        let written = self.run_change(change, env)?;
        if let (Some(profile), Some(start)) = (&env.profile, start) {
            profile.ran(key_of(change.table()), written.rows.len() as u64, start);
        }
        Ok(written)
    }

    fn run_change(&mut self, change: &Change, env: &Env) -> Result<Written> {
        match change {
            Change::Insert(insert) => self.insert(insert, env),
            Change::Update(update) => self.update(update, env),
            Change::Delete(delete) => self.delete(delete, env),
            Change::Merge(merge) => self.merge(merge, env),
        }
    }

    /// Notes that this part of the statement has changed a row.
    fn note(&mut self, entry: &TableEntry, key: Key) {
        if let Some(changed) = &mut self.changed {
            changed.insert((entry.id, key));
        }
    }

    /// If another part has changed the row. The first one counts, as in PostgreSQL.
    fn is_changed(&self, entry: &TableEntry, key: Key) -> bool {
        self.changed.as_ref().is_some_and(|changed| changed.contains(&(entry.id, key)))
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
        let of_update = update.iter().flat_map(|u| conditions(&u.visible).chain(&u.values).chain(&u.filter));
        run_subqueries_first(exprs_of(&insert.returning).chain(of_update).chain(conditions(&insert.checks)), &insert.table, env)?;
        let mut written = Written { affected: 0, rows: vec![] };
        // Rows that this statement has inserted or updated.
        let mut touched = HashSet::new();
        let has_triggers = self.cx.catalog.triggers.keys().any(|(table, _)| *table == entry.id);
        let reads_target = || *insert.reads_target.get_or_init(|| plan_reads(&insert.plan, &insert.table));
        if has_triggers || insert.or_replace || reads_target() {
            for row in collect(&insert.plan, None, env)? {
                self.insert_one(insert, &entry, &rules, row, env, &mut touched, &mut written)?;
            }
        } else {
            // Without a key column each row needs its own key at once if others are to be checked for it.
            let has_references = entry.constraints.iter().any(|c| matches!(c.kind, ConstraintKind::ForeignKey(_)));
            let is_simple = insert.on_conflict.is_none() && insert.returning.is_none() && insert.checks.is_empty() && self.changed.is_none();
            let may_wait = is_simple && Tx::can_insert_many(&entry) && (entry.key.is_some() || !has_references);
            let mut rows = NewRows::default();
            let mut most = MOST_REFERENCES;
            let result = run(&insert.plan, None, env, true, &mut |row| {
                // Most statements have only one row.
                if !may_wait || written.affected == 0 {
                    self.insert_one(insert, &entry, &rules, std::mem::take(row), env, &mut touched, &mut written)?;
                    return Ok(true);
                }
                rules.generate(row, env)?;
                rules.check(&entry, row, env)?;
                let key = self.new_key(&entry, row)?;
                encode_row(&entry.schema, self.tx.id(), 0, row, &mut rows.row)?;
                rows.bytes.extend_from_slice(&rows.row);
                rows.ends.push(rows.bytes.len());
                rows.keys.push(key);
                self.refers(&entry, key, None, row);
                written.affected += 1;
                if rows.keys.len() >= NewRows::MOST || rows.bytes.len() >= NewRows::MOST_BYTES {
                    self.insert_waiting(&entry, &mut rows)?;
                    most = self.settle_references(&entry, most)?;
                }
                Ok(true)
            });
            // Those before a wrong row may have an error too, which comes first.
            self.insert_waiting(&entry, &mut rows)?;
            result?;
        }
        Ok(written)
    }

    fn insert_waiting(&mut self, entry: &Arc<TableEntry>, rows: &mut NewRows) -> Result<()> {
        let result = self.insert_together(entry, rows);
        // Also after an error, or they would come once more.
        (rows.keys.clear(), rows.bytes.clear(), rows.ends.clear());
        result
    }

    fn insert_together(&mut self, entry: &Arc<TableEntry>, rows: &mut NewRows) -> Result<()> {
        let mut first = 0;
        while first < rows.keys.len() {
            let start = first.checked_sub(1).map_or(0, |last| rows.ends[last]);
            let ends: Vec<usize> = rows.ends[first..].iter().map(|end| end - start).collect();
            let Some(place) = self.tx.insert_many(self.cx.db, entry, &rows.keys[first..], &rows.bytes[start..], &ends)? else { break };
            first += place;
            if entry.key.is_some() {
                let start = first.checked_sub(1).map_or(0, |last| rows.ends[last]);
                let row = RowView::new(&rows.bytes[start..rows.ends[first]], &entry.schema)?.decode_all();
                return Err(self.duplicate(entry, None, &row));
            }
            // The counter of a table without a key column was behind.
            for key in &mut rows.keys[first..] {
                *key = self.new_key(entry, &[])?;
            }
        }
        Ok(())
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
        self.before(entry, TriggerEvent::Insert, None, Some(&row), None)?;
        rules.generate(&mut row, env)?;
        rules.check(entry, &row, env)?;
        if let Some(rule) = &insert.on_conflict {
            let is_arbiter = |i: usize| rule.arbiters.as_ref().is_none_or(|all| all.contains(&Arbiter::Index(i)));
            if entry.indexes.iter().enumerate().any(|(i, index)| index.is_deferrable && is_arbiter(i)) {
                let message = "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters";
                return Err(DovetailError::sql("55000", message));
            }
        }
        let key = loop {
            let key = self.new_key(entry, &row)?;
            let (index, other) = match self.tx.put(db, entry, key, &row, false)? {
                Put::Done(same) => {
                    self.note_same(entry, same, key);
                    break key;
                }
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
            if touched.contains(&other) || self.is_changed(entry, other) {
                return Err(DovetailError::sql("21000", "ON CONFLICT DO UPDATE command cannot affect row a second time"));
            }
            self.tx.lock_row(db, entry, other)?;
            let Some(old) = self.read(entry, other)? else { return Err(conflict()) };
            for own in &update.visible {
                if own.condition.test(&Scope::new(&old, None), env)? != Some(true) {
                    return Err(DovetailError::sql("55000", format!("conflicting row is not visible through view \"{}\"", own.view)));
                }
            }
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
            let Some((key, new)) = self.update_row(entry, rules, other, &old, new, &update.columns, env)? else { return Ok(()) };
            touched.insert(key);
            check_views(&insert.checks, &new, env)?;
            self.note(entry, other);
            self.note(entry, key);
            written.affected += 1;
            return self.give(&insert.returning, &new, &old, &[], env, written);
        };
        if insert.on_conflict.as_ref().is_some_and(|c| c.update.is_some()) {
            touched.insert(key);
        }
        check_views(&insert.checks, &row, env)?;
        self.note(entry, key);
        written.affected += 1;
        if insert.returning.is_some() {
            let nothing = vec![Value::Null; row.len()];
            self.give(&insert.returning, &row, &nothing, &[], env, written)?;
        }
        self.refers(entry, key, None, &row);
        self.after(entry, TriggerEvent::Insert, None, Some(&row), None)?;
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

    /// The keys of [`Self::target_rows`] alone, which take much less memory.
    fn target_keys(&self, plan: &Plan, env: &Env) -> Result<Vec<Key>> {
        let mut keys = vec![];
        run(plan, None, env, false, &mut |row| {
            keys.push(key_in(row)?);
            Ok(true)
        })?;
        if !keys.windows(2).all(|w| w[0] < w[1]) {
            let mut seen = HashSet::new();
            keys.retain(|key| seen.insert(*key));
        }
        Ok(keys)
    }

    /// [`rewrite`] for a plan that gives rows in the order of their keys. They are changed a few
    /// pages at a time, and their new form is made while the old one is on its page.
    fn rewrite_all(
        &mut self,
        entry: &Arc<TableEntry>,
        plan: &Plan,
        update: Option<(&[usize], &Rules)>,
        checks: &[ViewCheck],
        env: &Env,
    ) -> Result<Option<u64>> {
        let start = env.profile.as_ref().map(|_| Instant::now());
        /// Bytes of new rows that are kept before they are written.
        const MAX_BYTES: usize = 1 << 20;
        /// So many steps, each of them with twice as many pages as the one before, are made by one thread.
        const ALONE: usize = 4;
        let Some((scan, exprs)) = plan.in_key_order() else { return Ok(None) };
        let count = entry.schema.columns.len();
        let exprs = &exprs[1..][..update.map_or(0, |(columns, _)| columns.len())];
        if update.is_some_and(|(columns, rules)| !rules.are_pure || entry.key.is_some_and(|k| columns.contains(&k)))
            || (scan.offset, scan.key_slot) != (0, Some(count))
            || !scan.filter.iter().chain(exprs).chain(conditions(checks)).all(Expr::is_pure)
        {
            return Ok(None);
        }
        let access = scan.access.map(&mut |e| eval_owned(e, &Scope::new(&[], None), env))?;
        let Some(mut walk) = Walk::new(&access) else { return Ok(Some(0)) };
        let (first, _) = scan.columns.split_at(scan.filter_columns);
        let all: Vec<usize> = (0..count).filter(|c| !first.contains(c)).collect();
        // The other columns are only needed if the row must be made anew.
        let mut is_used = vec![false; count + 1];
        exprs.iter().chain(conditions(checks)).for_each(|e| e.columns(&mut |c| is_used[c] = true));
        let (used, unused): (Vec<usize>, Vec<usize>) = all.into_iter().partition(|c| is_used[*c]);
        let (id, snapshot) = (self.tx.id(), self.tx.snapshot);
        let mut row = vec![Value::Null; count + 1];
        let mut values = vec![];
        let (mut affected, mut removed) = (0, 0);
        // A condition for the key alone needs nothing from inside of the row.
        let is_key = |c: &usize| Some(*c) == entry.key;
        let needs_view = !first.iter().all(is_key);
        let db = self.cx.db;
        // Reads some rows and makes their new form. Returns false if there are no more.
        let mut make = |env: &Env, rows: &mut Encoded| walk.next(db, entry, &snapshot, |key, bytes| {
            if needs_view {
                let view = RowView::new(bytes, &entry.schema)?;
                first.iter().for_each(|c| set(&mut row[*c], view.get_value(*c)));
            } else {
                first.iter().for_each(|c| set(&mut row[*c], ValueRef::Int64(key)));
            }
            set(&mut row[count], ValueRef::Int64(key));
            if let Some(filter) = &scan.filter {
                if filter.test(&Scope::new(&row, None), env)? != Some(true) {
                    removed += 1;
                    return Ok(true);
                }
            }
            if let Some((columns, rules)) = update {
                let view = RowView::new(bytes, &entry.schema)?;
                used.iter().for_each(|c| set(&mut row[*c], view.get_value(*c)));
                for e in exprs {
                    values.push(eval_owned(e, &Scope::new(&row, None), env)?);
                }
                if rules.allow_numbers() && view.push_changed(id, columns.iter().copied().zip(&values), &mut rows.bytes) {
                    if !checks.is_empty() {
                        // The next row brings its own values again for all columns that are used.
                        columns.iter().zip(values.drain(..)).for_each(|(c, v)| row[*c] = v);
                        check_views(checks, &row, env)?;
                    }
                    values.clear();
                    rows.ends.push(rows.bytes.len());
                    rows.keys.push(encode_i64_key(key));
                    return Ok(rows.bytes.len() < MAX_BYTES);
                }
                unused.iter().for_each(|c| set(&mut row[*c], view.get_value(*c)));
                columns.iter().zip(values.drain(..)).for_each(|(c, v)| row[*c] = v);
                rules.generate(&mut row, env)?;
                rules.check(entry, &row, env)?;
                check_views(checks, &row, env)?;
                encode_row(&entry.schema, id, 0, &row[..count], &mut rows.last)?;
            }
            rows.push(encode_i64_key(key));
            Ok(rows.bytes.len() < MAX_BYTES)
        });
        let mut take = |rows: &mut Encoded| {
            affected += match update {
                Some(_) => rows.write(self.tx, db, entry)?,
                None => self.tx.write_many(db, entry, &rows.keys, None)?,
            };
            rows.clear();
            Ok(())
        };
        let mut rows = Encoded::default();
        let mut steps = 0;
        while make(env, &mut rows)? {
            take(&mut rows)?;
            steps += 1;
            // Few rows are not worth a thread.
            if steps == ALONE && one_ahead(scan, env, &mut make, &mut take)? {
                break;
            }
        }
        note_joint(plan, affected, Some(removed), start, env);
        Ok(Some(affected))
    }

    /// The row that a plan of UPDATE or DELETE finds by its key, with its key and what the plan gives for it.
    fn target_row(&self, entry: &TableEntry, plan: &ByKey, env: &Env) -> Result<Option<(Key, Row, Row)>> {
        let Some(number) = int(&eval_owned(plan.key, &Scope::new(&[], None), env)?) else { return Ok(None) };
        let key = encode_i64_key(number);
        // The first one gives the key.
        let exprs = &plan.exprs[1..];
        if plan.filter.is_none() && exprs.is_empty() {
            let found = self.cx.db.read_row(entry, &key, &self.tx.snapshot, |_| ())?;
            return Ok(found.map(|_| (key, vec![], vec![])));
        }
        let Some(mut old) = self.read(entry, key)? else { return Ok(None) };
        old.push(Value::Int64(number));
        let scope = Scope::new(&old, None);
        if let Some(filter) = plan.filter {
            if filter.test(&scope, env)? != Some(true) {
                return Ok(None);
            }
        }
        let values = exprs.iter().map(|e| eval_owned(e, &scope, env)).collect::<Result<_>>()?;
        old.pop();
        Ok(Some((key, old, values)))
    }

    /// If nothing but the row itself has to be changed.
    fn is_plain(&self, entry: &TableEntry) -> bool {
        entry.indexes.is_empty() && self.is_alone(entry)
    }

    /// If a change of the table can have no effect on others, and none on its own rows but those that it is for.
    fn is_alone(&self, entry: &TableEntry) -> bool {
        self.cx.catalog.triggers.keys().all(|(table, _)| *table != entry.id)
            && entry.foreign_keys().next().is_none()
            && self.cx.catalog.references_to(entry.id).is_empty()
    }

    fn update(&mut self, update: &Update, env: &Env) -> Result<Written> {
        let entry = self.entry(&update.table)?;
        let rules = self.cx.rules(&entry)?;
        run_subqueries_first(exprs_of(&update.returning).chain(conditions(&update.checks)), &update.table, env)?;
        self.tx.write_to(self.cx.db, &entry)?;
        let mut written = Written { affected: 0, rows: vec![] };
        let may_rewrite = update.returning.is_none() && self.is_plain(&entry);
        // Rows that views check are written one by one, unless they can be checked before.
        let is_plain = may_rewrite && update.checks.is_empty();
        let (plan_of, start) = (&update.plan, env.profile.as_ref().map(|_| Instant::now()));
        if let Some(plan) = update.plan.by_key().filter(|_| self.changed.is_none()) {
            if is_plain {
                if let Some(affected) = rewrite(self.cx.db, self.tx, &entry, &plan, Some((&update.columns, &rules)), env, &mut Room::new(&plan))? {
                    written.affected = affected;
                    note_joint(plan_of, affected, None, start, env);
                    return Ok(written);
                }
            }
            env.start_clock();
            let found = self.target_row(&entry, &plan, env)?;
            note_joint(plan_of, found.is_some() as u64, None, start, env);
            let Some((key, old, values)) = found else { return Ok(written) };
            let mut new = old.clone();
            update.columns.iter().zip(values).for_each(|(c, v)| new[*c] = v);
            let Some((_, new)) = self.update_row(&entry, &rules, key, &old, new, &update.columns, env)? else { return Ok(written) };
            check_views(&update.checks, &new, env)?;
            written.affected = 1;
            self.give(&update.returning, &new, &old, &[], env, &mut written)?;
            return Ok(written);
        }
        let count = update.columns.len();
        let keeps_key = !entry.key.is_some_and(|k| update.columns.contains(&k));
        if update.has_old && keeps_key && self.changed.is_none() && self.is_alone(&entry) {
            // Rows are written while others are still being read.
            if may_rewrite {
                if let Some(affected) = self.rewrite_all(&entry, &update.plan, Some((&update.columns, &rules)), &update.checks, env)? {
                    written.affected = affected;
                    return Ok(written);
                }
            }
            let mut rows = Encoded::default();
            run(&update.plan, None, env, false, &mut |row| {
                let key = key_in(row)?;
                let old: Row = row.drain(1 + count..).collect();
                let mut new = if is_plain { vec![] } else { old.clone() };
                let old = if is_plain { std::mem::replace(&mut new, old) } else { old };
                update.columns.iter().zip(row.drain(1..)).for_each(|(c, v)| new[*c] = v);
                if is_plain {
                    rules.generate(&mut new, env)?;
                    rules.check(&entry, &new, env)?;
                    encode_row(&entry.schema, self.tx.id(), 0, &new, &mut rows.last)?;
                    rows.push(key);
                    if rows.keys.len() == CHUNK {
                        written.affected += rows.write(self.tx, self.cx.db, &entry)?;
                    }
                } else if let Some((_, new)) = self.update_row(&entry, &rules, key, &old, new, &update.columns, env)? {
                    check_views(&update.checks, &new, env)?;
                    written.affected += 1;
                    self.give(&update.returning, &new, &old, &[], env, &mut written)?;
                }
                Ok(true)
            })?;
            written.affected += rows.write(self.tx, self.cx.db, &entry)?;
            return Ok(written);
        }
        let rows = self.target_rows(&update.plan, env)?;
        let changed = |old: &Row, row: &Row| {
            let mut new = old.clone();
            update.columns.iter().zip(&row[1..]).for_each(|(c, v)| new[*c] = v.clone());
            new
        };
        if rows.len() > 1 && is_plain && self.changed.is_none() && keeps_key {
            for chunk in rows.chunks(CHUNK) {
                let mut rows = Encoded::default();
                for (key, row) in chunk {
                    let Some(old) = self.read(&entry, *key)? else { continue };
                    let mut new = changed(&old, row);
                    rules.generate(&mut new, env)?;
                    rules.check(&entry, &new, env)?;
                    encode_row(&entry.schema, self.tx.id(), 0, &new, &mut rows.last)?;
                    rows.push(*key);
                }
                written.affected += rows.write(self.tx, self.cx.db, &entry)?;
            }
            return Ok(written);
        }
        for (key, row) in rows {
            if self.is_changed(&entry, key) {
                continue;
            }
            // A trigger or a foreign key may have deleted it since.
            let Some(old) = self.read(&entry, key)? else { continue };
            let new = changed(&old, &row);
            let Some((new_key, new)) = self.update_row(&entry, &rules, key, &old, new, &update.columns, env)? else { continue };
            check_views(&update.checks, &new, env)?;
            self.note(&entry, key);
            self.note(&entry, new_key);
            written.affected += 1;
            let others = if update.has_old { &[] } else { &row[count + 1..] };
            self.give(&update.returning, &new, &old, others, env, &mut written)?;
        }
        Ok(written)
    }

    fn delete(&mut self, delete: &Delete, env: &Env) -> Result<Written> {
        let entry = self.entry(&delete.table)?;
        run_subqueries_first(exprs_of(&delete.returning), &delete.table, env)?;
        self.tx.write_to(self.cx.db, &entry)?;
        self.tx.prepare_deletes(self.cx.db);
        let mut written = Written { affected: 0, rows: vec![] };
        let (plan_of, start) = (&delete.plan, env.profile.as_ref().map(|_| Instant::now()));
        if let Some(plan) = delete.plan.by_key().filter(|_| self.changed.is_none()) {
            if delete.returning.is_none() && self.is_plain(&entry) {
                if let Some(affected) = rewrite(self.cx.db, self.tx, &entry, &plan, None, env, &mut Room::new(&plan))? {
                    written.affected = affected;
                    note_joint(plan_of, affected, None, start, env);
                    return Ok(written);
                }
            }
            env.start_clock();
            let found = self.target_row(&entry, &plan, env)?;
            note_joint(plan_of, found.is_some() as u64, None, start, env);
            let Some((key, ..)) = found else { return Ok(written) };
            let needs_old = delete.returning.is_some();
            if !needs_old && self.is_plain(&entry) {
                written.affected = self.tx.write_many(self.cx.db, &entry, &[key], None)?;
                return Ok(written);
            }
            let Some(old) = self.delete_row(&entry, key, needs_old)? else { return Ok(written) };
            written.affected = 1;
            if needs_old {
                let nothing = vec![Value::Null; old.len()];
                self.give(&delete.returning, &nothing, &old, &[], env, &mut written)?;
            }
            return Ok(written);
        }
        if delete.returning.is_none() && delete.plan.is_in_key_order() && self.changed.is_none() && self.is_alone(&entry) {
            let is_plain = self.is_plain(&entry);
            if is_plain {
                if let Some(affected) = self.rewrite_all(&entry, &delete.plan, None, &[], env)? {
                    written.affected = affected;
                    return Ok(written);
                }
            }
            let mut keys = vec![];
            run(&delete.plan, None, env, false, &mut |row| {
                let key = key_in(row)?;
                keys.push(key);
                if keys.len() == CHUNK {
                    written.affected += self.delete_rows(&entry, &keys)?;
                    keys.clear();
                }
                Ok(true)
            })?;
            written.affected += self.delete_rows(&entry, &keys)?;
            return Ok(written);
        }
        if delete.returning.is_none() && self.changed.is_none() {
            let keys = self.target_keys(&delete.plan, env)?;
            written.affected = self.delete_rows(&entry, &keys)?;
            return Ok(written);
        }
        let rows = self.target_rows(&delete.plan, env)?;
        let needs_old = delete.returning.is_some();
        for (key, row) in rows {
            if self.is_changed(&entry, key) {
                continue;
            }
            let Some(old) = self.delete_row(&entry, key, needs_old)? else { continue };
            self.note(&entry, key);
            written.affected += 1;
            if needs_old {
                let nothing = vec![Value::Null; old.len()];
                self.give(&delete.returning, &nothing, &old, &row[1..], env, &mut written)?;
            }
        }
        Ok(written)
    }

    fn merge(&mut self, merge: &Merge, env: &Env) -> Result<Written> {
        enum Step {
            Update(Key, Vec<Value>),
            Delete(Key),
            Insert(Row),
        }
        let entry = self.entry(&merge.table)?;
        let rules = self.cx.rules(&entry)?;
        run_subqueries_first(exprs_of(&merge.returning).chain(conditions(&merge.checks)), &merge.table, env)?;
        self.tx.write_to(self.cx.db, &entry)?;
        let count = merge.table.columns.len();
        // What to do is decided for all rows before the first one is written.
        let mut steps = vec![];
        run(&merge.plan, None, env, true, &mut |row| {
            let when = match (&row[count], row.last()) {
                (Value::Null, _) => MergeWhen::NotMatchedByTarget,
                (_, Some(Value::Null) | None) => MergeWhen::NotMatchedBySource,
                _ => MergeWhen::Matched,
            };
            let scope = Scope::new(row, None);
            for case in merge.cases.iter().filter(|c| c.when == when) {
                if case.condition.as_ref().map_or(Ok(Some(true)), |c| c.test(&scope, env))? != Some(true) {
                    continue;
                }
                let values = |exprs: &[Expr]| exprs.iter().map(|e| eval_owned(e, &scope, env)).collect::<Result<Vec<_>>>();
                let key = || key_in(&row[count..]);
                let step = match &case.step {
                    MergeStep::Nothing => break,
                    MergeStep::Update(columns, exprs) => (Some(columns), Step::Update(key()?, values(exprs)?)),
                    MergeStep::Delete => (None, Step::Delete(key()?)),
                    MergeStep::Insert(exprs) => (None, Step::Insert(values(exprs)?)),
                };
                let others = if merge.returning.is_some() { row[count + 1..row.len() - 1].to_vec() } else { vec![] };
                steps.push((step, others));
                break;
            }
            Ok(true)
        })?;
        let mut written = Written { affected: 0, rows: vec![] };
        let mut touched = HashSet::new();
        let nothing = vec![Value::Null; count];
        for ((columns, step), others) in steps {
            if let Step::Update(key, _) | Step::Delete(key) = &step {
                if self.is_changed(&entry, *key) && !touched.contains(key) {
                    continue;
                }
                if !touched.insert(*key) {
                    return Err(DovetailError::sql("21000", "MERGE command cannot affect row a second time"));
                }
            }
            let (action, old, new) = match step {
                Step::Insert(row) => ("INSERT", nothing.clone(), self.insert_row(&entry, &rules, row, env)?),
                Step::Delete(key) => {
                    let Some(old) = self.delete_row(&entry, key, true)? else { continue };
                    self.note(&entry, key);
                    ("DELETE", old, nothing.clone())
                }
                Step::Update(key, values) => {
                    let Some(old) = self.read(&entry, key)? else { continue };
                    let mut new = old.clone();
                    let columns = columns.map_or(&[][..], |c| c);
                    columns.iter().zip(values).for_each(|(c, v)| new[*c] = v);
                    let Some((new_key, new)) = self.update_row(&entry, &rules, key, &old, new, columns, env)? else { continue };
                    self.note(&entry, key);
                    self.note(&entry, new_key);
                    ("UPDATE", old, new)
                }
            };
            if action != "DELETE" {
                check_views(&merge.checks, &new, env)?;
            }
            written.affected += 1;
            if merge.returning.is_some() {
                let current = if action == "DELETE" { &old } else { &new };
                let rest = [&others[..], &new, &[Value::Text(action.into())]].concat();
                self.give(&merge.returning, current, &old, &rest, env, &mut written)?;
            }
        }
        Ok(written)
    }

    /// Inserts a row that must not have a conflict with others.
    fn insert_row(&mut self, entry: &Arc<TableEntry>, rules: &Rules, mut row: Row, env: &Env) -> Result<Row> {
        self.before(entry, TriggerEvent::Insert, None, Some(&row), None)?;
        rules.generate(&mut row, env)?;
        rules.check(entry, &row, env)?;
        let key = loop {
            let key = self.new_key(entry, &row)?;
            match self.tx.put(self.cx.db, entry, key, &row, false)? {
                Put::Done(same) => {
                    self.note_same(entry, same, key);
                    break key;
                }
                // The counter of a table without a key column was behind.
                Put::Conflict { index: None, .. } if entry.key.is_none() => continue,
                Put::Conflict { index, .. } => return Err(self.duplicate(entry, index, &row)),
            }
        };
        self.note(entry, key);
        self.refers(entry, key, None, &row);
        self.after(entry, TriggerEvent::Insert, None, Some(&row), None)?;
        Ok(row)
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
        let (name, key) = match (index, entry.primary_key()) {
            (Some(i), _) => match entry.indexes[i].key_values(row) {
                Ok(values) => (entry.indexes[i].name.clone(), index_key_text(entry, &entry.indexes[i], &values, self.cx)),
                Err(e) => return e,
            },
            (None, Some((c, columns))) => (c.name.clone(), key_text(entry, columns, &pick(row, columns), self.cx)),
            (None, None) => (String::new(), key_text(entry, &[], &[], self.cx)),
        };
        let name = split_name(&name).1;
        let detail = format!("{key} already exists.");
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
                    Some(value) => match entry.indexes[*i].other_row_with(&value, &key)? {
                        // The row with the same key may have the same value too.
                        None => {
                            let same = |r: &[u8]| -> Result<bool> {
                                let is_live = row_xmin_xmax(r).is_some_and(|(_, xmax)| xmax == 0);
                                Ok(is_live && entry.indexes[*i].unique_key(&entry.schema, r)?.as_ref() == Some(&value))
                            };
                            entry.tree.get_with(&key, same)?.transpose()?.filter(|same| *same).map(|_| key)
                        }
                        other => other,
                    },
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
    /// `set` are the columns that the statement names.
    #[allow(clippy::too_many_arguments)]
    fn update_row(&mut self, entry: &Arc<TableEntry>, rules: &Rules, key: Key, old: &Row, mut new: Row, set: &[usize], env: &Env) -> Result<Option<(Key, Row)>> {
        let db = self.cx.db;
        if self.before(entry, TriggerEvent::Update, Some(old), Some(&new), Some((set, rules)))? && self.read(entry, key)?.as_ref() != Some(old) {
            let message = "tuple to be updated was already modified by an operation triggered by the current command";
            return Err(DovetailError::sql("27000", message));
        }
        rules.generate(&mut new, env)?;
        rules.check(entry, &new, env)?;
        let new_key = if entry.key.is_some() { self.new_key(entry, &new)? } else { key };
        if new_key != key && !self.tx.delete(db, entry, key)? {
            return Ok(None);
        }
        match self.tx.put(db, entry, new_key, &new, new_key == key)? {
            Put::Done(same) => self.note_same(entry, same, new_key),
            Put::Conflict { index, .. } => return Err(self.duplicate(entry, index, &new)),
        }
        self.refers(entry, new_key, Some(old), &new);
        self.lose(entry, key, old, Some(&new))?;
        self.after(entry, TriggerEvent::Update, Some(old), Some(&new), Some((set, rules)))?;
        Ok(Some((new_key, new)))
    }

    /// Deletes a row and returns it, or an empty one unless `needs_old`. The result is `None` if there is
    /// no such row anymore.
    /// Deletes rows and does what has to be done for each. Returns how many there were.
    fn delete_rows(&mut self, entry: &Arc<TableEntry>, keys: &[Key]) -> Result<u64> {
        let mut count = 0;
        if keys.len() == 1 || self.has_triggers(entry) || !Tx::can_delete_many(entry) {
            for key in keys {
                count += self.delete_row(entry, *key, false)?.is_some() as u64;
            }
            return Ok(count);
        }
        // Only the columns that others refer to.
        let references = self.references_to(entry);
        let mut columns = vec![];
        for (child, constraint) in &references.0 {
            columns.extend(&foreign_key(child, *constraint)?.ref_columns);
        }
        columns.sort_unstable();
        columns.dedup();
        let mut gone: Vec<(Key, Row)> = vec![];
        for keys in keys.chunks(CHUNK) {
            count += self.tx.delete_many(self.cx.db, entry, keys, &mut |key, row| {
                if !columns.is_empty() {
                    let view = RowView::new(row, &entry.schema)?;
                    let mut old = vec![Value::Null; entry.schema.columns.len()];
                    columns.iter().for_each(|c| old[*c] = view.get_value(*c).to_owned());
                    gone.push((key, old));
                }
                Ok(())
            })?;
            for (key, old) in gone.drain(..) {
                self.lose(entry, key, &old, None)?;
            }
        }
        Ok(count)
    }

    fn has_triggers(&self, entry: &TableEntry) -> bool {
        self.cx.catalog.triggers.keys().any(|(table, _)| *table == entry.id)
    }

    fn delete_row(&mut self, entry: &Arc<TableEntry>, key: Key, needs_old: bool) -> Result<Option<Row>> {
        if !needs_old && !self.has_triggers(entry) && self.cx.catalog.references_to(entry.id).is_empty() {
            return Ok(self.tx.delete(self.cx.db, entry, key)?.then(Row::new));
        }
        let Some(old) = self.read(entry, key)? else { return Ok(None) };
        self.before(entry, TriggerEvent::Delete, Some(&old), None, None)?;
        if !self.tx.delete(self.cx.db, entry, key)? {
            return Ok(None);
        }
        self.lose(entry, key, &old, None)?;
        self.after(entry, TriggerEvent::Delete, Some(&old), None, None)?;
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
        all.map(|(_, t)| t).filter(|t| t.timing == timing && t.events.contains(&event) && matches!(t.firing, TriggerFiring::Usual | TriggerFiring::Always)).cloned().collect()
    }

    fn compiled(&mut self, entry: &TableEntry, trigger: &Trigger) -> Result<Arc<Compiled>> {
        if let Some(compiled) = self.known.compiled.borrow().get(&trigger.id) {
            return Ok(compiled.clone());
        }
        let (version, definition) = (self.cx.catalog.version, entry.definition);
        let earlier = self.cx.session.triggers.borrow().get(&trigger.id).filter(|t| (t.0, t.1) == (version, definition)).map(|t| t.2.clone());
        let compiled = match earlier {
            Some(compiled) => {
                compiled.condition.iter().chain(&compiled.bodies).for_each(|body| body.adopt(self.cx));
                compiled
            }
            None => {
                let compiled = Arc::new(compile(entry, trigger)?);
                let mut triggers = self.cx.session.triggers.borrow_mut();
                triggers.retain(|_, t| t.0 == version);
                triggers.insert(trigger.id, (version, definition, compiled.clone()));
                compiled
            }
        };
        self.known.compiled.borrow_mut().insert(trigger.id, compiled.clone());
        Ok(compiled)
    }

    /// The triggers that have to run for a row. `set` has the columns that an UPDATE sets.
    fn chosen(
        &mut self,
        entry: &TableEntry,
        timing: TriggerTiming,
        event: TriggerEvent,
        old: Option<&Row>,
        new: Option<&Row>,
        set: Option<(&[usize], &Rules)>,
    ) -> Result<Vec<Arc<Trigger>>> {
        let mut chosen = self.triggers(entry, timing, event);
        if let Some((set, rules)) = set {
            // A generated column changes with those that it is made of.
            let depends = |e: &Expr| e.any(&mut |e, _| matches!(e, Expr::Column(c) if set.contains(c)));
            let is_set = |c: usize| set.contains(&c) || rules.generated.iter().any(|(at, e)| *at == c && depends(e));
            chosen.retain(|t| t.columns.is_empty() || t.columns.iter().any(|c| entry.schema.column_index(c).is_some_and(is_set)));
        }
        let mut i = 0;
        while i < chosen.len() {
            if self.is_true_for(entry, &chosen[i].clone(), old, new)? { i += 1 } else { drop(chosen.remove(i)) }
        }
        Ok(chosen)
    }

    /// If the condition of a trigger is true for a row.
    fn is_true_for(&mut self, entry: &TableEntry, trigger: &Trigger, old: Option<&Row>, new: Option<&Row>) -> Result<bool> {
        if trigger.condition.is_none() {
            return Ok(true);
        }
        let compiled = self.compiled(entry, trigger)?;
        let Some(condition) = &compiled.condition else { return Ok(true) };
        let planned = plan_condition(self.cx, condition)?;
        let found = self.inner().statement(&planned.work, &condition.params(old, new))?;
        Ok(!found.rows.is_empty())
    }

    /// Runs the BEFORE triggers for a row and returns if there were any.
    fn before(&mut self, entry: &Arc<TableEntry>, event: TriggerEvent, old: Option<&Row>, new: Option<&Row>, set: Option<(&[usize], &Rules)>) -> Result<bool> {
        let triggers = self.chosen(entry, TriggerTiming::Before, event, old, new, set)?;
        self.fire(entry, &triggers, old, new)?;
        Ok(!triggers.is_empty())
    }

    fn fire(&mut self, entry: &Arc<TableEntry>, triggers: &[Arc<Trigger>], old: Option<&Row>, new: Option<&Row>) -> Result<()> {
        for trigger in triggers {
            if self.depth >= MAX_DEPTH {
                return Err(DovetailError::sql("54001", format!("triggers call each other more than {MAX_DEPTH} times")));
            }
            for body in &self.compiled(entry, trigger)?.bodies {
                let planned = body.plan(self.cx)?;
                self.inner().statement(&planned.work, &body.params(old, new))?;
            }
        }
        Ok(())
    }

    /// Notes the AFTER triggers for a row, which run at the end of the statement.
    fn after(&mut self, entry: &Arc<TableEntry>, event: TriggerEvent, old: Option<&Row>, new: Option<&Row>, set: Option<(&[usize], &Rules)>) -> Result<()> {
        let triggers = self.chosen(entry, TriggerTiming::After, event, old, new, set)?;
        if !triggers.is_empty() {
            let copy = |row: Option<&Row>| row.map(|r| Rc::new(r.clone()));
            self.queue.push_back(Event::After { table: entry.clone(), triggers, old: copy(old), new: copy(new) });
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Foreign keys
    // -----------------------------------------------------------------------------------------

    /// The row may refer to others.
    fn refers(&mut self, entry: &Arc<TableEntry>, key: Key, old: Option<&Row>, new: &Row) {
        for (i, constraint) in entry.constraints.iter().enumerate() {
            let ConstraintKind::ForeignKey(foreign) = &constraint.kind else { continue };
            if let ([column], false) = (&foreign.columns[..], constraint.flags.child_off) {
                if let (Value::Int64(id), true) = (&new[*column], entry.columns[*column].ty.is_integer()) {
                    if old.is_some_and(|old| old[*column] == new[*column]) {
                        continue;
                    }
                    let row = Reference { constraint: i as u32, key, id: *id };
                    match self.queue.back_mut() {
                        Some(Event::NeedsIds { child, rows }) if Arc::ptr_eq(child, entry) => rows.push(row),
                        _ => self.queue.push_back(Event::NeedsIds { child: entry.clone(), rows: vec![row] }),
                    }
                    continue;
                }
            }
            let values = pick(new, &foreign.columns);
            if constraint.flags.child_off || has_null(&values) || old.is_some_and(|old| pick(old, &foreign.columns) == values) {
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

    /// The foreign keys that refer to a table. `true` if rows that go with it take nothing else with them, so
    /// that it does not matter which of several tables comes first.
    fn references_to(&self, entry: &TableEntry) -> Rc<References> {
        let known = self.known.references.borrow().get(&entry.id).cloned();
        known.unwrap_or_else(|| {
            let all = self.cx.catalog.references_to(entry.id);
            let is_simple = all.iter().all(|(child, constraint)| {
                let action = foreign_key(child, *constraint).map(|f| f.on_delete);
                matches!(action, Ok(ForeignKeyAction::Cascade)) && !self.has_triggers(child) && self.cx.catalog.references_to(child.id).is_empty()
            });
            let found = Rc::new((all, is_simple));
            self.known.references.borrow_mut().insert(entry.id, found.clone());
            found
        })
    }

    /// Others may refer to the old values of the row, which has been changed already.
    fn lose(&mut self, entry: &Arc<TableEntry>, key: Key, old: &Row, new: Option<&Row>) -> Result<()> {
        let references = self.references_to(entry);
        for (child, constraint) in references.0.iter() {
            let (child, constraint) = (child.clone(), *constraint);
            let foreign = foreign_key(&child, constraint)?;
            let values = pick(old, &foreign.ref_columns);
            let new = new.map(|new| pick(new, &foreign.ref_columns));
            if child.constraints[constraint].flags.parent_off || has_null(&values) || new.as_ref() == Some(&values) {
                continue;
            }
            if self.tx.is_shared(self.cx.db, entry, key) {
                return Err(conflict());
            }
            let Some(new) = new else {
                let before = if references.1 { references.0.len() } else { 1 };
                let mut last = self.queue.iter_mut().rev().take(before).map_while(|event| match event {
                    Event::Gone { child, constraint, parent, old } if Arc::ptr_eq(parent, entry) => Some((child, *constraint, old)),
                    _ => None,
                });
                match last.find(|(c, i, _)| *i == constraint && Arc::ptr_eq(c, &child)) {
                    Some((_, _, old)) => old.extend(values),
                    None => self.queue.push_back(Event::Gone { child, constraint, parent: entry.clone(), old: values }),
                }
                continue;
            };
            self.queue.push_back(Event::Lost { child, constraint, parent: entry.clone(), old: values, new });
        }
        Ok(())
    }

    /// The row has the same keys in these indexes as others, which must have changed when it is checked.
    fn note_same(&mut self, entry: &Arc<TableEntry>, indexes: Vec<usize>, key: Key) {
        self.queue.extend(indexes.into_iter().map(|index| Event::Same { table: entry.clone(), index, key }));
    }

    /// Fails if another row still has the same unique key. The keys of both are locked since they were written.
    fn check_same(&self, entry: &TableEntry, index: usize, key: Key) -> Result<()> {
        let is_live = |row: &Vec<u8>| row_xmin_xmax(row).is_some_and(|(_, xmax)| xmax == 0);
        let Some(row) = entry.tree.get(&key)?.filter(is_live) else { return Ok(()) };
        let own = &entry.indexes[index];
        let Some(value) = own.unique_key(&entry.schema, &row)? else { return Ok(()) };
        match own.other_row_with(&value, &key)? {
            Some(_) => Err(self.duplicate(entry, Some(index), &RowView::new(&row, &entry.schema)?.decode_all())),
            None => Ok(()),
        }
    }

    /// Everything that was put off until the end of the statement.
    fn finish(&mut self) -> Result<()> {
        while let Some(event) = self.queue.pop_front() {
            match event {
                Event::Needs { child, constraint, keys, values } => match &child.constraints[constraint] {
                    own if self.waits(&child, own) => {
                        self.tx.deferred.push((child.id, own.name.clone()), child.id, Check::Needs { keys, values });
                    }
                    _ => self.check_parent(&child, constraint, &keys, &values)?,
                },
                Event::NeedsIds { child, rows } => self.check_ids(&child, &rows)?,
                Event::Lost { child, constraint, parent, old, new } => {
                    let own = &child.constraints[constraint];
                    let foreign = foreign_key(&child, constraint)?;
                    // Only the check waits, never what follows from the change.
                    if foreign.on_update == ForeignKeyAction::NoAction && self.waits(&child, own) {
                        self.tx.deferred.push((child.id, own.name.clone()), parent.id, Check::Lost { old, new: Some(new) });
                    } else {
                        self.follow(&child, constraint, &parent, &old, Some(new))?;
                    }
                }
                Event::Gone { child, constraint, parent, old } => {
                    let own = &child.constraints[constraint];
                    let foreign = foreign_key(&child, constraint)?;
                    let rows = old.chunks(foreign.columns.len());
                    if foreign.on_delete == ForeignKeyAction::NoAction && self.waits(&child, own) {
                        for old in rows {
                            self.tx.deferred.push((child.id, own.name.clone()), parent.id, Check::Lost { old: old.to_vec(), new: None });
                        }
                    } else if rows.len() == 1 || !self.follow_all(&child, constraint, &parent, &old)? {
                        for old in rows {
                            self.follow(&child, constraint, &parent, old, None)?;
                        }
                    }
                }
                Event::Same { table, index, key } => {
                    let name = split_name(&table.indexes[index].name).1;
                    match table.constraints.iter().find(|c| c.name == name) {
                        Some(own) if self.waits(&table, own) => {
                            self.tx.deferred.push((table.id, name.to_owned()), table.id, Check::Same { key });
                        }
                        _ => self.check_same(&table, index, key)?,
                    }
                }
                Event::After { table, triggers, old, new } => {
                    self.fire(&table, &triggers, old.as_deref(), new.as_deref())?;
                }
            }
        }
        Ok(())
    }

    /// The keys of rows with these values in the columns, as they are committed now or in this
    /// transaction. `types` are those of the values. A single array stands for any of its items if the column is
    /// none itself.
    fn find(&mut self, entry: &Arc<TableEntry>, columns: &[usize], values: &[Value], types: Vec<SqlType>) -> Result<Vec<Key>> {
        let db = self.cx.db;
        // Only GIN and full-text indexes may be behind, and those do not find equal values.
        // Older versions of rows are kept for the snapshot of the transaction, which is older than this one.
        let snapshot = Snapshot { txn_id: self.tx.id(), read_ts: db.txn_mgr.current_commit_ts() };
        if let ([column], [Value::Int64(n)], true) = (columns, values, types.iter().all(SqlType::is_integer)) {
            if entry.key == Some(*column) {
                let key = encode_i64_key(*n);
                return Ok(db.read_row(entry, &key, &snapshot, |_| ())?.map(|_| key).into_iter().collect());
            }
        }
        let latest = Context::new(db, self.cx.session, self.cx.catalog.clone(), snapshot, self.cx.now);
        let id = (entry.definition, columns.to_vec(), types);
        let known = self.cx.session.lookups.borrow().get(&id).cloned();
        let lookup = match known.filter(|known| self.cx.session.has_plan_settings(&known.settings) && are_current(&known.used)) {
            Some(known) => known,
            None => {
                let equal = columns.iter().enumerate().map(|(i, c)| Ast::BinaryOp {
                    left: Box::new(Ast::Column { table: None, name: entry.schema.columns[*c].name.clone(), at: At::NOWHERE }),
                    op: BinaryOp::Eq,
                    right: Box::new(Ast::Param(i + 1)),
                });
                let equal = equal.map(|e| match (e, &id.2[0]) {
                    (Ast::BinaryOp { left, op, right }, SqlType::Array(_)) if !matches!(entry.columns[columns[0]].ty, SqlType::Array(_)) => {
                        Ast::Quantified { expr: left, op, array: right, all: false }
                    }
                    (e, _) => e,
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
                let Main::Change(Change::Delete(delete)) = plan(&latest, &Statement::Delete(stmt), id.2.clone())?.0.main else {
                    return Err(DovetailError::sql("XX000", "the plan of a foreign key is not a DELETE"));
                };
                let lookup = Arc::new(Lookup { plan: delete.plan, used: latest.used.take(), settings: self.cx.session.plan_settings() });
                let mut lookups = self.cx.session.lookups.borrow_mut();
                // Those of tables that are gone or have another definition now are of no use.
                let is_same = |entry: &TableEntry| self.cx.catalog.by_id.get(&entry.table_id()).is_some_and(|e| e.definition == entry.definition);
                lookups.retain(|_, l| l.used.iter().all(|(_, entry)| is_same(entry)));
                if lookups.len() >= MOST_LOOKUPS {
                    lookups.clear();
                }
                lookups.insert(id, lookup.clone());
                lookup
            }
        };
        let mut keys = vec![];
        run(&lookup.plan, None, &Env::new(&latest, values), false, &mut |row| {
            keys.push(key_in(row)?);
            Ok(true)
        })?;
        Ok(keys)
    }

    /// Forgets references of the running statement to rows that are there, if it has more than `most`. The others
    /// are checked at its end, when these rows may have come. Returns how many it may have the next time.
    fn settle_references(&mut self, entry: &Arc<TableEntry>, most: usize) -> Result<usize> {
        let mut rows = match self.queue.back_mut() {
            Some(Event::NeedsIds { child, rows }) if rows.len() >= most && Arc::ptr_eq(child, entry) => std::mem::take(rows),
            _ => return Ok(most),
        };
        if !entry.constraints.iter().any(|own| self.waits(entry, own)) {
            let mut at = 0;
            let mut unsure = self.unsure_ids(entry, &rows)?.into_iter().peekable();
            rows.retain(|_| {
                at += 1;
                unsure.next_if_eq(&(at - 1)).is_some()
            });
            rows.shrink_to(MOST_REFERENCES);
        }
        let left = rows.len();
        if let Some(Event::NeedsIds { rows: kept, .. }) = self.queue.back_mut() {
            *kept = rows;
        }
        Ok(MOST_REFERENCES + 2 * left)
    }

    /// [`Self::check_parent`] for many rows. Those they refer to are looked up in the order of their keys.
    fn check_ids(&mut self, child: &Arc<TableEntry>, rows: &[Reference]) -> Result<()> {
        let unsure: Vec<&Reference> = self.unsure_ids(child, rows)?.into_iter().map(|at| &rows[at]).collect();
        for same in unsure.chunk_by(|a, b| (a.constraint, a.id) == (b.constraint, b.id)) {
            let keys: Vec<Key> = same.iter().map(|r| r.key).collect();
            self.check_parent(child, same[0].constraint as usize, &keys, &[Value::Int64(same[0].id)])?;
        }
        Ok(())
    }

    /// The places of those rows for which it is not certain that the row they refer to is there. The others
    /// stay, since the transaction has a share of them from now on.
    fn unsure_ids(&mut self, child: &Arc<TableEntry>, rows: &[Reference]) -> Result<Vec<usize>> {
        let mut unsure = vec![];
        for (i, own) in child.constraints.iter().enumerate().filter(|(_, c)| matches!(c.kind, ConstraintKind::ForeignKey(_))) {
            let of = |row: &&Reference| row.constraint as usize == i;
            if self.waits(child, own) {
                let rows: Vec<&Reference> = rows.iter().filter(of).collect();
                for same in rows.chunk_by(|a, b| a.id == b.id) {
                    let check = Check::Needs { keys: same.iter().map(|r| r.key).collect(), values: vec![Value::Int64(same[0].id)] };
                    self.tx.deferred.push((child.id, own.name.clone()), child.id, check);
                }
                continue;
            }
            let foreign = foreign_key(child, i)?;
            let parent = self.cx.catalog.table_with_id(foreign.table).filter(|p| p.key == Some(foreign.ref_columns[0])).cloned();
            let mut wanted: Vec<(Key, usize)> = rows.iter().enumerate().filter(|(_, r)| of(r)).map(|(at, r)| (encode_i64_key(r.id), at)).collect();
            let Some(parent) = parent.filter(|_| wanted.len() > 1) else {
                unsure.extend(wanted.iter().map(|(_, at)| *at));
                continue;
            };
            wanted.sort_unstable();
            for some in wanted.chunks(CHUNK) {
                check_query_canceled()?;
                let mut ids: Vec<Key> = some.iter().map(|(id, _)| *id).collect();
                ids.dedup();
                let mut missing = vec![];
                self.tx.share_live_rows(self.cx.db, &parent, &ids, |i| missing.push(ids[i]))?;
                // Whoever locks a row from now on finds the share.
                if !self.cx.db.exclusive.is_empty() {
                    let holder = |id: &Key| self.cx.db.exclusive.find(parent.table_id(), *id, |id| id != self.tx.id());
                    missing.extend(ids.iter().filter(|id| holder(id).is_some()));
                    missing.sort_unstable();
                }
                if !missing.is_empty() {
                    unsure.extend(some.iter().filter(|(id, _)| missing.binary_search(id).is_ok()).map(|(_, at)| *at));
                }
            }
        }
        // In their own order, so that the first one that fails is reported.
        unsure.sort_unstable();
        Ok(unsure)
    }

    fn check_parent(&mut self, child: &Arc<TableEntry>, constraint: usize, keys: &[Key], values: &[Value]) -> Result<()> {
        let foreign = foreign_key(child, constraint)?;
        let Some(parent) = self.cx.catalog.table_with_id(foreign.table).cloned() else {
            return Err(DovetailError::sql("XX000", "the table of a foreign key is missing"));
        };
        if let ([column], [Value::Int64(n)]) = (&foreign.ref_columns[..], values) {
            if parent.key == Some(*column) && child.columns[foreign.columns[0]].ty.is_integer() {
                let row = encode_i64_key(*n);
                if self.tx.share_live_row(self.cx.db, &parent, row)? {
                    return self.fail_if_held(&parent, row);
                }
            }
        }
        let types = foreign.columns.iter().map(|c| child.columns[*c].ty.clone()).collect::<Vec<_>>();
        if let Some(row) = self.find(&parent, &foreign.ref_columns, values, types)?.first() {
            self.tx.share_row(self.cx.db, &parent, *row);
            self.fail_if_held(&parent, *row)?;
            // Whoever changes the row from now on finds the share. Somebody may have done it just before.
            let expected = self.latest_values(&parent, *row, &foreign.ref_columns)?;
            let current = parent.tree.get_with(row, |bytes| {
                let view = RowView::new(bytes, &parent.schema).ok()?;
                (view.xmax() == 0).then(|| pick_from(&view, &foreign.ref_columns))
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

    /// Fails if another transaction has locked the row with `FOR UPDATE`.
    fn fail_if_held(&self, entry: &TableEntry, key: Key) -> Result<()> {
        let Some(holder) = self.cx.db.exclusive.find(entry.table_id(), key, |id| id != self.tx.id()) else { return Ok(()) };
        let (block, keys) = lock_block(key);
        note_blocker(Blocker { table: entry.table_id(), block, keys, holder, kind: LockKind::Row });
        Err(conflict())
    }

    fn latest_values(&self, entry: &TableEntry, key: Key, columns: &[usize]) -> Result<Option<Vec<Value>>> {
        let db = self.cx.db;
        let snapshot = Snapshot { txn_id: self.tx.id(), read_ts: db.txn_mgr.current_commit_ts() };
        db.read_row(entry, &key, &snapshot, |row| pick_from(row, columns))
    }

    /// [`Self::follow`] for many rows that are gone, if it is possible to do it for all of them together, else it
    /// does nothing and returns false.
    fn follow_all(&mut self, child: &Arc<TableEntry>, constraint: usize, parent: &Arc<TableEntry>, old: &[Value]) -> Result<bool> {
        use SqlType::{Date, Int2, Int4, Int8, Text, Timestamp, TimestampTz, Uuid, Varchar};
        let foreign = foreign_key(child, constraint)?;
        let ([column], [of]) = (&foreign.columns[..], &foreign.ref_columns[..]) else { return Ok(false) };
        let (own, ty) = (&child.columns[*column].ty, &parent.columns[*of].ty);
        if ![own, ty].iter().all(|ty| matches!(ty, Int2 | Int4 | Int8 | Text | Varchar(_) | Uuid | Date | Timestamp(_) | TimestampTz(_))) {
            return Ok(false);
        }
        // Before the first one is deleted, since looking for them is fastest while nobody has changed the table.
        let mut keys = vec![];
        for some in old.chunks(LOST_ROWS) {
            check_query_canceled()?;
            let any = Array::from_items(some.to_vec()).into_value();
            keys.extend(self.find(child, &[*column], &[any], vec![SqlType::Array(Box::new(ty.clone()))])?);
        }
        if keys.is_empty() {
            return Ok(true);
        }
        if foreign.on_delete != ForeignKeyAction::Cascade || self.has_triggers(child) {
            return Ok(false);
        }
        keys.sort_unstable();
        self.delete_rows(child, &keys)?;
        Ok(true)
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
            self.update_row(child, &rules, key, &before, after, &foreign.columns, &env)?;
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
