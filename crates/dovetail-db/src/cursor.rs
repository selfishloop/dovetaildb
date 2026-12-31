//! Cursors: rows of a statement that a program takes one after another.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dovetail_common::datetime::now_micros;
use dovetail_common::error::QueryCancelGuard;
use dovetail_common::{check_query_canceled, DovetailError, Result, SqlType, Value, ValueRef};
use dovetail_query::eval::Env;
use dovetail_query::exec::run;
use dovetail_query::plan::{Plan, Row, Source};
use dovetail_query::store::{Place, RowStore};
use dovetail_sql::Statement;
use dovetail_txn::Snapshot;

use crate::catalog::Catalog;
use crate::connection::{plan_for, Args, Client, Labels, PreparedStatement, QueryResult, Ready};
use crate::session::{Context, Session};
use crate::sql_cursor::Kept;
use crate::write::only_query;
use crate::Database;

/// A query with more rows runs in a thread, which waits while nobody takes them.
const MAX_KEPT: usize = 1024;
const BATCH: usize = 256;
/// Batches that wait to be taken.
const WAITING: usize = 4;
/// While it waits for rows, a program sees after this time that its statement is canceled.
const LOOK_AFTER: Duration = Duration::from_millis(20);

type Batch = Result<Vec<Row>>;

pub struct SqlRowCursor {
    columns: Vec<String>,
    types: Vec<SqlType>,
    rows_affected: u64,
    rows: std::vec::IntoIter<Row>,
    /// Where the next rows come from if there is no worker.
    kept: Option<(RowStore, Place)>,
    worker: Option<Worker>,
    /// How long the next rows may take.
    limit: Option<Duration>,
}

struct Worker {
    /// `None` once it is closed.
    batches: Option<Receiver<Batch>>,
    canceled: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.canceled.store(true, Ordering::Relaxed);
        self.batches = None;
        // It holds the database open.
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Whether the first rows come before all rows were read, so that it costs little to start again.
fn is_streaming(plan: &Plan) -> bool {
    fn source_is(source: &Source) -> bool {
        match source {
            Source::Query { plan, .. } => is_streaming(plan),
            Source::Filter { source, .. } | Source::Lookup { source, .. } => source_is(source),
            Source::Join(join) => source_is(&join.left),
            Source::Nothing | Source::Scan(_) | Source::Functions { .. } => true,
        }
    }
    match plan {
        Plan::Source { source, .. } => source_is(source),
        Plan::Filter { input, .. } | Plan::Project { input, .. } | Plan::ProjectSet { input, .. } => is_streaming(input),
        Plan::Limit { input, .. } | Plan::Truncate { input, .. } => is_streaming(input),
        Plan::SetOperation { all: true, left, right, .. } => is_streaming(left) && is_streaming(right),
        _ => false,
    }
}

/// Keeps a snapshot from being forgotten.
struct Registered {
    db: Arc<Database>,
    snapshot: Snapshot,
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.db.txn_mgr.end_read_only(self.snapshot.txn_id);
    }
}

/// What a query needs to run in another thread.
struct Job {
    view: Registered,
    session: Session,
    catalog: Arc<Catalog>,
    ready: Arc<Ready>,
    params: Vec<Value>,
    now: i64,
}

impl Job {
    fn run(&self, batches: &SyncSender<Batch>) -> Result<()> {
        let db = &*self.view.db;
        let Some(query) = only_query(&self.ready.work) else { return Err(DovetailError::StalePlan) };
        let cx = Context::new(db, &self.session, self.catalog.clone(), self.view.snapshot, self.now);
        let mut op = Some(db.ops.enter());
        let mut batch = Vec::with_capacity(BATCH);
        let labels = Labels::of(&query.columns);
        let is_open = run(&query.plan, None, &Env::new(&cx, &self.params), true, &mut |row| {
            labels.show(row)?;
            batch.push(std::mem::take(row));
            if batch.len() < BATCH {
                return Ok(true);
            }
            let full = std::mem::replace(&mut batch, Vec::with_capacity(BATCH));
            match batches.try_send(Ok(full)) {
                Ok(()) => Ok(true),
                Err(TrySendError::Disconnected(_)) => Ok(false),
                Err(TrySendError::Full(full)) => {
                    // Whoever takes the rows may be waiting for something that waits for all statements.
                    op = None;
                    let sent = batches.send(full).is_ok();
                    op = Some(db.ops.enter());
                    Ok(sent)
                }
            }
        })?;
        drop(op);
        if is_open && !batch.is_empty() {
            let _ = batches.send(Ok(batch));
        }
        Ok(())
    }
}

impl SqlRowCursor {
    fn of(result: QueryResult) -> Self {
        SqlRowCursor {
            columns: result.columns,
            types: result.types,
            rows_affected: result.rows_affected,
            rows: result.rows.into_iter(),
            kept: None,
            worker: None,
            limit: None,
        }
    }

    fn of_kept(kept: Kept, rows_affected: u64) -> Self {
        let (columns, types) = kept.columns.into_iter().unzip();
        SqlRowCursor { columns, types, rows_affected, rows: vec![].into_iter(), kept: Some((kept.rows, Place::default())), worker: None, limit: None }
    }

    /// Runs the statement to its end.
    fn all(db: &Arc<Database>, client: &mut Client, prepared: &PreparedStatement, args: Args) -> Result<Self> {
        if !prepared.is_single() {
            return client.all(db, prepared, args).map(Self::of);
        }
        let mut kept = Kept::new();
        let rows_affected = client.statement(db, prepared, args, &mut kept)?;
        Ok(Self::of_kept(kept, rows_affected))
    }

    pub(crate) fn open(db: &Arc<Database>, client: &mut Client, prepared: &PreparedStatement, args: Args) -> Result<Self> {
        let is_query = matches!(&prepared.stmt, Statement::Select(s) if s.locks.is_empty());
        if client.tx.is_some() || !prepared.is_single() || !is_query {
            return Self::all(db, client, prepared, args);
        }
        match client.time_limit() {
            Some(limit) => crate::timeout::run(limit, || Self::query(db, client, prepared, args)),
            None => Self::query(db, client, prepared, args),
        }
    }

    fn query(db: &Arc<Database>, client: &mut Client, prepared: &PreparedStatement, args: Args) -> Result<Self> {
        let op = db.ops.enter();
        let mut found = QueryResult::default();
        if client.read_direct(db, prepared, args, &mut found)? {
            return Ok(Self::of(found));
        }
        let (catalog, snapshot) = db.begin_view();
        let view = Registered { db: db.clone(), snapshot };
        let now = now_micros();
        let cx = Context::new(db, &client.session, catalog.clone(), snapshot, now);
        let ready = plan_for(&cx, prepared, args)?;
        if ready.is_write {
            drop((cx, view, op));
            return Self::all(db, client, prepared, args);
        }
        let params = args.bind(&ready, &cx)?.into_owned();
        let Some(query) = only_query(&ready.work) else { return Err(DovetailError::StalePlan) };
        let can_restart = is_streaming(&query.plan) && !query.plan.is_volatile();

        let mut kept = Kept::new();
        kept.columns = query.columns.clone();
        let labels = Labels::of(&query.columns);
        let is_complete = run(&query.plan, None, &Env::new(&cx, &params), true, &mut |row| {
            if can_restart && kept.rows.len() == MAX_KEPT {
                return Ok(false);
            }
            labels.show(row)?;
            kept.rows.push(row.iter())?;
            Ok(true)
        });
        drop(cx);
        client.end_statement(db, is_complete.is_ok());
        is_complete?;
        let is_large = kept.rows.len() >= MAX_KEPT;
        let mut cursor = Self::of_kept(kept, 0);
        if !can_restart || !is_large {
            return Ok(cursor);
        }

        cursor.kept = None;
        cursor.limit = client.time_limit();
        let job = Job { view, session: client.session.copy(), catalog, ready: ready.clone(), params, now };
        let (sender, batches) = sync_channel(WAITING);
        let canceled = Arc::new(AtomicBool::new(false));
        let flag = canceled.clone();
        let thread = std::thread::Builder::new().name("dovetail-cursor".into()).stack_size(8 << 20).spawn(move || {
            let _canceled = QueryCancelGuard::enter(flag);
            if let Err(e) = job.run(&sender) {
                let _ = sender.send(Err(e));
            }
        })?;
        cursor.worker = Some(Worker { batches: Some(batches), canceled, thread: Some(thread) });
        Ok(cursor)
    }

    pub fn columns(&self) -> &[String] {
        &self.columns
    }

    pub fn types(&self) -> &[SqlType] {
        &self.types
    }

    pub fn rows_affected(&self) -> u64 {
        self.rows_affected
    }

    /// Whether the next row is there already, so that nothing has to run for it.
    pub fn has_next(&self) -> bool {
        !self.rows.as_slice().is_empty()
    }

    /// Whether the rows are read while they are taken.
    pub fn is_streaming(&self) -> bool {
        self.worker.is_some()
    }

    /// Gets the next rows if there are none left. Returns false at the end.
    fn fill(&mut self) -> Result<bool> {
        while self.rows.as_slice().is_empty() {
            if let Some((store, place)) = &mut self.kept {
                let mut rows = Vec::with_capacity(BATCH.min(store.len()));
                while let Some(row) = (rows.len() < BATCH).then(|| store.next(place)).transpose()?.flatten() {
                    rows.push(row);
                }
                if rows.is_empty() {
                    self.kept = None;
                    return Ok(false);
                }
                self.rows = rows.into_iter();
                return Ok(true);
            }
            let Some(batches) = self.worker.as_ref().and_then(|w| w.batches.as_ref()) else { return Ok(false) };
            // Only the time that the query needs counts, not that of the program between the rows.
            let start = Instant::now();
            let next = loop {
                // The other thread does not know if the statement of this one is canceled.
                let left = self.limit.map_or(LOOK_AFTER, |limit| limit.saturating_sub(start.elapsed()).min(LOOK_AFTER));
                let next = batches.recv_timeout(left);
                if let Err(e) = check_query_canceled() {
                    self.worker = None;
                    return Err(e);
                }
                if !matches!(next, Err(RecvTimeoutError::Timeout)) || self.limit.is_some_and(|limit| start.elapsed() >= limit) {
                    break next;
                }
            };
            match next {
                Ok(Ok(rows)) => self.rows = rows.into_iter(),
                Ok(Err(e)) => {
                    self.close();
                    return Err(e);
                }
                Err(RecvTimeoutError::Timeout) => {
                    self.worker = None;
                    return Err(crate::timeout::late());
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.close();
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    fn close(&mut self) {
        if let Some(worker) = &mut self.worker {
            worker.batches = None;
        }
    }

    pub fn next_row(&mut self) -> Result<Option<Vec<Value>>> {
        self.fill()?;
        Ok(self.rows.next())
    }

    /// Calls `visit` with some of the next rows. Returns their number, 0 at the end.
    pub fn visit_rows(&mut self, mut visit: impl FnMut(&[ValueRef<'_>])) -> Result<usize> {
        self.fill()?;
        let mut count = 0;
        for row in self.rows.by_ref().take(BATCH) {
            let refs: Vec<ValueRef> = row.iter().map(Value::as_ref).collect();
            visit(&refs);
            count += 1;
        }
        Ok(count)
    }

    /// The next rows, at most `max` or, for 0, a number that is easy to handle.
    pub fn next_chunk(&mut self, max: usize) -> Result<Vec<Vec<Value>>> {
        let max = if max == 0 { BATCH } else { max.min(4096) };
        let mut rows = vec![];
        while rows.len() < max && self.fill()? {
            let missing = max - rows.len();
            rows.extend(self.rows.by_ref().take(missing));
        }
        Ok(rows)
    }
}
