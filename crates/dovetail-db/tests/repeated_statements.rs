//! From the third time on, a prepared statement in a transaction takes a short way. Its effects and its
//! errors must be those of the long one, which every statement takes that is parsed again.

use dovetail_common::Value;
use dovetail_db::connection::PreparedStatement;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

fn open(name: &str) -> (std::path::PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_repeat_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    (dir, db)
}

/// The number of rows, or the error.
fn outcome(result: dovetail_common::Result<dovetail_db::connection::QueryResult>) -> String {
    match result {
        Ok(done) => done.rows_affected.to_string(),
        Err(e) => format!("{} {e}", e.sqlstate()),
    }
}

/// `a` keeps its statements, `b` prepares them each time. `T` is the table in a statement.
struct Pair {
    short: Connection,
    long: Connection,
    kept: Vec<(String, PreparedStatement)>,
}

impl Pair {
    fn new(db: &Arc<Database>) -> Pair {
        let mut pair = Pair { short: Connection::new(db.clone()), long: Connection::new(db.clone()), kept: vec![] };
        // Read once, so that other values follow from other rows.
        for c in [&mut pair.short, &mut pair.long] {
            c.execute_sql("SELECT 1").unwrap();
        }
        pair
    }

    fn both(&mut self, sql: &str) {
        let a = outcome(self.short.execute_sql(&sql.replace("TT", "a")));
        let b = outcome(self.long.execute_sql(&sql.replace("TT", "b")));
        assert_eq!(a.replace("\"a", "\"b"), b, "{sql}");
    }

    fn run(&mut self, sql: &str, params: &[Value]) -> String {
        let i = self.kept.iter().position(|(known, _)| known == sql).unwrap_or_else(|| {
            self.kept.push((sql.to_owned(), self.short.prepare(&sql.replace("TT", "a")).unwrap()));
            self.kept.len() - 1
        });
        let a = outcome(self.short.execute_prepared(&self.kept[i].1, params));
        let again = self.long.prepare(&sql.replace("TT", "b")).unwrap();
        let b = outcome(self.long.execute_prepared(&again, params));
        assert_eq!(a.replace("\"a", "\"b").replace("relation a", "relation b"), b, "{sql} {params:?}");
        b
    }

    fn same(&mut self) {
        let a = self.short.execute_sql("SELECT * FROM a ORDER BY 1").unwrap().rows;
        let b = self.long.execute_sql("SELECT * FROM b ORDER BY 1").unwrap().rows;
        assert_eq!(a, b);
    }
}

fn int(v: i64) -> Value {
    Value::Int64(v)
}

const INSERT: &str = "INSERT INTO TT (id, n, f, t) VALUES ($1, $2, $3, $4)";
const UPDATE: &str = "UPDATE TT SET n = n + $2 WHERE id = $1";
const DELETE: &str = "DELETE FROM TT WHERE id = $1 AND n < 1000";

fn row(i: i64) -> [Value; 4] {
    // Numbers of all sizes, and NULLs.
    let n = [i, 300, 40_000, 9_000_000, 3_000_000_000, -5][i as usize % 6];
    let f = if i % 7 == 0 { Value::Null } else { Value::Float64([1.0, 0.5, 0.1, -0.0, 70_000.0][i as usize % 5]) };
    [int(i), int(n), f, Value::Text(format!("row {i}"))]
}

#[test]
fn rows_and_errors_are_those_of_the_long_way() {
    let shapes = [
        "id BIGINT PRIMARY KEY, n BIGINT, f DOUBLE PRECISION, t TEXT",
        "id BIGINT PRIMARY KEY, n BIGINT NOT NULL CHECK (n < 4000000000), f DOUBLE PRECISION DEFAULT 2.5, t VARCHAR(12)",
        "id BIGINT PRIMARY KEY, n BIGINT, f DOUBLE PRECISION, t TEXT UNIQUE, twice BIGINT GENERATED ALWAYS AS (n * 2) STORED",
        "id INT PRIMARY KEY, n BIGINT, f REAL, t TEXT, d NUMERIC DEFAULT 1.50",
        "id BIGINT, n BIGINT, f DOUBLE PRECISION, t TEXT",
    ];
    for (i, shape) in shapes.iter().enumerate() {
        for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
            let (dir, db) = open(&format!("shape_{i}_{}", &level[..4]));
            let mut p = Pair::new(&db);
            p.both(&format!("CREATE TABLE TT ({shape})"));
            p.both(&format!("BEGIN ISOLATION LEVEL {level}"));
            for i in 1..200 {
                p.run(INSERT, &row(i));
            }
            // A row that is there, a number against the CHECK, no value where one is needed, a text that is too long, an int4 that is too large.
            let bad = [row(7), [int(499), int(4_000_000_000), Value::Null, Value::Null], [int(500), Value::Null, Value::Null, Value::Null], [int(501), int(1), Value::Null, Value::Text("x".repeat(40))], [
                int(5_000_000_000),
                int(1),
                Value::Null,
                Value::Null,
            ]];
            for params in bad {
                p.both("SAVEPOINT s");
                p.run(INSERT, &params);
                p.both("ROLLBACK TO s");
            }
            for by in [1, 300, 5_000_000_000, i64::MAX, -40_000] {
                for i in 1..60 {
                    p.both("SAVEPOINT s");
                    if p.run(UPDATE, &[int(i), int(by)]).len() > 1 {
                        p.both("ROLLBACK TO s");
                    }
                }
            }
            for i in 1..210 {
                p.run(DELETE, &[int(i)]);
            }
            p.same();
            p.both("COMMIT");
            p.same();
            drop(p);
            drop(db);
            let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
            Pair::new(&db).same();
            drop(db);
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

#[test]
fn texts_for_other_types_are_those_of_the_long_way() {
    let (dir, db) = open("texts");
    let mut p = Pair::new(&db);
    p.both("CREATE TABLE TT (id BIGINT PRIMARY KEY, j JSONB, n NUMERIC(8, 2), i INT, b BOOL, u UUID, d DATE, s TIMESTAMPTZ, a INT[], c CHAR(5))");
    p.both("BEGIN");
    let text = |s: &str| Value::Text(s.into());
    let values = [
        ("j", vec![r#"{"a": 1, "b": [true, {"c": null}]}"#, r#"{"z": "new", "a": 1.50}"#, "[]", "{", "1e999999999"]),
        ("n", vec!["1.005", " 7 ", "NaN", "1234567.8", "x"]),
        ("i", vec!["12", " -3 ", "99999999999", "1.5", ""]),
        ("b", vec!["yes", "off", "maybe"]),
        ("u", vec!["a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11", "A0EEBC999C0B4EF8BB6D6BB9BD380A11", "0"]),
        ("d", vec!["2024-02-29", "2023-02-29", "today", "infinity"]),
        ("s", vec!["2024-02-29 12:00", "2024-02-29 12:00+03", "today", "no"]),
        ("a", vec!["{1,2,NULL}", "{", "{x}"]),
        ("c", vec!["ab", "abcdefg", "abcde  "]),
    ];
    let mut id = 0;
    for zone in ["UTC", "Asia/Tokyo"] {
        p.both(&format!("SET TIME ZONE '{zone}'"));
        for (column, texts) in &values {
            let insert = format!("INSERT INTO TT (id, {column}) VALUES ($1, $2)");
            // Each one after the statement is known, too.
            for value in std::iter::repeat_n(texts[0], 3).chain(texts.iter().copied()).chain([texts[0]]) {
                id += 1;
                p.both("SAVEPOINT s");
                if p.run(&insert, &[int(id), text(value)]).len() > 1 {
                    p.both("ROLLBACK TO s");
                }
            }
            p.run(&insert, &[int(-id), Value::Null]);
        }
    }
    p.same();
    p.both("COMMIT");
    drop(p);
    drop(db);
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let mut p = Pair::new(&db);
    p.same();
    assert_eq!(p.short.execute_sql("SELECT count(*) FROM a WHERE j->>'z' = 'new'").unwrap().rows, [[int(2)]]);
    drop(p);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn what_changes_in_between_counts() {
    let (dir, db) = open("between");
    let mut p = Pair::new(&db);
    p.both("CREATE TABLE TT (id BIGINT PRIMARY KEY, n BIGINT, f DOUBLE PRECISION, t TEXT)");
    p.both("CREATE TABLE TT_log (id BIGINT)");
    p.both("BEGIN");
    let mut next = 1;
    let mut some = |p: &mut Pair| {
        let mut last = String::new();
        for _ in 0..5 {
            last = p.run(INSERT, &row(next));
            p.run(UPDATE, &[int(next), int(1)]);
            next += 1;
        }
        last
    };
    assert_eq!(some(&mut p), "1");
    p.both("SAVEPOINT one");
    assert_eq!(some(&mut p), "1");
    p.both("ROLLBACK TO one");
    assert_eq!(some(&mut p), "1");
    // Another transaction, then the schema in the same one.
    p.both("COMMIT");
    p.both("BEGIN");
    assert_eq!(some(&mut p), "1");
    p.both("COMMIT");
    p.both("CREATE TRIGGER TT_t AFTER INSERT ON TT BEGIN INSERT INTO TT_log VALUES (NEW.id); END");
    p.both("BEGIN");
    assert_eq!(some(&mut p), "1");
    p.both("COMMIT");
    let count = |c: &mut Connection, t: &str| c.execute_sql(&format!("SELECT COUNT(*) FROM {t}_log")).unwrap().rows[0][0].clone();
    assert_eq!((count(&mut p.short, "a"), count(&mut p.long, "b")), (int(5), int(5)));
    p.same();
    // Others are seen in between, and a transaction that may only read does not write.
    p.both("BEGIN");
    assert_eq!(some(&mut p), "1");
    p.both("SET TRANSACTION READ ONLY");
    assert!(p.run(INSERT, &row(9_000)).starts_with("25006"));
    p.both("ROLLBACK");
    p.same();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_index_that_others_make_in_between_gets_the_rows() {
    let (dir, db) = open("index");
    let mut c = Connection::new(db.clone());
    let mut other = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, n BIGINT, f DOUBLE PRECISION, t TEXT)").unwrap();
    c.execute_sql("CREATE TABLE other (id BIGINT PRIMARY KEY)").unwrap();
    let insert = c.prepare(&INSERT.replace("TT", "a")).unwrap();
    c.execute_sql("BEGIN").unwrap();
    for i in 0..5 {
        c.execute_prepared(&insert, &row(i)).unwrap();
    }
    other.execute_sql("CREATE INDEX other_i ON other (id)").unwrap();
    for i in 5..10 {
        c.execute_prepared(&insert, &row(i)).unwrap();
    }
    c.execute_sql("COMMIT").unwrap();
    other.execute_sql("CREATE UNIQUE INDEX a_t ON a (t)").unwrap();
    c.execute_sql("BEGIN").unwrap();
    for i in 10..20 {
        c.execute_prepared(&insert, &row(i)).unwrap();
    }
    c.execute_sql("COMMIT").unwrap();
    for i in 0..20 {
        let found = c.execute_sql(&format!("SELECT id FROM a WHERE t = 'row {i}'")).unwrap().rows;
        assert_eq!(found, [[int(i)]]);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_row_of_another_transaction_is_waited_for_once() {
    let (dir, db) = open("wait");
    let (mut c, mut other) = (Connection::new(db.clone()), Connection::new(db.clone()));
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, n BIGINT, f DOUBLE PRECISION, t TEXT)").unwrap();
    for i in 0..20 {
        c.execute_sql(&format!("INSERT INTO a VALUES ({i}, 0, 0, '')")).unwrap();
    }
    let update = c.prepare(&UPDATE.replace("TT", "a")).unwrap();
    c.execute_sql("SET lock_timeout = 400").unwrap();
    c.execute_sql("BEGIN").unwrap();
    for i in 0..5 {
        c.execute_prepared(&update, &[int(i), int(1)]).unwrap();
    }
    other.execute_sql("BEGIN").unwrap();
    other.execute_sql("UPDATE a SET n = 10 WHERE id = 7").unwrap();
    c.execute_sql("SAVEPOINT s").unwrap();
    let start = std::time::Instant::now();
    let error = c.execute_prepared(&update, &[int(7), int(1)]).unwrap_err();
    let waited = start.elapsed().as_millis();
    assert_eq!(error.sqlstate(), "55P03");
    assert!((350..790).contains(&waited), "{waited} ms");
    c.execute_sql("ROLLBACK TO s").unwrap();
    // READ COMMITTED goes on with what the other one has written.
    c.execute_sql("SET lock_timeout = 20000").unwrap();
    for i in 10..15 {
        c.execute_prepared(&update, &[int(i), int(1)]).unwrap();
    }
    let thread = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(200));
        other.execute_sql("COMMIT").unwrap();
    });
    assert_eq!(c.execute_prepared(&update, &[int(7), int(1)]).unwrap().rows_affected, 1);
    thread.join().unwrap();
    c.execute_sql("COMMIT").unwrap();
    assert_eq!(c.execute_sql("SELECT n FROM a WHERE id = 7").unwrap().rows, [[int(11)]]);
    let _ = std::fs::remove_dir_all(dir);
}
