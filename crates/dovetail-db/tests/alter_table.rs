//! `ALTER TABLE` with indexes, constraints, open transactions and reopening.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions, SqlRowCursor};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dovetail_alter_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Arc<Database> {
        let opts = DatabaseOptions {
            sync_mode: dovetail_wal::SyncMode::Normal,
            // Many statements here must fail because of an open transaction.
            lock_wait: std::time::Duration::from_millis(20),
            ..Default::default()
        };
        Arc::new(Database::open(self.0.join("a.dtdb"), opts).unwrap())
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(db: &Database, sql: &str) {
    db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn fails(db: &Database, sql: &str) {
    assert!(db.execute_sql(sql).is_err(), "should fail: {sql}");
}

fn ids(db: &Database, sql: &str) -> Vec<i64> {
    let rows = db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    let mut ids: Vec<i64> = rows
        .iter()
        .map(|r| match r[0] {
            Value::Int64(v) => v,
            ref other => panic!("{sql}: {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn drop_column_keeps_the_indexes_of_other_columns() {
    let dir = TempDb::new("drop_indexes");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT, g BIGINT, h BIGINT, s TEXT, d JSONB)");
    for sql in [
        "CREATE INDEX i1 ON t (g)",
        "CREATE INDEX i2 ON t (g, h)",
        "CREATE INDEX i3 ON t USING fts (s)",
        "CREATE INDEX i4 ON t USING gin (d)",
        "CREATE INDEX i5 ON t ((d->>'a'))",
        "CREATE INDEX i6 ON t (h) WHERE k = 2",
        "CREATE INDEX i7 ON t (k, h)",
        "CREATE INDEX i8 ON t (h) WHERE g = 10",
    ] {
        run(&db, sql);
    }
    run(&db, "INSERT INTO t VALUES (1, 0, 10, 20, 'red', '{\"a\": \"x\"}')");
    run(&db, "ALTER TABLE t DROP COLUMN k");
    for round in 0..2 {
        let id = 2 + round;
        run(&db, &format!("INSERT INTO t VALUES ({id}, 11, 21, 'blue', '{{\"a\": \"y\"}}')"));
        run(&db, "UPDATE t SET h = 20 WHERE id = 1");
        assert_eq!(ids(&db, "SELECT id FROM t WHERE g = 10"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE h = 20"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE h = 20 AND g = 10"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE g = 11 AND h = 21").len(), 1 + round);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE fts_match(s, 'red')"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE d @> '{\"a\": \"x\"}'"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE d->>'a' = 'x'"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE d->>'a' = 'y'").len(), 1 + round);
        drop(db);
        db = dir.open();
    }
    // Indexes that need the dropped column are gone, the others are still there.
    for (name, exists) in [("i1", true), ("i2", true), ("i6", false), ("i7", false), ("i8", true)] {
        assert_eq!(db.execute_sql(&format!("DROP INDEX {name}")).is_ok(), exists, "{name}");
    }
}

#[test]
fn constraints_follow_their_columns() {
    let dir = TempDb::new("constraints");
    let mut db = dir.open();
    run(
        &db,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT UNIQUE, c BIGINT, e BIGINT, \
         CHECK (a > 0), CHECK (c < 100), UNIQUE (c, e))",
    );
    run(&db, "CREATE TABLE child (id BIGINT PRIMARY KEY, p BIGINT REFERENCES t (b) ON DELETE CASCADE)");
    run(&db, "INSERT INTO t VALUES (1, 1, 10, 20, 30)");
    run(&db, "INSERT INTO child VALUES (1, 10)");
    fails(&db, "ALTER TABLE t DROP COLUMN b");
    run(&db, "ALTER TABLE t DROP COLUMN a");
    run(&db, "ALTER TABLE t RENAME COLUMN c TO cc");
    run(&db, "ALTER TABLE t RENAME COLUMN b TO bb");
    for round in 0..2 {
        fails(&db, "INSERT INTO t VALUES (2, 10, 21, 30)"); // bb
        fails(&db, "INSERT INTO t VALUES (2, 11, 20, 30)"); // cc, e
        fails(&db, "INSERT INTO t VALUES (2, 11, 100, 30)"); // cc < 100
        run(&db, &format!("INSERT INTO t VALUES ({}, {}, 20, {})", 3 + round, 13 + round, 40 + round));
        fails(&db, "INSERT INTO child VALUES (2, 999)");
        drop(db);
        db = dir.open();
    }
    run(&db, "DELETE FROM t WHERE id = 1");
    assert_eq!(ids(&db, "SELECT id FROM child"), []);
}

#[test]
fn partial_indexes_follow_renamed_columns() {
    let dir = TempDb::new("rename_partial");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, k BIGINT)");
    run(&db, "CREATE INDEX ip ON t (g) WHERE k = 2");
    run(&db, "INSERT INTO t VALUES (1, 5, 2)");
    run(&db, "ALTER TABLE t RENAME COLUMN k TO kk");
    for id in 2..4 {
        run(&db, &format!("INSERT INTO t VALUES ({id}, 5, 2)"));
        assert_eq!(ids(&db, "SELECT id FROM t WHERE g = 5 AND kk = 2").len() as i64, id);
        drop(db);
        db = dir.open();
    }
}

#[test]
fn failed_add_column_changes_nothing() {
    let dir = TempDb::new("add_fails");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT)");
    run(&db, "INSERT INTO t VALUES (1, 10), (2, 20)");
    fails(&db, "ALTER TABLE t ADD COLUMN u BIGINT UNIQUE DEFAULT 5");
    fails(&db, "ALTER TABLE t ADD COLUMN n BIGINT NOT NULL");
    for id in 3..5 {
        run(&db, &format!("INSERT INTO t VALUES ({id}, 30)"));
        assert_eq!(ids(&db, "SELECT id FROM t").len() as i64, id);
        assert_eq!(db.execute_sql("SELECT * FROM t").unwrap().columns, ["id", "g"]);
        drop(db);
        db = dir.open();
    }
}

#[test]
fn open_transactions_and_cursors_survive_alter_table() {
    let dir = TempDb::new("open_txn");
    let db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, s TEXT, d JSONB)");
    run(&db, "CREATE INDEX i_s ON t USING fts (s)");
    for id in 0..5000 {
        run(&db, &format!("INSERT INTO t VALUES ({id}, {id}, 'text grp{id}', '{{\"g\": \"{id}\"}}')"));
    }
    let mut old = Connection::new(db.clone());
    old.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    old.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
    run(&db, "UPDATE t SET s = 'changed' WHERE id = 7");
    run(&db, "DELETE FROM t WHERE id = 8");
    let mut cursor: SqlRowCursor =
        Database::open_cursor_arc(db.clone(), "SELECT id, s FROM t WHERE g >= 0", &[]).unwrap();
    assert!(cursor.next_row().unwrap().is_some());
    run(&db, "ALTER TABLE t ADD COLUMN z BIGINT DEFAULT 5");
    run(&db, "ALTER TABLE t DROP COLUMN g");
    for sql in [
        // The transaction sees the table as it was.
        "SELECT id, s, g FROM t WHERE fts_match(s, 'grp7')",
        "SELECT id, s, g FROM t WHERE s || '' = 'text grp7'",
        "SELECT id, s, g FROM t WHERE id = 7",
    ] {
        let rows = old.execute_sql(sql).unwrap().rows;
        assert_eq!(rows, [[Value::Int64(7), Value::Text("text grp7".into()), Value::Int64(7)]], "{sql}");
    }
    assert_eq!(old.execute_sql("SELECT z FROM t").unwrap_err().sqlstate(), "42703");
    assert_eq!(old.execute_sql("SELECT COUNT(*) FROM t").unwrap().rows, [[Value::Int64(5000)]]);
    // The cursor may finish or report an error, but must not return rows it misread.
    let mut rows = 1;
    loop {
        match cursor.next_row() {
            Ok(Some(row)) => {
                assert!(matches!(&row[1], Value::Text(s) if s.starts_with("text grp") || s == "changed"));
                rows += 1;
            }
            Ok(None) => break assert_eq!(rows, 4999),
            Err(_) => break,
        }
    }
}

#[test]
fn json_path_indexes_find_every_kind_of_value() {
    let dir = TempDb::new("json_path");
    let db = dir.open();
    for t in ["plain", "indexed"] {
        run(&db, &format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, d JSONB)"));
    }
    run(&db, "CREATE INDEX ip ON indexed ((d->>'g'))");
    let values = ["\"5\"", "5", "5.0", "1.5", "\"1.5\"", "true", "\"true\"", "false", "null", "[1]", "{\"a\": 1}", "\"[1]\""];
    for (id, v) in values.iter().enumerate() {
        for t in ["plain", "indexed"] {
            run(&db, &format!("INSERT INTO {t} VALUES ({id}, '{{\"g\": {v}}}')"));
        }
    }
    for text in ["5", "5.0", "1.5", "true", "false", "null", "[1]", "{\"a\":1}", "{\"a\": 1}"] {
        let q = |t: &str| format!("SELECT id FROM {t} WHERE d->>'g' = '{text}'");
        assert_eq!(ids(&db, &q("indexed")), ids(&db, &q("plain")), "{text}");
    }
    assert_eq!(ids(&db, "SELECT id FROM indexed WHERE d->>'g' = '5'"), [0, 1]);
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Type {
    Int,
    Text,
    Float,
    Bool,
    Json,
}
use Type::*;

/// Columns without `id`, and per row the number that each of its values is made from.
#[derive(Clone, Default)]
struct Model {
    columns: Vec<(String, Type)>,
    rows: BTreeMap<i64, Vec<Option<i64>>>,
}

fn literal(ty: Type, v: Option<i64>) -> String {
    let Some(n) = v else { return "NULL".into() };
    match ty {
        Int => format!("{n}"),
        Text => format!("'all grp{n}'"),
        Float => format!("{n}.5"),
        Bool => format!("{}", n % 2 == 0),
        Json if n % 3 == 0 => format!("'{{\"g\": {n}}}'"),
        Json => format!("'{{\"g\": \"{n}\"}}'"),
    }
}

struct Session {
    conn: Connection,
    /// What an open transaction sees.
    own: Option<Model>,
    wrote: bool,
    /// The table and its columns when the transaction began.
    begun: Option<(String, Vec<(String, Type)>)>,
    /// Others have rewritten the table since, so that the transaction sees it as it was.
    is_old: bool,
}

struct Fuzz {
    seed: u64,
    table: String,
    committed: Model,
    next_name: usize,
    indexes: Vec<String>,
    log: Vec<String>,
}

impl Fuzz {
    fn random(&mut self, n: usize) -> usize {
        self.seed = self.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        (self.seed >> 33) as usize % n
    }

    fn value(&mut self) -> Option<i64> {
        (self.random(8) != 0).then(|| self.random(12) as i64)
    }

    fn check(&mut self, session: &mut Session) {
        let model = session.own.as_ref().unwrap_or(&self.committed).clone();
        let mut select = |log: &[String], sql: String| {
            let result = session.conn.execute_sql(&sql);
            result.unwrap_or_else(|e| panic!("{sql}: {e}\n{}", log.join("\n"))).rows
        };
        let table = match &session.begun {
            Some((table, _)) if session.is_old => table.clone(),
            _ => self.table.clone(),
        };
        for (at, (name, ty)) in model.columns.iter().enumerate() {
            let n = self.random(12) as i64;
            let shown = if *ty == Json { format!("{name}->>'g'") } else { name.clone() };
            let mut got = select(&self.log, format!("SELECT id, {shown} FROM {table}"));
            let expected: Vec<Vec<Value>> = model
                .rows
                .iter()
                .map(|(id, row)| {
                    let value = match (row[at], ty) {
                        (None, _) => Value::Null,
                        (Some(n), Int) => Value::Int64(n),
                        (Some(n), Text) => Value::Text(format!("all grp{n}").into()),
                        (Some(n), Float) => Value::Float64(n as f64 + 0.5),
                        (Some(n), Bool) => Value::Bool(n % 2 == 0),
                        (Some(n), Json) => Value::Text(n.to_string().into()),
                    };
                    vec![Value::Int64(*id), value]
                })
                .collect();
            got.sort_by_key(|r| int(&r[0]));
            assert_eq!(got, expected, "{shown}\n{}", self.log.join("\n"));
            let conditions: Vec<(String, Box<dyn Fn(i64) -> bool>)> = match ty {
                Int => vec![
                    (format!("{name} = {n}"), Box::new(move |v| v == n)),
                    (format!("{name} >= {n} AND {name} <= {}", n + 2), Box::new(move |v| v >= n && v <= n + 2)),
                ],
                Text => vec![
                    (format!("{name} = 'all grp{n}'"), Box::new(move |v| v == n)),
                    (format!("fts_match({name}, 'grp{n}')"), Box::new(move |v| v == n)),
                ],
                Float => vec![(format!("{name} = {n}.5"), Box::new(move |v| v == n))],
                Bool => vec![(format!("{name} = {}", n % 2 == 0), Box::new(move |v| v % 2 == n % 2))],
                Json => vec![
                    (format!("{name}->>'g' = '{n}'"), Box::new(move |v| v == n)),
                    (format!("{name} @> {}", literal(Json, Some(n))), Box::new(move |v| v == n)),
                ],
            };
            for (condition, matches) in conditions {
                // Together with a second condition, composite and partial indexes are used as well.
                let other = self.random(model.columns.len());
                let (other_name, other_ty) = &model.columns[other];
                let m = self.random(3) as i64;
                let mut variants = vec![(condition.clone(), None)];
                if *other_ty == Int && other != at {
                    variants.push((format!("{condition} AND {other_name} = {m}"), Some(m)));
                }
                for (condition, second) in variants {
                    let expected: Vec<i64> = model
                        .rows
                        .iter()
                        .filter(|(_, r)| r[at].is_some_and(&matches) && second.map_or(true, |m| r[other] == Some(m)))
                        .map(|(id, _)| *id)
                        .collect();
                    let mut got: Vec<i64> = select(&self.log, format!("SELECT id FROM {table} WHERE {condition}"))
                        .iter()
                        .map(|r| int(&r[0]))
                        .collect();
                    got.sort_unstable();
                    assert_eq!(got, expected, "{condition}\n{}", self.log.join("\n"));
                }
            }
        }
    }

    /// Runs `ALTER TABLE` and applies `change` to what everybody sees. It must fail while a
    /// transaction has uncommitted writes.
    fn alter(&mut self, db: &Database, sessions: &mut [Session], sql: String, change: impl Fn(&mut Model)) -> bool {
        self.log.push(sql.clone());
        let result = db.execute_sql(&sql);
        if sessions.iter().any(|s| s.wrote) {
            assert!(result.is_err(), "{sql}");
            return false;
        }
        result.unwrap_or_else(|e| panic!("{e}\n{}", self.log.join("\n")));
        change(&mut self.committed);
        for session in sessions.iter_mut().filter(|s| !s.is_old) {
            let (Some(own), Some((_, columns))) = (&mut session.own, &session.begun) else { continue };
            if sql.contains(" ADD COLUMN ") || sql.contains(" DROP COLUMN ") {
                session.is_old = true;
                own.columns = columns.clone();
            } else {
                change(own);
            }
        }
        true
    }
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int64(v) => *v,
        other => panic!("{other:?}"),
    }
}

fn fuzz(seed: u64) {
    let dir = TempDb::new(&format!("fuzz{seed}"));
    let mut db = dir.open();
    let mut f = Fuzz {
        seed,
        table: "t0".into(),
        committed: Model { columns: vec![("c0".into(), Int), ("c1".into(), Text)], rows: BTreeMap::new() },
        next_name: 2,
        indexes: Vec::new(),
        log: vec![format!("-- seed {seed}")],
    };
    run(&db, "CREATE TABLE t0 (id BIGINT PRIMARY KEY, c0 BIGINT CHECK (c0 >= 0), c1 TEXT)");
    let connect = |db: &Arc<Database>| -> Vec<Session> {
        (0..3).map(|_| Session { conn: Connection::new(db.clone()), own: None, wrote: false, begun: None, is_old: false }).collect()
    };
    let mut sessions = connect(&db);
    for step in 0..220 {
        f.next_name += 1;
        let new = format!("{}", f.next_name);
        let cols = f.committed.columns.clone();
        let table = f.table.clone();
        let who = f.random(3);
        match f.random(22) {
            0 | 1 if cols.len() < 7 => {
                let ty = [Int, Text, Float, Bool, Json][f.random(5)];
                let default = f.value();
                let sql_type = match ty {
                    Int => "BIGINT",
                    Text => "TEXT",
                    Float => "DOUBLE",
                    Bool => "BOOLEAN",
                    Json => "JSONB",
                };
                let sql = format!("ALTER TABLE {table} ADD COLUMN c{new} {sql_type} DEFAULT {}", literal(ty, default));
                f.alter(&db, &mut sessions, sql, |m| {
                    m.columns.push((format!("c{new}"), ty));
                    m.rows.values_mut().for_each(|r| r.push(default));
                });
            }
            2 | 3 if cols.len() > 2 => {
                let at = f.random(cols.len());
                let sql = format!("ALTER TABLE {table} DROP COLUMN {}", cols[at].0);
                f.alter(&db, &mut sessions, sql, |m| {
                    m.columns.remove(at);
                    m.rows.values_mut().for_each(|r| {
                        r.remove(at);
                    });
                });
            }
            4 => {
                let at = f.random(cols.len());
                let sql = format!("ALTER TABLE {table} RENAME COLUMN {} TO c{new}", cols[at].0);
                f.alter(&db, &mut sessions, sql, |m| m.columns[at].0 = format!("c{new}"));
            }
            5 if f.random(3) == 0 => {
                let sql = format!("ALTER TABLE {table} RENAME TO t{new}");
                if f.alter(&db, &mut sessions, sql, |_| {}) {
                    f.table = format!("t{new}");
                }
            }
            // An open transaction that has written keeps others from changing indexes.
            6 | 7 | 8 | 9 if sessions.iter().any(|s| s.wrote) => {}
            6 | 7 | 8 => {
                let (name, ty) = &cols[f.random(cols.len())];
                let int_col = cols.iter().rev().find(|c| c.1 == Int && c.0 != *name);
                let on = match (ty, f.random(3), int_col) {
                    (Json, 0, _) => format!("USING gin ({name})"),
                    (Json, ..) => format!("(({name}->>'g'))"),
                    (Text, 0, _) => format!("USING fts ({name})"),
                    (_, 1, Some((other, _))) => format!("({name}, {other})"),
                    (_, 2, Some((other, _))) => format!("({name}) WHERE {other} = 1"),
                    _ => format!("({name})"),
                };
                let sql = format!("CREATE INDEX i{new} ON {table} {on}");
                f.log.push(sql.clone());
                run(&db, &sql);
                f.indexes.push(format!("i{new}"));
            }
            9 if !f.indexes.is_empty() => {
                let at = f.random(f.indexes.len());
                let sql = format!("DROP INDEX IF EXISTS {}", f.indexes.remove(at));
                f.log.push(sql.clone());
                run(&db, &sql);
            }
            10 if sessions[who].own.is_none() => {
                f.log.push(format!("-- {who} BEGIN"));
                sessions[who].conn.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                sessions[who].own = Some(f.committed.clone());
                sessions[who].begun = Some((f.table.clone(), f.committed.columns.clone()));
                sessions[who].is_old = false;
            }
            11 if sessions[who].own.is_some() => {
                let s = &mut sessions[who];
                let own = s.own.take().unwrap();
                if f.random(2) == 0 {
                    f.log.push(format!("-- {who} COMMIT"));
                    s.conn.commit().unwrap();
                    if s.wrote {
                        // Only one transaction writes at a time here, but others commit around it.
                        for (id, row) in &own.rows {
                            if *id >= 1000 {
                                f.committed.rows.insert(*id, row.clone());
                            }
                        }
                        f.committed.rows.retain(|id, _| *id < 1000 || own.rows.contains_key(id));
                    }
                } else {
                    f.log.push(format!("-- {who} ROLLBACK"));
                    s.conn.rollback().unwrap();
                }
                s.wrote = false;
                // The next statement sees the table as it is now.
                s.is_old = false;
            }
            12 if f.random(3) == 0 => {
                f.log.push("-- reopen".into());
                drop(std::mem::take(&mut sessions));
                drop(db);
                db = dir.open();
                sessions = connect(&db);
                let check = db.execute_sql("PRAGMA integrity_check").unwrap().rows;
                assert_eq!(check, [[Value::Text("ok".into())]], "{}", f.log.join("\n"));
            }
            13 if sessions.iter().all(|s| s.own.is_none()) => {
                f.log.push("VACUUM".into());
                run(&db, "VACUUM");
            }
            _ => {
                // The rows from 1000 on belong to the transaction of the first session.
                let in_txn = who == 0 && sessions[0].own.is_some();
                if who == 0 && !in_txn {
                    continue;
                }
                if in_txn && sessions[0].is_old {
                    let table = sessions[0].begun.as_ref().unwrap().0.clone();
                    let error = sessions[0].conn.execute_sql(&format!("DELETE FROM {table}")).unwrap_err();
                    assert_eq!(error.sqlstate(), "40001");
                    continue;
                }
                let id = f.random(15) as i64 + if in_txn { 1000 } else { 0 };
                let model = if in_txn { sessions[0].own.as_mut().unwrap() } else { &mut f.committed };
                let exists = model.rows.contains_key(&id);
                let at = {
                    f.seed = f.seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    (f.seed >> 33) as usize
                };
                let values: Vec<Option<i64>> =
                    (0..cols.len()).map(|i| (at >> i & 7 != 0).then_some((at >> (2 * i) & 15) as i64 % 12)).collect();
                let sql = if !exists {
                    let list: Vec<String> = cols.iter().zip(&values).map(|(c, v)| literal(c.1, *v)).collect();
                    model.rows.insert(id, values);
                    format!("INSERT INTO {table} VALUES ({id}, {})", list.join(", "))
                } else if at % 5 == 0 {
                    model.rows.remove(&id);
                    format!("DELETE FROM {table} WHERE id = {id}")
                } else {
                    let i = at % cols.len();
                    model.rows.get_mut(&id).unwrap()[i] = values[i];
                    format!("UPDATE {table} SET {} = {} WHERE id = {id}", cols[i].0, literal(cols[i].1, values[i]))
                };
                f.log.push(format!("{}{sql}", if in_txn { "-- 0: " } else { "" }));
                let result = if in_txn {
                    sessions[0].wrote = true;
                    sessions[0].conn.execute_sql(&sql)
                } else {
                    db.execute_sql(&sql)
                };
                result.unwrap_or_else(|e| panic!("{e}\n{}", f.log.join("\n")));
            }
        }
        if step % 2 == 0 {
            let reader = f.random(3);
            let mut session = std::mem::replace(
                &mut sessions[reader],
                Session { conn: Connection::new(db.clone()), own: None, wrote: false, begun: None, is_old: false },
            );
            f.check(&mut session);
            sessions[reader] = session;
        }
        if step % 10 == 0 {
            assert_eq!(db.verify_integrity(false), ["ok"], "{}", f.log.join("\n"));
        }
    }
}

#[test]
fn random_changes_agree_with_a_model() {
    let seeds: Vec<u64> = match std::env::var("ALTER_SEEDS") {
        Ok(v) => {
            let (from, to) = v.split_once("..").expect("ALTER_SEEDS=from..to");
            (from.parse().unwrap()..to.parse().unwrap()).collect()
        }
        Err(_) => (1..41).collect(),
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                while let Some(seed) = seeds.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    fuzz(*seed);
                }
            });
        }
    });
}

#[test]
fn renames_survive_a_reopen() {
    let dir = TempDb::new("renames");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)");
    // The checkpoint of the first change leaves nothing else for the second one to write.
    run(&db, "ALTER TABLE t ADD COLUMN b BIGINT");
    run(&db, "ALTER TABLE t RENAME COLUMN a TO c");
    run(&db, "ALTER TABLE t RENAME TO u");
    run(&db, "INSERT INTO u VALUES (1, 'x', 2)");
    drop(db);
    db = dir.open();
    assert_eq!(ids(&db, "SELECT id FROM u WHERE c = 'x' AND b = 2"), [1]);
}
