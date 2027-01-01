//! Connections: how statements get a snapshot, a plan and a transaction.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dovetail_common::datetime::now_micros;
use dovetail_common::unicode::Charset;
use dovetail_common::{check_query_canceled, DovetailError, Result, SqlType, Value, ValueRef};
use dovetail_query::analyze::Analyzer;
use dovetail_query::array::Array;
use dovetail_query::eval::{eval_owned, Scope};
use dovetail_query::cast::{parse, Names, Plain};
use dovetail_query::eval::{Database as _, Env};
use dovetail_query::exec::run;
use dovetail_query::plan::{Plan, Row, Table};
use dovetail_sql::{parse_sql_batch, Statement, TransactionModes};
use dovetail_txn::lock_manager::take_blocker;
use dovetail_common::TxnId;
use dovetail_txn::Snapshot;

use crate::catalog::{Catalog, TableEntry};
pub use crate::cursor::SqlRowCursor;
use crate::deferred::ConstraintId;
use crate::direct::{forget_large, Direct};
use crate::repeat::Repeats;
use crate::activity::Activity;
use crate::notify::{Notification, Wake};
use crate::session::{are_current, split_name, Context, PlanSettings, Session, SessionMark};
use crate::sql_cursor::NamedCursor;
use crate::tx::{conflict, Tx};
use crate::waits::{lock_timeout, Wanted};
use crate::write::{columns, only_query, plan, plans, Writer};
use dovetail_query::analyze::write::{Main, Work};
use crate::{ddl, Database};

/// How often a statement is planned again because others change the schema.
const MAX_PLANS: usize = 50;

/// How long a statement is tried again if nobody has what it needs, but it fails each time.
const MOST_ALONE: Duration = Duration::from_secs(5);

/// The rows of a statement and how many it has changed.
#[derive(Debug, Clone, Default)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub types: Vec<SqlType>,
    pub rows: Vec<Vec<Value>>,
    pub rows_affected: u64,
}

impl QueryResult {
    pub fn empty(rows_affected: u64) -> Self {
        QueryResult { rows_affected, ..Self::default() }
    }
}

/// Gets the rows of a statement.
pub trait Sink {
    /// Comes first if the statement gives rows, even if there are none.
    fn start(&mut self, columns: &[(String, SqlType)]) -> Result<()>;
    /// Returns false if it wants no more rows. It may take the row.
    fn row(&mut self, row: &mut Vec<Value>, names: &dyn Names) -> Result<bool>;
    /// Whether `flush` should be called before the next row.
    fn is_full(&self) -> bool {
        false
    }
    /// Gives the rows to somebody who may be slow. Meanwhile others can even run `VACUUM`.
    fn flush(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Gives rows to a sink and lets others work while it waits.
struct Giver<'a> {
    db: &'a Database,
    sink: &'a mut dyn Sink,
    /// Keeps the pages of the tables where they are.
    held: Option<TxnId>,
    labels: Labels,
}

/// The columns whose values are numbers of labels. Outside of the engine they are texts.
pub(crate) struct Labels(Vec<(usize, SqlType)>);

impl Labels {
    pub fn of(columns: &[(String, SqlType)]) -> Labels {
        let own = columns.iter().enumerate().filter(|(_, c)| c.1.enumeration().is_some());
        Labels(own.map(|(i, c)| (i, c.1.clone())).collect())
    }

    pub fn show(&self, row: &mut [Value]) -> Result<()> {
        for (i, ty) in &self.0 {
            let Some(own) = ty.enumeration() else { continue };
            let label = |value: &mut Value| {
                if let Value::Int64(n) = value {
                    let label = own.label(*n).ok_or_else(|| DovetailError::sql("XX000", format!("invalid internal value for enum: {n}")))?;
                    *value = Value::Text(label.to_owned());
                }
                Ok::<_, DovetailError>(())
            };
            match &mut row[*i] {
                Value::Array(bytes) => {
                    let mut array = Array::read(bytes, ty.item().unwrap_or(ty))?;
                    array.items.iter_mut().try_for_each(label)?;
                    row[*i] = array.into_value();
                }
                value => label(value)?,
            }
        }
        Ok(())
    }
}

impl<'a> Giver<'a> {
    fn new(db: &'a Database, sink: &'a mut dyn Sink, columns: &[(String, SqlType)]) -> Self {
        Giver { db, sink, held: None, labels: Labels::of(columns) }
    }

    fn give(&mut self, row: &mut Vec<Value>, names: &dyn Names) -> Result<bool> {
        self.labels.show(row)?;
        let goes_on = self.sink.row(row, names)?;
        if goes_on && self.sink.is_full() {
            self.held.get_or_insert_with(|| self.db.txn_mgr.begin().txn_id);
            self.db.ops.pause(|| self.sink.flush())?;
        }
        Ok(goes_on)
    }
}

impl Drop for Giver<'_> {
    fn drop(&mut self) {
        if let Some(id) = self.held {
            self.db.txn_mgr.end_read_only(id);
        }
    }
}

impl Sink for QueryResult {
    fn start(&mut self, columns: &[(String, SqlType)]) -> Result<()> {
        (self.columns, self.types) = columns.iter().cloned().unzip();
        Ok(())
    }

    fn row(&mut self, row: &mut Vec<Value>, _: &dyn Names) -> Result<bool> {
        if self.rows.len() == 1 {
            // More than one row: probably some more.
            self.rows.reserve(15);
        }
        self.rows.push(std::mem::take(row));
        Ok(true)
    }
}

/// Only counts the rows.
#[derive(Default)]
pub(crate) struct Counter(pub u64);

impl Sink for Counter {
    fn start(&mut self, _: &[(String, SqlType)]) -> Result<()> {
        Ok(())
    }

    fn row(&mut self, _: &mut Vec<Value>, _: &dyn Names) -> Result<bool> {
        self.0 += 1;
        Ok(true)
    }
}

struct Refs<F>(F);

impl<F: FnMut(&[ValueRef<'_>]) -> bool> Sink for Refs<F> {
    fn start(&mut self, _: &[(String, SqlType)]) -> Result<()> {
        Ok(())
    }

    fn row(&mut self, row: &mut Vec<Value>, _: &dyn Names) -> Result<bool> {
        let refs: Vec<ValueRef> = row.iter().map(Value::as_ref).collect();
        Ok((self.0)(&refs))
    }
}

/// The result of several statements: that of the last one if it gives rows, or of a query before
/// `COMMIT` and the like, else the number of all changed rows.
fn merged(results: Vec<QueryResult>) -> QueryResult {
    let total = results.iter().map(|r| r.rows_affected).sum();
    let Some(last) = results.last() else { return QueryResult::empty(0) };
    if last.columns.is_empty() && last.rows_affected > 0 {
        return QueryResult::empty(total);
    }
    results.into_iter().rev().find(|r| !r.columns.is_empty()).unwrap_or_else(|| QueryResult::empty(total))
}

/// A plan and what it was made for.
pub(crate) struct Ready {
    pub work: Work,
    /// If the statement changes data or locks rows.
    pub is_write: bool,
    /// The types that the caller has given for the parameters.
    declared: Vec<SqlType>,
    pub params: Vec<SqlType>,
    version: u64,
    /// Names have been looked up and literals read with them.
    settings: Arc<PlanSettings>,
    /// Not 0 if there are temporary tables, which are others in every session.
    session: u32,
    used: Vec<(u64, Arc<TableEntry>)>,
    /// The tables whose rows the query locks.
    pub locked: Vec<Arc<Table>>,
    /// If it only reads a row by its key.
    direct: Option<Direct>,
}

/// A statement, or several, that can run many times.
#[derive(Clone)]
pub struct PreparedStatement {
    pub sql: String,
    pub stmt: Statement,
    pub(crate) ready: Arc<Mutex<Option<Arc<Ready>>>>,
    more: Vec<PreparedStatement>,
}

impl std::fmt::Debug for PreparedStatement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedStatement").field("sql", &self.sql).finish()
    }
}

impl PreparedStatement {
    pub fn new(stmt: Statement, sql: impl Into<String>) -> Self {
        PreparedStatement { sql: sql.into(), stmt, ready: Arc::default(), more: vec![] }
    }

    /// `None` if there is no statement in the text.
    pub fn parse(sql: &str) -> Result<Option<Self>> {
        let mut all = parse_sql_batch(sql)?.into_iter().map(|(stmt, sql)| Self::new(stmt, sql));
        let Some(mut first) = all.next() else { return Ok(None) };
        first.more = all.collect();
        Ok(Some(first))
    }

    pub(crate) fn is_single(&self) -> bool {
        self.more.is_empty()
    }

    fn each(&self) -> impl Iterator<Item = &PreparedStatement> {
        std::iter::once(self).chain(&self.more)
    }
}

/// The parameters of a statement.
#[derive(Clone, Copy)]
pub enum Args<'a> {
    /// Values as a program has them. A text can stand for any type, like a literal in quotes.
    Values(&'a [Value]),
    /// Values of the types `types`, which [`Connection::describe`] gave for these declared types.
    Typed { declared: &'a [SqlType], types: &'a [SqlType], values: &'a [Value] },
}

fn type_of(value: &Value) -> SqlType {
    match value {
        Value::Null | Value::Text(_) | Value::Array(_) => SqlType::Unknown,
        Value::Bool(_) => SqlType::Bool,
        Value::Int64(_) => SqlType::Int8,
        Value::Float64(_) => SqlType::Float8,
        Value::Timestamp(_) => SqlType::Timestamp(None),
        Value::TimestampTz(_) => SqlType::TimestampTz(None),
        Value::Interval(_) => SqlType::Interval,
        Value::Blob(_) => SqlType::Bytea,
        Value::Jsonb(_) => SqlType::Jsonb,
        Value::Decimal(_) => SqlType::Numeric(None),
        Value::Date(_) => SqlType::Date,
        Value::Time(_) => SqlType::Time(None),
        Value::Uuid(_) => SqlType::Uuid,
    }
}

fn is_small(value: &Value) -> bool {
    matches!(value, Value::Int64(n) if i32::try_from(*n).is_ok())
}

impl<'a> Args<'a> {
    fn values(self) -> &'a [Value] {
        match self {
            Args::Values(values) | Args::Typed { values, .. } => values,
        }
    }

    fn fit(self, declared: &[SqlType]) -> bool {
        match self {
            Args::Typed { declared: own, .. } => own == declared,
            Args::Values(values) => {
                let fits = |(value, ty): (&Value, &SqlType)| match value {
                    Value::Null => true,
                    Value::Int64(_) if *ty == SqlType::Int4 => is_small(value),
                    Value::Int64(_) if *ty == SqlType::Int8 => true,
                    Value::Text(_) if *ty == SqlType::Unknown => true,
                    value => type_of(value) == *ty,
                };
                values.len() == declared.len() && values.iter().zip(declared).all(fits)
            }
        }
    }

    /// The values if the plan can use them as they are.
    pub(crate) fn ready_values(self, ready: &Ready) -> Option<&'a [Value]> {
        let values = self.values();
        if values.len() < ready.params.len() || !self.fit(&ready.declared) {
            return None;
        }
        let is_ready = match self {
            Args::Typed { types, .. } => types == ready.params,
            Args::Values(_) => values.iter().zip(&ready.params).all(|(value, ty)| match value {
                Value::Text(_) => matches!(ty, SqlType::Text | SqlType::Varchar(_) | SqlType::Name),
                Value::Array(_) => false,
                _ => true,
            }),
        };
        is_ready.then_some(values)
    }

    /// The values as the plan wants them.
    pub(crate) fn bind(self, ready: &Ready, names: &dyn Names) -> Result<Cow<'a, [Value]>> {
        let values = self.values();
        if values.len() < ready.params.len() {
            let (given, wanted) = (values.len(), ready.params.len());
            return Err(DovetailError::sql("08P01", format!("{given} parameters were given, but the statement requires {wanted}")));
        }
        if let Args::Typed { types, .. } = self {
            if types != ready.params {
                return Err(DovetailError::sql("0A000", "cached plan must not change the types of its parameters"));
            }
            return Ok(Cow::Borrowed(values));
        }
        if values.iter().zip(&ready.params).all(|(value, ty)| is_like(value, ty)) {
            return Ok(Cow::Borrowed(values));
        }
        let bind = |(i, value): (usize, &Value)| match (value, ready.params.get(i)) {
            (value, Some(ty)) if !is_like(value, ty) => bind_value(i, value, ty, names),
            _ => Ok(value.clone()),
        };
        Ok(Cow::Owned(values.iter().enumerate().map(bind).collect::<Result<_>>()?))
    }

    /// [`Self::bind`] for a plan that knows nothing of the session. `None` if a value depends on that, or if it
    /// is wrong.
    pub(crate) fn bind_alone(self, ready: &Ready, names: &dyn Names) -> Option<Cow<'a, [Value]>> {
        use SqlType::{Bool, Bytea, Float4, Float8, Int2, Int4, Int8, Jsonb, Numeric, Uuid};
        if let Some(values) = self.ready_values(ready) {
            return Some(Cow::Borrowed(values));
        }
        let Args::Values(values) = self else { return None };
        // Others depend on settings or on the time, or can be words such as "now".
        let is_alone = |(value, ty): (&Value, &SqlType)| match value {
            Value::Text(_) => is_like(value, ty) || matches!(ty, Bool | Bytea | Float4 | Float8 | Int2 | Int4 | Int8 | Jsonb | Numeric(_) | Uuid),
            Value::Array(_) => false,
            _ => true,
        };
        let fits = values.len() >= ready.params.len() && self.fit(&ready.declared) && values.iter().zip(&ready.params).all(is_alone);
        if fits { self.bind(ready, names).ok() } else { None }
    }
}

/// If a plan can use a value for a parameter as it is.
fn is_like(value: &Value, ty: &SqlType) -> bool {
    match value {
        Value::Text(_) => matches!(ty, SqlType::Text | SqlType::Varchar(_) | SqlType::Name),
        Value::Array(_) => matches!(ty, SqlType::Array(_)) && ty.enumeration().is_none(),
        _ => true,
    }
}

fn bind_value(i: usize, value: &Value, ty: &SqlType, names: &dyn Names) -> Result<Value> {
    match value {
        Value::Text(text) => parse(text, ty, false, names),
        Value::Array(bytes) if matches!(ty, SqlType::Array(_)) => {
            let item = ty.item().unwrap_or(ty);
            let mut array = Array::read(bytes, &SqlType::Text)?;
            for value in array.items.iter_mut().filter(|v| **v != Value::Null) {
                let Value::Text(label) = &*value else {
                    return Err(DovetailError::sql("42804", format!("parameter ${} must have texts for {ty}", i + 1)));
                };
                *value = parse(label, item, false, names)?;
            }
            Ok(array.into_value())
        }
        _ => Err(DovetailError::sql("42804", format!("parameter ${} is an array, but {ty} is expected", i + 1))),
    }
}

pub(crate) fn make_plan(cx: &Context, stmt: &Statement, declared: Vec<SqlType>) -> Result<Ready> {
    cx.used.borrow_mut().clear();
    // An enumeration may have got other labels since.
    let (work, params) = plan(cx, stmt, declared.iter().map(|ty| cx.type_now(ty)).collect())?;
    let session = if cx.catalog.has_temporary() { cx.session.id } else { 0 };
    let settings = cx.session.plan_settings();
    let mut locked = vec![];
    for plan in plans(&work) {
        plan.any(&mut |p| {
            if let Plan::Lock { tables, .. } = p {
                locked.extend(tables.iter().map(|t| t.table.clone()));
            }
            false
        });
    }
    let is_write = !locked.is_empty() || only_query(&work).is_none();
    let used = cx.used.take();
    let direct = if is_write { None } else { Direct::new(&work, &params, &used) };
    Ok(Ready { work, is_write, declared, params, version: cx.catalog.version, settings, session, used, locked, direct })
}

/// The plan of a statement: the last one if it is still good.
pub(crate) fn plan_for(cx: &Context, prepared: &PreparedStatement, args: Args) -> Result<Arc<Ready>> {
    if let Some(ready) = &*prepared.ready.lock().unwrap() {
        let is_same = |entry: &TableEntry| cx.catalog.by_id.get(&entry.table_id()).is_some_and(|e| e.definition == entry.definition);
        if ready.version == cx.catalog.version
            && (ready.session == 0 || ready.session == cx.session.id)
            && args.fit(&ready.declared)
            && cx.session.has_plan_settings(&ready.settings)
            && ready.used.iter().all(|(_, entry)| is_same(entry))
            && are_current(&ready.used)
        {
            if let Some(reads) = &cx.reads {
                reads.borrow_mut().extend(ready.used.iter().map(|(_, entry)| entry.clone()));
            }
            return Ok(ready.clone());
        }
    }
    let ready = match args {
        Args::Typed { declared, .. } => make_plan(cx, &prepared.stmt, declared.to_vec())?,
        Args::Values(values) => {
            let types: Vec<SqlType> = values.iter().map(type_of).collect();
            match make_plan(cx, &prepared.stmt, types.clone()) {
                // Programs have only one type for integers, but many functions want an `integer`.
                Err(e) if e.sqlstate() == "42883" && values.iter().any(is_small) => {
                    let small = values.iter().zip(types).map(|(v, ty)| if is_small(v) { SqlType::Int4 } else { ty });
                    make_plan(cx, &prepared.stmt, small.collect()).map_err(|_| e)?
                }
                result => result?,
            }
        }
    };
    let ready = Arc::new(ready);
    *prepared.ready.lock().unwrap() = Some(ready.clone());
    Ok(ready)
}

/// What a client is told besides the result: a SQLSTATE and a message.
pub type Notice = (&'static str, String);

/// The types of the parameters of a statement and the columns of its result.
#[derive(Debug, Clone, Default)]
pub struct Description {
    pub params: Vec<SqlType>,
    pub columns: Vec<(String, SqlType)>,
}

/// The state of a connection.
pub(crate) struct Client {
    pub session: Session,
    pub tx: Option<Tx>,
    /// When the transaction began.
    now: i64,
    repeats: Repeats,
    /// The last rows of [`Client::read_direct`], whose memory is used again.
    rows: Vec<Vec<Value>>,
    /// If the transaction has run a query or changed something, which fixes its isolation.
    has_run: bool,
    /// Savepoints with the settings that had been changed before.
    savepoints: Vec<(String, SessionMark)>,
    /// If the transaction was opened for several statements at once, not by `BEGIN`.
    pub is_implicit: bool,
    pub cursors: BTreeMap<String, NamedCursor>,
    /// What `PREPARE` has made
    pub prepared: BTreeMap<String, Arc<NamedStatement>>,
    /// If statements of others may run in between, so that nothing can stay open.
    is_shared: bool,
    /// Whether COPY may use files.
    pub may_use_files: bool,
}

/// A statement of `PREPARE`.
pub(crate) struct NamedStatement {
    statement: PreparedStatement,
    declared: Vec<SqlType>,
    params: Vec<SqlType>,
    pub columns: Vec<(String, SqlType)>,
}

pub(crate) fn no_statement<T>(name: &str) -> Result<T> {
    Err(DovetailError::sql("26000", format!("prepared statement \"{name}\" does not exist")))
}

pub(crate) fn none_open<T>(what: &str) -> Result<T> {
    Err(DovetailError::sql("25P01", format!("{what} can only be used in transaction blocks")))
}

/// The deferrable constraints with these names.
fn constraints(cx: &Context, names: &[String], wait: bool) -> Result<Vec<ConstraintId>> {
    let mut ids = vec![];
    for name in names {
        let (schema, short) = match name.contains('.') {
            true => (Some(split_name(name).0), split_name(name).1),
            false => (None, &name[..]),
        };
        let mut is_known = false;
        for table in cx.catalog.tables.values().filter(|t| schema.is_none_or(|s| split_name(t.name()).0 == s)) {
            for constraint in table.constraints.iter().filter(|c| c.name == short) {
                is_known = true;
                if constraint.flags.deferrable {
                    ids.push((table.id, constraint.name.clone()));
                } else if wait {
                    return Err(DovetailError::sql("42809", format!("constraint \"{short}\" is not deferrable")));
                }
            }
        }
        if !is_known {
            return Err(DovetailError::sql("42704", format!("constraint \"{short}\" does not exist")));
        }
    }
    Ok(ids)
}

impl Client {
    pub fn new(is_shared: bool) -> Client {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        Client {
            session: Session::new(NEXT.fetch_add(1, Ordering::Relaxed)),
            tx: None,
            now: 0,
            repeats: Repeats::default(),
            rows: vec![],
            has_run: false,
            savepoints: vec![],
            is_implicit: false,
            cursors: BTreeMap::new(),
            prepared: BTreeMap::new(),
            is_shared,
            may_use_files: true,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Transactions
    // -----------------------------------------------------------------------------------------

    fn start(&mut self, db: &Database) {
        self.tx = Some(Tx::begin(db));
        self.now = now_micros();
        self.has_run = false;
    }

    /// Ends the transaction. An error means that it was rolled back.
    pub fn finish(&mut self, db: &Database, commit: bool) -> Result<()> {
        let is_ready = match &self.tx {
            Some(tx) if commit && !tx.deferred.is_empty() => self.before_commit(db),
            _ => Ok(()),
        };
        let commit = commit && is_ready.is_ok();
        // Others may see what this transaction has done before they get its messages, but never the other way
        // round, and all get the messages of several transactions in the order of the commits.
        let _order = (commit && self.session.requests.borrow().has_messages()).then(|| db.channels.in_order());
        let result = match self.tx.take() {
            Some(tx) if commit => tx.commit(db),
            Some(tx) => {
                tx.rollback(db);
                Ok(())
            }
            None => Ok(()),
        };
        self.savepoints.clear();
        self.repeats.clear();
        self.is_implicit = false;
        self.end_cursors(commit && result.is_ok());
        self.end_statement(db, commit && result.is_ok());
        is_ready.and(result)
    }

    /// Does what has waited for the end of the transaction.
    fn before_commit(&mut self, db: &Database) -> Result<()> {
        self.writing(db, |session, tx, now| {
            let catalog = tx.catalog.clone().unwrap_or_else(|| db.catalog_since(&tx.begun_with));
            Writer::run_waiting(&Context::new(db, session, catalog.clone(), tx.snapshot, now), tx, None)?;
            let names = tx.deferred.drops.iter().filter_map(|id| catalog.table_with_id(*id)).map(|t| t.name().to_owned());
            let names: Vec<String> = names.collect();
            if !names.is_empty() {
                ddl::execute(db, session, tx, now, &Statement::DropTable { names, if_exists: true, cascade: true })?;
                tx.deferred.drops.clear();
            }
            Ok(())
        })
    }

    pub fn set_constraints(&mut self, db: &Database, names: Option<&[String]>, wait: bool) -> Result<()> {
        if self.tx.is_none() {
            // It has no effect, but the names must be right.
            self.start(db);
            let result = self.set_constraints(db, names, wait);
            self.finish(db, false)?;
            self.session.notice("25P01", "SET CONSTRAINTS can only be used in transaction blocks");
            return result;
        }
        self.writing(db, |session, tx, now| {
            let catalog = tx.catalog.clone().unwrap_or_else(|| db.catalog_since(&tx.begun_with));
            let cx = Context::new(db, session, catalog, tx.snapshot, now);
            let ids = names.map(|names| constraints(&cx, names, wait)).transpose()?;
            tx.deferred.set(ids.as_deref(), wait);
            if wait { Ok(()) } else { Writer::run_waiting(&cx, tx, ids.as_deref()) }
        })
    }

    /// Ends what belongs to a transaction besides its changes.
    pub fn end_statement(&self, db: &Database, committed: bool) {
        self.session.end_transaction(committed);
        if !self.session.requests.borrow().is_empty() {
            let requests = self.session.requests.take();
            if committed {
                self.session.is_listening.set(db.channels.commit(self.session.id, requests));
            }
        }
        if self.session.has_locked.take() {
            db.advisory.release(self.session.id, true);
        }
    }

    pub fn begin(&mut self, db: &Database, modes: &TransactionModes) -> Result<()> {
        self.start(db);
        let read_only = modes.read_only.unwrap_or_else(|| self.session.is_set_to("default_transaction_read_only", "on"));
        let isolation = match modes.isolation {
            Some(level) => level.to_owned(),
            None => self.session.setting("default_transaction_isolation").unwrap_or_default(),
        };
        self.session.set("transaction_isolation", &isolation, true)?;
        self.session.set("transaction_read_only", if read_only { "on" } else { "off" }, true)
    }

    pub fn set_isolation(&mut self, level: &str) -> Result<()> {
        if self.has_run && !self.session.is_set_to("transaction_isolation", level) {
            return Err(DovetailError::sql("25001", "SET TRANSACTION ISOLATION LEVEL must be called before any query"));
        }
        self.session.set("transaction_isolation", level, true)
    }

    /// If every statement sees what others have committed before it.
    fn is_read_committed(&self) -> bool {
        self.session.flags().is_read_committed
    }

    /// Gives the open transaction the snapshot for its next statement.
    fn renew(&mut self, db: &Database) {
        let is_first = !std::mem::replace(&mut self.has_run, true);
        if self.tx.is_some() && (is_first || self.is_read_committed()) {
            self.tx.iter_mut().for_each(|tx| tx.renew(db));
        }
    }

    pub fn check_writable(&self, what: &str) -> Result<()> {
        let flags = self.session.flags();
        if if self.tx.is_some() { flags.is_read_only } else { flags.are_new_read_only } {
            return Err(DovetailError::sql("25006", format!("cannot execute {what} in a read-only transaction")));
        }
        Ok(())
    }

    fn savepoint(&mut self, name: &str) -> Result<()> {
        let Some(tx) = self.tx.as_mut().filter(|_| !self.is_implicit) else { return none_open("SAVEPOINT") };
        tx.savepoint(name);
        self.savepoints.push((name.to_owned(), self.session.mark()));
        Ok(())
    }

    pub fn savepoint_count(&self) -> usize {
        self.savepoints.len()
    }

    fn release_savepoint(&mut self, name: &str) -> Result<()> {
        let Some(tx) = &mut self.tx else { return none_open("RELEASE SAVEPOINT") };
        tx.release_savepoint(name)?;
        if let Some(at) = self.savepoints.iter().rposition(|s| s.0 == name) {
            self.savepoints.truncate(at);
            self.end_cursor_level(at, false);
        }
        Ok(())
    }

    fn rollback_to_savepoint(&mut self, db: &Database, name: &str) -> Result<()> {
        let Some(tx) = &mut self.tx else { return none_open("ROLLBACK TO SAVEPOINT") };
        tx.rollback_to_savepoint(db, name)?;
        if let Some(at) = self.savepoints.iter().rposition(|s| s.0 == name) {
            self.session.undo_to(self.savepoints[at].1);
            self.savepoints.truncate(at + 1);
            self.end_cursor_level(at + 1, true);
        }
        Ok(())
    }

    /// The catalog and the snapshot for a statement in the transaction.
    fn view(&self, db: &Database) -> Option<(Arc<Catalog>, Snapshot)> {
        let tx = self.tx.as_ref()?;
        let catalog = tx.catalog.clone().unwrap_or_else(|| db.catalog_since(&tx.begun_with));
        Some((catalog, tx.snapshot))
    }

    /// Calls `f` with the database as a query sees it now, which must not write.
    pub fn reading<R>(&mut self, db: &Database, f: impl FnOnce(&Context) -> Result<R>) -> Result<R> {
        if let Some(tx) = &mut self.tx {
            tx.flush_deltas(db)?;
        }
        self.reading_rows(db, f)
    }

    /// Like [`Client::reading`], but `f` must not look for anything in a GIN or full-text index.
    fn reading_rows<R>(&mut self, db: &Database, f: impl FnOnce(&Context) -> Result<R>) -> Result<R> {
        self.renew(db);
        if let Some((catalog, snapshot)) = self.view(db) {
            let cx = Context::new(db, &self.session, catalog, snapshot, self.now);
            let mark = self.session.requests.borrow().len();
            let result = f(&cx);
            if result.is_err() {
                self.session.requests.borrow_mut().truncate(mark);
            }
            self.tx.iter_mut().for_each(|tx| cx.end(tx));
            return result;
        }
        let (catalog, snapshot) = db.view();
        let result = f(&Context::new(db, &self.session, catalog, *snapshot, now_micros()));
        drop(snapshot);
        self.end_statement(db, result.is_ok());
        result
    }

    /// Runs `f`, which changes something, in the open transaction or in one of its own. If others get in
    /// its way, it is undone and runs again once they are done, with a new snapshot if the isolation of
    /// the transaction allows that.
    pub fn writing<R>(&mut self, db: &Database, mut f: impl FnMut(&Session, &mut Tx, i64) -> Result<R>) -> Result<R> {
        let is_own = self.tx.is_none();
        let timeout = self.session.lock_timeout();
        let wait = timeout.unwrap_or(db.lock_wait);
        // From the first time that others are in the way.
        let mut end = None;
        let mut alone = None;
        let mut tries = 0;
        let is_renewed = is_own || self.is_read_committed();
        loop {
            if is_own {
                self.start(db);
            } else {
                self.renew(db);
            }
            let _ = take_blocker();
            let Some(tx) = &mut self.tx else { return Err(DovetailError::sql("XX000", "there is no transaction")) };
            tx.lock_wait = wait;
            let (mark, settings) = (tx.mark(), self.session.mark());
            let result = f(&self.session, tx, self.now);
            let blocker = take_blocker();
            let id = if is_own { 0 } else { tx.id() };
            let error = match result {
                Ok(value) if !is_own => return Ok(value),
                Ok(value) => match self.finish(db, true) {
                    Ok(()) => return Ok(value),
                    Err(e) => e,
                },
                Err(e) if is_own => {
                    self.finish(db, false)?;
                    e
                }
                Err(e) => {
                    tx.undo_to(db, mark);
                    self.session.undo_to(settings);
                    e
                }
            };
            tries += 1;
            match error {
                DovetailError::StalePlan if tries < MAX_PLANS => {}
                DovetailError::StalePlan => return Err(conflict()),
                e if e.sqlstate() == "40001" && (is_renewed || blocker.is_some()) => {
                    let end = *end.get_or_insert_with(|| Instant::now().checked_add(wait));
                    let is_free = match blocker {
                        Some(blocker) => {
                            alone = None;
                            let written = || self.tx.as_ref().map_or(vec![], Tx::written);
                            db.wait_for(id, &Wanted::Lock(blocker), written, end, || !db.is_blocked(id, &blocker))?
                        }
                        // Somebody was faster, and is done. That does not go on for long.
                        None => {
                            std::thread::sleep(Duration::from_micros(50 << tries.min(6)));
                            let now = Instant::now();
                            let since = *alone.get_or_insert(now);
                            now - since < MOST_ALONE && end.is_none_or(|end| now < end)
                        }
                    };
                    if !is_free {
                        let is_told = !is_own || timeout.is_some();
                        return Err(if is_told { lock_timeout() } else { e });
                    }
                }
                e => return Err(e),
            }
            check_query_canceled()?;
        }
    }

    // -----------------------------------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------------------------------

    /// Runs one statement and returns how many rows it has changed.
    /// How long a statement may take.
    pub fn time_limit(&self) -> Option<Duration> {
        let has_limit = self.session.flags().has_statement_timeout;
        has_limit.then(|| self.session.duration("statement_timeout")).flatten()
    }

    pub fn statement(&mut self, db: &Database, prepared: &PreparedStatement, args: Args, sink: &mut dyn Sink) -> Result<u64> {
        let result = match self.time_limit() {
            Some(limit) => crate::timeout::run(limit, || self.run(db, prepared, args, sink)),
            None => self.run(db, prepared, args, sink),
        };
        dovetail_common::memory::give_back();
        result
    }

    fn run(&mut self, db: &Database, prepared: &PreparedStatement, args: Args, sink: &mut dyn Sink) -> Result<u64> {
        if self.is_shared {
            check_shared(&prepared.stmt)?;
        }
        if let Statement::Vacuum(tables) = &prepared.stmt {
            // Waits for all others, so it must not count as a running statement itself.
            return self.vacuum(db, tables, sink);
        }
        if matches!(&prepared.stmt, Statement::Pragma { name, .. } if name == "integrity_check") {
            return self.integrity_check(db, sink);
        }
        let _op = db.ops.enter();
        match &prepared.stmt {
            Statement::Select(_) => {
                if self.read_direct(db, prepared, args, sink)? {
                    return Ok(0);
                }
                let is_write = self.reading(db, |cx| {
                    let ready = plan_for(cx, prepared, args)?;
                    if ready.is_write {
                        return Ok(true);
                    }
                    let params = args.bind(&ready, cx)?;
                    let Some(query) = only_query(&ready.work) else { return Err(DovetailError::StalePlan) };
                    sink.start(&query.columns)?;
                    let mut giver = Giver::new(db, sink, &query.columns);
                    run(&query.plan, None, &Env::new(cx, &params), true, &mut |row| giver.give(row, cx))?;
                    Ok(false)
                })?;
                if is_write { self.change_rows(db, prepared, args, sink) } else { Ok(0) }
            }
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => self.change_rows(db, prepared, args, sink),
            Statement::Begin(modes) => {
                if self.is_implicit {
                    // What has run before in it belongs to the transaction.
                    self.is_implicit = false;
                    if let Some(level) = modes.isolation {
                        self.set_isolation(level)?;
                    }
                    if let Some(read_only) = modes.read_only {
                        self.session.set("transaction_read_only", if read_only { "on" } else { "off" }, true)?;
                    }
                    return Ok(0);
                }
                if self.tx.is_some() {
                    self.session.notice("25001", "there is already a transaction in progress");
                    return Ok(0);
                }
                self.begin(db, modes).map(|_| 0)
            }
            Statement::Commit { chain } | Statement::Rollback { chain } => {
                if self.tx.is_none() || self.is_implicit {
                    if *chain {
                        return none_open(if matches!(prepared.stmt, Statement::Commit { .. }) { "COMMIT AND CHAIN" } else { "ROLLBACK AND CHAIN" });
                    }
                    self.session.notice("25P01", "there is no transaction in progress");
                    return self.finish(db, matches!(prepared.stmt, Statement::Commit { .. })).map(|_| 0);
                }
                let read_only = Some(self.session.is_set_to("transaction_read_only", "on"));
                let level = self.session.setting("transaction_isolation").unwrap_or_default();
                self.finish(db, matches!(prepared.stmt, Statement::Commit { .. }))?;
                if *chain {
                    self.begin(db, &TransactionModes { read_only, ..Default::default() })?;
                    self.session.set("transaction_isolation", &level, true)?;
                }
                Ok(0)
            }
            Statement::Savepoint(name) => self.savepoint(name).map(|_| 0),
            Statement::ReleaseSavepoint(name) => self.release_savepoint(name).map(|_| 0),
            Statement::RollbackToSavepoint(name) => self.rollback_to_savepoint(db, name).map(|_| 0),
            Statement::DeclareCursor { .. } => self.declare_cursor(db, &prepared.stmt, args),
            Statement::Prepare { name, types, statement } => {
                if self.prepared.contains_key(name) {
                    return Err(DovetailError::sql("42P05", format!("prepared statement \"{name}\" already exists")));
                }
                let statement = PreparedStatement::new((**statement).clone(), "");
                let types = self.known_types(db, types)?;
                let Description { params, columns } = self.describe(db, &statement, &types)?;
                self.prepared.insert(name.clone(), Arc::new(NamedStatement { statement, declared: types, params, columns }));
                Ok(0)
            }
            Statement::Execute { name, args } => {
                let Some(named) = self.prepared.get(name).cloned() else { return no_statement(name) };
                let values = self.argument_values(db, name, args, &named.params)?;
                let args = Args::Typed { declared: &named.declared, types: &named.params, values: &values };
                self.run(db, &named.statement, args, sink)
            }
            Statement::Fetch { name, direction, is_move } => self.fetch_cursor(db, name, *direction, *is_move, sink),
            stmt if ddl::changes_schema(stmt) => {
                self.check_writable("schema changes")?;
                self.writing(db, |session, tx, now| ddl::execute(db, session, tx, now, stmt))
            }
            stmt => self.utility(db, stmt, args, sink),
        }
    }

    /// What the types of a statement stand for.
    fn known_types(&mut self, db: &Database, types: &[SqlType]) -> Result<Vec<SqlType>> {
        if !types.iter().any(|ty| matches!(ty.base(), SqlType::Named(_)) || matches!(ty.item(), Some(SqlType::Named(_)))) {
            return Ok(types.to_vec());
        }
        self.reading(db, |cx| types.iter().map(|ty| cx.known_type(ty)).collect())
    }

    /// The arguments of `EXECUTE` for parameters of these types.
    pub fn argument_values(&mut self, db: &Database, name: &str, args: &[dovetail_sql::Expr], types: &[SqlType]) -> Result<Vec<Value>> {
        if args.len() != types.len() {
            return Err(DovetailError::sql("42601", format!("wrong number of parameters for prepared statement \"{name}\"")));
        }
        self.reading(db, |cx| {
            let one = |(i, (arg, ty))| {
                let value = Analyzer::new(cx, vec![]).argument_value(arg, i + 1, &cx.type_now(ty))?;
                eval_owned(&value, &Scope::new(&[], None), &Env::new(cx, &[]))
            };
            args.iter().zip(types).enumerate().map(one).collect()
        })
    }

    /// Reads a row by its key, or the first rows of a table, if the statement does nothing else. Returns false if it must run as usual.
    pub fn read_direct(&mut self, db: &Database, prepared: &PreparedStatement, args: Args, sink: &mut dyn Sink) -> Result<bool> {
        let ready = match &*prepared.ready.lock().unwrap() {
            Some(ready) if ready.direct.is_some() && self.session.profile.borrow().is_none() => ready.clone(),
            _ => return Ok(false),
        };
        let (Some(direct), Some(params)) = (&ready.direct, args.ready_values(&ready)) else { return Ok(false) };
        if ready.session != 0 && ready.session != self.session.id
            || self.session.flags().is_serializable
            || !self.session.has_plan_settings(&ready.settings)
        {
            return Ok(false);
        }
        check_query_canceled()?;
        self.renew(db);
        let registered;
        let snapshot = {
            let catalog = db.catalog.read().unwrap();
            if catalog.version != ready.version || !direct.is_current() {
                return Ok(false);
            }
            match &self.tx {
                Some(tx) if tx.catalog.is_some() || !Arc::ptr_eq(&tx.begun_with, &catalog) => return Ok(false),
                Some(tx) => tx.snapshot,
                None if direct.needs_registered_snapshot() => {
                    registered = db.txn_mgr.read_snapshot();
                    *registered
                }
                None => db.txn_mgr.read_only_snapshot(),
            }
        };
        let Some(count) = direct.read(db, &snapshot, params, &mut self.rows)? else { return Ok(false) };
        let columns = columns(&ready.work);
        sink.start(columns)?;
        let mut giver = Giver::new(db, sink, columns);
        for row in &mut self.rows[..count] {
            if !giver.give(row, &Plain(db.json_dict()))? {
                break;
            }
        }
        drop(giver);
        self.rows[..count].iter_mut().for_each(forget_large);
        if self.tx.is_none() {
            self.end_statement(db, true);
        }
        Ok(true)
    }

    fn change_rows(&mut self, db: &Database, prepared: &PreparedStatement, args: Args, sink: &mut dyn Sink) -> Result<u64> {
        if self.tx.is_some() {
            self.renew(db);
            if let Some(tx) = &mut self.tx {
                if let Some(count) = self.repeats.run(db, &self.session, tx, &prepared.ready, args)? {
                    return Ok(count);
                }
            }
        }
        self.check_writable(match prepared.stmt {
            Statement::Insert(_) => "INSERT",
            Statement::Update(_) => "UPDATE",
            Statement::Select(_) => "SELECT FOR UPDATE",
            Statement::Merge(_) => "MERGE",
            _ => "DELETE",
        })?;
        let (ready, written) = self.writing(db, |session, tx, now| {
            let catalog = tx.catalog.clone().unwrap_or_else(|| db.catalog_since(&tx.begun_with));
            let cx = Context::new(db, session, catalog, tx.snapshot, now);
            let ready = plan_for(&cx, prepared, args)?;
            let params = args.bind(&ready, &cx)?;
            cx.allow_locks(tx, &ready.locked)?;
            let written = Writer::run(&cx, tx, &ready.work, &params);
            cx.end(tx);
            Ok((ready, written?))
        })?;
        if let Some(tx) = &self.tx {
            self.repeats.note(db, &self.session, tx, &prepared.ready, &ready);
        }
        let columns = columns(&ready.work);
        if !columns.is_empty() {
            // Names of tables in the rows are those after the statement.
            self.reading_rows(db, |cx| {
                sink.start(columns)?;
                let mut giver = Giver::new(db, sink, columns);
                for mut row in written.rows {
                    if !giver.give(&mut row, cx)? {
                        break;
                    }
                }
                Ok(())
            })?;
        }
        Ok(if matches!(ready.work.main, Main::Change(_)) { written.affected } else { 0 })
    }

    /// The types of the parameters and of the result, without running the statement.
    pub fn describe(&mut self, db: &Database, prepared: &PreparedStatement, declared: &[SqlType]) -> Result<Description> {
        let _op = db.ops.enter();
        match &prepared.stmt {
            Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_) => self.reading(db, |cx| {
                let ready = plan_for(cx, prepared, Args::Typed { declared, types: &[], values: &[] })?;
                Ok(Description { params: ready.params.clone(), columns: columns(&ready.work).to_vec() })
            }),
            stmt @ (Statement::DeclareCursor { .. } | Statement::Explain(_)) => {
                let columns = self.utility_columns(stmt);
                let query = match stmt {
                    Statement::DeclareCursor { query, .. } => (**query).clone(),
                    Statement::Explain(explain) => explain.statement.clone(),
                    _ => return Err(DovetailError::StalePlan),
                };
                let query = PreparedStatement::new(query, "");
                Ok(Description { params: self.describe(db, &query, declared)?.params, columns })
            }
            stmt => Ok(Description { params: vec![], columns: self.utility_columns(stmt) }),
        }
    }

    pub fn all(&mut self, db: &Database, prepared: &PreparedStatement, args: Args) -> Result<QueryResult> {
        if prepared.is_single() {
            let mut result = QueryResult::default();
            result.rows_affected = self.statement(db, prepared, args, &mut result)?;
            return Ok(result);
        }
        let mut results = vec![];
        for one in prepared.each() {
            let mut result = QueryResult::default();
            result.rows_affected = self.statement(db, one, args, &mut result)?;
            results.push(result);
        }
        Ok(merged(results))
    }

    /// Undoes what is open and forgets everything that belongs to the session.
    pub fn close(&mut self, db: &Database) {
        let _op = db.ops.enter();
        // There is nobody to tell.
        let _ = self.finish(db, false);
        db.advisory.release(self.session.id, false);
        db.channels.forget(self.session.id);
        db.activities.remove(self.session.id);
        let _ = ddl::drop_temporary(db, &self.session);
    }
}

fn check_shared(stmt: &Statement) -> Result<()> {
    let needs_own = match stmt {
        Statement::Begin(_) | Statement::Commit { .. } | Statement::Rollback { .. } | Statement::Savepoint(_) => true,
        Statement::DeclareCursor { .. } | Statement::Fetch { .. } | Statement::LockTable { .. } => true,
        Statement::Prepare { .. } | Statement::Execute { .. } | Statement::Listen(_) => true,
        Statement::RollbackToSavepoint(_) | Statement::ReleaseSavepoint(_) | Statement::Set { .. } | Statement::SetTransaction { .. } => true,
        Statement::CreateTable(create) => create.temporary,
        Statement::CreateSequence { temporary, .. } => *temporary,
        _ => false,
    };
    match needs_own {
        true => Err(DovetailError::InvalidArgument("Transactions, settings, channels and temporary tables require a Connection".into())),
        false => Ok(()),
    }
}

/// A connection with its own transactions, settings and temporary tables. An open transaction is rolled
/// back when it is dropped.
pub struct Connection {
    db: Arc<Database>,
    pub(crate) client: Client,
}

impl Connection {
    pub fn new(db: Arc<Database>) -> Self {
        Connection { db, client: Client::new(false) }
    }

    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    /// Makes the connection visible to others until it is closed. `cancel` ends its current statement.
    pub fn show(&self, cancel: Arc<AtomicBool>) -> Arc<Activity> {
        let session = &self.client.session;
        let application = session.setting("application_name").unwrap_or_default().to_string();
        self.db.activities.add(session.id, [session.user.clone(), session.database.clone(), application], cancel)
    }

    /// A connection for a user of a server.
    pub fn for_client(db: Arc<Database>, user: &str, database: &str) -> Self {
        let mut conn = Self::new(db);
        conn.client.session.user = user.to_owned();
        conn.client.session.database = database.to_owned();
        conn.client.may_use_files = false;
        conn
    }

    /// What `current_database()` gives.
    pub fn database_name(&self) -> &str {
        &self.client.session.database
    }

    /// Fails if a transaction is open, also one that nobody has opened with `BEGIN`.
    pub fn check_no_transaction(&self, statement: &str) -> Result<()> {
        match self.client.tx {
            Some(_) => Err(DovetailError::sql("25001", format!("{statement} cannot run inside a transaction block"))),
            None => Ok(()),
        }
    }

    /// Adds a message for [`Connection::take_notices`].
    pub fn notice(&self, code: &'static str, message: impl Into<String>) {
        self.client.session.notice(code, message);
    }

    /// Tells which databases the server has, for `pg_database`.
    pub fn set_databases(&mut self, names: Arc<dyn Fn() -> Vec<String> + Send + Sync>) {
        self.client.session.others = Some(names);
    }

    /// The messages of `NOTIFY` that have come for the channels to which this connection listens.
    pub fn take_notifications(&mut self) -> Vec<Notification> {
        self.inbox().take()
    }

    /// Whether the connection listens to channels, or messages wait for it.
    pub fn is_listening(&self) -> bool {
        self.client.session.is_listening.get()
    }

    /// Calls `wake` in the thread of the sender when the first message comes after all have been taken.
    /// It must only tell another thread, which can use [`Connection::inbox`].
    pub fn on_notification(&mut self, wake: Wake) {
        self.db.channels.set_wake(self.id(), wake);
    }

    /// Takes messages while another thread uses the connection.
    pub fn inbox(&self) -> Inbox {
        Inbox { db: self.db.clone(), session: self.id() }
    }

    /// What `pg_backend_pid()` gives.
    pub fn id(&self) -> u32 {
        self.client.session.id
    }

    /// Whether a transaction is open that `BEGIN` or [`Connection::begin`] has started.
    pub fn in_transaction(&self) -> bool {
        self.client.tx.is_some() && !self.client.is_implicit
    }

    /// Opens a transaction for several statements that belong together although nobody wrote `BEGIN`,
    /// if none is open.
    pub fn begin_implicit(&mut self) -> Result<()> {
        if self.client.tx.is_none() {
            let _op = self.db.ops.enter();
            self.client.begin(&self.db, &TransactionModes::default())?;
            self.client.is_implicit = true;
        }
        Ok(())
    }

    /// Ends such a transaction if one is open.
    pub fn end_implicit(&mut self, commit: bool) -> Result<()> {
        if !self.client.is_implicit {
            return Ok(());
        }
        let _op = self.db.ops.enter();
        self.client.finish(&self.db, commit)
    }

    pub fn has_savepoints(&self) -> bool {
        !self.client.savepoints.is_empty()
    }

    /// The value of a setting. `name` in small letters.
    pub fn setting(&self, name: &str) -> Option<String> {
        self.client.session.setting(name)
    }

    /// A setting that is a time, or `None` if there is no limit.
    pub fn time_limit(&self, name: &str) -> Option<Duration> {
        self.client.session.duration(name)
    }

    /// Changes whenever tables or other things in the catalog have changed.
    pub fn catalog_version(&self) -> u64 {
        self.client.view(&self.db).map_or_else(|| self.db.catalog().version, |(catalog, _)| catalog.version)
    }

    /// What the texts of the client are in, or `None` for UTF8. Only a server has to convert them.
    pub fn charset(&self) -> Option<Charset> {
        self.client.session.charset()
    }

    /// Changes whenever a setting may have changed.
    pub fn settings_version(&self) -> u64 {
        self.client.session.settings_version.get()
    }

    /// Sets what `RESET` goes back to.
    pub fn start_with(&mut self, name: &str, value: &str) -> Result<()> {
        self.client.session.start_with(name, value)
    }

    /// The same for a setting that nobody can change with SQL.
    pub fn start_as(&mut self, name: &str, value: &str) {
        self.client.session.start_as(name, value);
    }

    /// Calls `f` with what is needed to read and write values as text.
    pub fn with_names<R>(&mut self, f: impl FnOnce(&dyn Names) -> Result<R>) -> Result<R> {
        let _op = self.db.ops.enter();
        self.client.reading(&self.db, |cx| f(cx))
    }

    fn need_transaction(&self) -> Result<()> {
        match self.client.tx {
            Some(_) => Ok(()),
            None => Err(DovetailError::sql("25P01", "there is no transaction in progress")),
        }
    }

    pub fn begin(&mut self) -> Result<()> {
        if self.client.tx.is_some() {
            return Err(DovetailError::sql("25001", "there is already a transaction in progress"));
        }
        let _op = self.db.ops.enter();
        self.client.begin(&self.db, &TransactionModes::default())
    }

    pub fn commit(&mut self) -> Result<()> {
        self.need_transaction()?;
        let _op = self.db.ops.enter();
        self.client.finish(&self.db, true)
    }

    pub fn rollback(&mut self) -> Result<()> {
        self.need_transaction()?;
        let _op = self.db.ops.enter();
        self.client.finish(&self.db, false)
    }

    pub fn savepoint(&mut self, name: &str) -> Result<()> {
        self.client.savepoint(name)
    }

    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        self.client.release_savepoint(name)
    }

    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        let _op = self.db.ops.enter();
        self.client.rollback_to_savepoint(&self.db, name)
    }

    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        self.db.prepare(sql)
    }

    pub fn execute_sql(&mut self, sql: &str) -> Result<QueryResult> {
        self.execute_sql_params(sql, &[])
    }

    pub fn execute_sql_params(&mut self, sql: &str, params: &[Value]) -> Result<QueryResult> {
        match PreparedStatement::parse(sql)? {
            Some(prepared) => self.execute_prepared(&prepared, params),
            None => Ok(QueryResult::empty(0)),
        }
    }

    /// Runs several statements and returns the result of each.
    pub fn execute_sql_batch(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let Some(prepared) = PreparedStatement::parse(sql)? else { return Ok(vec![]) };
        prepared.each().map(|one| self.client.all(&self.db, &PreparedStatement { more: vec![], ..one.clone() }, Args::Values(&[]))).collect()
    }

    pub fn execute_prepared(&mut self, prepared: &PreparedStatement, params: &[Value]) -> Result<QueryResult> {
        self.client.all(&self.db, prepared, Args::Values(params))
    }

    pub fn execute_stmt(&mut self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        self.execute_prepared(&PreparedStatement::new(stmt.clone(), ""), params)
    }

    /// Runs one statement and gives its rows to `sink`. Returns how many rows it has changed.
    pub fn run(&mut self, prepared: &PreparedStatement, args: Args, sink: &mut dyn Sink) -> Result<u64> {
        self.client.statement(&self.db, prepared, args, sink)
    }

    /// The type with a number that only the catalog knows.
    pub fn type_with_oid(&mut self, oid: i32) -> Result<Option<SqlType>> {
        let _op = self.db.ops.enter();
        self.client.reading(&self.db, |cx| Ok(cx.catalog.types.with_oid(oid)))
    }

    /// What the names of types stand for.
    pub fn known_types(&mut self, types: &[SqlType]) -> Result<Vec<SqlType>> {
        let _op = self.db.ops.enter();
        self.client.known_types(&self.db, types)
    }

    /// The types of the parameters, of which some may be `declared`, and those of the result.
    pub fn describe(&mut self, prepared: &PreparedStatement, declared: &[SqlType]) -> Result<Description> {
        self.client.describe(&self.db, prepared, declared)
    }

    /// The arguments of `EXECUTE` for the parameters of a statement that the caller keeps.
    pub fn argument_values(&mut self, name: &str, args: &[dovetail_sql::Expr], types: &[SqlType]) -> Result<Vec<Value>> {
        let _op = self.db.ops.enter();
        self.client.argument_values(&self.db, name, args, types)
    }

    /// Warnings since the last call.
    pub fn take_notices(&mut self) -> Vec<Notice> {
        self.client.session.notices.take()
    }

    pub fn open_cursor(&mut self, sql: &str, params: &[Value]) -> Result<SqlRowCursor> {
        self.open_prepared_cursor(&self.db.prepare(sql)?, params)
    }

    /// Opens a cursor. Many rows of a query are not kept in memory, except in a transaction.
    pub fn open_prepared_cursor(&mut self, prepared: &PreparedStatement, params: &[Value]) -> Result<SqlRowCursor> {
        self.open_cursor_with(prepared, Args::Values(params))
    }

    pub fn open_cursor_with(&mut self, prepared: &PreparedStatement, args: Args) -> Result<SqlRowCursor> {
        SqlRowCursor::open(&self.db, &mut self.client, prepared, args)
    }

    pub(crate) fn parts(&mut self) -> (&Arc<Database>, &mut Client) {
        (&self.db, &mut self.client)
    }
}

/// The messages for one connection.
pub struct Inbox {
    db: Arc<Database>,
    session: u32,
}

impl Inbox {
    pub fn take(&self) -> Vec<Notification> {
        self.db.channels.take(self.session)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.client.close(&self.db);
    }
}

/// Statements without a connection. Each one is a transaction of its own.
impl Database {
    /// The committed catalog and a snapshot that sees exactly its transactions.
    pub(crate) fn view(&self) -> (Arc<Catalog>, dovetail_txn::ReadSnapshot<'_>) {
        let catalog = self.catalog.read().unwrap();
        let snapshot = self.txn_mgr.read_snapshot();
        (catalog.clone(), snapshot)
    }

    pub(crate) fn with_client<R>(&self, f: impl FnOnce(&mut Client) -> Result<R>) -> Result<R> {
        let idle = self.idle_clients.lock().unwrap().pop();
        let mut client = idle.unwrap_or_else(|| Client::new(true));
        let result = f(&mut client);
        self.idle_clients.lock().unwrap().push(client);
        result
    }

    pub fn prepare(&self, sql: &str) -> Result<PreparedStatement> {
        PreparedStatement::parse(sql)?.ok_or_else(|| DovetailError::InvalidArgument("Empty SQL statement".into()))
    }

    pub fn execute_sql(&self, sql: &str) -> Result<QueryResult> {
        self.execute_sql_params(sql, &[])
    }

    pub fn execute_sql_params(&self, sql: &str, params: &[Value]) -> Result<QueryResult> {
        match PreparedStatement::parse(sql)? {
            Some(prepared) => self.execute_prepared(&prepared, params),
            None => Ok(QueryResult::empty(0)),
        }
    }

    pub fn execute_sql_batch(&self, sql: &str) -> Result<Vec<QueryResult>> {
        let Some(prepared) = PreparedStatement::parse(sql)? else { return Ok(vec![]) };
        let one = |one: &PreparedStatement| self.execute_prepared(&PreparedStatement { more: vec![], ..one.clone() }, &[]);
        prepared.each().map(one).collect()
    }

    pub fn execute_prepared(&self, prepared: &PreparedStatement, params: &[Value]) -> Result<QueryResult> {
        self.with_client(|client| client.all(self, prepared, Args::Values(params)))
    }

    pub fn execute_stmt(&self, stmt: &Statement, params: &[Value]) -> Result<QueryResult> {
        self.execute_prepared(&PreparedStatement::new(stmt.clone(), ""), params)
    }

    pub fn open_cursor_arc(db: Arc<Self>, sql: &str, params: &[Value]) -> Result<SqlRowCursor> {
        let prepared = db.prepare(sql)?;
        Self::open_prepared_cursor_arc(db, &prepared, params)
    }

    pub fn open_prepared_cursor_arc(db: Arc<Self>, prepared: &PreparedStatement, params: &[Value]) -> Result<SqlRowCursor> {
        db.with_client(|client| SqlRowCursor::open(&db, client, prepared, Args::Values(params)))
    }

    /// Calls `on_row` with every row until it returns false. Returns the names of the columns and the
    /// number of changed rows.
    pub fn execute_sql_stream<F: FnMut(Vec<Value>) -> bool>(&self, sql: &str, params: &[Value], on_row: F) -> Result<(Vec<String>, u64)> {
        self.execute_prepared_stream(&self.prepare(sql)?, params, on_row)
    }

    pub fn execute_prepared_stream<F: FnMut(Vec<Value>) -> bool>(
        &self,
        prepared: &PreparedStatement,
        params: &[Value],
        on_row: F,
    ) -> Result<(Vec<String>, u64)> {
        struct Rows<F>(F);
        impl<F: FnMut(Vec<Value>) -> bool> Sink for Rows<F> {
            fn start(&mut self, _: &[(String, SqlType)]) -> Result<()> {
                Ok(())
            }

            fn row(&mut self, row: &mut Row, _: &dyn Names) -> Result<bool> {
                Ok((self.0)(std::mem::take(row)))
            }
        }
        self.stream(prepared, params, Rows(on_row))
    }

    pub fn execute_sql_stream_refs<F: FnMut(&[ValueRef<'_>]) -> bool>(
        &self,
        sql: &str,
        params: &[Value],
        on_row: F,
    ) -> Result<(Vec<String>, u64)> {
        self.execute_prepared_stream_refs(&self.prepare(sql)?, params, on_row)
    }

    pub fn execute_prepared_stream_refs<F: FnMut(&[ValueRef<'_>]) -> bool>(
        &self,
        prepared: &PreparedStatement,
        params: &[Value],
        on_row: F,
    ) -> Result<(Vec<String>, u64)> {
        self.stream(prepared, params, Refs(on_row))
    }

    fn stream(&self, prepared: &PreparedStatement, params: &[Value], sink: impl Sink) -> Result<(Vec<String>, u64)> {
        struct Named<S>(Vec<String>, S);
        impl<S: Sink> Sink for Named<S> {
            fn start(&mut self, columns: &[(String, SqlType)]) -> Result<()> {
                self.0 = columns.iter().map(|c| c.0.clone()).collect();
                self.1.start(columns)
            }

            fn row(&mut self, row: &mut Row, names: &dyn Names) -> Result<bool> {
                self.1.row(row, names)
            }
        }
        if !prepared.is_single() {
            return Err(DovetailError::InvalidArgument("Only a single statement can be streamed".into()));
        }
        let mut sink = Named(vec![], sink);
        let affected = self.with_client(|client| client.statement(self, prepared, Args::Values(params), &mut sink))?;
        Ok((sink.0, affected))
    }
}
