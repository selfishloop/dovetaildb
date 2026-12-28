//! Runs the cases of the conformance test (`dovetail-pgwire/tests/sql`) that only need queries on a
//! small database in memory, which finds rows without indexes.
//!
//! `DOVETAIL_SQL_REPORT=<file>` writes the differences to a file.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_json::JsonKeyDict;
use dovetail_query::analyze::write::{Change, ColumnRule, Main, Returning, TargetTable, Work};
use dovetail_query::analyze::Analyzer;
use dovetail_query::cast::{value_text, Names};
use dovetail_query::eval::{eval_owned, Database, Emit, Env, ScanRequest, Scope};
use dovetail_query::exec::collect;
use dovetail_query::plan::{Relation, Row, Table, TableColumn};
use dovetail_sql::{ConstraintKind, SelectStmt, Statement};

type Rows = Mutex<Vec<Row>>;

#[derive(Clone)]
struct Stored {
    table: Arc<Table>,
    rules: Vec<ColumnRule>,
}

#[derive(Default)]
struct Memory {
    dict: JsonKeyDict,
    tables: RefCell<HashMap<String, Stored>>,
    views: RefCell<HashMap<String, (Vec<String>, Arc<SelectStmt>)>>,
    counters: RefCell<Vec<i64>>,
}

impl Names for Memory {
    fn dict(&self) -> &JsonKeyDict {
        &self.dict
    }

    fn name_of(&self, ty: &SqlType, oid: i64) -> String {
        let known = SqlType::from_oid(oid as i32, -1).filter(|_| *ty == SqlType::RegType);
        known.map_or(oid.to_string(), |ty| ty.to_string())
    }

    fn oid_of(&self, _: &SqlType, name: &str) -> Result<i64> {
        self.tables.borrow().get(name).map(|t| t.table.oid).ok_or_else(|| missing(name))
    }
}

fn missing(name: &str) -> DovetailError {
    DovetailError::sql("42P01", format!("relation \"{name}\" does not exist"))
}

impl Database for Memory {
    fn relation(&self, name: &str) -> Result<Option<Relation>> {
        let name = name.strip_prefix("public.").unwrap_or(name);
        if let Some((columns, query)) = self.views.borrow().get(name) {
            return Ok(Some(Relation::View { columns: columns.clone(), query: query.clone(), check: None }));
        }
        Ok(self.tables.borrow().get(name).map(|t| Relation::Table(t.table.clone())))
    }

    fn scan(&self, request: &ScanRequest, row: &mut Row, filter: &mut dyn FnMut(&Row) -> Result<bool>, emit: Emit) -> Result<()> {
        let rows = request.table.handle.downcast_ref::<Rows>().unwrap().lock().unwrap().clone();
        for (i, stored) in rows.iter().enumerate() {
            for c in request.columns {
                row[request.offset + c] = stored[*c].clone();
            }
            if let Some(slot) = request.key_slot {
                row[slot] = Value::Int64(i as i64);
            }
            if filter(row)? && !emit(row)? {
                return Ok(());
            }
        }
        Ok(())
    }

    fn system(&self, name: &str, args: &[Value]) -> Result<Value> {
        if let ("nextval", [Value::Int64(n)]) = (name, args) {
            let counter = &mut self.counters.borrow_mut()[*n as usize];
            *counter += 1;
            return Ok(Value::Int64(*counter));
        }
        Err(DovetailError::unsupported(name))
    }

    fn transaction_time(&self) -> i64 {
        dovetail_common::datetime::now_micros()
    }

    fn target(&self, name: &str) -> Result<TargetTable> {
        let stored = self.table(name)?;
        Ok(TargetTable { table: stored.table.clone(), rules: stored.rules.clone(), primary_key: None })
    }

    /// Nobody else is here.
    fn lock_row(&self, _: &dovetail_query::plan::LockedTable, _: i64) -> Result<bool> {
        Ok(true)
    }
}

impl Memory {
    /// A call of `nextval` for a new sequence, whose number is its place in the list.
    fn counter(&self) -> dovetail_sql::Expr {
        let mut counters = self.counters.borrow_mut();
        counters.push(0);
        dovetail_sql::parse_expr_sql(&format!("nextval('{}')", counters.len() - 1)).unwrap()
    }

    fn table(&self, name: &str) -> Result<Stored> {
        self.tables.borrow().get(name).cloned().ok_or_else(|| missing(name))
    }
}

impl Stored {
    fn rows(&self) -> &Rows {
        self.table.handle.downcast_ref().unwrap()
    }

    fn check(&self, row: &Row, others: &[Row]) -> Result<()> {
        if self.table.columns.iter().zip(row).any(|(c, v)| !c.nullable && *v == Value::Null) {
            return Err(DovetailError::sql("23502", "null value"));
        }
        let key = &self.table.primary_key;
        match !key.is_empty() && others.iter().any(|r| key.iter().all(|c| r[*c] == row[*c])) {
            true => Err(DovetailError::DuplicateKey),
            false => Ok(()),
        }
    }
}

fn rows_as_text(db: &Memory, sql: &str, columns: &[(String, SqlType)], rows: &[Row]) -> (String, String) {
    let text = |(v, (_, ty)): (&Value, &(String, SqlType))| match v {
        Value::Null => "NULL".to_owned(),
        v => value_text(v, ty, db).replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r"),
    };
    let mut rows: Vec<String> = rows.iter().map(|r| r.iter().zip(columns).map(text).collect::<Vec<_>>().join(",")).collect();
    if !sql.to_ascii_lowercase().contains("order by") {
        rows.sort();
    }
    let types: Vec<_> = columns.iter().map(|c| c.1.oid().to_string()).collect();
    (format!("({})", rows.join("|")), types.join(","))
}

fn answer(db: &Memory, sql: &str, tag: &str, count: usize, returning: &Option<Returning>, rows: Vec<Row>) -> Result<Option<(String, String)>> {
    let Some(returning) = returning else { return Ok(Some((format!("{tag} {count}"), String::new()))) };
    let env = Env::new(db, &[]);
    let values = |row: &Row| returning.exprs.iter().map(|e| eval_owned(e, &Scope::new(row, None), &env)).collect::<Result<Row>>();
    let rows = rows.iter().map(values).collect::<Result<Vec<_>>>()?;
    Ok(Some(rows_as_text(db, sql, &returning.columns, &rows)))
}

/// `None` for statements that this database does not know.
fn run(db: &Memory, sql: &str) -> Result<Option<(String, String)>> {
    let done = |tag: String| Ok(Some((tag, String::new())));
    let stmt = dovetail_sql::parse_sql(sql)?;
    let work = match &stmt {
        Statement::Insert(insert) if insert.on_conflict.is_some() || insert.or_replace => return Ok(None),
        Statement::Select(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) => {
            let Work { first, main, last } = Analyzer::new(db, vec![]).statement(&stmt)?;
            if !first.is_empty() || !last.is_empty() {
                return Ok(None);
            }
            Some(main)
        }
        _ => None,
    };
    match (stmt, work) {
        (Statement::Select(_), Some(Main::Select(query))) => {
            let rows = collect(&query.plan, None, &Env::new(db, &[]))?;
            Ok(Some(rows_as_text(db, sql, &query.columns, &rows)))
        }
        (Statement::CreateTable(stmt), _) if stmt.as_query.is_none() => {
            if db.tables.borrow().contains_key(&stmt.name) {
                return Err(DovetailError::sql("42P07", "relation already exists"));
            }
            let columns = stmt.columns.iter().map(|c| TableColumn { name: c.name.clone(), ty: c.ty.clone(), nullable: c.nullable });
            let columns: Vec<_> = columns.collect();
            let find = |name: &String| columns.iter().position(|c| c.name == *name).unwrap();
            let primary_key = stmt.constraints.iter().find_map(|c| match &c.kind {
                ConstraintKind::PrimaryKey(names) => Some(names.iter().map(find).collect()),
                _ => None,
            });
            let stored = Stored {
                rules: stmt.columns.iter().map(|c| ColumnRule {
                    default: match c.auto_increment {
                        true => Some(db.counter()),
                        false => c.default.as_ref().map(|d| d.expr.clone()),
                    },
                    ..ColumnRule::default()
                }).collect(),
                table: Arc::new(Table {
                    name: stmt.name.clone(),
                    oid: 1,
                    primary_key: primary_key.unwrap_or_default(),
                    columns,
                    key: None,
                    expressions: vec![],
                    indexes: vec![],
                    is_materialized: false,
                    rows: 10,
                    handle: Arc::new(Rows::default()),
                }),
            };
            db.tables.borrow_mut().insert(stmt.name, stored);
            done("CREATE TABLE".into())
        }
        (Statement::DropTable { names, .. }, _) => {
            names.iter().for_each(|n| drop(db.tables.borrow_mut().remove(n)));
            done("DROP TABLE".into())
        }
        (Statement::CreateView { name, columns, query, .. }, _) => {
            db.views.borrow_mut().insert(name, (columns, Arc::from(query)));
            done("CREATE VIEW".into())
        }
        (Statement::Insert(stmt), Some(Main::Change(Change::Insert(insert)))) => {
            let stored = db.table(&stmt.table_name)?;
            let env = Env::new(db, &[]);
            let new = collect(&insert.plan, None, &env)?;
            let mut all = stored.rows().lock().unwrap().clone();
            let mut out = vec![];
            for row in &new {
                stored.check(row, &all)?;
                all.push(row.clone());
                let nulls = vec![Value::Null; row.len()];
                out.push([&row[..], &nulls].concat());
            }
            *stored.rows().lock().unwrap() = all;
            answer(db, sql, "INSERT 0", new.len(), &insert.returning, out)
        }
        (Statement::Update(stmt), Some(Main::Change(Change::Update(update)))) => {
            let stored = db.table(&stmt.table_name)?;
            let mut all = stored.rows().lock().unwrap().clone();
            let (mut done, mut out) = (HashSet::new(), vec![]);
            for found in collect(&update.plan, None, &Env::new(db, &[]))? {
                let Value::Int64(key) = found[0] else { panic!("no key") };
                if !done.insert(key) {
                    continue;
                }
                let old = all[key as usize].clone();
                let mut new = old.clone();
                update.columns.iter().zip(&found[1..]).for_each(|(c, v)| new[*c] = v.clone());
                stored.check(&new, &[])?;
                out.push([&new[..], &old, &found[1 + update.columns.len()..]].concat());
                all[key as usize] = new;
            }
            *stored.rows().lock().unwrap() = all;
            answer(db, sql, "UPDATE", done.len(), &update.returning, out)
        }
        (Statement::Delete(stmt), Some(Main::Change(Change::Delete(delete)))) => {
            let stored = db.table(&stmt.table_name)?;
            let mut all: Vec<Option<Row>> = stored.rows().lock().unwrap().iter().cloned().map(Some).collect();
            let mut out = vec![];
            for found in collect(&delete.plan, None, &Env::new(db, &[]))? {
                let Value::Int64(key) = found[0] else { panic!("no key") };
                if let Some(old) = all[key as usize].take() {
                    let nulls = vec![Value::Null; old.len()];
                    out.push([&nulls[..], &old, &found[1..]].concat());
                }
            }
            *stored.rows().lock().unwrap() = all.into_iter().flatten().collect();
            answer(db, sql, "DELETE", out.len(), &delete.returning, out)
        }
        _ => Ok(None),
    }
}

fn is_case(line: &str) -> bool {
    !(line.is_empty() || line.starts_with(['#', '=', ':', '~']) || line.starts_with("setup "))
}

#[test]
fn queries_match_postgresql() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../dovetail-pgwire/tests/sql");
    let mut files: Vec<_> = std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    let (mut report, mut total, mut wrong) = (String::new(), 0, 0);
    for path in files {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        if !name.starts_with("queries") && !name.starts_with("functions") {
            continue;
        }
        let text = std::fs::read_to_string(&path).unwrap().replace('\r', "");
        let lines: Vec<&str> = text.lines().collect();
        let db = Memory::default();
        let mut skipped = false;
        for sql in lines.iter().filter_map(|l| l.strip_prefix("setup ")) {
            let result = run(&db, sql);
            if !matches!(result, Ok(Some(_))) {
                skipped = true;
                report += &format!("{name}: setup {sql}: {result:?}\n");
            }
        }
        let (mut of_file, mut wrong_here) = (0, 0);
        for (i, case) in lines.iter().enumerate().filter(|(_, l)| is_case(l)) {
            let Some(want) = lines.get(i + 1).and_then(|l| l.strip_prefix("= ")) else { continue };
            let want_types = lines.get(i + 2).and_then(|l| l.strip_prefix(": ")).unwrap_or("");
            let (mut results, mut types, mut known) = (vec![], String::new(), true);
            for sql in case.split(" ;; ") {
                let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| run(&db, sql)));
                match caught.unwrap_or_else(|_| Err(DovetailError::sql("PANIC", "panic"))) {
                    Ok(Some((result, ty))) => {
                        results.push(result);
                        if !ty.is_empty() {
                            types = ty;
                        }
                    }
                    Ok(None) => {
                        known = false;
                        break;
                    }
                    Err(e) => {
                        results.push(format!("!{}", e.sqlstate()));
                        if want.rsplit('!').next() != Some(e.sqlstate()) {
                            types = format!("{types} {e}");
                        }
                        break;
                    }
                }
            }
            if !known {
                skipped = true;
                continue;
            }
            of_file += 1;
            let got = results.join(" ;; ");
            if got != want || types != want_types {
                wrong_here += 1;
                report += &format!("{name} {case}\n    want {want}  [{want_types}]\n    got  {got}  [{types}]\n");
            }
        }
        println!("{name:28} {of_file:4} cases, wrong: {wrong_here:4}{}", if skipped { "  (some skipped)" } else { "" });
        total += of_file;
        wrong += wrong_here;
    }
    println!("{wrong} of {total} cases do not match");
    if let Some(file) = std::env::var_os("DOVETAIL_SQL_REPORT") {
        std::fs::write(file, report).unwrap();
    }
    // What is left needs more than this database has. Lower the number when it gets smaller.
    // Statements that are skipped change the data for the cases after them.
    // 25 of them are in `queries_char`, where 10 need unique keys, foreign keys or `ALTER TABLE`.
    assert!(wrong <= 126, "{wrong} cases do not match PostgreSQL, 126 did not before");
}
