//! Rows of an INSERT that are written and checked many at a time. The result must be the same as for one
//! after the other.

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dovetail_together_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(dir: &Path) -> Arc<Database> {
    Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap())
}

fn numbers(c: &mut Connection, sql: &str) -> Vec<i64> {
    let rows = c.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    let number = |v| match v {
        Value::Int64(n) => n,
        other => panic!("{sql}: {other:?}"),
    };
    rows.into_iter().flatten().map(number).collect()
}

fn fails(c: &mut Connection, sql: &str, code: &str, part: &str) {
    let error = c.execute_sql(sql).expect_err(sql);
    let detail = match &error {
        DovetailError::Violation(v) => &v.detail[..],
        _ => "",
    };
    let text = format!("{error} {detail}");
    assert!(error.sqlstate() == code && text.contains(part), "{sql}: {} {text}", error.sqlstate());
}

fn check(c: &mut Connection) {
    assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows, vec![vec![Value::Text("ok".into())]]);
}

#[test]
fn many_rows_are_the_same_as_single_ones() {
    let dir = folder("rows");
    let db = open(&dir);
    let mut c = Connection::new(db.clone());
    c.execute_sql(
        "CREATE TABLE t (id INT PRIMARY KEY, v INT, s TEXT, x INT NOT NULL CHECK (x < 90000), y INT GENERATED ALWAYS AS (x * 2) STORED);
         CREATE INDEX t_v ON t (v); CREATE INDEX t_s ON t (s, v); CREATE INDEX t_part ON t (x) WHERE v IS NULL;
         CREATE TABLE plain (v INT, s TEXT)",
    )
    .unwrap();
    // Ascending, with long rows between, then in between of others, descending, and without a key.
    let row = "CASE WHEN g % 7 = 0 THEN NULL ELSE g * 31 % 101 END, CASE WHEN g % 900 = 0 THEN repeat('long ', 3000) || g ELSE 's' || g % 50 END, g % 1000";
    c.execute_sql(&format!("INSERT INTO t (id, v, s, x) SELECT g * 2, {row} FROM generate_series(1, 5000) g")).unwrap();
    c.execute_sql(&format!("INSERT INTO t (id, v, s, x) SELECT g * 2 + 1, {row} FROM generate_series(1, 6000) g")).unwrap();
    c.execute_sql(&format!("INSERT INTO t (id, v, s, x) SELECT -g, {row} FROM generate_series(1, 1000) g")).unwrap();
    c.execute_sql("INSERT INTO plain SELECT v, s FROM t").unwrap();
    assert_eq!(numbers(&mut c, "SELECT count(*), count(v), sum(x), sum(y) FROM t"), [12000, 10287, 5994000, 2 * 5994000]);
    assert_eq!(numbers(&mut c, "SELECT count(*), count(v) FROM plain"), [12000, 10287]);
    let by_index = numbers(&mut c, "SELECT count(*), sum(id) FROM t WHERE v = 31");
    assert_eq!(by_index, numbers(&mut c, "SELECT count(*), sum(id) FROM t WHERE v + 0 = 31"));
    assert_eq!(numbers(&mut c, "SELECT count(*) FROM t WHERE v IS NULL AND x = 7"), numbers(&mut c, "SELECT count(*) FROM t WHERE v IS NULL AND x + 0 = 7"));
    check(&mut c);

    // The first wrong row is the one that is reported, and nothing of the statement stays.
    let from = |low: i64, values: &str| format!("INSERT INTO t (id, v, s, x) SELECT {values} FROM generate_series({low}, {low} + 999) g");
    c.execute_sql("INSERT INTO t (id, v, s, x) VALUES (20500, 1, 'here', 1)").unwrap();
    fails(&mut c, &from(20100, "g, 1, 'a', CASE g WHEN 20700 THEN NULL ELSE 1 END"), "23505", "(id)=(20500)");
    fails(&mut c, &from(20100, "g, 1, 'a', CASE g WHEN 20300 THEN NULL ELSE 1 END"), "23502", "\"x\"");
    fails(&mut c, &from(20100, "g, 1, 'a', CASE g WHEN 20300 THEN 90000 ELSE 1 END"), "23514", "t_x_check");
    fails(&mut c, &from(20100, "g, 1, 'a', 1 / (g - 20900)"), "23505", "(id)=(20500)");
    fails(&mut c, &from(20100, "g, 1, 'a', 1 / (g - 20400)"), "22012", "division");
    fails(&mut c, &from(30100, "30100 + g % 600, 1, 'a', 1"), "23505", "already exists");
    assert_eq!(numbers(&mut c, "SELECT count(*), count(*) FILTER (WHERE id > 13000) FROM t"), [12001, 1]);
    check(&mut c);

    // In a transaction that is undone in part.
    c.execute_sql(&format!("BEGIN; {}; SAVEPOINT a; {}", from(30001, "g, 5, 'b', 1"), from(31001, "g, 5, 'b', 1"))).unwrap();
    assert_eq!(numbers(&mut c, "SELECT count(*) FROM t WHERE s = 'b'"), [2000]);
    let mut other = Connection::new(db.clone());
    assert_eq!(numbers(&mut other, "SELECT count(*) FROM t WHERE s = 'b'"), [0]);
    c.execute_sql(&format!("ROLLBACK TO a; {}; COMMIT", from(31501, "g, 5, 'b', 1"))).unwrap();
    assert_eq!(numbers(&mut other, "SELECT count(*), min(id), max(id) FROM t WHERE s = 'b'"), [2000, 30001, 32500]);
    check(&mut c);
    drop((c, other, db));
    let mut c = Connection::new(open(&dir));
    assert_eq!(numbers(&mut c, "SELECT count(*), count(*) FILTER (WHERE s = 'b') FROM t"), [14001, 2000]);
    check(&mut c);
    drop(c);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn others_may_have_a_row_or_its_key() {
    let dir = folder("others");
    let db = open(&dir);
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    a.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, v INT); CREATE INDEX ON t (v)").unwrap();
    a.execute_sql("BEGIN; INSERT INTO t VALUES (700, 0)").unwrap();
    b.execute_sql("SET lock_timeout = '50ms'").unwrap();
    fails(&mut b, "INSERT INTO t SELECT g, 1 FROM generate_series(1, 1000) g", "55P03", "lock");
    a.execute_sql("ROLLBACK").unwrap();
    b.execute_sql("INSERT INTO t SELECT g, 1 FROM generate_series(1, 1000) g").unwrap();
    // Several at once, each with its own keys.
    std::thread::scope(|scope| {
        for k in 0..4i64 {
            let db = &db;
            scope.spawn(move || {
                let mut c = Connection::new(db.clone());
                for round in 0..20 {
                    let low = 10_000 + round * 4000 + k * 1000;
                    c.execute_sql(&format!("INSERT INTO t SELECT g, {k} FROM generate_series({low}, {low} + 999) g")).unwrap();
                }
            });
        }
    });
    assert_eq!(numbers(&mut a, "SELECT v, count(*) FROM t GROUP BY v ORDER BY v"), [0, 20000, 1, 21000, 2, 20000, 3, 20000]);
    check(&mut a);
    drop((a, b, db));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn references_are_checked_together() {
    let dir = folder("references");
    let db = open(&dir);
    let mut c = Connection::new(db.clone());
    c.execute_sql(
        "CREATE TABLE p (id INT PRIMARY KEY, u INT UNIQUE); INSERT INTO p SELECT g, g + 100000 FROM generate_series(1, 9000) g;
         CREATE TABLE k (id INT PRIMARY KEY, a INT REFERENCES p, b BIGINT CONSTRAINT k_b REFERENCES p, u INT REFERENCES p (u), own INT REFERENCES k);
         CREATE TABLE late (id INT PRIMARY KEY, a INT REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    )
    .unwrap();
    let from = |values: &str| format!("INSERT INTO k SELECT {values} FROM generate_series(1, 9000) g");
    let missing = |column: &str, id: i64| format!("Key ({column})=({id}) is not present in table");
    fn detail(c: &mut Connection, sql: &str) -> String {
        match c.execute_sql(sql).expect_err(sql) {
            DovetailError::Violation(v) => v.detail.clone(),
            other => panic!("{sql}: {other}"),
        }
    }
    // The first row counts, not the first constraint.
    let sql = from("g, CASE g WHEN 8000 THEN 0 ELSE 9001 - g END, CASE g WHEN 6000 THEN 9999 ELSE g END, NULL, NULL");
    assert!(detail(&mut c, &sql).starts_with(&missing("b", 9999)));
    let sql = from("g, CASE g WHEN 5000 THEN 0 ELSE g % 50 + 1 END, CASE g WHEN 6000 THEN 9999 ELSE g END, NULL, NULL");
    assert!(detail(&mut c, &sql).starts_with(&missing("a", 0)));
    let sql = from("g, g, g, CASE g WHEN 10 THEN 5 ELSE g + 100000 END, NULL");
    assert!(detail(&mut c, &sql).starts_with(&missing("u", 5)));
    let sql = from("g, g, g, NULL, CASE g WHEN 10 THEN 9001 ELSE 9001 - g END");
    assert!(detail(&mut c, &sql).starts_with(&missing("own", 9001)));
    assert_eq!(numbers(&mut c, "SELECT count(*) FROM k"), [0]);
    c.execute_sql(&from("g, 9001 - g, g % 50 + 1, g + 100000, 9001 - g")).unwrap();
    assert_eq!(numbers(&mut c, "SELECT count(*), sum(a), sum(own) FROM k"), [9000, 40504500, 40504500]);

    // Deferred: at the end of the transaction, and not if the row is there by then.
    c.execute_sql("BEGIN; INSERT INTO late SELECT g, 9000 + g FROM generate_series(1, 300) g; INSERT INTO p SELECT 9000 + g, g FROM generate_series(1, 300) g; COMMIT").unwrap();
    c.execute_sql("BEGIN; INSERT INTO late SELECT 1000 + g, 9200 + g FROM generate_series(1, 300) g").unwrap();
    assert!(detail(&mut c, "COMMIT").starts_with(&missing("a", 9301)));

    // Others may not delete what an open transaction refers to, but everything else.
    c.execute_sql("DELETE FROM k; DELETE FROM late; INSERT INTO p SELECT g, NULL FROM generate_series(20001, 20200) g").unwrap();
    c.execute_sql("BEGIN; INSERT INTO k (id, a) SELECT g, 20000 + g FROM generate_series(1, 100) g").unwrap();
    let mut other = Connection::new(db.clone());
    other.execute_sql("SET lock_timeout = '50ms'").unwrap();
    fails(&mut other, "DELETE FROM p WHERE id = 20064", "55P03", "lock");
    other.execute_sql("DELETE FROM p WHERE id > 20100").unwrap();
    c.execute_sql("COMMIT").unwrap();
    fails(&mut other, "DELETE FROM p WHERE id = 20064", "23503", "k_a_fkey");
    // A row that is deleted by an open transaction, or locked by it.
    other.execute_sql("DELETE FROM k; BEGIN; DELETE FROM p WHERE id = 20050").unwrap();
    c.execute_sql("SET lock_timeout = '50ms'").unwrap();
    let insert = "INSERT INTO k (id, a) SELECT g, 20000 + g FROM generate_series(1, 100) g";
    fails(&mut c, insert, "55P03", "lock");
    other.execute_sql("ROLLBACK; BEGIN; SELECT * FROM p WHERE id = 20050 FOR UPDATE").unwrap();
    fails(&mut c, insert, "55P03", "lock");
    // Those that were refused are given back.
    let mut third = Connection::new(db.clone());
    third.execute_sql("SET lock_timeout = '50ms'; DELETE FROM p WHERE id = 20051").unwrap();
    other.execute_sql("ROLLBACK").unwrap();
    assert!(detail(&mut c, insert).starts_with(&missing("a", 20051)));
    check(&mut c);
    drop((c, other, third, db));
    let _ = std::fs::remove_dir_all(dir);
}
