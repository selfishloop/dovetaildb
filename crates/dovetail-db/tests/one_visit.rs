//! UPDATE and DELETE of a table without indexes change a row in a single visit of its page. The same
//! statements on a table with an index go another way, so both must always give the same.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

struct Random(u64);

impl Random {
    fn below(&mut self, n: u64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n) as i64
    }
}

/// The path of a file that does not exist yet.
fn new_file(name: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("dovetail_one_visit_{name}_{}.dtdb", std::process::id()));
    remove(&path);
    path
}

fn remove(path: &Path) {
    for suffix in ["", ".dtwal"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
}

fn open(path: &Path) -> Arc<Database> {
    Arc::new(Database::open(path, DatabaseOptions::default()).unwrap())
}

fn rows(c: &mut Connection, sql: &str) -> Vec<Vec<Value>> {
    c.execute_sql(sql).unwrap().rows
}

/// Runs a statement on both tables. They must change as many rows, or fail with the same error.
fn both(c: &mut Connection, sql: &str) -> Result<u64, String> {
    let mut results = ["plain", "indexed"].map(|table| {
        c.execute_sql("SAVEPOINT statement").unwrap();
        let result = c.execute_sql(&sql.replace("TABLE", table));
        if result.is_err() {
            c.execute_sql("ROLLBACK TO statement").unwrap();
        }
        c.execute_sql("RELEASE statement").unwrap();
        result.map(|r| r.rows_affected).map_err(|e| e.sqlstate().to_owned())
    });
    assert_eq!(results[0], results[1], "{sql}");
    std::mem::replace(&mut results[0], Ok(0))
}

fn same(c: &mut Connection, what: &str) {
    let [a, b] = ["plain", "indexed"].map(|t| rows(c, &format!("SELECT id, v, t, d FROM {t} ORDER BY id")));
    assert!(a == b, "{what}: {} and {} rows, first difference {:?}", a.len(), b.len(), a.iter().zip(&b).find(|(a, b)| a != b));
    let [a, b] = ["plain", "indexed"].map(|t| rows(c, &format!("SELECT count(*), sum(v) FROM {t}")));
    assert_eq!(a, b, "{what}");
}

#[test]
fn both_ways_give_the_same() {
    let path = new_file("both");
    let db = open(&path);
    let mut c = Connection::new(db.clone());
    for table in ["plain", "indexed"] {
        c.execute_sql(&format!(
            "CREATE TABLE {table} (id INTEGER PRIMARY KEY, v bigint NOT NULL CHECK (v < 5000), t text, d bigint GENERATED ALWAYS AS (v * 2) STORED)"
        ))
        .unwrap();
    }
    c.execute_sql("CREATE INDEX ON indexed (v)").unwrap();
    let mut random = Random(20261225);
    let mut errors = 0;
    for round in 0..60 {
        // Somebody who still sees the rows as they are now.
        let mut reader = Connection::new(db.clone());
        reader.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
        let before = rows(&mut reader, "SELECT * FROM plain ORDER BY id");
        c.execute_sql("BEGIN").unwrap();
        both(&mut c, "INSERT INTO TABLE (id, v, t) SELECT g, g % 1000, 'row ' || g FROM generate_series(1, 3000) g ON CONFLICT DO NOTHING").unwrap();
        for part in 0..6 {
            c.execute_sql(&format!("SAVEPOINT s{part}")).unwrap();
            let from = random.below(3000);
            let count = [1, 5, 100, 700][random.below(4) as usize];
            let kind = random.below(9);
            // One after the other, in order, backwards or anywhere.
            let order = random.below(3);
            for i in 0..if kind < 5 { count } else { 1 } {
                let id = match order {
                    0 => from + i,
                    1 => from - i,
                    _ => random.below(3200),
                };
                let sql = match kind {
                    0 => format!("DELETE FROM TABLE WHERE id = {id}"),
                    1 => format!("UPDATE TABLE SET v = v + 1 WHERE id = {id}"),
                    2 => format!("UPDATE TABLE SET t = repeat('long ', {}), v = v + 1 WHERE id = {id} AND v % 3 <> 0", id % 40 * if id % 97 == 0 { 100 } else { 1 }),
                    3 => format!("DELETE FROM TABLE WHERE id = {id} AND t LIKE '%7%'"),
                    4 => format!("UPDATE TABLE SET v = v * 7 WHERE id = {id}"),
                    5 => format!("UPDATE TABLE SET v = v + 1, t = coalesce(t, '') || 'x' WHERE id >= {from}"),
                    6 => format!("DELETE FROM TABLE WHERE id % 7 = {} AND id < {from}", from % 7),
                    7 => format!("UPDATE TABLE SET t = CASE WHEN id % 5 = 0 THEN NULL ELSE repeat(t, 2) END WHERE length(t) < 300 AND id BETWEEN {from} AND {}", from + 900),
                    _ => format!("UPDATE TABLE SET v = v * 3 WHERE id > {from}"),
                };
                errors += both(&mut c, &sql).is_err() as u32;
            }
            same(&mut c, &format!("round {round}, part {part}, kind {kind}"));
            if random.below(3) == 0 {
                c.execute_sql(&format!("ROLLBACK TO s{}", random.below(part + 1))).unwrap();
                same(&mut c, &format!("round {round}, part {part} undone"));
                for again in 0..=part {
                    c.execute_sql(&format!("SAVEPOINT s{again}")).unwrap();
                }
            }
        }
        assert!(rows(&mut reader, "SELECT * FROM plain ORDER BY id") == before, "round {round}: the snapshot has changed");
        c.execute_sql(if random.below(4) == 0 { "ROLLBACK" } else { "COMMIT" }).unwrap();
        assert!(rows(&mut reader, "SELECT * FROM plain ORDER BY id") == before, "round {round}: the snapshot has changed");
        reader.execute_sql("COMMIT").unwrap();
        same(&mut c, &format!("round {round}"));
    }
    assert!(errors > 10, "only {errors} statements violated the constraint");
    let last = rows(&mut c, "SELECT * FROM plain ORDER BY id");
    assert_eq!(rows(&mut c, "PRAGMA integrity_check"), vec![vec![Value::Text("ok".into())]]);
    drop(c);
    drop(db);
    let mut c = Connection::new(open(&path));
    assert!(rows(&mut c, "SELECT * FROM plain ORDER BY id") == last, "other rows after opening the file again");
    same(&mut c, "opened again");
    drop(c);
    remove(&path);
}

#[test]
fn rows_of_others_are_treated_as_before() {
    let path = new_file("others");
    let db = open(&path);
    let mut a = Connection::new(db.clone());
    let mut b = Connection::new(db.clone());
    a.execute_sql("CREATE TABLE p (id INTEGER PRIMARY KEY, v bigint)").unwrap();
    a.execute_sql("INSERT INTO p SELECT g, 0 FROM generate_series(1, 10) g").unwrap();
    b.execute_sql("SET lock_timeout = '50ms'").unwrap();
    a.execute_sql("BEGIN").unwrap();
    a.execute_sql("INSERT INTO p VALUES (11, 0)").unwrap();
    a.execute_sql("UPDATE p SET v = 1 WHERE id = 1").unwrap();
    a.execute_sql("DELETE FROM p WHERE id = 2").unwrap();
    let change = |c: &mut Connection, sql: &str| c.execute_sql(sql).map(|r| r.rows_affected).map_err(|e| e.sqlstate().to_owned());
    // Nobody else sees the new row yet, so there is nothing to wait for.
    for sql in ["DELETE FROM p WHERE id = 11", "UPDATE p SET v = 5 WHERE id = 11", "DELETE FROM p WHERE id = 1 AND v = 1", "UPDATE p SET v = 5 WHERE id = 2 AND v = 7"] {
        assert_eq!(change(&mut b, sql), Ok(0), "{sql}");
    }
    for sql in ["DELETE FROM p WHERE id = 1", "UPDATE p SET v = 5 WHERE id = 2", "UPDATE p SET v = v + 1", "DELETE FROM p WHERE v = 0"] {
        let error = change(&mut b, sql).unwrap_err();
        assert!(error == "55P03" || error == "40001", "{sql}: {error}");
    }
    assert_eq!(change(&mut b, "UPDATE p SET v = 5 WHERE id = 3"), Ok(1));
    a.execute_sql("COMMIT").unwrap();
    // The deleted row is gone, and the new value counts.
    assert_eq!(change(&mut b, "UPDATE p SET v = v + 10 WHERE id = 1"), Ok(1));
    assert_eq!(change(&mut b, "UPDATE p SET v = 5 WHERE id = 2"), Ok(0));
    // In a transaction with an older snapshot it is an error.
    b.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    assert_eq!(rows(&mut b, "SELECT v FROM p WHERE id = 1"), vec![vec![Value::Int64(11)]]);
    a.execute_sql("UPDATE p SET v = 100 WHERE id = 1").unwrap();
    a.execute_sql("INSERT INTO p VALUES (12, 0)").unwrap();
    assert_eq!(change(&mut b, "DELETE FROM p WHERE id = 12"), Ok(0));
    assert_eq!(change(&mut b, "DELETE FROM p WHERE id = 1"), Err("40001".into()));
    b.execute_sql("ROLLBACK").unwrap();
    assert_eq!(rows(&mut b, "SELECT id, v FROM p WHERE id < 4 ORDER BY id"), vec![vec![Value::Int64(1), Value::Int64(100)], vec![Value::Int64(3), Value::Int64(5)]]);
    drop((a, b, db));
    remove(&path);
}

/// A deleted row does not name its creator if everybody has seen it. Those who have not must still find
/// what was there before, or nothing.
#[test]
fn deleted_rows_stay_hidden_from_those_who_never_saw_them() {
    let path = new_file("hidden");
    let db = open(&path);
    let mut writer = Connection::new(db.clone());
    let mut other = Connection::new(db.clone());
    for (table, index) in [("plain", ""), ("indexed", "CREATE INDEX indexed_v ON indexed(v)")] {
        writer.execute_sql(&format!("CREATE TABLE {table} (id INTEGER PRIMARY KEY, v bigint)")).unwrap();
        writer.execute_sql(&format!("INSERT INTO {table} SELECT g, 0 FROM generate_series(1, 300) g")).unwrap();
        if !index.is_empty() {
            writer.execute_sql(index).unwrap();
        }
        for delete in ["id = 1", "id = 301", "id IN (1, 301, 302)", "id > 0", "v = 1"] {
            let all = format!("SELECT * FROM {table} ORDER BY id");
            other.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
            let before = rows(&mut other, &all);
            writer.execute_sql(&format!("UPDATE {table} SET v = 1")).unwrap();
            writer.execute_sql(&format!("INSERT INTO {table} VALUES (301, 1), (302, 1)")).unwrap();
            for end in ["ROLLBACK", "COMMIT"] {
                writer.execute_sql("BEGIN").unwrap();
                writer.execute_sql(&format!("DELETE FROM {table} WHERE {delete}")).unwrap();
                for _ in 0..2 {
                    assert!(rows(&mut other, &all) == before, "{table}, {delete}, {end}");
                    assert_eq!(rows(&mut other, &format!("SELECT v FROM {table} WHERE id = 1")).len(), 1);
                    assert!(rows(&mut other, &format!("SELECT v FROM {table} WHERE id = 301")).is_empty(), "{table}, {delete}, {end}");
                    if writer.in_transaction() {
                        writer.execute_sql(end).unwrap();
                    }
                }
            }
            other.execute_sql("COMMIT").unwrap();
            writer.execute_sql(&format!("DELETE FROM {table}")).unwrap();
            writer.execute_sql(&format!("INSERT INTO {table} SELECT g, 0 FROM generate_series(1, 300) g")).unwrap();
        }
    }
    drop((writer, other, db));
    remove(&path);
}
