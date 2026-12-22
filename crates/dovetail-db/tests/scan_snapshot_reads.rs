//! Queries that read a table without an index must return exactly the rows their snapshot sees, while
//! other connections write or roll back.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> (Self, Arc<Database>) {
        let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let opts = DatabaseOptions {
            sync_mode: dovetail_wal::SyncMode::Normal,
            ..Default::default()
        };
        let db = Database::open(dir.join("a.dtdb"), opts).unwrap();
        (Self(dir), Arc::new(db))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const ROWS: i64 = 200;

/// Queries that take different scan paths. None of them reads `n`, which writers change for good.
const QUERIES: [&str; 13] = [
    "SELECT id, g FROM t",
    "SELECT id FROM t WHERE g = 2",
    "SELECT id, s FROM t WHERE s = 'grp2'",
    "SELECT id FROM t WHERE id >= 20 AND id < 90",
    "SELECT id FROM t WHERE g = 2 LIMIT 100",
    "SELECT COUNT(*), SUM(g) FROM t",
    "SELECT COUNT(*) FROM t WHERE g > 4",
    "SELECT g, COUNT(*) FROM t GROUP BY g",
    "SELECT s, COUNT(*) FROM t GROUP BY s",
    "SELECT g + 1, COUNT(*), MAX(s) FROM t GROUP BY g + 1",
    "SELECT id, g FROM t ORDER BY g, id LIMIT 30",
    "SELECT id, g FROM t ORDER BY g DESC, id",
    "SELECT d.name, COUNT(*), SUM(t.g) FROM t JOIN d ON t.g = d.id GROUP BY d.name",
];

fn setup(db: &Database) {
    db.execute_sql("CREATE TABLE d (id BIGINT PRIMARY KEY, name TEXT)").unwrap();
    db.execute_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, n BIGINT, s TEXT, d JSONB)",
    )
    .unwrap();
    for g in 0..10 {
        db.execute_sql(&format!("INSERT INTO d VALUES ({g}, 'name{g}')")).unwrap();
    }
    for i in 0..ROWS {
        let g = i % 10;
        let sql = format!("INSERT INTO t VALUES ({i}, {g}, 0, 'grp{g}', '{{\"g\": \"{g}\"}}')");
        db.execute_sql(&sql).unwrap();
    }
}

fn sorted(rows: Vec<Vec<Value>>) -> Vec<String> {
    let mut rows: Vec<String> = rows.iter().map(|r| format!("{r:?}")).collect();
    rows.sort_unstable();
    rows
}

type Read = Box<dyn FnMut() -> Vec<String> + Send>;

/// Every reader returns the same rows as long as only `n` changes and all else is rolled back.
fn readers(db: &Arc<Database>) -> Vec<(String, Read)> {
    let mut out: Vec<(String, Read)> = Vec::new();
    for sql in QUERIES {
        let d = db.clone();
        let read = move || sorted(d.execute_sql(sql).unwrap().rows);
        out.push((format!("autocommit: {sql}"), Box::new(read)));
        let mut c = Connection::new(db.clone());
        let read = move || {
            c.begin().unwrap();
            let rows = sorted(c.execute_sql(sql).unwrap().rows);
            c.commit().unwrap();
            rows
        };
        out.push((format!("transaction: {sql}"), Box::new(read)));
    }
    let t = db.table_id("t").unwrap();
    let d = db.clone();
    let read = move || {
        let mut rows = Vec::new();
        d.execute_sql_stream("SELECT id, g FROM t", &[], |r| {
            rows.push(r);
            true
        })
        .unwrap();
        sorted(rows)
    };
    out.push(("stream".into(), Box::new(read)));
    let d = db.clone();
    let read = move || {
        let mut rows = Vec::new();
        d.execute_sql_stream_refs("SELECT id, g FROM t", &[], |r| {
            rows.push(format!("{r:?}"));
            true
        })
        .unwrap();
        rows.sort_unstable();
        rows
    };
    out.push(("stream refs".into(), Box::new(read)));
    let d = db.clone();
    let read = move || vec![format!("{:?}", d.scan_filter_sum_i64(t, 1, 4, 1).unwrap())];
    out.push(("filter sum".into(), Box::new(read)));
    let d = db.clone();
    let read = move || vec![format!("{:?}", d.scan_json_path_eq_str(t, 4, "$.g", "2").unwrap())];
    out.push(("json path".into(), Box::new(read)));
    let d = db.clone();
    let read = move || vec![format!("{}", d.scan_json_contains(t, 4, "{\"g\": \"2\"}").unwrap())];
    out.push(("json contains".into(), Box::new(read)));
    let d = db.clone();
    let mut id = 0;
    let read = move || {
        id = (id + 1) % 4;
        let row = d.get_row_i64(t, id).unwrap();
        vec![format!("{} {}", row.is_some(), d.fast_get_i64_col(t, id, 1).unwrap() == Some(id))]
    };
    out.push(("point read".into(), Box::new(read)));
    let d = db.clone();
    let prepared = db.prepare("SELECT s FROM t WHERE id = $1").unwrap();
    let read = move || sorted(d.execute_prepared(&prepared, &[Value::Int64(0)]).unwrap().rows);
    out.push(("prepared point read".into(), Box::new(read)));
    out
}

fn check_with_writers(name: &str, write: fn(&mut Connection, &Database, i64)) {
    let (_tmp, db) = TempDb::new(name);
    setup(&db);
    let mut failures = Vec::new();
    let mut pending = readers(&db);
    while !pending.is_empty() {
        let batch: Vec<_> = pending.drain(..pending.len().min(4)).collect();
        let stop = Arc::new(AtomicBool::new(false));
        let mut batch: Vec<_> = batch
            .into_iter()
            .map(|(name, mut read)| {
                let expected = read();
                assert!(expected.iter().all(|r| !r.contains("false")), "{name}: {expected:?}");
                (name, read, expected)
            })
            .collect();
        std::thread::scope(|s| {
            for w in 0..2 {
                let (db, stop) = (db.clone(), stop.clone());
                s.spawn(move || {
                    let mut c = Connection::new(db.clone());
                    for step in 0i64.. {
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                        // Mostly the first rows, so that point reads meet writes too.
                        write(&mut c, &db, step % 25 * 4 + w * 2);
                    }
                });
            }
            let handles: Vec<_> = batch
                .iter_mut()
                .map(|(name, read, expected)| {
                    let stop = stop.clone();
                    s.spawn(move || {
                        let (mut reads, mut wrong) = (0, 0);
                        while !stop.load(Ordering::Relaxed) {
                            wrong += (read() != *expected) as i32;
                            reads += 1;
                        }
                        (wrong > 0).then(|| format!("{name}: {wrong} of {reads} reads wrong"))
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(250));
            stop.store(true, Ordering::Relaxed);
            failures.extend(handles.into_iter().filter_map(|h| h.join().unwrap()));
        });
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn rollbacks_never_change_query_results() {
    check_with_writers("scan_rollback", |c, _, id| {
        c.begin().unwrap();
        let set = "g = 99, s = 'new', d = '{\"g\": \"99\"}'";
        c.execute_sql(&format!("UPDATE t SET {set} WHERE id = {id}")).unwrap();
        c.execute_sql(&format!("DELETE FROM t WHERE id = {}", id + 1)).unwrap();
        c.rollback().unwrap();
    });
}

#[test]
fn updates_of_other_columns_never_hide_rows() {
    check_with_writers("scan_autocommit", |_, db, id| {
        db.execute_sql(&format!("UPDATE t SET n = n + 1 WHERE id = {id}")).unwrap();
    });
}

#[test]
fn a_deleted_and_reinserted_row_never_makes_two() {
    // The number of rows is 200 or 199 for each writer, never anything else.
    let (_tmp, db) = TempDb::new("scan_delete");
    setup(&db);
    let t = db.table_id("t").unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|s| {
        s.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                // Exactly one of the rows 0 and 199 is missing at any time after the first delete.
                for (gone, back) in [(0, 199), (199, 0)] {
                    let row = [back, back % 10, 0].map(Value::Int64);
                    let mut row = row.to_vec();
                    row.extend([Value::Text("x".into()), Value::Null]);
                    if db.get_row_i64(t, back).unwrap().is_none() {
                        db.insert_row_i64_strict(t, back, &row).unwrap();
                    }
                    db.delete_row_i64(t, gone).unwrap();
                }
            }
        });
        for _ in 0..20_000 {
            let n = db.execute_sql("SELECT COUNT(*) FROM t").unwrap().rows[0][0].clone();
            if !matches!(n, Value::Int64(199 | 200)) {
                stop.store(true, Ordering::Relaxed);
                panic!("{n:?} rows");
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
}

#[test]
fn foreign_keys_without_an_index_see_all_visible_rows() {
    let (_tmp, db) = TempDb::new("scan_fk");
    db.execute_sql("CREATE TABLE p (id BIGINT PRIMARY KEY, code BIGINT UNIQUE)").unwrap();
    db.execute_sql("CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p(id))").unwrap();
    db.execute_sql("CREATE TABLE e (id BIGINT PRIMARY KEY, code BIGINT REFERENCES p(code))")
        .unwrap();
    db.execute_sql("INSERT INTO p VALUES (1, 100)").unwrap();
    db.execute_sql("INSERT INTO c VALUES (10, 1)").unwrap();
    let mut other = Connection::new(db.clone());

    other.begin().unwrap();
    other.execute_sql("UPDATE c SET pid = NULL WHERE id = 10").unwrap();
    assert!(db.execute_sql("DELETE FROM p WHERE id = 1").is_err(), "child is still there");
    other.rollback().unwrap();

    db.execute_sql("INSERT INTO e VALUES (20, 100)").unwrap();
    other.begin().unwrap();
    other.execute_sql("UPDATE e SET code = NULL WHERE id = 20").unwrap();
    assert!(db.execute_sql("UPDATE p SET code = 101 WHERE id = 1").is_err(), "child uses the code");
    other.rollback().unwrap();
}
