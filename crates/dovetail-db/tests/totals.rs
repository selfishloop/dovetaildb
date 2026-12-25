//! Totals of integer columns are added up without building rows. The results must be the same as those
//! of the ordinary way, which a query takes if its calls have a filter.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(name: &str) -> (Dir, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_totals_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    (Dir(dir), db)
}

const COLUMNS: [&str; 4] = ["id", "s", "i", "b"];

/// Asks for all totals of the rows with a condition, in both ways.
fn check(c: &mut Connection, condition: &str, params: &[Value]) -> Vec<Value> {
    let list = |filter: &str| {
        let one = |c: &&str| ["count", "sum", "avg", "min", "max"].map(|f| format!("{f}({c}){filter}")).join(", ");
        COLUMNS.iter().map(one).collect::<Vec<_>>().join(", ")
    };
    // True for all rows, which only reading them shows. The condition is also written in a way that is
    // not a comparison of a column.
    let filter = " FILTER (WHERE length(coalesce(note, 'x')) > 0)";
    let quick = format!("SELECT count(*), {} FROM t {condition}", list(""));
    let slow_condition = condition.replacen("WHERE ", "WHERE length(coalesce(note, 'x')) > 0 AND (", 1) + if condition.is_empty() { "" } else { ")" };
    let slow = format!("SELECT count(*){filter}, {} FROM t {slow_condition}", list(filter));
    let quick = c.execute_sql_params(&quick, params).unwrap().rows;
    let slow = c.execute_sql_params(&slow, params).unwrap().rows;
    assert_eq!(quick, slow, "{condition} {params:?}");
    assert_eq!(quick.len(), 1);
    // Only the number of rows, for which nothing is read from them.
    let sql = format!("SELECT count(*) FROM t {condition}");
    assert_eq!(c.execute_sql_params(&sql, params).unwrap().rows[0][0], quick[0][0], "{condition}");
    quick.into_iter().next().unwrap().to_vec()
}

fn check_all(c: &mut Connection) {
    for condition in [
        "",
        "WHERE i > 100",
        "WHERE 100 > i",
        "WHERE i >= -5 AND i < 700 AND s <> 3",
        "WHERE b = 9000000000",
        "WHERE b <= 7 AND id > 40",
        "WHERE id BETWEEN 100 AND 900",
        "WHERE id > 100 AND id < 50",
        "WHERE id = 77",
        "WHERE i > NULL",
        "WHERE i > 100 OR s = 1",
        "WHERE i > s",
        "WHERE i > 100.5",
        "WHERE note = 'n5' AND i > 0",
        "WHERE id < -1",
    ] {
        check(c, condition, &[]);
    }
    for value in [Value::Int64(100), Value::Int64(i64::MIN), Value::Int64(i64::MAX), Value::Null] {
        for condition in ["WHERE b < $1", "WHERE $1 <= b", "WHERE id >= $1", "WHERE id < $1 AND b <> $1"] {
            check(c, condition, std::slice::from_ref(&value));
        }
    }
}

fn fill(c: &mut Connection, rows: usize) {
    c.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, s SMALLINT, note TEXT, i INT, b BIGINT)").unwrap();
    // Numbers of all sizes and NULLs. The sum of `b` is larger than a BIGINT.
    let sql = format!(
        "INSERT INTO t SELECT g, CASE WHEN g % 7 <> 0 THEN g % 9 - 4 END, 'n' || g, CASE WHEN g % 5 <> 0 THEN g % 3000 * 700 - 90000 END, \
         CASE g % 4 WHEN 0 THEN 9000000000000000000 WHEN 1 THEN g WHEN 2 THEN 9000000000 END FROM generate_series(1, {rows}) g"
    );
    c.execute_sql(&sql).unwrap();
}

#[test]
fn small_and_empty_tables() {
    let (_dir, db) = open("small");
    let mut c = Connection::new(db);
    fill(&mut c, 2000);
    check_all(&mut c);
    let all = check(&mut c, "", &[]);
    assert_eq!(all[0], Value::Int64(2000));
    assert_eq!(all[2], Value::Decimal("2001000".parse_decimal()));
    // Rows that got a column later.
    c.execute_sql("ALTER TABLE t ADD COLUMN later INT DEFAULT 5").unwrap();
    c.execute_sql("ALTER TABLE t ADD COLUMN none INT").unwrap();
    c.execute_sql("INSERT INTO t (id, later) VALUES (5000, 6)").unwrap();
    let rows = c.execute_sql("SELECT sum(later), count(none), max(none), count(later) FROM t").unwrap().rows;
    assert_eq!(rows[0].to_vec(), [Value::Int64(10_006), Value::Int64(0), Value::Null, Value::Int64(2001)]);
    c.execute_sql("ALTER TABLE t DROP COLUMN s").unwrap();
    c.execute_sql("ALTER TABLE t ADD COLUMN s SMALLINT").unwrap();
    check_all(&mut c);
    c.execute_sql("DELETE FROM t").unwrap();
    check_all(&mut c);
    let all = check(&mut c, "", &[]);
    assert_eq!(all[..3], [Value::Int64(0), Value::Int64(0), Value::Null]);
}

trait ParseDecimal {
    fn parse_decimal(&self) -> dovetail_common::Decimal;
}

impl ParseDecimal for str {
    fn parse_decimal(&self) -> dovetail_common::Decimal {
        dovetail_common::Decimal::parse_str(self).unwrap()
    }
}

/// So many rows that several threads read them.
#[test]
fn snapshots_and_own_changes() {
    let (_dir, db) = open("large");
    let (mut c, mut old) = (Connection::new(db.clone()), Connection::new(db));
    fill(&mut c, 120_000);
    check_all(&mut c);
    old.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    let before = check(&mut old, "", &[]);
    let part = check(&mut old, "WHERE i > 100 AND id > 1000", &[]);

    c.execute_sql("BEGIN").unwrap();
    c.execute_sql("UPDATE t SET i = i + 1000000, s = NULL WHERE id % 3 = 0").unwrap();
    c.execute_sql("DELETE FROM t WHERE id % 10 = 1").unwrap();
    c.execute_sql("INSERT INTO t VALUES (200000, 1, 'new', 1, 1)").unwrap();
    check_all(&mut c);
    let own = check(&mut c, "", &[]);
    assert_eq!(own[0], Value::Int64(108_001));
    // Nobody else sees it, neither before the commit nor in an old snapshot.
    assert_eq!(check(&mut old, "", &[]), before);
    c.execute_sql("COMMIT").unwrap();
    assert_eq!(check(&mut old, "", &[]), before);
    assert_eq!(check(&mut old, "WHERE i > 100 AND id > 1000", &[]), part);
    check_all(&mut old);
    old.execute_sql("COMMIT").unwrap();
    assert_eq!(check(&mut old, "", &[]), own);

    // The query sees the table as it was before the statement.
    let rows = c.execute_sql("WITH gone AS (DELETE FROM t WHERE id <= 1000 RETURNING id) SELECT count(*), max(id) FROM t").unwrap().rows;
    assert_eq!(rows[0].to_vec(), [Value::Int64(108_001), Value::Int64(200_000)]);
    let sql = "WITH gone AS (DELETE FROM t WHERE id BETWEEN 1002 AND 1010 RETURNING id) SELECT count(*), (SELECT count(*) FROM t) FROM gone";
    let count = c.execute_sql("SELECT count(*) FROM t").unwrap().rows[0][0].clone();
    assert_eq!(c.execute_sql(sql).unwrap().rows[0].to_vec(), [Value::Int64(9), count]);
    check_all(&mut c);
}

/// Ends the writers, also if the test fails.
struct Stop<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A sum that is always the same, while others move parts of it from row to row.
#[test]
fn next_to_writers() {
    let (_dir, db) = open("writers");
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, i INT)").unwrap();
    c.execute_sql("INSERT INTO t SELECT g, 100 FROM generate_series(1, 60000) g").unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|scope| {
        for w in 0..2i64 {
            let (db, stop) = (db.clone(), &stop);
            scope.spawn(move || {
                let mut c = Connection::new(db);
                let mut n = w;
                while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                    n += 2;
                    let (from, to) = (n * 7919 % 30000 * 2 + w + 1, n * 104729 % 30000 * 2 + w + 1);
                    c.execute_sql("BEGIN").unwrap();
                    c.execute_sql(&format!("UPDATE t SET i = i - 7 WHERE id = {from}")).unwrap();
                    c.execute_sql(&format!("UPDATE t SET i = i + 7 WHERE id = {to}")).unwrap();
                    c.execute_sql("COMMIT").unwrap();
                }
            });
        }
        let _stop = Stop(&stop);
        for _ in 0..300 {
            let rows = c.execute_sql("SELECT count(*), sum(i), count(i) FROM t").unwrap().rows;
            assert_eq!(rows[0].to_vec(), [Value::Int64(60_000), Value::Int64(6_000_000), Value::Int64(60_000)]);
        }
    });
}
