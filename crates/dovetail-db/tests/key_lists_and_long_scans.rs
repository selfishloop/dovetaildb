//! `id IN (...)` looks the keys up, and a long scan lets other threads change the tree in between.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

struct Files(PathBuf);
impl Files {
    fn new(name: &str) -> Self {
        let files = Self(std::env::temp_dir().join(format!("dovetail_{name}_{}.dtdb", std::process::id())));
        files.remove();
        files
    }
    fn remove(&self) {
        for suffix in ["", ".dtwal", ".dtdwb", ".dtspill", ".lock"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", self.0.display()));
        }
    }
}
impl Drop for Files {
    fn drop(&mut self) {
        self.remove();
    }
}

fn fill(db: &Database, rows: i64) {
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT, s TEXT)").unwrap();
    for from in (0..rows).step_by(5000) {
        let values: Vec<String> = (from..(from + 5000).min(rows)).map(|i| format!("({},{i},'row {i}')", i * 2)).collect();
        db.execute_sql(&format!("INSERT INTO t VALUES {}", values.join(","))).unwrap();
    }
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int64(n) => *n,
        // The type of the sum of BIGINT values
        Value::Decimal(n) => n.to_string().parse().unwrap(),
        v => panic!("{v:?}"),
    }
}

#[test]
fn key_lists_give_the_same_rows_as_a_scan() {
    let files = Files::new("key_list");
    let db = Arc::new(Database::open(&files.0, DatabaseOptions::default()).unwrap());
    fill(&db, 1000);
    // `id + 0` is not recognized as the key and is therefore checked on every row.
    for list in ["(4)", "(1998, 4, 4, 3, 0)", "(-5, 5000)", "(4, NULL, 6)", "(4, 2 + 4)", "(9223372036854775807, 8)"] {
        for rest in ["", " AND n > 2", " AND n < 0", " OR n = 500"] {
            for select in ["SELECT * FROM t", "SELECT COUNT(*), SUM(n), MIN(id) FROM t", "SELECT s, COUNT(*) FROM t x", "SELECT DISTINCT n FROM t"] {
                let group = if select.contains("s, COUNT") { " GROUP BY s ORDER BY s" } else if select.contains("COUNT") { "" } else { " ORDER BY n" };
                let run = |key: &str| db.execute_sql(&format!("{select} WHERE {key} IN {list}{rest}{group}")).unwrap().rows;
                assert_eq!(run("id"), run("id + 0"), "{select} {list} {rest}");
            }
        }
        let run = |key: &str| db.execute_sql(&format!("SELECT COUNT(*) FROM t WHERE {key} NOT IN {list}")).unwrap().rows;
        assert_eq!(run("id"), run("id + 0"));
    }
    assert_eq!(db.execute_sql("UPDATE t SET n = -1 WHERE id IN (2, 1000, 3)").unwrap().rows_affected, 2);
    assert_eq!(db.execute_sql("DELETE FROM t WHERE id IN (6, 1600, 7) AND n <> 3").unwrap().rows_affected, 1);
    let rows = db.execute_sql("SELECT COUNT(*), SUM(CASE WHEN n = -1 THEN 1 ELSE 0 END) FROM t").unwrap().rows;
    assert_eq!(rows, [[Value::Int64(999), Value::Int64(2)]]);
    let r = db.execute_sql_params("SELECT id FROM t WHERE id IN ($1, $2)", &[Value::Int64(10), Value::Int64(12)]);
    assert_eq!(r.unwrap().rows.len(), 2);
}

#[test]
fn a_transaction_finds_old_versions_and_own_changes_by_key_list() {
    let files = Files::new("key_list_txn");
    let db = Arc::new(Database::open(&files.0, DatabaseOptions::default()).unwrap());
    fill(&db, 100);
    let sum = "SELECT SUM(n), COUNT(*) FROM t WHERE id IN (2, 4, 6)";
    let mut old = Connection::new(db.clone());
    old.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    let before = old.execute_sql(sum).unwrap().rows;
    let mut c = Connection::new(db.clone());
    c.execute_sql("BEGIN").unwrap();
    c.execute_sql("UPDATE t SET n = 100 WHERE id = 2").unwrap();
    c.execute_sql("DELETE FROM t WHERE id = 6").unwrap();
    let rows = c.execute_sql(sum).unwrap().rows;
    assert_eq!((int(&rows[0][0]), int(&rows[0][1])), (102, 2));
    c.execute_sql("COMMIT").unwrap();
    assert_eq!(old.execute_sql(sum).unwrap().rows, before);
    old.execute_sql("COMMIT").unwrap();
}

/// Splits and removals of pages between two parts of a scan must not lose or repeat a row.
#[test]
fn scans_see_every_row_once_while_pages_split() {
    let files = Files::new("scan_split");
    let db = Arc::new(Database::open(&files.0, DatabaseOptions::default()).unwrap());
    const ROWS: i64 = 100_000;
    fill(&db, ROWS);
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for w in 0..3i64 {
            let (db, stop) = (&db, &stop);
            scope.spawn(move || {
                // Odd keys everywhere, so that pages split in front of and behind the scans.
                let mut i = w;
                while !stop.load(Ordering::Relaxed) {
                    let id = i.wrapping_mul(7919).rem_euclid(ROWS) / 3 * 3 + w;
                    let text = "x".repeat(200);
                    db.execute_sql(&format!("INSERT INTO t VALUES ({}, -1, '{text}') ON CONFLICT DO NOTHING", id * 2 + 1)).unwrap();
                    i += 3;
                }
            });
        }
        let expected = ROWS * (ROWS - 1) / 2;
        for i in 0..60 {
            let rows = db.execute_sql("SELECT COUNT(*), SUM(n) FROM t WHERE n >= 0").unwrap().rows;
            assert_eq!((int(&rows[0][0]), int(&rows[0][1])), (ROWS, expected));
            if i % 10 == 0 {
                let rows = db.execute_sql("SELECT id FROM t").unwrap().rows;
                assert!(rows.windows(2).all(|w| int(&w[0][0]) < int(&w[1][0])));
                assert_eq!(rows.iter().filter(|r| int(&r[0]) % 2 == 0).count() as i64, ROWS);
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(db.execute_sql("PRAGMA integrity_check").unwrap().rows, [[Value::Text("ok".into())]]);
}
