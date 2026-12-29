//! `ORDER BY … LIMIT` in the order of an index gives the same rows as sorting the whole table, also for
//! snapshots that do not see what the index holds by now.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const ROWS: i64 = 12_000;

fn open(name: &str) -> (std::path::PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_order_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    // `n` is NULL in some rows, `f` has few values and `rare` is almost always NULL.
    db.execute_sql(&format!(
        "CREATE TABLE t (id INT PRIMARY KEY, a INT NOT NULL, n INT, s TEXT, d DOUBLE PRECISION, f INT, rare INT, c CHAR(8), at TIMESTAMP);
         INSERT INTO t SELECT g, g * 7919 % 100003, CASE WHEN g % 50 = 0 THEN NULL ELSE g * 31 % 5003 END,
             repeat('x', CASE WHEN g % 9 = 0 THEN 3000 ELSE 1 END) || (g * 13 % 7001), (g * 17 % 9001 - 4000) / 8.0, g % 3,
             CASE WHEN g % 3000 = 7 THEN g END, 'c' || g % 977, timestamp '2026-01-01' + g * 37 % 40009 * interval '1 minute'
         FROM generate_series(1, {ROWS}) g;
         CREATE INDEX t_a ON t (a); CREATE INDEX t_n ON t (n); CREATE INDEX t_s ON t (s); CREATE INDEX t_d ON t (d);
         CREATE INDEX t_f ON t (f, at); CREATE INDEX t_rare ON t (rare); CREATE INDEX t_c ON t (c); CREATE INDEX t_at ON t (at DESC)"
    ))
    .unwrap();
    (dir, db)
}

/// Each query, and the same without the help of an index: `+ 0` is not a column.
fn queries() -> Vec<(String, String)> {
    let mut all = vec![];
    for column in ["a", "n", "s", "d", "f", "rare", "c", "at"] {
        for end in ["", " DESC", " NULLS FIRST", " DESC NULLS LAST"] {
            for filter in ["", "WHERE id % 3 = 1", "WHERE f = 1", "WHERE a > 50000", "WHERE n < 100 AND n > 7", "WHERE a BETWEEN 10 AND 20", "WHERE id > 11990 AND id < 0"] {
                for limit in ["LIMIT 1", "LIMIT 25 OFFSET 40", "LIMIT 170"] {
                    let sql = |key: &str| format!("SELECT id, {column}, f FROM t {filter} ORDER BY {key}{end}, id DESC {limit}");
                    all.push((sql(column), sql(&format!("(CASE WHEN id > 0 THEN {column} END)"))));
                }
            }
        }
    }
    all
}

fn check(c: &mut Connection, when: &str) {
    for (sql, plain) in queries() {
        let (found, expected) = (c.execute_sql(&sql).unwrap().rows, c.execute_sql(&plain).unwrap().rows);
        assert!(found == expected, "{when}: {sql}\n{:?}\n{:?}", found.iter().map(|r| &r[0]).collect::<Vec<_>>(), expected.iter().map(|r| &r[0]).collect::<Vec<_>>());
    }
}

#[test]
fn the_same_rows_as_without_an_index() {
    let (dir, db) = open("same");
    let mut c = Connection::new(db.clone());
    let plan = format!("{:?}", c.execute_sql("EXPLAIN SELECT id FROM t ORDER BY a LIMIT 5").unwrap().rows);
    assert!(plan.contains("Index for Few Rows: t_a"), "{plan}");
    check(&mut c, "at first");
    let mut old = Connection::new(db.clone());
    old.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM t").unwrap();
    let before: Vec<_> = queries().iter().map(|q| old.execute_sql(&q.0).unwrap().rows).collect();
    // The first rows of every order go, change and come.
    c.execute_sql(
        "DELETE FROM t WHERE id IN (SELECT id FROM t ORDER BY a LIMIT 300); DELETE FROM t WHERE id % 11 = 0;
         UPDATE t SET a = 100003 - a, n = CASE WHEN n % 2 = 0 THEN NULL ELSE n + 1 END, s = 'y' || s, d = -d, f = 2 - f WHERE id % 7 = 0;
         INSERT INTO t SELECT g, -g, -g, '', '-Infinity', 1, g, '', timestamp '2020-01-01' FROM generate_series(50001, 50050) g",
    )
    .unwrap();
    check(&mut c, "after changes");
    for (q, rows) in queries().iter().zip(&before) {
        assert!(old.execute_sql(&q.0).unwrap().rows == *rows, "old snapshot: {}", q.0);
    }
    // Own changes that are not committed.
    c.execute_sql("BEGIN; UPDATE t SET a = a - 200000, at = at + interval '1 year' WHERE id % 13 = 0; DELETE FROM t WHERE id % 17 = 0").unwrap();
    check(&mut c, "in a transaction");
    c.execute_sql("ROLLBACK").unwrap();
    check(&mut c, "after it was undone");
    drop((c, old, db));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_moving_row_is_never_missing_or_there_twice() {
    let (dir, db) = open("moving");
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        // Exchanges the first rows with some of the last ones, so that there are always as many small values.
        scope.spawn(|| {
            let mut c = Connection::new(db.clone());
            c.execute_sql("UPDATE t SET a = id + 1000; UPDATE t SET a = id WHERE id <= 30").unwrap();
            let mut i = 0;
            while !stop.load(Ordering::Relaxed) {
                let (one, other) = (i % 30 + 1, ROWS - i % 30);
                c.execute_sql(&format!("BEGIN; UPDATE t SET a = {} WHERE id = {one}; UPDATE t SET a = {one} WHERE id = {other}; COMMIT", other + 1000)).unwrap();
                c.execute_sql(&format!("BEGIN; UPDATE t SET a = {} WHERE id = {other}; UPDATE t SET a = {one} WHERE id = {one}; COMMIT", other + 1000)).unwrap();
                i += 1;
            }
        });
        let mut c = Connection::new(db.clone());
        while c.execute_sql("SELECT a FROM t WHERE id = 30").unwrap().rows[0][0] != Value::Int64(30) {
            std::thread::yield_now();
        }
        let expected: Vec<Value> = (1..=30).map(Value::Int64).collect();
        for i in 0..3000 {
            let end = if i % 2 == 0 { "ORDER BY a LIMIT 30" } else { "WHERE a > 0 ORDER BY a LIMIT 30" };
            let rows = c.execute_sql(&format!("SELECT a FROM t {end}")).unwrap().rows;
            let found: Vec<Value> = rows.into_iter().map(|mut r| r.remove(0)).collect();
            if found != expected {
                stop.store(true, Ordering::Relaxed);
                panic!("{found:?}");
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}
