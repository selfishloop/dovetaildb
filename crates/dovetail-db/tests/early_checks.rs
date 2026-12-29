//! Simple conditions are checked before the values of a row are copied. The rows must be the same as if
//! the whole filter had run for each of them.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

const CONDITIONS: [&str; 34] = [
    "i = 7", "7 < i", "i <> 7", "i >= -3", "i = NULL", "i < 5000000000", "i > 2.5", "s = 'a7'", "s > 'a5'", "'a5' >= s",
    "f > 3.5", "f = 'NaN'", "f <= 0", "f < 3", "n = 3.50", "n > 2", "n <> 'NaN'", "d = '2024-01-08'", "d < '2024-01-20'",
    "ts >= '2024-01-05 00:00'", "ts < '2024-01-05'", "b", "b = true", "c = 'x'", "c LIKE 'x%'", "c LIKE 'x'",
    "s LIKE '%7%'", "s LIKE 'a_'", "s NOT LIKE 'a%'", "s ILIKE 'A1%'", "s NOT ILIKE '%A%'", "s LIKE NULL",
    "s LIKE '%é%' AND i > 3", "i > 3 AND s LIKE 'a%' AND i % 2 = 0 AND n > 1",
];

fn open(name: &str) -> (std::path::PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_early_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    (dir, db)
}

fn compare(c: &mut Connection, when: &str) {
    for condition in CONDITIONS {
        for rest in ["", " AND id > 20", " AND EXISTS (SELECT 1 FROM t u WHERE u.id = t.id + 1)"] {
            for end in ["ORDER BY id", "ORDER BY id DESC", "ORDER BY s, id LIMIT 7"] {
                let early = c.execute_sql(&format!("SELECT * FROM t WHERE {condition}{rest} {end}")).unwrap().rows;
                let late = c.execute_sql(&format!("SELECT * FROM t WHERE CASE WHEN {condition} THEN true END{rest} {end}")).unwrap().rows;
                assert_eq!(format!("{early:?}"), format!("{late:?}"), "{when}: {condition}{rest} {end}");
            }
        }
    }
}

#[test]
fn early_checks_find_the_same_rows() {
    let (dir, db) = open("rows");
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, i BIGINT, s TEXT, f FLOAT8, n NUMERIC, d DATE, ts TIMESTAMP, b BOOL, c CHAR(3))").unwrap();
    db.execute_sql(
        "INSERT INTO t SELECT g, CASE WHEN g % 9 <> 0 THEN g % 20 - 5 END, CASE g % 7 WHEN 0 THEN NULL WHEN 1 THEN 'é' || g ELSE 'a' || g % 30 END,
         CASE g % 11 WHEN 0 THEN NULL WHEN 1 THEN 'NaN' ELSE g / 10.0 END, CASE g % 13 WHEN 0 THEN NULL WHEN 1 THEN 'NaN' ELSE g / 20.0 END,
         date '2024-01-01' + g % 40, timestamp '2024-01-01' + g * interval '3 hours', g % 3 = 0, CASE WHEN g % 5 > 0 THEN 'x' ELSE 'xy' END
         FROM generate_series(1, 300) g",
    )
    .unwrap();
    let mut reader = Connection::new(db.clone());
    compare(&mut reader, "alone");
    reader.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    let all = reader.execute_sql("SELECT * FROM t ORDER BY id").unwrap().rows;
    db.execute_sql("UPDATE t SET i = 7, s = 'a7', f = 100 WHERE id % 3 = 0; DELETE FROM t WHERE id % 10 = 1").unwrap();
    compare(&mut reader, "old snapshot");
    assert_eq!(format!("{:?}", reader.execute_sql("SELECT * FROM t ORDER BY id").unwrap().rows), format!("{all:?}"));
    let old = reader.execute_sql("SELECT count(*) FROM t WHERE i = 7").unwrap().rows;
    reader.execute_sql("COMMIT").unwrap();
    compare(&mut reader, "new snapshot");
    assert_ne!(reader.execute_sql("SELECT count(*) FROM t WHERE i = 7").unwrap().rows, old);
    drop((reader, db));
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn errors_stay_errors() {
    let (dir, db) = open("errors");
    db.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, s TEXT); INSERT INTO t VALUES (1, 'abc'), (2, 'x')").unwrap();
    let error = |sql: &str| db.execute_sql(sql).unwrap_err().to_string();
    assert!(error("SELECT * FROM t WHERE s LIKE 'ab\\'").contains("must not end with escape character"));
    // A condition in front runs first, and protects from an error or leads to it.
    assert!(error("SELECT * FROM t WHERE 1 / (id - 2) < 5 AND s = 'abc'").contains("division by zero"));
    let rows = db.execute_sql("SELECT id FROM t WHERE s = 'abc' AND 1 / (id - 2) < 5").unwrap().rows;
    assert_eq!(rows, [[Value::Int64(1)]]);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}
