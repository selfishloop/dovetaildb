//! What `EXPLAIN` shows, and that `EXPLAIN ANALYZE` counts what the steps of a plan really did.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::Arc;

const PLAIN: &str = "ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF";

fn open(name: &str) -> (Database, PathBuf) {
    let dir = std::env::temp_dir().join(format!("dovetail_explain_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Database::open(dir.join("x.db"), DatabaseOptions::default()).unwrap();
    for sql in [
        "CREATE TABLE a (id INT PRIMARY KEY, n INT, s TEXT)",
        "CREATE TABLE b (id INT PRIMARY KEY, a_id INT, v INT)",
        "CREATE INDEX b_a ON b (a_id)",
        "INSERT INTO a SELECT i, i % 10, 's' || i FROM generate_series(1, 2000) i",
        "INSERT INTO b SELECT i, i % 500, i FROM generate_series(1, 5000) i",
    ] {
        db.execute_sql(sql).unwrap();
    }
    (db, dir)
}

fn lines(db: &Database, sql: &str) -> String {
    let rows = db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    let line = |row: Vec<Value>| match row.into_iter().next() {
        Some(Value::Text(line)) => line,
        other => panic!("{sql}: {other:?}"),
    };
    rows.into_iter().map(line).collect::<Vec<_>>().join("\n")
}

fn number(db: &Database, sql: &str) -> i64 {
    match db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows.remove(0).remove(0) {
        Value::Int64(n) => n,
        other => panic!("{sql}: {other:?}"),
    }
}

fn close(db: Database, dir: PathBuf) {
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn counts_the_rows_of_every_step() {
    let (db, dir) = open("rows");
    for (sql, expected) in [
        ("SELECT * FROM a WHERE n = 1", "Seq Scan on a (actual rows=200.00 loops=1)\n  Filter: (n = 1)\n  Rows Removed by Filter: 1800"),
        ("SELECT * FROM a WHERE id = 7 AND n = 1", "Index Scan using a_pkey on a (actual rows=0.00 loops=1)\n  Index Cond: (id = 7)\n  Filter: (n = 1)\n  Rows Removed by Filter: 1"),
        (
            "SELECT n, count(*) FROM a GROUP BY n HAVING n > 7",
            "HashAggregate (actual rows=2.00 loops=1)\n  Group Key: n\n  Filter: (n > 7)\n  Rows Removed by Filter: 8\n  ->  Seq Scan on a (actual rows=2000.00 loops=1)",
        ),
        (
            "SELECT n FROM a GROUP BY n HAVING count(*) > 200",
            "HashAggregate (actual rows=0.00 loops=1)\n  Group Key: n\n  Filter: (count(*) > 200)\n  Rows Removed by Filter: 10\n  ->  Seq Scan on a (actual rows=2000.00 loops=1)",
        ),
        ("SELECT * FROM generate_series(1, 10) g WHERE g > 3", "Function Scan on generate_series (actual rows=7.00 loops=1)\n  Filter: (generate_series > 3)\n  Rows Removed by Filter: 3"),
        (
            "SELECT * FROM a WHERE id < 5 AND (SELECT max(v) FROM b WHERE a_id = a.id) > 0",
            "SubPlan 1\n    ->  Aggregate (actual rows=1.00 loops=4)",
        ),
    ] {
        let found = lines(&db, &format!("EXPLAIN ({PLAIN}) {sql}"));
        assert!(found.contains(expected), "{sql}:\n{found}");
    }
    close(db, dir);
}

#[test]
fn a_change_is_done_once_and_counted_once() {
    let (db, dir) = open("changes");
    for (sql, expected) in [
        ("UPDATE a SET n = n + 1 WHERE id = 7", "Update on a (actual rows=0.00 loops=1)\n  ->  Index Scan using a_pkey on a (actual rows=1.00 loops=1)"),
        ("UPDATE a SET n = n + 1 WHERE s = 's7'", "Update on a (actual rows=0.00 loops=1)\n  ->  Seq Scan on a (actual rows=1.00 loops=1)\n        Filter: (s = 's7'::text)\n        Rows Removed by Filter: 1999"),
        ("UPDATE a SET n = n + 1 WHERE id = 7 RETURNING id", "Update on a (actual rows=1.00 loops=1)\n  ->  Index Scan using a_pkey on a (actual rows=1.00 loops=1)"),
        ("INSERT INTO a VALUES (5000, 1, 'new')", "Insert on a (actual rows=0.00 loops=1)\n  ->  Result (actual rows=1.00 loops=1)"),
        ("DELETE FROM a WHERE id > 1990 AND id < 5000", "Delete on a (actual rows=0.00 loops=1)\n  ->  Index Scan using a_pkey on a (actual rows=10.00 loops=1)"),
    ] {
        let found = lines(&db, &format!("EXPLAIN ({PLAIN}) {sql}"));
        assert!(found.contains(expected), "{sql}:\n{found}");
    }
    assert_eq!(number(&db, "SELECT n FROM a WHERE id = 7"), 10);
    assert_eq!(number(&db, "SELECT count(*) FROM a"), 1991);
    // Without ANALYZE nothing happens.
    lines(&db, "EXPLAIN DELETE FROM a");
    assert_eq!(number(&db, "SELECT count(*) FROM a"), 1991);
    assert_eq!(db.verify_integrity(false), ["ok"]);
    close(db, dir);
}

/// The sum of rows over all loops of the first step that reads a table.
fn rows_read(plan: &str) -> f64 {
    let line = plan.lines().find(|l| l.contains("Scan")).unwrap_or_else(|| panic!("{plan}"));
    let after = |word: &str| line.rsplit_once(word).unwrap().1.split([' ', ')']).next().unwrap().parse::<f64>().unwrap();
    after("rows=") * after("loops=")
}

#[test]
fn several_threads_count_together() {
    let (db, dir) = open("threads");
    db.execute_sql("CREATE TABLE big (id INT PRIMARY KEY, n INT, t TEXT)").unwrap();
    db.execute_sql("INSERT INTO big SELECT i, i % 100, 'x' || i FROM generate_series(1, 200000) i").unwrap();
    for (sql, rows) in [
        ("SELECT n, count(*) FROM big WHERE t LIKE '%7' GROUP BY n", 20000.0),
        ("SELECT count(*), sum(n) FROM big WHERE n < 50", 100000.0),
        ("SELECT * FROM big ORDER BY t LIMIT 5", 200000.0),
        ("UPDATE big SET n = 0 WHERE id > 150000", 50000.0),
    ] {
        let plan = lines(&db, &format!("EXPLAIN ({PLAIN}) {sql}"));
        // The number for one loop is rounded.
        assert!((rows_read(&plan) - rows).abs() < 1.0, "{sql}:\n{plan}");
    }
    close(db, dir);
}

#[test]
fn a_very_deep_statement_is_measured_too() {
    let (db, dir) = open("deep");
    let mut sql = "SELECT id FROM a WHERE n = 1".to_owned();
    for i in 0..60 {
        sql = format!("SELECT id FROM ({sql} OFFSET 0) q{i}");
    }
    let plan = lines(&db, &format!("EXPLAIN ({PLAIN}) {sql}"));
    assert!(!plan.contains("never executed"), "{plan}");
    assert_eq!(rows_read(plan.lines().rev().find(|l| l.contains("Seq Scan")).unwrap()), 200.0);
    close(db, dir);
}

#[test]
fn json_is_valid_and_has_the_same_numbers() {
    let (db, dir) = open("json");
    let sql = "SELECT n, count(*) FROM a JOIN b ON b.a_id = a.id WHERE s LIKE '%\"%' OR v > 10 GROUP BY n ORDER BY 2 LIMIT 3";
    let json = lines(&db, &format!("EXPLAIN (ANALYZE, FORMAT JSON) {sql}"));
    let ask = |path: &str| {
        let value = json.replace('\'', "''");
        db.execute_sql(&format!("SELECT ('{value}'::jsonb #>> '{path}')::numeric::int8")).unwrap().rows.remove(0).remove(0)
    };
    assert_eq!(ask("{0,Plan,Actual Rows}"), Value::Int64(3), "{json}");
    assert_eq!(ask("{0,Plan,Plans,0,Plans,0,Actual Rows}"), Value::Int64(10), "{json}");
    assert!(matches!(ask("{0,Execution Time}"), Value::Int64(_)), "{json}");
    let result = db.execute_sql(&format!("EXPLAIN (FORMAT JSON) {sql}")).unwrap();
    assert_eq!((result.rows.len(), result.types[0].to_string()), (1, "json".to_owned()));
    close(db, dir);
}

#[test]
fn measuring_ends_with_the_statement() {
    let (db, dir) = open("ends");
    let db = Arc::new(db);
    let mut c = Connection::new(db.clone());
    assert_eq!(c.execute_sql("EXPLAIN ANALYZE SELECT 1 / (n - n) FROM a").unwrap_err().sqlstate(), "22012");
    assert_eq!(c.execute_sql("EXPLAIN (ANALYZE, GENERIC_PLAN) SELECT 1").unwrap_err().sqlstate(), "22023");
    assert_eq!(c.execute_sql("SELECT count(*) FROM a").unwrap().rows, [[Value::Int64(2000)]]);
    assert_eq!(c.execute_sql("EXPLAIN ANALYZE SELECT * FROM a").unwrap().rows.len(), 3);
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}
