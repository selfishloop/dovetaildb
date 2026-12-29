//! Statements about the database itself, and functions for programs that do not want to write SQL for
//! tables and indexes.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

use dovetail_common::{ColumnDef, DovetailError, Result, SqlType, TableId, Value};
use dovetail_query::explain::{tree, Options};
use dovetail_query::plan::Table;
use dovetail_query::profile::Profile;
use dovetail_sql::{
    ConstraintKind, CreateIndexStmt, CreateTableStmt, ExplainStmt, IndexMethod, IndexTarget, ShowKind, SqlColumnDef, Statement, TableConstraint,
};

use crate::catalog::TableEntry;
use crate::connection::no_statement;
use crate::connection::{none_open, plan_for, Args, Client, Counter, PreparedStatement, QueryResult, Sink};
use crate::json_index::JsonIndexKind;
use crate::notify::Request;
use crate::session::{no_relation, split_name, Context};
use crate::{definitions, Database};

fn text(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

fn columns(names: &[(&str, SqlType)]) -> Vec<(String, SqlType)> {
    names.iter().map(|(name, ty)| (name.to_string(), ty.clone())).collect()
}

fn texts(names: &[&str]) -> Vec<(String, SqlType)> {
    names.iter().map(|name| (name.to_string(), SqlType::Text)).collect()
}

/// A name is cut off where PostgreSQL does it.
fn channel_name(name: &str) -> String {
    let end = (0..=name.len().min(63)).rev().find(|&i| name.is_char_boundary(i)).unwrap_or(0);
    name[..end].to_owned()
}

/// How PostgreSQL writes the name of a setting.
fn setting_title(name: &str) -> String {
    match name {
        "datestyle" => "DateStyle".into(),
        "timezone" => "TimeZone".into(),
        "intervalstyle" => "IntervalStyle".into(),
        name => name.to_owned(),
    }
}

impl Client {
    pub(crate) fn give(&mut self, db: &Database, sink: &mut dyn Sink, columns: &[(String, SqlType)], rows: Vec<Vec<Value>>) -> Result<u64> {
        let mut rows = rows.into_iter();
        self.give_each(db, sink, columns, &mut || Ok(rows.next()))
    }

    /// Gives the rows that `next` returns, until there is none.
    pub(crate) fn give_each(
        &mut self,
        db: &Database,
        sink: &mut dyn Sink,
        columns: &[(String, SqlType)],
        next: &mut dyn FnMut() -> Result<Option<Vec<Value>>>,
    ) -> Result<u64> {
        self.reading(db, |cx| {
            sink.start(columns)?;
            while let Some(mut row) = next()? {
                if !sink.row(&mut row, cx)? {
                    break;
                }
            }
            Ok(0)
        })
    }

    pub(crate) fn vacuum(&mut self, db: &Database, tables: &[String], sink: &mut dyn Sink) -> Result<u64> {
        if self.tx.is_some() {
            return Err(DovetailError::sql("25001", "VACUUM cannot run inside a transaction block"));
        }
        self.reading(db, |cx| tables.iter().try_for_each(|name| cx.stored(name).map(|_| ())))?;
        let pages = db.vacuum()?;
        let _op = db.ops.enter();
        self.give(db, sink, &self.utility_columns(&Statement::Vacuum(vec![])), vec![vec![Value::Int64(pages as i64)]])
    }

    pub(crate) fn integrity_check(&mut self, db: &Database, sink: &mut dyn Sink) -> Result<u64> {
        let found = db.verify_integrity(false);
        let _op = db.ops.enter();
        self.give(db, sink, &texts(&["integrity_check"]), found.into_iter().map(|m| vec![text(m)]).collect())
    }

    /// The columns of the result of a statement that is not a query.
    pub(crate) fn utility_columns(&self, stmt: &Statement) -> Vec<(String, SqlType)> {
        use SqlType::{Bool, Int8, Text};
        match stmt {
            Statement::Vacuum(_) => columns(&[("pages_reclaimed", Int8)]),
            Statement::Fetch { name, is_move: false, .. } => self.cursors.get(name).map_or(vec![], |c| c.columns.clone()),
            Statement::Execute { name, .. } => self.prepared.get(name).map_or(vec![], |s| s.columns.clone()),
            Statement::VacuumInto(_) => columns(&[("backup_path", Text), ("rows_backed_up", Int8)]),
            Statement::Analyze { .. } => columns(&[("table", Text), ("row_count", Int8)]),
            Statement::Explain(explain) => columns(&[("QUERY PLAN", if explain.json { SqlType::Json } else { Text })]),
            Statement::ShowSetting(name) if name == "all" => texts(&["name", "setting", "description"]),
            Statement::ShowSetting(name) => texts(&[&setting_title(name)]),
            Statement::Show(ShowKind::Tables) => texts(&["table_name"]),
            Statement::Show(ShowKind::Views) => texts(&["view_name"]),
            Statement::Show(ShowKind::Triggers) => texts(&["trigger_name", "table_name", "timing", "event"]),
            Statement::Show(ShowKind::Indexes(_)) => texts(&["table_name", "index_name", "kind", "predicate"]),
            Statement::DescribeTable(_) => {
                columns(&[("cid", Int8), ("name", Text), ("type", Text), ("notnull", Bool), ("dflt_value", Text), ("pk", Bool)])
            }
            Statement::Pragma { name, .. } => match &name[..] {
                "table_info" => self.utility_columns(&Statement::DescribeTable(String::new())),
                "table_list" => self.utility_columns(&Statement::Show(ShowKind::Tables)),
                "index_list" => self.utility_columns(&Statement::Show(ShowKind::Indexes(None))),
                "dovetail_stats" => columns(&[("metric", Text), ("value", Int8)]),
                "page_size" | "work_mem" => columns(&[(name, Int8)]),
                name => texts(&[name]),
            },
            _ => vec![],
        }
    }

    pub(crate) fn utility(&mut self, db: &Database, stmt: &Statement, args: Args, sink: &mut dyn Sink) -> Result<u64> {
        let columns = self.utility_columns(stmt);
        let rows = match stmt {
            Statement::Set { name, value, local } => {
                match value {
                    Some(value) if name == "transaction_isolation" && self.tx.is_some() => self.set_isolation(value)?,
                    Some(value) => self.session.set(name, value, *local)?,
                    None => self.session.reset(name)?,
                }
                if *local && self.tx.is_none() {
                    self.session.notice("25P01", "SET LOCAL can only be used in transaction blocks");
                }
                if self.tx.is_none() {
                    self.session.end_transaction(true);
                }
                return Ok(0);
            }
            Statement::SetTransaction { modes, session } => {
                if let Some(level) = modes.isolation {
                    if *session {
                        self.session.set("default_transaction_isolation", level, false)?;
                    } else if self.tx.is_some() {
                        self.set_isolation(level)?;
                    }
                }
                if let Some(read_only) = &modes.read_only {
                    let value = if *read_only { "on" } else { "off" };
                    if *session {
                        self.session.set("default_transaction_read_only", value, false)?;
                    } else if self.tx.is_some() {
                        self.session.set("transaction_read_only", value, true)?;
                    }
                }
                if self.tx.is_none() {
                    self.session.end_transaction(true);
                    if !session {
                        self.session.notice("25P01", "SET TRANSACTION can only be used in transaction blocks");
                    }
                }
                return Ok(0);
            }
            Statement::Reset(name) => {
                match name {
                    Some(name) => self.session.reset(name)?,
                    None => self.session.reset_all(),
                }
                if self.tx.is_none() {
                    self.session.end_transaction(true);
                }
                return Ok(0);
            }
            Statement::DiscardAll => {
                if self.tx.is_some() {
                    return Err(DovetailError::sql("25001", "DISCARD ALL cannot run inside a transaction block"));
                }
                self.session.reset_all();
                self.cursors.clear();
                self.prepared.clear();
                db.advisory.release(self.session.id, false);
                self.session.requests.borrow_mut().push(Request::Unlisten(None));
                self.end_statement(db, true);
                crate::ddl::drop_temporary(db, &self.session)?;
                return Ok(0);
            }
            Statement::Listen(_) | Statement::Unlisten(_) | Statement::Notify { .. } => {
                match stmt {
                    Statement::Listen(channel) => self.session.requests.borrow_mut().push(Request::Listen(channel_name(channel))),
                    Statement::Unlisten(channel) => {
                        let channel = channel.as_deref().map(channel_name);
                        self.session.requests.borrow_mut().push(Request::Unlisten(channel));
                    }
                    Statement::Notify { channel, payload } => {
                        let payload = payload.as_deref().unwrap_or_default();
                        db.channels.add(&mut self.session.requests.borrow_mut(), self.session.id, &channel_name(channel), payload)?;
                    }
                    _ => {}
                }
                if self.tx.is_none() {
                    self.end_statement(db, true);
                }
                return Ok(0);
            }
            Statement::Deallocate(None) => {
                self.prepared.clear();
                return Ok(0);
            }
            Statement::CloseCursor(None) => {
                self.cursors.clear();
                return Ok(0);
            }
            Statement::CloseCursor(Some(name)) => return self.close_cursor(name).map(|_| 0),
            Statement::LockTable { names, is_strong, nowait } => return self.lock_tables(db, names, *is_strong, *nowait),
            Statement::SetConstraints { names, deferred } => return self.set_constraints(db, names.as_deref(), *deferred).map(|_| 0),
            Statement::Deallocate(Some(name)) => return if self.prepared.remove(name).is_some() { Ok(0) } else { no_statement(name) },
            Statement::ShowSetting(name) if name == "all" => {
                let row = |(name, value): (String, String)| vec![text(setting_title(&name)), text(value), text("")];
                self.session.settings().into_iter().map(row).collect()
            }
            Statement::ShowSetting(name) => match self.session.setting(name) {
                Some(value) => vec![vec![text(value)]],
                None => return Err(DovetailError::sql("42704", format!("unrecognized configuration parameter \"{name}\""))),
            },
            Statement::Checkpoint => {
                db.checkpoint()?;
                return Ok(0);
            }
            Statement::VacuumInto(path) => {
                if self.tx.is_some() {
                    return Err(DovetailError::sql("25001", "VACUUM cannot run inside a transaction block"));
                }
                let select = dovetail_sql::parse_sql("SELECT ''")?;
                let Statement::Select(mut select) = select else { return Err(DovetailError::StalePlan) };
                select.projection = vec![dovetail_sql::SelectItem::Expr { expr: path.clone(), alias: None }];
                let mut found = QueryResult::default();
                self.statement(db, &PreparedStatement::new(Statement::Select(select), ""), args, &mut found)?;
                let Some([Value::Text(path)]) = found.rows.first().map(|r| &r[..]) else {
                    return Err(DovetailError::sql("42804", "VACUUM INTO needs the name of a file"));
                };
                let rows = db.vacuum_into(path)?;
                vec![vec![text(path), Value::Int64(rows as i64)]]
            }
            Statement::Analyze { table_name } => {
                let counts = self.analyze(db, table_name.as_deref())?;
                counts.into_iter().map(|(name, rows)| vec![text(name), Value::Int64(rows as i64)]).collect()
            }
            Statement::Explain(explain) => self.explain(db, explain, args)?,
            Statement::Show(kind) => self.reading(db, |cx| show(cx, kind))?,
            Statement::DescribeTable(name) => self.reading(db, |cx| describe(cx, name))?,
            Statement::Pragma { name, arg } => self.pragma(db, name, arg.as_deref())?,
            Statement::Copy(copy) => return self.copy(db, copy),
            Statement::CreateDatabase { .. } | Statement::DropDatabase { .. } => {
                return Err(DovetailError::unsupported("CREATE and DROP DATABASE without the server (every file is a database)"))
            }
            _ => return Err(DovetailError::unsupported("this statement")),
        };
        self.give(db, sink, &columns, rows)
    }

    fn analyze(&mut self, db: &Database, name: Option<&str>) -> Result<Vec<(String, u64)>> {
        self.reading(db, |cx| {
            let tables = match name {
                Some(name) => vec![cx.stored(name)?.clone()],
                None => cx.catalog.tables.values().filter(|t| !t.temporary || cx.find_table(t.name()).is_some()).cloned().collect(),
            };
            let mut counts = vec![];
            for table in tables {
                let mut rows = 0;
                db.scan_visible_rows(&table, &cx.snapshot, |_, _| rows += 1)?;
                // A transaction adds its own rows to the number when it commits.
                if !db.txn_mgr.has_active_txns() {
                    table.state.rows.store(rows as i64, Ordering::Relaxed);
                }
                counts.push((table.name().to_owned(), rows));
            }
            Ok(counts)
        })
    }

    /// A strong lock keeps others from changing the rows and the definition of a table. Readers never wait.
    fn lock_tables(&mut self, db: &Database, names: &[String], is_strong: bool, nowait: bool) -> Result<u64> {
        if self.tx.is_none() {
            return none_open("LOCK TABLE");
        }
        if !is_strong {
            return self.reading(db, |cx| names.iter().try_for_each(|name| lockable(cx, name).map(drop))).map(|_| 0);
        }
        self.writing(db, |session, tx, now| {
            if nowait {
                tx.lock_wait = std::time::Duration::ZERO;
            }
            let lock = |tx: &mut crate::tx::Tx| {
                let catalog = std::sync::Arc::new(tx.change_schema(db)?);
                let cx = Context::new(db, session, catalog, tx.snapshot, now);
                names.iter().try_for_each(|name| match lockable(&cx, name)? {
                    Some(table) => tx.lock_table(db, &table),
                    None => Ok(()),
                })
            };
            lock(tx).map_err(|e| match e.sqlstate() {
                "55P03" if nowait => DovetailError::sql("55P03", format!("could not obtain lock on relation \"{}\"", split_name(&names[0]).1)),
                _ => e,
            })
        })?;
        Ok(0)
    }

    fn explain(&mut self, db: &Database, explain: &ExplainStmt, args: Args) -> Result<Vec<Vec<Value>>> {
        let stmt = &explain.statement;
        if !matches!(stmt, Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)) {
            return Err(DovetailError::unsupported("EXPLAIN for this statement"));
        }
        let prepared = PreparedStatement::new(stmt.clone(), "");
        let start = Instant::now();
        let mut ready = self.reading(db, |cx| plan_for(cx, &prepared, args))?;
        let mut times = vec![("Planning Time", start.elapsed())];
        let mut profile = None;
        if explain.analyze {
            let own = Arc::new(Profile::new(explain.timing));
            self.session.profile.replace(Some(own.clone()));
            let start = Instant::now();
            let result = self.statement(db, &prepared, args, &mut Counter::default());
            times.push(("Execution Time", start.elapsed()));
            self.session.profile.take();
            result?;
            profile = Some(own);
            // It may have been planned again. The steps are known by their addresses.
            if let Some(used) = &*prepared.ready.lock().unwrap() {
                ready = used.clone();
            }
        }
        times.retain(|_| explain.summary);
        let times = times.into_iter().map(|(name, time)| (name, format!("{:.3}", time.as_secs_f64() * 1000.0)));
        let options = Options { costs: explain.costs, verbose: explain.verbose };
        self.reading(db, |cx| {
            let key_name = |table: &Table| cx.entry_of(table).ok()?.primary_key().map(|(own, _)| own.name.clone());
            let tree = tree(&ready.work, cx, &key_name, &options);
            if explain.json {
                let mut out = "[\n  {\n    \"Plan\": ".to_owned();
                tree.json(&options, profile.as_deref(), 2, &mut out);
                times.for_each(|(name, time)| out += &format!(",\n    \"{name}\": {time}"));
                return Ok(vec![vec![text(out + "\n  }\n]")]]);
            }
            let lines = tree.lines(&options, profile.as_deref()).into_iter();
            Ok(lines.chain(times.map(|(name, time)| format!("{name}: {time} ms"))).map(|line| vec![text(line)]).collect())
        })
    }

    fn pragma(&mut self, db: &Database, name: &str, arg: Option<&str>) -> Result<Vec<Vec<Value>>> {
        let one = |value: Value| Ok(vec![vec![value]]);
        match name {
            "table_info" => match arg {
                Some(table) => self.reading(db, |cx| describe(cx, table)),
                None => Err(DovetailError::InvalidArgument("PRAGMA table_info(table_name) requires a table name".into())),
            },
            "table_list" => self.reading(db, |cx| show(cx, &ShowKind::Tables)),
            "index_list" => self.reading(db, |cx| show(cx, &ShowKind::Indexes(arg.map(str::to_owned)))),
            "journal_mode" => one(text("wal")),
            "page_size" => one(Value::Int64(dovetail_storage::PAGE_SIZE as i64)),
            "version" => one(text(concat!("DovetailDB ", env!("CARGO_PKG_VERSION")))),
            "quick_check" => Ok(db.verify_integrity(true).into_iter().map(|m| vec![text(m)]).collect()),
            "dovetail_stats" => Ok(statistics(db).into_iter().map(|(name, n)| vec![text(name), Value::Int64(n)]).collect()),
            other => Err(DovetailError::InvalidArgument(format!("Unsupported PRAGMA '{other}'"))),
        }
    }
}

/// The table to lock, or `None` for views and system tables, whose rows nobody changes.
fn lockable(cx: &Context, name: &str) -> Result<Option<std::sync::Arc<TableEntry>>> {
    use dovetail_query::eval::Database as _;
    if let Some(table) = cx.find_table(name) {
        return Ok(Some(table.clone()));
    }
    if cx.relation(name)?.is_some() {
        return Ok(None);
    }
    match crate::system::relation_oid(cx, name) {
        Some(_) => Err(DovetailError::sql("42809", format!("cannot lock relation \"{}\"", split_name(name).1))),
        None => no_relation(name),
    }
}

fn statistics(db: &Database) -> Vec<(&'static str, i64)> {
    let (pool, wal) = (db.pool.stats(), db.wal.stats());
    vec![
        ("buffer_pool_used_pages", db.pool.used_frames() as i64),
        ("buffer_pool_capacity_pages", pool.capacity_frames as i64),
        ("buffer_pool_hits", pool.hits as i64),
        ("buffer_pool_misses", pool.misses as i64),
        ("wal_bytes", wal.wal_bytes_written as i64),
        ("wal_total_bytes", wal.total_wal_bytes_written as i64),
        ("active_snapshots", db.txn_mgr.active_txn_count() as i64),
        ("version_store_entries", db.version_store.len() as i64),
        ("version_store_bytes", db.version_store.approx_bytes() as i64),
        ("version_store_disk_bytes", db.version_store.on_disk().1 as i64),
        ("checkpoint_in_progress", db.checkpoint_in_progress.load(Ordering::Acquire) as i64),
        ("checkpoints_completed", db.checkpoints.completed.load(Ordering::Acquire) as i64),
        ("last_checkpoint_us", db.checkpoints.last_us.load(Ordering::Acquire) as i64),
        ("txn_statuses_len", db.txn_mgr.status_table_len() as i64),
    ]
}

fn show(cx: &Context, kind: &ShowKind) -> Result<Vec<Vec<Value>>> {
    let catalog = &cx.catalog;
    Ok(match kind {
        ShowKind::Tables => catalog.tables.keys().map(|n| vec![text(n)]).collect(),
        ShowKind::Views => catalog.views.keys().map(|n| vec![text(n)]).collect(),
        ShowKind::Triggers => {
            let mut triggers: Vec<_> = catalog.triggers.values().collect();
            triggers.sort_by(|a, b| a.name.cmp(&b.name));
            let table = |id| catalog.table_with_id(id).map_or("", |t| t.name()).to_owned();
            let word = |w: String| text(w.to_ascii_uppercase());
            let row = |t: &std::sync::Arc<crate::catalog::Trigger>| {
                vec![text(&t.name), text(table(t.table)), word(format!("{:?}", t.timing)), word(t.events.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>().join(" OR "))]
            };
            triggers.into_iter().map(row).collect()
        }
        ShowKind::Indexes(name) => {
            let tables: Vec<&std::sync::Arc<TableEntry>> = match name {
                Some(name) => vec![cx.stored(name)?],
                None => catalog.tables.values().collect(),
            };
            let mut rows = vec![];
            for table in tables {
                let mut indexes: Vec<_> = table.indexes.iter().collect();
                indexes.sort_by(|a, b| a.name.cmp(&b.name));
                for index in indexes {
                    let kind = match &index.kind {
                        JsonIndexKind::ScalarBTree => "BTREE",
                        JsonIndexKind::CompositeBTree { .. } => "COMPOSITE_BTREE",
                        JsonIndexKind::PathExpression { .. } => "JSON_EXPR",
                        JsonIndexKind::Gin => "GIN",
                        JsonIndexKind::Fts => "FTS",
                    };
                    let predicate = index.predicate.as_ref().map_or(Value::Null, |p| text(cx.catalog.types.shown(&p.sql)));
                    rows.push(vec![text(table.name()), text(split_name(&index.name).1), text(kind), predicate]);
                }
            }
            rows
        }
    })
}

fn describe(cx: &Context, name: &str) -> Result<Vec<Vec<Value>>> {
    let Some(entry) = cx.find_table(name) else { return no_relation(name) };
    let key = entry.primary_key().map_or(&[][..], |(_, columns)| columns);
    let row = |(i, column): (usize, &ColumnDef)| {
        let own = &entry.columns[i];
        vec![
            Value::Int64(i as i64),
            text(&column.name),
            text(own.ty.to_string()),
            Value::Bool(!column.nullable),
            own.default.as_ref().map_or(Value::Null, |d| text(cx.catalog.types.shown(&definitions::default(d, &own.ty)))),
            Value::Bool(key.contains(&i)),
        ]
    };
    Ok(entry.schema.columns.iter().enumerate().map(row).collect())
}

/// Functions for tables and indexes without SQL.
impl Database {
    fn run_schema_change(&self, stmt: Statement) -> Result<()> {
        self.execute_stmt(&stmt, &[]).map(|_| ())
    }

    /// Creates a table. An integer column `primary_key_col` is the key of the rows.
    pub fn create_table(&self, name: impl Into<String>, columns: Vec<ColumnDef>, primary_key_col: usize) -> Result<TableId> {
        let name = name.into();
        let Some(key) = columns.get(primary_key_col).map(|c| c.name.clone()) else {
            return Err(DovetailError::InvalidSchema("The primary key is not one of the columns".into()));
        };
        let column = |c: ColumnDef| SqlColumnDef {
            ty: SqlType::from_storage(c.data_type),
            name: c.name,
            nullable: c.nullable,
            auto_increment: false,
            identity_always: false,
            identity: None,
            default: None,
            generated: None,
        };
        self.run_schema_change(Statement::CreateTable(CreateTableStmt {
            name: name.clone(),
            if_not_exists: false,
            temporary: false,
            columns: columns.into_iter().map(column).collect(),
            constraints: vec![TableConstraint { name: None, kind: ConstraintKind::PrimaryKey(vec![key]), flags: Default::default() }],
            ..CreateTableStmt::new()
        }))?;
        self.table_id(&name).map_or_else(|| no_relation(&name), Ok)
    }

    fn create_index(&self, table_id: TableId, name: String, columns: &[usize], method: IndexMethod, path: Option<&str>) -> Result<()> {
        let entry = self.get_table(table_id)?;
        let mut names = vec![];
        for c in columns {
            match entry.schema.columns.get(*c) {
                Some(column) => names.push(column.name.clone()),
                None => return Err(DovetailError::InvalidSchema(format!("There is no column {c}"))),
            }
        }
        let target = match path {
            Some(path) => IndexTarget::JsonPathExpr { column: names.remove(0), path: path.to_owned() },
            None => IndexTarget::columns(names),
        };
        let (schema, table) = split_name(entry.name());
        self.run_schema_change(Statement::CreateIndex(CreateIndexStmt {
            name: Some(name),
            if_not_exists: false,
            table_name: format!("{schema}.{table}"),
            unique: false,
            method,
            target,
            orders: vec![],
            include: vec![],
            predicate: None,
            nulls_not_distinct: false,
        }))
    }

    pub fn create_scalar_index(&self, table_id: TableId, index_name: impl Into<String>, column: usize) -> Result<()> {
        self.create_index(table_id, index_name.into(), &[column], IndexMethod::BTree, None)
    }

    pub fn create_composite_index(&self, table_id: TableId, index_name: impl Into<String>, columns: Vec<usize>) -> Result<()> {
        self.create_index(table_id, index_name.into(), &columns, IndexMethod::BTree, None)
    }

    pub fn create_json_path_index(&self, table_id: TableId, index_name: impl Into<String>, column: usize, path: &str) -> Result<()> {
        self.create_index(table_id, index_name.into(), &[column], IndexMethod::BTree, Some(path))
    }

    pub fn create_json_gin_index(&self, table_id: TableId, index_name: impl Into<String>, column: usize) -> Result<()> {
        self.create_index(table_id, index_name.into(), &[column], IndexMethod::Gin, None)
    }

    pub fn create_fts_index(&self, table_id: TableId, index_name: impl Into<String>, column: usize) -> Result<()> {
        self.create_index(table_id, index_name.into(), &[column], IndexMethod::Fts, None)
    }

    /// Counts the rows of one table or all, which plans depend on.
    pub fn analyze(&self, table_name: Option<&str>) -> Result<Vec<(String, u64)>> {
        let _op = self.ops.enter();
        self.with_client(|client| client.analyze(self, table_name))
    }

    /// OID and size of the type of every column.
    pub fn table_pg_col_oids(&self, name: &str) -> HashMap<String, (i32, i16)> {
        let entry = self.table_id(name).and_then(|id| self.get_table(id).ok());
        entry.map_or_else(HashMap::new, |entry| type_oids(&entry))
    }

    pub fn all_table_pg_col_oids(&self) -> HashMap<String, HashMap<String, (i32, i16)>> {
        self.catalog().tables.values().map(|entry| (entry.name().to_owned(), type_oids(entry))).collect()
    }
}

fn type_oids(entry: &TableEntry) -> HashMap<String, (i32, i16)> {
    let column = |(def, own): (&ColumnDef, &crate::catalog::Column)| (def.name.clone(), (own.ty.oid(), own.ty.size()));
    entry.schema.columns.iter().zip(&entry.columns).map(column).collect()
}
