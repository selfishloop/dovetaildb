//! A unique index must hold whatever other transactions do at the same time or undo later.

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::Arc;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> (Self, Arc<Database>) {
        let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        // Nearly every case ends with a conflict that no waiting would solve.
        let opts = DatabaseOptions { lock_wait: std::time::Duration::from_millis(20), ..Default::default() };
        let db = Database::open(dir.join("a.dtdb"), opts).unwrap();
        (Self(dir), Arc::new(db))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const INDEXES: [&str; 4] = [
    "CREATE UNIQUE INDEX u ON t (v)",
    "CREATE UNIQUE INDEX u ON t (v, w)",
    "CREATE UNIQUE INDEX u ON t (v) WHERE v > 0",
    "CREATE UNIQUE INDEX u ON t ((d->>'k'))",
];

fn insert(id: i64, v: i64) -> String {
    format!("INSERT INTO t VALUES ({id}, {v}, {v}, '{{\"k\": \"{v}\"}}')")
}

fn update(id: i64, v: i64) -> String {
    format!("UPDATE t SET v = {v}, w = {v}, d = '{{\"k\": \"{v}\"}}' WHERE id = {id}")
}

fn delete(id: i64) -> String {
    format!("DELETE FROM t WHERE id = {id}")
}

fn table_with(name: &str, rows: &[(i64, i64)]) -> (TempDb, Arc<Database>) {
    let (dir, db) = TempDb::new(name);
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, w BIGINT, d JSONB)").unwrap();
    for &(id, v) in rows {
        db.execute_sql(&insert(id, v)).unwrap();
    }
    (dir, db)
}

fn begin(db: &Arc<Database>) -> Connection {
    let mut conn = Connection::new(db.clone());
    conn.begin().unwrap();
    conn
}

/// The values of `v` in the table, without using an index.
fn values(db: &Database) -> Vec<i64> {
    let rows = db.execute_sql("SELECT v FROM t ORDER BY v + 0").unwrap().rows;
    rows.iter()
        .map(|row| match row[0] {
            Value::Int64(v) => v,
            ref other => panic!("{other:?}"),
        })
        .collect()
}

#[track_caller]
fn assert_unique(db: &Database, case: &str) {
    let all = values(db);
    let mut distinct = all.clone();
    distinct.dedup();
    assert_eq!(all, distinct, "{case}: duplicates");
    assert_eq!(db.verify_integrity(false), ["ok"], "{case}");
}

fn is_conflict<T>(result: &Result<T, DovetailError>) -> bool {
    matches!(result, Err(ref e) if e.sqlstate() == "40001")
}

fn is_lock_timeout<T>(result: &Result<T, DovetailError>) -> bool {
    matches!(result, Err(ref e) if e.sqlstate() == "55P03")
}

/// Regression: the index was created, and the rollback brought the duplicate back. As in PostgreSQL,
/// others wait for the end of the transaction, which can create the index itself.
#[test]
fn new_index_counts_rows_that_a_rollback_restores() {
    for (i, create) in INDEXES.iter().enumerate() {
        for change in [delete(2), update(2, 9)] {
            for (own, commit) in [(false, false), (false, true), (true, false), (true, true)] {
                let case = format!("{create} / {change} / in the transaction {own} / commit {commit}");
                let (_dir, db) = table_with(&format!("uq_new_{i}"), &[(1, 7), (2, 7), (3, 8)]);
                let mut conn = begin(&db);
                conn.execute_sql(&change).unwrap();
                assert!(is_lock_timeout(&db.execute_sql(create)), "{case}");
                if own {
                    conn.execute_sql(create).unwrap();
                }
                if commit {
                    conn.commit().unwrap();
                } else {
                    // The index is gone too, and the duplicate is back.
                    conn.rollback().unwrap();
                    let again = db.execute_sql(create);
                    assert!(matches!(again, Err(ref e) if e.sqlstate() == "23505"), "{case}");
                    db.execute_sql(&change).unwrap();
                }
                if !(own && commit) {
                    db.execute_sql(create).unwrap();
                }
                assert_unique(&db, &case);
            }
        }
    }
}

/// A key that is free only until a rollback is protected, because the index waits for the change.
#[test]
fn new_index_protects_keys_of_open_transactions() {
    for (i, create) in INDEXES.iter().enumerate() {
        for change in [delete(1), update(1, 9)] {
            for commit in [false, true] {
                let case = format!("{create} / {change} / commit {commit}");
                let (_dir, db) = table_with(&format!("uq_protect_{i}"), &[(1, 7), (3, 8)]);
                let mut conn = begin(&db);
                conn.execute_sql(&change).unwrap();
                assert!(is_lock_timeout(&db.execute_sql(create)), "{case}");
                if commit {
                    conn.commit().unwrap();
                    db.execute_sql(create).unwrap();
                    db.execute_sql(&insert(2, 7)).unwrap();
                } else {
                    conn.rollback().unwrap();
                    db.execute_sql(create).unwrap();
                    let again = db.execute_sql(&insert(2, 7));
                    assert!(matches!(again, Err(ref e) if e.sqlstate() == "23505"), "{case}");
                }
                assert_unique(&db, &case);
            }
        }
    }
}

/// Regression: another transaction could take the key of a row whose deletion was rolled back later.
#[test]
fn keys_of_uncommitted_changes_cannot_be_taken() {
    for (i, create) in INDEXES.iter().enumerate() {
        for first in [delete(1), update(1, 9)] {
            for second in [insert(2, 7), update(3, 7)] {
                for commit in [false, true] {
                    for in_txn in [false, true] {
                        let case = format!("{create} / {first} / {second} / {commit} / {in_txn}");
                        let (_dir, db) = table_with(&format!("uq_taken_{i}"), &[(1, 7), (3, 8)]);
                        db.execute_sql(create).unwrap();
                        let mut a = begin(&db);
                        a.execute_sql(&first).unwrap();
                        let mut b = Connection::new(db.clone());
                        if in_txn {
                            b.begin().unwrap();
                        }
                        let refused = b.execute_sql(&second);
                        // Whoever is in a transaction learns that it was the waiting that ended.
                        assert!(if in_txn { is_lock_timeout(&refused) } else { is_conflict(&refused) }, "{case}");
                        if in_txn {
                            b.rollback().unwrap();
                        }
                        if commit {
                            a.commit().unwrap();
                            b.execute_sql(&second).unwrap();
                        } else {
                            a.rollback().unwrap();
                            let again = b.execute_sql(&second);
                            assert!(matches!(again, Err(ref e) if e.sqlstate() == "23505"), "{case}");
                        }
                        assert_unique(&db, &case);
                    }
                }
            }
        }
    }
}

/// A refused statement must not keep the key locked, and a transaction may move keys between its rows.
#[test]
fn locks_do_not_outlive_their_use() {
    let (_dir, db) = table_with("uq_locks", &[(1, 7), (3, 8)]);
    db.execute_sql(INDEXES[0]).unwrap();
    let mut a = begin(&db);
    assert!(a.execute_sql(&insert(2, 7)).is_err());
    db.execute_sql(&update(1, 6)).unwrap();
    a.rollback().unwrap();

    let mut a = begin(&db);
    a.execute_sql(&delete(1)).unwrap();
    a.execute_sql(&update(3, 6)).unwrap();
    a.execute_sql("SAVEPOINT s").unwrap();
    a.execute_sql(&update(3, 5)).unwrap();
    a.execute_sql(&insert(1, 6)).unwrap();
    assert!(db.execute_sql(&insert(4, 6)).is_err());
    a.execute_sql("ROLLBACK TO SAVEPOINT s").unwrap();
    assert!(is_conflict(&db.execute_sql(&insert(4, 8))));
    a.commit().unwrap();
    db.execute_sql(&insert(4, 8)).unwrap();
    db.execute_sql(&insert(5, 5)).unwrap();
    assert_eq!(values(&db), [5, 6, 8]);
    assert_unique(&db, "locks");
}

/// The usual order in migrations, in one transaction.
#[test]
fn own_transaction_may_fill_a_column_and_index_it() {
    let (_dir, db) = TempDb::new("uq_migration");
    let mut conn = begin(&db);
    conn.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    conn.execute_sql("INSERT INTO t VALUES (1, NULL), (2, NULL)").unwrap();
    conn.execute_sql("UPDATE t SET v = id").unwrap();
    conn.execute_sql("CREATE UNIQUE INDEX u ON t (v)").unwrap();
    assert!(conn.execute_sql("INSERT INTO t VALUES (3, 1)").is_err());
    conn.commit().unwrap();
    assert_unique(&db, "migration");
}

/// The index is not created before the value that a row had at the savepoint is final.
#[test]
fn savepoint_older_than_the_index_cannot_bring_back_a_taken_key() {
    let (_dir, db) = table_with("uq_savepoint", &[(1, 7)]);
    let mut a = begin(&db);
    a.execute_sql(&update(1, 8)).unwrap();
    a.execute_sql("SAVEPOINT s").unwrap();
    a.execute_sql(&update(1, 9)).unwrap();
    assert!(is_lock_timeout(&db.execute_sql(INDEXES[0])));
    a.execute_sql("ROLLBACK TO SAVEPOINT s").unwrap();
    a.commit().unwrap();
    db.execute_sql(INDEXES[0]).unwrap();
    let again = db.execute_sql(&insert(2, 8));
    assert!(matches!(again, Err(ref e) if e.sqlstate() == "23505"));
    assert_eq!(values(&db), [8]);
    assert_unique(&db, "savepoint");
}

/// Regression: the check and the write were separate steps, so that 4 threads all inserted the value.
#[test]
fn simultaneous_writers_cannot_share_a_key() {
    for mode in ["autocommit", "transaction", "batch", "upsert", "move", "delete"] {
        let (_dir, db) = TempDb::new(&format!("uq_race_{mode}"));
        db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT UNIQUE)").unwrap();
        if mode == "move" {
            db.execute_sql("INSERT INTO t VALUES (0, -1), (1, -2), (2, -3), (3, -4)").unwrap();
        }
        std::thread::scope(|s| {
            for w in 0..4i64 {
                let mut c = Connection::new(db.clone());
                s.spawn(move || {
                    for i in 0..200i64 {
                        let id = i * 4 + w;
                        let sql = match mode {
                            "batch" => format!("INSERT INTO t VALUES ({id}, {i}), ({}, {})", id + 10_000, i + 1000),
                            "upsert" => format!("INSERT INTO t VALUES ({id}, {i}) ON CONFLICT DO NOTHING"),
                            "move" => format!("UPDATE t SET v = {} WHERE id = {w}", i % 5),
                            "delete" if i % 2 == 1 => format!("DELETE FROM t WHERE id = {}", id - 4),
                            "delete" => format!("INSERT INTO t VALUES ({id}, 0)"),
                            _ => format!("INSERT INTO t VALUES ({id}, {i})"),
                        };
                        if mode != "transaction" {
                            let _ = c.execute_sql(&sql);
                            continue;
                        }
                        c.begin().unwrap();
                        if c.execute_sql(&sql).is_ok() && i % 3 != 0 {
                            c.commit().unwrap();
                        } else {
                            c.rollback().unwrap();
                        }
                    }
                });
            }
        });
        assert_unique(&db, mode);
        if matches!(mode, "autocommit" | "batch" | "upsert") {
            // All locks are free again, and each value found an owner or can still get one.
            for i in 0..200 {
                let _ = db.execute_sql(&format!("INSERT INTO t VALUES ({}, {i})", 50_000 + i));
            }
            assert_eq!(values(&db).iter().filter(|&&v| v < 200).count(), 200, "{mode}");
        }
    }
}

/// Regression: while a row was updated, its unchanged key was missing from the index for a moment.
#[test]
fn updates_of_other_columns_keep_the_key() {
    let (_dir, db) = TempDb::new("uq_other_column");
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT UNIQUE, n BIGINT)").unwrap();
    db.execute_sql("INSERT INTO t VALUES (0, 0, 0)").unwrap();
    std::thread::scope(|s| {
        for w in 0..4i64 {
            let mut c = Connection::new(db.clone());
            s.spawn(move || {
                for i in 0..500i64 {
                    if w > 0 {
                        assert!(c.execute_sql(&format!("INSERT INTO t VALUES ({}, 0, 0)", i * 4 + w)).is_err());
                        continue;
                    }
                    c.begin().unwrap();
                    c.execute_sql(&format!("UPDATE t SET n = {i} WHERE id = 0")).unwrap();
                    if i % 2 == 0 {
                        c.commit().unwrap();
                    } else {
                        c.rollback().unwrap();
                    }
                }
            });
        }
    });
    assert_eq!(values(&db), [0]);
    assert_unique(&db, "other column");
}

/// Rows written without SQL are checked as well.
#[test]
fn direct_writes_are_checked() {
    let (_dir, db) = TempDb::new("uq_direct");
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT UNIQUE)").unwrap();
    let table = db.table_id("t").unwrap();
    let row = |id: i64, v: i64| (id, vec![Value::Int64(id), Value::Int64(v)]);
    let put = |id, v| db.put_row_i64(table, id, &row(id, v).1);
    put(1, 7).unwrap();
    assert!(matches!(put(2, 7), Err(ref e) if e.sqlstate() == "23505"));
    put(1, 7).unwrap();
    let batch = |rows: &[(i64, Vec<Value>)]| db.insert_batch_i64(table, rows);
    assert!(matches!(batch(&[row(2, 5), row(3, 5)]), Err(ref e) if e.sqlstate() == "23505"));
    assert!(matches!(batch(&[row(2, 5), row(3, 7)]), Err(ref e) if e.sqlstate() == "23505"));
    batch(&[row(1, 8), row(2, 7)]).unwrap();
    db.delete_batch_i64(table, &[1]).unwrap();
    put(3, 8).unwrap();
    db.delete_row_i64(table, 3).unwrap();
    put(4, 8).unwrap();
    assert_eq!(values(&db), [7, 8]);
    assert_unique(&db, "direct");
}

/// NULL never counts as a duplicate, neither for writes nor for `integrity_check`.
#[test]
fn nulls_may_repeat() {
    let (_dir, db) = TempDb::new("uq_nulls");
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, w BIGINT, UNIQUE (v, w))").unwrap();
    db.execute_sql("INSERT INTO t VALUES (1, 1, NULL), (2, 1, NULL), (3, NULL, NULL), (4, NULL, NULL)").unwrap();
    db.execute_sql("INSERT INTO t VALUES (5, 1, NULL)").unwrap();
    db.execute_sql("CREATE UNIQUE INDEX u ON t (w)").unwrap();
    assert_eq!(db.verify_integrity(false), ["ok"]);
}

/// The setting was accepted, but nothing used it.
#[test]
fn lock_timeout_ends_the_waiting() {
    let dir = std::env::temp_dir().join(format!("dovetail_lock_timeout_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("a.dtdb"), DatabaseOptions::default()).unwrap());
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    db.execute_sql("INSERT INTO t VALUES (1, 1)").unwrap();
    let mut a = begin(&db);
    a.execute_sql("UPDATE t SET v = 2").unwrap();
    let mut b = Connection::new(db.clone());
    b.execute_sql("SET lock_timeout = '50ms'").unwrap();
    for sql in ["UPDATE t SET v = 3", "ALTER TABLE t ADD COLUMN w INT"] {
        let started = std::time::Instant::now();
        let error = b.execute_sql(sql).unwrap_err();
        assert_eq!(error.sqlstate(), "55P03", "{sql}: {error}");
        let took = started.elapsed().as_millis();
        assert!((50..2000).contains(&took), "{sql}: {took} ms");
    }
    // Without the end of the waiting, the statement runs as soon as the row is free.
    b.execute_sql("SET lock_timeout = 0").unwrap();
    std::thread::scope(|scope| {
        let waiting = scope.spawn(|| b.execute_sql("UPDATE t SET v = v + 10").unwrap());
        std::thread::sleep(std::time::Duration::from_millis(100));
        a.commit().unwrap();
        waiting.join().unwrap();
    });
    assert_eq!(db.execute_sql("SELECT v FROM t").unwrap().rows, [[dovetail_common::Value::Int64(12)]]);
    drop((a, b, db));
    let _ = std::fs::remove_dir_all(&dir);
}
