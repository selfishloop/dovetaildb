//! `CREATE INDEX` must cover rows changed by open transactions and by concurrent autocommit writes.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> (Self, Arc<Database>) {
        let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = Database::open(dir.join("a.dtdb"), DatabaseOptions::default()).unwrap();
        (Self(dir), Arc::new(db))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const INDEXES: [(&str, &str); 5] = [
    ("btree", "CREATE INDEX btree ON t (v)"),
    ("composite", "CREATE INDEX composite ON t (v, s)"),
    ("path", "CREATE INDEX path ON t ((d->>'k'))"),
    ("gin", "CREATE INDEX gin ON t USING gin (d)"),
    ("fts", "CREATE INDEX fts ON t USING fts (s)"),
];

fn row(n: i64) -> String {
    // Texts differ in length so that a wrong full-text token total changes the scores.
    format!("{n}, 'all n{n}{}', '{{\"k\": \"{n}\"}}'", " pad".repeat(n as usize % 7))
}

fn set(id: i64, n: i64) -> String {
    let pad = " pad".repeat(n as usize % 7);
    format!("UPDATE t SET v = {n}, s = 'all n{n}{pad}', d = '{{\"k\": \"{n}\"}}' WHERE id = {id}")
}

fn setup(db: &Database) {
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT, d JSONB)").unwrap();
    for i in 0..20 {
        db.execute_sql(&format!("INSERT INTO t VALUES ({i}, {})", row(i))).unwrap();
    }
}

/// Everything the index answers, including full-text scores.
fn answers(db: &Database, index: &str) -> Vec<String> {
    let t = db.table_id("t").unwrap();
    let mut out = Vec::new();
    for n in 0..120 {
        let sql = match index {
            "btree" => format!("SELECT id FROM t WHERE v = {n}"),
            "composite" => {
                let pad = " pad".repeat(n as usize % 7);
                format!("SELECT id FROM t WHERE v = {n} AND s = 'all n{n}{pad}'")
            }
            "path" => format!("SELECT id FROM t WHERE d->>'k' = '{n}'"),
            "gin" => format!("SELECT id FROM t WHERE d @> '{{\"k\": \"{n}\"}}'"),
            _ => {
                let mut hits = db.query_fts(t, index, &format!("n{n}")).unwrap();
                hits.sort_by_key(|h| h.0);
                out.push(format!("{n}: {hits:.9?}"));
                continue;
            }
        };
        let mut ids: Vec<String> =
            db.execute_sql(&sql).unwrap().rows.iter().map(|r| format!("{:?}", r[0])).collect();
        ids.sort();
        out.push(format!("{n}: {ids:?}"));
    }
    out
}

fn assert_like_fresh_index(db: &Database, index: &str, ddl: &str, case: &str) {
    assert_eq!(db.verify_integrity(false), ["ok"], "{index}, {case}");
    let built_during = answers(db, index);
    db.execute_sql(&format!("DROP INDEX {index}")).unwrap();
    db.execute_sql(ddl).unwrap();
    assert_eq!(built_during, answers(db, index), "{index}, {case}");
}

#[test]
fn create_index_covers_rows_changed_by_an_open_transaction() {
    for (index, ddl) in INDEXES {
        for own in [false, true] {
            for other_indexes in [false, true] {
                for end in ["COMMIT", "ROLLBACK", "SAVEPOINT", "DROP"] {
                    let case = format!("own={own} other_indexes={other_indexes} end={end}");
                    let (_tmp, db) = TempDb::new("index_open_txn");
                    setup(&db);
                    if other_indexes {
                        // Their updates are deferred until the transaction commits or reads.
                        db.execute_sql("CREATE INDEX g0 ON t USING gin (d)").unwrap();
                        db.execute_sql("CREATE INDEX f0 ON t USING fts (s)").unwrap();
                    }
                    let mut c = Connection::new(db.clone());
                    c.begin().unwrap();
                    c.execute_sql(&set(3, 50)).unwrap();
                    c.execute_sql(&set(4, 51)).unwrap();
                    c.execute_sql(&format!("INSERT INTO t VALUES (100, {})", row(60))).unwrap();
                    c.execute_sql(&format!("INSERT INTO t VALUES (101, {})", row(61))).unwrap();
                    c.execute_sql("DELETE FROM t WHERE id = 5").unwrap();
                    c.execute_sql("SAVEPOINT a").unwrap();
                    c.execute_sql(&set(6, 52)).unwrap();
                    if own {
                        c.execute_sql(ddl).unwrap();
                    }
                    // Another connection waits until the transaction has ended.
                    let builder = (!own).then(|| {
                        let db = db.clone();
                        std::thread::spawn(move || db.execute_sql(ddl).map(|_| ()))
                    });
                    if builder.is_some() {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    c.execute_sql(&set(3, 70)).unwrap();
                    c.execute_sql(&set(100, 71)).unwrap();
                    c.execute_sql(&set(7, 72)).unwrap();
                    c.execute_sql("DELETE FROM t WHERE id = 101").unwrap();
                    c.execute_sql(&format!("INSERT INTO t VALUES (102, {})", row(73))).unwrap();
                    match end {
                        "SAVEPOINT" => {
                            c.execute_sql("ROLLBACK TO SAVEPOINT a").unwrap();
                            c.execute_sql(&set(8, 74)).unwrap();
                            c.commit().unwrap();
                        }
                        "DROP" => {}
                        sql => drop(c.execute_sql(sql).unwrap()),
                    }
                    drop(c);
                    // Another end than COMMIT undoes the index too.
                    if own && end != "COMMIT" {
                        db.execute_sql(ddl).unwrap();
                    }
                    if let Some(builder) = builder {
                        builder.join().unwrap().unwrap();
                    }
                    assert_like_fresh_index(&db, index, ddl, &case);
                    if other_indexes {
                        assert_like_fresh_index(&db, "f0", "CREATE INDEX f0 ON t USING fts (s)", &case);
                    }
                }
            }
        }
    }
}

#[test]
fn create_index_covers_concurrent_autocommit_writes() {
    for (index, ddl) in INDEXES {
        let (_tmp, db) = TempDb::new("index_autocommit");
        setup(&db);
        for i in 200..1500 {
            db.execute_sql(&format!("INSERT INTO t VALUES ({i}, {})", row(i % 120))).unwrap();
        }
        let stop = Arc::new(AtomicBool::new(false));
        let writer = {
            let (db, stop) = (db.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut i = 1500;
                while !stop.load(Ordering::Relaxed) {
                    db.execute_sql(&format!("INSERT INTO t VALUES ({i}, {})", row(i % 120))).unwrap();
                    db.execute_sql(&set(i % 1300 + 200, i % 97)).unwrap();
                    i += 1;
                }
            })
        };
        std::thread::sleep(std::time::Duration::from_millis(10));
        db.execute_sql(ddl).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(10));
        stop.store(true, Ordering::Relaxed);
        writer.join().unwrap();
        assert_like_fresh_index(&db, index, ddl, "concurrent autocommit");
    }
}

#[test]
fn create_unique_index_sees_uncommitted_duplicates() {
    let (_tmp, db) = TempDb::new("index_unique");
    setup(&db);
    let mut c = Connection::new(db.clone());
    c.begin().unwrap();
    c.execute_sql("UPDATE t SET v = 4 WHERE id = 3").unwrap();
    assert!(db.execute_sql("CREATE UNIQUE INDEX u ON t (v)").is_err());
    c.commit().unwrap();
    let rows = db.execute_sql("SELECT COUNT(*) FROM t WHERE v = 4").unwrap().rows;
    assert_eq!(rows[0][0], Value::Int64(2));
}
