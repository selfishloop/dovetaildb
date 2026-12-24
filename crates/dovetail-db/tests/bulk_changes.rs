//! Bulk UPDATE and DELETE change many rows per page visit in a table without indexes. The same statements
//! on a table with an index, whose rows are changed one by one, must have the same effect.

use dovetail_common::{Result, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::Arc;

const TABLES: [&str; 2] = ["plain", "indexed"];
const ROWS: i64 = 3000;

fn new_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dovetail_bulk_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(dir: &std::path::Path) -> Arc<Database> {
    Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap())
}

fn body(i: i64) -> String {
    match i % 500 {
        // Compressed inside the leaf.
        7 => "abc".repeat(700),
        // In pages of its own.
        8 => (0..9000u32).map(|n| char::from(33 + (n.wrapping_mul(2_654_435_761) >> 25) as u8 % 90)).collect(),
        _ => format!("row {i}"),
    }
}

fn fill(c: &mut Connection) {
    for t in TABLES {
        c.execute_sql(&format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, v BIGINT, body TEXT, CHECK (v < 1000000))")).unwrap();
        c.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        for i in 0..ROWS {
            let row = [Value::Int64(i * 3), Value::Int64(i % 100), Value::Text(body(i))];
            c.execute_sql_params(&format!("INSERT INTO {t} VALUES ($1, $2, $3)"), &row).unwrap();
        }
        c.execute_sql("COMMIT").unwrap();
    }
    c.execute_sql("CREATE INDEX indexed_v ON indexed (v)").unwrap();
}

fn rows(c: &mut Connection, table: &str) -> Vec<Vec<Value>> {
    c.execute_sql(&format!("SELECT * FROM {table} ORDER BY id")).unwrap().rows
}

/// Runs a statement on both tables and compares its result and the tables.
fn both(c: &mut Connection, sql: &str) -> Result<u64> {
    let [a, b] = TABLES.map(|t| c.execute_sql(&sql.replace("{t}", t)));
    let result = match (a, b) {
        (Ok(a), Ok(b)) => {
            assert_eq!((a.rows_affected, a.rows), (b.rows_affected, b.rows), "{sql}");
            Ok(b.rows_affected)
        }
        (Err(a), Err(b)) => {
            assert_eq!(a.to_string().replace(TABLES[0], TABLES[1]), b.to_string(), "{sql}");
            Err(a)
        }
        (a, b) => panic!("{sql}: {a:?} and {b:?}"),
    };
    assert_eq!(rows(c, TABLES[0]), rows(c, TABLES[1]), "{sql}");
    result
}

#[test]
fn same_effect_as_single_changes() {
    let dir = new_dir("same");
    let db = open(&dir);
    let mut c = Connection::new(db.clone());
    fill(&mut c);
    let before = rows(&mut c, "plain");

    // A snapshot keeps seeing the old rows, whatever happens to them.
    let mut reader = Connection::new(db.clone());
    reader.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    assert_eq!(rows(&mut reader, "plain"), before);

    c.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    // Grows the rows, so that leaves are split.
    let grown = format!("UPDATE {{t}} SET v = v + 1, body = '{}' WHERE id >= 300 AND id < 6000", "x".repeat(300));
    assert_eq!(both(&mut c, &grown).unwrap(), 1900);
    both(&mut c, "UPDATE {t} SET v = v * 2 WHERE v % 3 = 0").unwrap();
    both(&mut c, "UPDATE {t} SET body = NULL WHERE id < 90 RETURNING id, v, body").unwrap();
    both(&mut c, "DELETE FROM {t} WHERE id >= 600 AND id < 2400").unwrap();
    both(&mut c, "DELETE FROM {t} WHERE v % 7 = 0").unwrap();
    assert_eq!(both(&mut c, "DELETE FROM {t} WHERE id >= 600 AND id < 2400").unwrap(), 0);
    both(&mut c, "INSERT INTO {t} VALUES (601, 5, 'new'), (603, 6, 'again')").unwrap();
    both(&mut c, "UPDATE {t} SET body = 'both' WHERE id < 900").unwrap();
    let changed = rows(&mut c, "plain");

    // The last rows break the condition: the statement must leave nothing behind.
    both(&mut c, "UPDATE {t} SET v = CASE WHEN id > 8900 THEN 1000000 ELSE 1 END").unwrap_err();
    assert_eq!(rows(&mut c, "plain"), changed);
    for t in TABLES {
        assert_eq!(rows(&mut reader, t), before);
    }

    c.execute_sql("ROLLBACK").unwrap();
    for t in TABLES {
        assert_eq!(rows(&mut c, t), before);
    }

    // Autocommit, and overflow values written by the batch.
    both(&mut c, &grown).unwrap();
    both(&mut c, "UPDATE {t} SET body = body || body WHERE id > 5000").unwrap();
    both(&mut c, "DELETE FROM {t} WHERE id < 1000").unwrap();
    for t in TABLES {
        assert_eq!(rows(&mut reader, t), before);
    }
    reader.execute_sql("COMMIT").unwrap();
    both(&mut c, "UPDATE {t} SET v = -v").unwrap();
    db.vacuum().unwrap();
    let last = rows(&mut c, "plain");
    drop((c, reader, db));

    let db = open(&dir);
    let mut c = Connection::new(db.clone());
    for t in TABLES {
        assert_eq!(rows(&mut c, t), last);
    }
    assert_eq!(both(&mut c, "DELETE FROM {t}").unwrap(), last.len() as u64);
    drop((c, db));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn conflicts_undo_the_whole_statement() {
    let dir = new_dir("conflict");
    let db = open(&dir);
    let mut c = Connection::new(db.clone());
    fill(&mut c);
    for change in ["UPDATE plain SET v = 0", "DELETE FROM plain", "DELETE FROM plain WHERE id >= 0"] {
        let before = rows(&mut c, "plain");
        let mut late = Connection::new(db.clone());
        late.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        assert_eq!(rows(&mut late, "plain"), before);

        // Row locked by an open transaction.
        c.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        c.execute_sql("UPDATE plain SET v = v + 1 WHERE id = 6000").unwrap();
        late.execute_sql(change).unwrap_err();
        // Neither the rows before it nor its neighbours stay locked by the failed statement.
        c.execute_sql("UPDATE plain SET v = v + 1 WHERE id < 6300").unwrap();
        c.execute_sql("COMMIT").unwrap();
        let after = rows(&mut c, "plain");
        late.execute_sql("ROLLBACK").unwrap();

        // Row changed after the snapshot.
        late.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        assert_eq!(rows(&mut late, "plain"), after);
        c.execute_sql("UPDATE plain SET v = v + 1 WHERE id = 6000").unwrap();
        let after = rows(&mut c, "plain");
        late.execute_sql(change).unwrap_err();
        late.execute_sql("ROLLBACK").unwrap();
        assert_eq!(rows(&mut c, "plain"), after);

        // No row stays locked.
        c.execute_sql("UPDATE plain SET v = v + 1").unwrap();
    }
    drop((c, db));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn assignments_see_the_old_row() {
    let dir = new_dir("assign");
    let db = open(&dir);
    let mut c = Connection::new(db.clone());
    for t in TABLES {
        c.execute_sql(&format!("CREATE TABLE {t} (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT, s TEXT, u TEXT, d DOUBLE PRECISION)")).unwrap();
        for i in 0..700i64 {
            let text = |n: i64| if i % n == 0 { Value::Null } else { Value::Text("t".repeat((i % 40) as usize) + &i.to_string()) };
            let row = [Value::Int64(i), Value::Int64(i % 9), Value::Int64(-i), text(5), text(7), Value::Float64(i as f64 / 4.0)];
            c.execute_sql_params(&format!("INSERT INTO {t} VALUES ($1, $2, $3, $4, $5, $6)"), &row).unwrap();
        }
    }
    c.execute_sql("CREATE INDEX indexed_a ON indexed (a)").unwrap();
    for set in [
        "a = b, b = a",
        "s = u, u = s",
        "s = 'same', u = s",
        "s = NULL, a = a + 1",
        "s = 'again' WHERE a % 2 = 0",
        "u = CASE WHEN a > 3 THEN u ELSE s END, a = 4",
        "d = 3, b = b - 1",
        "u = COALESCE(u, 'none'), s = 'x' WHERE id > 20 AND id < 650",
        "a = 1, b = CASE WHEN b BETWEEN -300 AND -100 THEN a ELSE b END",
    ] {
        assert!(both(&mut c, &format!("UPDATE {{t}} SET {set}")).unwrap() > 100, "{set}");
        both(&mut c, &format!("UPDATE {{t}} SET {set} RETURNING *")).unwrap();
    }
    // The value does not fit the type, which matters even if there is no row.
    both(&mut c, "UPDATE {t} SET a = 'word'").unwrap_err();
    both(&mut c, "UPDATE {t} SET a = 'word' WHERE id > 5000").unwrap_err();
    drop((c, db));
    std::fs::remove_dir_all(&dir).unwrap();
}
