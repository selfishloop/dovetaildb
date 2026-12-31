//! Queries that need only columns of an index are answered without the table, as long as the index holds
//! exactly what the snapshot sees. The answers must always be those of the table.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn open(name: &str) -> (std::path::PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_alone_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    (dir, db)
}

/// Queries, and the same ones over all rows of the table, where no index is used.
fn queries() -> Vec<[String; 2]> {
    let conditions = [
        ("a", "a BETWEEN 100 AND 180"),
        ("a", "a = 77"),
        ("a", "a > 4900 AND a % 3 = 1"),
        ("d", "d >= '2026-02-01' AND d < '2026-02-20'"),
        ("s", "s = 'k5'"),
        ("s", "s >= 'k1' AND s < 'k3'"),
        ("s", "s > 'y'"),
        ("c", "c = 'c7'"),
        ("at", "g = 3 AND at > '2026-01-05'"),
        ("n", "g = 4 AND n IS NULL"),
        ("n", "g = 4 AND n > 10"),
        ("at", "g = 2"),
        ("u", "u = '00000000-0000-0000-0000-000000000009'"),
        ("m", "m = 1.50"),
        ("e", "e = 'high'"),
        ("b", "f = 2.5"),
        ("s", "lower(s) = 'k7'"),
        ("a", "a = 78 AND n + 1 > 5"),
        ("d", "'2026-03-20' <= d"),
        ("d", "'2026-01-07' > d AND d <> '2026-01-03'"),
        ("a", "a > 100 AND a <= 140 AND a > 120 AND a < 139"),
        ("a", "a BETWEEN 180 AND 100"),
        ("a", "a > 4990 AND a < NULL::int"),
        ("a", "a >= 100 AND a < 180 AND s < 'k3'"),
        ("a", "a < 40 OR a = 45"),
        ("n", "g = 4 AND n <= 10"),
        ("n", "g = 4 AND n < 10 AND n >= 4 AND s > 'k5'"),
        ("n", "g > 4 AND n = 10"),
        ("at", "g = 2 AND at >= '2026-01-02' AND at < '2026-01-03'"),
        ("at", "g = 2 AND at::date = '2026-01-02'"),
    ];
    let mut all = vec![];
    for (column, condition) in conditions {
        for columns in ["count(*)".into(), format!("id, {column}"), format!("{column}, count(*), min(id), max(id)"), format!("{column}, id, g")] {
            let sql = |table: &str| {
                let group = if columns.contains("count(*),") { format!("GROUP BY {column}") } else { String::new() };
                let order = if columns == "count(*)" { "" } else { "ORDER BY 1, 2, 3" };
                let order = if columns.matches(',').count() == 1 { "ORDER BY 1, 2" } else { order };
                format!("SELECT {columns} FROM {table} t WHERE {condition} {group} {order}")
            };
            all.push([sql("t"), sql("(SELECT * FROM t OFFSET 0)")]);
        }
    }
    // Groups of the whole table, counted in an index.
    for (keys, more) in [
        ("d", ""),
        ("s", ", count(s), max(s)"),
        ("c", ""),
        ("g, n", ", count(n), min(n)"),
        ("n, g", ", max(g), any_value(n)"),
        ("g", ", sum(g), count(DISTINCT g)"),
        ("g", ", count(at)"),
        ("g", ", count(*) FILTER (WHERE g > 3)"),
        ("a", ""),
        ("u", ""),
        ("m", ""),
        ("e", ""),
        ("f, b", ""),
        ("lower(s)", ""),
    ] {
        let sql = |table: &str| format!("SELECT {keys}, count(*){more} FROM {table} t GROUP BY {keys} ORDER BY {keys}");
        all.push([sql("t"), sql("(SELECT * FROM t OFFSET 0)")]);
    }
    all
}

fn check(c: &mut Connection, when: &str) {
    for [sql, plain] in queries() {
        let (found, expected) = (c.execute_sql(&sql), c.execute_sql(&plain));
        let (found, expected) = (found.unwrap_or_else(|e| panic!("{sql}: {e}")).rows, expected.unwrap().rows);
        assert!(found == expected, "{when}: {sql}\n{:?}\n{:?}", &found[..found.len().min(5)], &expected[..expected.len().min(5)]);
    }
}

#[test]
fn the_same_answers_as_from_the_table() {
    let (dir, db) = open("same");
    let mut c = Connection::new(db.clone());
    c.execute_sql(
        "CREATE TYPE level AS ENUM ('low', 'high');
         CREATE TABLE t (id INT PRIMARY KEY, a INT, d DATE, s TEXT, c CHAR(5), g INT, at TIMESTAMPTZ, n BIGINT, u UUID, m NUMERIC(8, 2), e level, f REAL, b BOOL);
         INSERT INTO t SELECT g, g * 31 % 5003, date '2026-01-01' + g % 90, CASE WHEN g % 40 = 0 THEN repeat('z', 1500) || g % 3 ELSE 'k' || g % 100 END,
             'c' || g % 50, g % 7, timestamptz '2026-01-01' + g * interval '1 minute', CASE WHEN g % 3 = 0 THEN NULL ELSE g % 30 END,
             ('00000000-0000-0000-0000-' || lpad((g % 20)::text, 12, '0'))::uuid, (g % 9) * 0.5, CASE WHEN g % 100 = 0 THEN 'high' ELSE 'low' END::level, g % 5 + 0.5, g % 2 = 0
         FROM generate_series(1, 20000) g;
         CREATE INDEX ON t (a); CREATE INDEX ON t (d); CREATE INDEX ON t (s); CREATE INDEX ON t (c); CREATE INDEX ON t (g, at);
         CREATE INDEX ON t (g, n, s); CREATE INDEX ON t (u); CREATE INDEX ON t (m); CREATE INDEX ON t (e, a); CREATE INDEX ON t (f, b);
         CREATE INDEX ON t (lower(s)); CREATE INDEX ON t (a, (n + 1))",
    )
    .unwrap();
    check(&mut c, "at first");
    let mut old = Connection::new(db.clone());
    old.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM t").unwrap();
    let before: Vec<_> = queries().iter().map(|q| old.execute_sql(&q[0]).unwrap().rows).collect();
    let changes = "DELETE FROM t WHERE id % 13 = 0;
         UPDATE t SET a = a + 50, s = 'k' || a % 100, d = d + 3, n = CASE WHEN n IS NULL THEN 12 END, at = at + interval '1 hour' WHERE id % 5 = 0;
         INSERT INTO t (id, a, g, s) SELECT g, 77, 4, 'k5' FROM generate_series(30001, 30040) g";
    c.execute_sql("BEGIN").unwrap();
    c.execute_sql(changes).unwrap();
    check(&mut c, "own changes");
    check(&mut Connection::new(db.clone()), "changes of others that are not committed");
    c.execute_sql("ROLLBACK").unwrap();
    check(&mut c, "undone");
    c.execute_sql(changes).unwrap();
    check(&mut c, "committed");
    for (q, rows) in queries().iter().zip(&before) {
        assert!(old.execute_sql(&q[0]).unwrap().rows == *rows, "old snapshot: {}", q[0]);
    }
    old.execute_sql("COMMIT").unwrap();
    c.execute_sql("ALTER TABLE t ALTER COLUMN a TYPE BIGINT; ALTER TABLE t DROP COLUMN b; VACUUM").unwrap();
    for sql in ["SELECT a, id FROM t WHERE a = 77 ORDER BY 2", "SELECT count(*) FROM t WHERE a BETWEEN 5 AND 900"] {
        let plain = sql.replace("FROM t", "FROM (SELECT * FROM t OFFSET 0) t");
        assert!(c.execute_sql(sql).unwrap().rows == c.execute_sql(&plain).unwrap().rows, "{sql}");
    }
    drop((c, old, db));
    let _ = std::fs::remove_dir_all(dir);
}

/// An index on a single column has no keys for rows with NULL, but they are a group too.
#[test]
fn null_is_a_group_of_an_index() {
    let (dir, db) = open("null_group");
    let mut c = Connection::new(db.clone());
    for (ty, value) in [("TEXT", "'k' || g % 5"), ("NAME", "'k' || g % 5"), ("INT", "g % 5"), ("DATE", "date '2026-01-01' + g % 5"), ("NUMERIC", "g % 5 * 0.5")] {
        for index in ["CREATE UNIQUE INDEX ON t (k, id)", "CREATE INDEX ON t (k)", "CREATE INDEX ON t (k) INCLUDE (id)", "CREATE INDEX ON t (k DESC)"] {
            c.execute_sql(&format!("DROP TABLE IF EXISTS t; CREATE TABLE t (id INT PRIMARY KEY, k {ty}); {index}")).unwrap();
            let mut check = |change: &str| {
                c.execute_sql(change).unwrap();
                for more in ["", ", count(k), min(k), max(k)"] {
                    let sql = |table: &str| format!("SELECT k, count(*){more} FROM {table} t GROUP BY k ORDER BY k");
                    let (found, expected) = (c.execute_sql(&sql("t")).unwrap().rows, c.execute_sql(&sql("(SELECT * FROM t OFFSET 0)")).unwrap().rows);
                    assert_eq!(found, expected, "{ty}, {index}, {change}: {more}");
                }
            };
            check(&format!("INSERT INTO t SELECT g, {value} FROM generate_series(1, 3000) g"));
            check("INSERT INTO t VALUES (5000, NULL)");
            check("INSERT INTO t SELECT g, NULL FROM generate_series(6001, 7000) g");
            check("UPDATE t SET k = NULL WHERE id < 10");
            check("DELETE FROM t WHERE k IS NULL");
            check("REINDEX TABLE t");
            check("UPDATE t SET k = NULL");
        }
    }
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn totals_stay_the_same_while_others_move_values() {
    let (dir, db) = open("totals");
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, v INT NOT NULL, x TEXT); INSERT INTO t SELECT g, g, 'x' FROM generate_series(1, 2000) g; CREATE INDEX ON t (v)").unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for k in 0..2i64 {
            let (db, stop) = (&db, &stop);
            scope.spawn(move || {
                let mut c = Connection::new(db.clone());
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    // Exchanges the values of two rows, or undoes it. Each writer has rows of its own.
                    let (one, other) = (i * 37 % 900 + 1 + k * 1000, i * 37 % 900 + 50 + k * 1000);
                    let end = if i % 4 == 0 { "ROLLBACK" } else { "COMMIT" };
                    let moved = format!("UPDATE t SET v = (SELECT sum(b.v) FROM t b WHERE b.id IN ({one}, {other})) - v WHERE id IN ({one}, {other})");
                    c.execute_sql(&format!("BEGIN; {moved}; {end}")).unwrap();
                    if i % 50 == 0 {
                        std::thread::sleep(std::time::Duration::from_millis(3));
                    }
                    i += 1;
                }
            });
        }
        let mut c = Connection::new(db.clone());
        let expected = vec![vec![Value::Int64(1000), Value::Int64(1_500_500)]];
        for _ in 0..4000 {
            let rows = c.execute_sql("SELECT count(*), sum(v) FROM t WHERE v > 1000 AND v < 100000").unwrap().rows;
            if rows != expected {
                stop.store(true, Ordering::Relaxed);
                panic!("{rows:?}");
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}
