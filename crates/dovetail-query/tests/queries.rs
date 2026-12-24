//! Runs the cases of the conformance test (`dovetail-pgwire/tests/sql`) that only need queries on a
//! small database in memory, which finds rows without indexes.
//!
//! `DOVETAIL_SQL_REPORT=<file>` writes the differences to a file.

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_json::JsonKeyDict;
use dovetail_query::analyze::{Analyzer, Typed};
use dovetail_query::cast::{value_text, CastKind, Names};
use dovetail_query::eval::{eval_owned, Database, Emit, Env, ScanRequest, Scope};
use dovetail_query::exec::collect;
use dovetail_query::plan::{Expr, Relation, Row, Table, TableColumn};
use dovetail_sql::{ConstraintKind, InsertSource, SelectItem, SelectStmt, Statement};

type Rows = Mutex<Vec<Row>>;

#[derive(Clone)]
struct Stored {
    table: Arc<Table>,
    defaults: Vec<Option<dovetail_sql::Expr>>,
    counters: Vec<Option<Rc<RefCell<i64>>>>,
}

#[derive(Default)]
struct Memory {
    dict: JsonKeyDict,
    tables: RefCell<HashMap<String, Stored>>,
    views: RefCell<HashMap<String, (Vec<String>, Arc<SelectStmt>)>>,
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
        if let Some((columns, query)) = self.views.borrow().get(name) {
            return Ok(Some(Relation::View { columns: columns.clone(), query: query.clone() }));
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

    fn system(&self, name: &str, _: &[Value]) -> Result<Value> {
        Err(DovetailError::unsupported(name))
    }

    fn transaction_time(&self) -> i64 {
        dovetail_common::datetime::now_micros()
    }
}

/// `None` for statements that this database does not know.
fn run(db: &Memory, sql: &str) -> Result<Option<(String, String)>> {
    let done = |tag: String| Ok(Some((tag, String::new())));
    match dovetail_sql::parse_sql(sql)? {
        Statement::Select(stmt) => {
            let query = Analyzer::new(db, vec![]).select(&stmt)?;
            let rows = collect(&query.plan, None, &Env::new(db, &[]))?;
            let text = |(v, (_, ty)): (&Value, &(String, SqlType))| match v {
                Value::Null => "NULL".to_owned(),
                v => value_text(v, ty, db).replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r"),
            };
            let mut rows: Vec<String> =
                rows.iter().map(|r| r.iter().zip(&query.columns).map(text).collect::<Vec<_>>().join(",")).collect();
            if !sql.to_ascii_lowercase().contains("order by") {
                rows.sort();
            }
            let types: Vec<_> = query.columns.iter().map(|c| c.1.oid().to_string()).collect();
            Ok(Some((format!("({})", rows.join("|")), types.join(","))))
        }
        Statement::CreateTable(stmt) if stmt.as_query.is_none() => {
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
                defaults: stmt.columns.iter().map(|c| c.default.as_ref().map(|d| d.expr.clone())).collect(),
                counters: stmt.columns.iter().map(|c| c.auto_increment.then(Rc::default)).collect(),
                table: Arc::new(Table {
                    name: stmt.name.clone(),
                    oid: 1,
                    primary_key: primary_key.unwrap_or_default(),
                    columns,
                    key: None,
                    indexes: vec![],
                    rows: 10,
                    handle: Arc::new(Rows::default()),
                }),
            };
            db.tables.borrow_mut().insert(stmt.name, stored);
            done("CREATE TABLE".into())
        }
        Statement::DropTable { names, .. } => {
            names.iter().for_each(|n| drop(db.tables.borrow_mut().remove(n)));
            done("DROP TABLE".into())
        }
        Statement::CreateView { name, columns, query, .. } => {
            db.views.borrow_mut().insert(name, (columns, Arc::from(query)));
            done("CREATE VIEW".into())
        }
        Statement::Insert(stmt) if stmt.on_conflict.is_none() && stmt.returning.is_none() && stmt.ctes.is_empty() => {
            let stored = db.tables.borrow().get(&stmt.table_name).cloned().ok_or_else(|| missing(&stmt.table_name))?;
            let columns = &stored.table.columns;
            let position = |name: &String| {
                let found = columns.iter().position(|c| c.name == *name);
                found.ok_or_else(|| DovetailError::sql("42703", "column does not exist"))
            };
            let targets: Vec<usize> = match &stmt.columns {
                Some(names) => names.iter().map(position).collect::<Result<_>>()?,
                None => (0..columns.len()).collect(),
            };
            if (1..targets.len()).any(|i| targets[..i].contains(&targets[i])) {
                return Err(DovetailError::sql("42701", "column specified more than once"));
            }
            let env = Env::new(db, &[]);
            let analyzer = Analyzer::new(db, vec![]);
            let assign = |value: Value, from: &SqlType, to: &SqlType| {
                let expr = analyzer.cast(Typed::new(Expr::Const(value), from.clone()), to, CastKind::Assignment)?;
                eval_owned(&expr, &Scope::EMPTY, &env)
            };
            let one = |e: &dovetail_sql::Expr| -> Result<(Value, SqlType)> {
                if let dovetail_sql::Expr::Literal(dovetail_sql::Literal::String(s)) = e {
                    return Ok((Value::Text(s.clone()), SqlType::Unknown));
                }
                if let dovetail_sql::Expr::Literal(dovetail_sql::Literal::Null) = e {
                    return Ok((Value::Null, SqlType::Unknown));
                }
                let projection = vec![SelectItem::Expr { expr: e.clone(), alias: None }];
                let query = analyzer.select(&SelectStmt { projection, ..SelectStmt::default() })?;
                Ok((collect(&query.plan, None, &env)?.remove(0).remove(0), query.columns[0].1.clone()))
            };
            let mut given: Vec<Vec<Option<(Value, SqlType)>>> = vec![];
            match &stmt.source {
                InsertSource::Values(rows) => {
                    for row in rows {
                        let value = |e: &dovetail_sql::Expr| match e {
                            dovetail_sql::Expr::Default => Ok(None),
                            e => one(e).map(Some),
                        };
                        given.push(row.iter().map(value).collect::<Result<_>>()?);
                    }
                }
                InsertSource::Query(query) => {
                    let query = analyzer.select(query)?;
                    for row in collect(&query.plan, None, &env)? {
                        given.push(row.into_iter().zip(&query.columns).map(|(v, c)| Some((v, c.1.clone()))).collect());
                    }
                }
                InsertSource::DefaultValues => given.push(vec![]),
            }
            let mut rows = vec![];
            for values in given {
                if values.len() > targets.len() || (stmt.columns.is_some() && values.len() < targets.len() && !values.is_empty()) {
                    return Err(DovetailError::syntax("INSERT has another number of expressions than target columns"));
                }
                let mut row: Vec<Option<Value>> = vec![None; columns.len()];
                for (target, value) in targets.iter().zip(values) {
                    if let Some((value, ty)) = value {
                        row[*target] = Some(assign(value, &ty, &columns[*target].ty)?);
                    }
                }
                let mut full = vec![];
                for (i, value) in row.into_iter().enumerate() {
                    full.push(match (value, &stored.defaults[i], &stored.counters[i]) {
                        (Some(value), ..) => value,
                        (_, Some(e), _) => one(e).and_then(|(v, ty)| assign(v, &ty, &columns[i].ty))?,
                        (_, _, Some(n)) => {
                            *n.borrow_mut() += 1;
                            Value::Int64(*n.borrow())
                        }
                        _ => Value::Null,
                    });
                }
                rows.push(full);
            }
            let count = rows.len();
            let mut all = stored.table.handle.downcast_ref::<Rows>().unwrap().lock().unwrap().clone();
            for row in &rows {
                let key = &stored.table.primary_key;
                if !key.is_empty() && all.iter().any(|r| key.iter().all(|c| r[*c] == row[*c])) {
                    return Err(DovetailError::DuplicateKey);
                }
                all.push(row.clone());
            }
            stored.table.handle.downcast_ref::<Rows>().unwrap().lock().unwrap().extend(rows);
            done(format!("INSERT 0 {count}"))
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
    assert!(wrong <= 124, "{wrong} cases do not match PostgreSQL, 124 did not before");
}
