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

/// Where NULLs come first, the index on a nullable column has them too, so the table is not read.
#[test]
fn nulls_first_do_not_read_the_table() {
    let (dir, db) = open("nulls");
    let mut c = Connection::new(db.clone());
    c.execute_sql(
        "CREATE TABLE big (id INT PRIMARY KEY, n INT, m INT, s TEXT, u BIGINT UNIQUE);
         INSERT INTO big SELECT g, CASE WHEN g % 40000 <> 0 THEN g % 1000 END, NULL, CASE WHEN g % 50000 <> 0 THEN 's' || g END, CASE WHEN g % 60000 <> 0 THEN g END
         FROM generate_series(1, 120000) g;
         CREATE INDEX big_n ON big (n); CREATE INDEX big_s ON big (s); CREATE INDEX big_m ON big (m);
         INSERT INTO big VALUES (200000, NULL, NULL, NULL, NULL), (200001, NULL, 5, NULL, NULL); DELETE FROM big WHERE id = 40000;
         UPDATE big SET n = NULL, s = NULL, u = NULL WHERE id = 7; UPDATE big SET n = 1, s = 'x', u = 40000 WHERE id = 200000",
    )
    .unwrap();
    let check = |c: &mut Connection, when: &str| {
        for column in ["n", "s", "u"] {
            let mut run = |key: &str| {
                let sql = format!("SELECT id FROM big ORDER BY {key} DESC LIMIT 9");
                let mut best = std::time::Duration::MAX;
                let mut rows = vec![];
                for _ in 0..7 {
                    let start = std::time::Instant::now();
                    rows = c.execute_sql(&sql).unwrap().rows;
                    best = best.min(start.elapsed());
                }
                (rows, best)
            };
            let ((mut found, by_index), (mut expected, by_sorting)) = (run(column), run(&format!("(CASE WHEN id > 0 THEN {column} END)")));
            // NULL is in four rows, in any order.
            for rows in [&mut found, &mut expected] {
                rows[..4].sort_by_key(|row| format!("{row:?}"));
            }
            assert!(found.len() == 9 && found[..4] == expected[..4], "{when}, {column}: {found:?} {expected:?}");
            assert!(by_index * 5 < by_sorting, "{when}, {column}: {by_index:?} against {by_sorting:?}");
        }
        // Nearly all rows have NULL there.
        let mut best = std::time::Duration::MAX;
        for _ in 0..7 {
            let start = std::time::Instant::now();
            let rows = c.execute_sql("SELECT id, m FROM big WHERE id % 7 > 0 ORDER BY m DESC LIMIT 30 OFFSET 20").unwrap().rows;
            best = best.min(start.elapsed());
            let keys: std::collections::BTreeSet<_> = rows.iter().map(|row| format!("{:?}", row[0])).collect();
            assert!(keys.len() == 30 && rows.iter().all(|row| row[1] == Value::Null), "{when}: {rows:?}");
        }
        let start = std::time::Instant::now();
        c.execute_sql("SELECT id FROM big ORDER BY (CASE WHEN id > 0 THEN m END) DESC LIMIT 30").unwrap();
        assert!(best * 5 < start.elapsed(), "{when}: {best:?}");
        assert_eq!(c.execute_sql("SELECT id FROM big ORDER BY m LIMIT 1").unwrap().rows, [[Value::Int64(200001)]]);
        assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows, [[Value::Text("ok".into())]]);
    };
    check(&mut c, "built");
    // Rows that got a value are still NULL for an older snapshot, each once.
    let mut old = Connection::new(db.clone());
    old.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM big").unwrap();
    c.execute_sql("UPDATE big SET m = id WHERE id % 3 > 0; DELETE FROM big WHERE id % 30 = 0").unwrap();
    for (c, when) in [(&mut old, "before"), (&mut c, "after")] {
        let rows = c.execute_sql("SELECT id, m FROM big ORDER BY m DESC LIMIT 1700").unwrap().rows;
        let mut keys: Vec<i64> = rows.iter().map(|row| if let Value::Int64(key) = row[0] { key } else { 0 }).collect();
        keys.sort_unstable();
        keys.dedup();
        assert!(keys.len() == 1700 && rows.iter().all(|row| row[1] == Value::Null), "{when}: {}", keys.len());
        assert!(when == "before" || keys.iter().all(|key| key % 3 == 0 && key % 30 != 0));
    }
    old.execute_sql("ROLLBACK; BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM big WHERE id < 5").unwrap();
    // An index that is built again has no marks for the rows as they were, but an older snapshot finds them.
    c.execute_sql("UPDATE big SET m = 1 WHERE m IS NULL").unwrap();
    c.execute_sql("REINDEX INDEX big_m").unwrap();
    let rows = old.execute_sql("SELECT id, m FROM big ORDER BY m DESC LIMIT 1700").unwrap().rows;
    assert!(rows.len() == 1700 && rows.iter().all(|row| row[1] == Value::Null));
    // Marks come back with rows that are NULL again after a rollback.
    c.execute_sql("BEGIN; UPDATE big SET m = NULL WHERE id = 77; ROLLBACK; UPDATE big SET m = NULL WHERE id = 78").unwrap();
    assert_eq!(c.execute_sql("SELECT id FROM big ORDER BY m DESC LIMIT 1").unwrap().rows, [[Value::Int64(78)]]);
    old.execute_sql("ROLLBACK").unwrap();
    c.execute_sql("UPDATE big SET m = NULL WHERE id <> 200001").unwrap();
    drop(old);
    drop((c, db));
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    check(&mut c, "opened again");
    assert!(c.execute_sql("INSERT INTO big (id, u) VALUES (300000, 5)").is_err());
    c.execute_sql("INSERT INTO big (id) VALUES (300000), (300001); DELETE FROM big WHERE id = 300000").unwrap();
    assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows, [[Value::Text("ok".into())]]);
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}

/// Neither the old nor the new row has a key, but only the new one belongs to the index.
#[test]
fn a_row_with_null_that_comes_into_a_partial_index_is_marked() {
    let (dir, db) = open("partial");
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE p (id INT PRIMARY KEY, open BOOL, n INT, s TEXT)").unwrap();
    c.execute_sql("INSERT INTO p SELECT g, false, NULL, NULL FROM generate_series(1, 2000) g").unwrap();
    c.execute_sql("CREATE INDEX p_n ON p (n) WHERE open; CREATE UNIQUE INDEX p_s ON p (s) WHERE open").unwrap();
    for sql in ["UPDATE p SET open = true WHERE id = 700", "BEGIN; UPDATE p SET open = true WHERE id > 1900; COMMIT", "BEGIN; UPDATE p SET open = true WHERE id = 5; ROLLBACK"] {
        c.execute_sql(sql).unwrap();
        assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows, [[Value::Text("ok".into())]], "{sql}");
    }
    drop((c, db));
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
