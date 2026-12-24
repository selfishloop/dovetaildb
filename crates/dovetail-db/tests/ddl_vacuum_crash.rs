//! Crash safety of DDL while a write transaction is open, and VACUUM under concurrent writes.
//! A crash is simulated by copying `.dtdb` + `.dtwal` while the database is still open.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn live(&self) -> PathBuf {
        self.0.join("live.dtdb")
    }
    fn open(&self) -> Arc<Database> {
        open(&self.live()).unwrap()
    }
    /// Opens the database as it would be found after a crash right now.
    fn crash(&self) -> Result<Arc<Database>, String> {
        static IMAGES: AtomicUsize = AtomicUsize::new(0);
        let n = IMAGES.fetch_add(1, Ordering::Relaxed);
        let image = self.0.join(format!("crash{n}.dtdb"));
        std::fs::copy(self.live(), &image).unwrap();
        std::fs::copy(
            format!("{}.dtwal", self.live().display()),
            format!("{}.dtwal", image.display()),
        )
        .unwrap();
        let db = open(&image)?;
        match db.verify_integrity(false) {
            ok if ok == ["ok"] => Ok(db),
            errors => Err(format!("integrity: {errors:?}")),
        }
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path) -> Result<Arc<Database>, String> {
    let opts = DatabaseOptions {
        wal_checkpoint_threshold_bytes: 0,
        ..Default::default()
    };
    Database::open(path, opts)
        .map(Arc::new)
        .map_err(|e| format!("open: {e:?}"))
}

fn ints(db: &Database, sql: &str) -> Vec<i64> {
    let rows = db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}")).rows;
    rows.iter()
        .map(|r| match r[0] {
            Value::Int64(v) => v,
            ref other => panic!("{sql}: {other:?}"),
        })
        .collect()
}

/// Table `t` with checkpointed rows plus committed rows that split its leaves after the checkpoint.
fn seed(db: &Arc<Database>) {
    let pad = "x".repeat(300);
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT)").unwrap();
    for i in 0..200 {
        db.execute_sql(&format!("INSERT INTO t VALUES ({}, {i}, '{pad}')", i * 10)).unwrap();
    }
    db.checkpoint().unwrap();
    for i in 0..200 {
        db.execute_sql(&format!("INSERT INTO t VALUES ({}, {i}, 'word{i} {pad}')", i * 10 + 1))
            .unwrap();
    }
    db.execute_sql("UPDATE t SET v = 1000 WHERE id = 11").unwrap();
    db.execute_sql("DELETE FROM t WHERE id = 21").unwrap();
}

fn assert_rows_intact(db: &Database, step: &str) {
    assert_eq!(ints(db, "SELECT COUNT(*) FROM t"), [399], "{step}");
    assert_eq!(ints(db, "SELECT v FROM t WHERE id = 0"), [0], "{step}: uncommitted row leaked");
    assert_eq!(ints(db, "SELECT v FROM t WHERE id = 11"), [1000], "{step}");
}

#[test]
fn ddl_survives_a_crash_while_a_write_transaction_is_open() {
    let tmp = TempDb::new("ddl_open_txn");
    let db = tmp.open();
    seed(&db);
    db.execute_sql("CREATE TABLE doomed (id BIGINT PRIMARY KEY)").unwrap();
    db.execute_sql("CREATE INDEX doomed_idx ON t (id)").unwrap();

    db.execute_sql("CREATE TABLE other (id BIGINT PRIMARY KEY)").unwrap();

    // The transaction changes `t` only after the indexes on it exist: CREATE INDEX does not see rows
    // that an open transaction has changed, which is a separate limitation.
    let mut writer = Connection::new(db.clone());
    writer.begin().unwrap();
    writer.execute_sql("INSERT INTO other VALUES (1)").unwrap();

    let steps = [
        "CREATE TABLE a (id BIGINT PRIMARY KEY, u BIGINT UNIQUE)",
        "INSERT INTO a VALUES (1, 5)",
        "CREATE INDEX t_v ON t (v)",
        "DROP INDEX doomed_idx",
        // From here on the transaction has changed `t`, so that nobody else can change its indexes.
        "CREATE INDEX t_s ON t USING fts (s)",
        "INSERT INTO t VALUES (9999, 4242, 'late zebra')",
        "DELETE FROM t WHERE id = 9999",
        "CREATE VIEW w AS SELECT id FROM t WHERE v = 1000",
        "CREATE TABLE j (id BIGINT PRIMARY KEY, d JSONB)",
        "INSERT INTO j VALUES (1, '{\"brand_new_key\": 5}')",
        "DROP TABLE doomed",
        "DROP VIEW w",
    ];
    for sql in steps {
        db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
        if sql.starts_with("CREATE INDEX t_s") {
            writer.execute_sql("UPDATE t SET v = 777 WHERE id = 0").unwrap();
        }
        let after = tmp.crash().unwrap_or_else(|e| panic!("crash after `{sql}`: {e}"));
        if !sql.contains("9999, 4242") {
            assert_rows_intact(&after, sql);
        }
        if db.table_id("a").is_some() && !sql.starts_with("CREATE TABLE a") {
            assert_eq!(ints(&after, "SELECT id FROM a WHERE u = 5"), [1], "{sql}");
        }
        if sql.starts_with("INSERT INTO j") {
            let keys = "SELECT id FROM j WHERE d->>'brand_new_key' = '5'";
            assert_eq!(ints(&after, keys), [1]);
        }
        assert_eq!(after.table_id("doomed").is_some(), db.table_id("doomed").is_some(), "{sql}");
        assert_eq!(after.has_view("w"), db.has_view("w"), "{sql}");
    }

    let after = tmp.crash().unwrap();
    assert_eq!(ints(&after, "SELECT id FROM t WHERE v = 1000"), [11]);
    let word = "SELECT id FROM t WHERE fts_match(s, 'word7')";
    assert_eq!(ints(&after, word), ints(&db, word));
    drop(after);

    writer.commit().unwrap();
    let after = tmp.crash().unwrap();
    assert_eq!(ints(&after, "SELECT id FROM t WHERE v = 777"), [0]);
    db.checkpoint().unwrap();
    let after = tmp.crash().unwrap();
    assert_eq!(ints(&after, "SELECT id FROM t WHERE v = 777"), [0]);
    assert_eq!(ints(&after, word), ints(&db, word));
}

#[test]
fn ddl_inside_its_own_transaction_survives_a_crash() {
    let tmp = TempDb::new("ddl_own_txn");
    let db = tmp.open();
    seed(&db);
    let mut c = Connection::new(db.clone());
    c.begin().unwrap();
    c.execute_sql("INSERT INTO t VALUES (5, 5, 'x')").unwrap();
    c.execute_sql("CREATE TABLE a (id BIGINT PRIMARY KEY, d JSONB)").unwrap();
    c.execute_sql("INSERT INTO a VALUES (1, '{\"another_new_key\": 1}')").unwrap();
    c.commit().unwrap();
    let after = tmp.crash().unwrap();
    assert_eq!(ints(&after, "SELECT id FROM t WHERE id = 5"), [5]);
    assert_eq!(ints(&after, "SELECT id FROM a WHERE d->>'another_new_key' = '1'"), [1]);
}

/// ALTER TABLE and TRUNCATE rewrite rows outside the WAL, so they need a checkpoint to be durable.
/// With an open write transaction there can be none: they must fail instead of losing data later.
#[test]
fn table_rewrites_are_durable_or_refused() {
    let rewrites = [
        "ALTER TABLE t ADD COLUMN extra BIGINT DEFAULT 3",
        "ALTER TABLE t RENAME COLUMN v TO v2",
        "ALTER TABLE t DROP COLUMN s",
        "ALTER TABLE t RENAME TO t2",
        "TRUNCATE TABLE t",
    ];
    for sql in rewrites {
        let tmp = TempDb::new("rewrite");
        let db = tmp.open();
        seed(&db);
        let mut writer = Connection::new(db.clone());
        writer.begin().unwrap();
        writer.execute_sql("UPDATE t SET v = 777 WHERE id = 0").unwrap();
        assert!(db.execute_sql(sql).is_err(), "`{sql}` accepted with an open write transaction");
        assert_rows_intact(&tmp.crash().unwrap(), sql);
        writer.rollback().unwrap();

        db.execute_sql(sql).unwrap();
        let after = tmp.crash().unwrap_or_else(|e| panic!("crash after `{sql}`: {e}"));
        let table = if sql.ends_with("t2") { "t2" } else { "t" };
        let count = format!("SELECT COUNT(*) FROM {table}");
        assert_eq!(ints(&after, &count), ints(&db, &count), "{sql}");
        let expected = if sql.starts_with("TRUNCATE") { 0 } else { 399 };
        assert_eq!(ints(&after, &count), [expected], "{sql}");
    }
}

#[test]
fn vacuum_keeps_concurrent_autocommit_writes() {
    vacuum_with_concurrent_writers("vacuum_autocommit", 3);
}

#[test]
fn vacuum_keeps_concurrent_autocommit_and_transaction_writes() {
    vacuum_with_concurrent_writers("vacuum_mixed", 4);
}

fn vacuum_with_concurrent_writers(name: &str, writers: i64) {
    let tmp = TempDb::new(name);
    let db = tmp.open();
    // A dropped table makes the surviving ids non-contiguous; VACUUM must not renumber them.
    db.execute_sql("CREATE TABLE gone (id BIGINT PRIMARY KEY)").unwrap();
    seed(&db);
    db.execute_sql("DROP TABLE gone").unwrap();
    let table_id = db.table_id("t").unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..writers)
        .map(|w| {
            let (db, stop) = (db.clone(), stop.clone());
            std::thread::spawn(move || {
                let mut c = Connection::new(db.clone());
                let insert = db.prepare("INSERT INTO t VALUES ($1, $2, $3)").unwrap();
                let mut acked = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let id = 100_000 * (w + 1) + acked.len() as i64;
                    let row = [Value::Int64(id), Value::Int64(1), Value::Text("c".into())];
                    match w {
                        0 => db.insert_row_i64_strict(table_id, id, &row).unwrap(),
                        1 => drop(db.execute_prepared(&insert, &row).unwrap()),
                        2 => drop(c.execute_prepared(&insert, &row).unwrap()),
                        _ => {
                            c.begin().unwrap();
                            c.execute_prepared(&insert, &row).unwrap();
                            c.commit().unwrap();
                        }
                    }
                    acked.push(id);
                    // Reads must keep working too.
                    assert_eq!(ints(&db, &format!("SELECT id FROM t WHERE id = {id}")), [id]);
                }
                acked
            })
        })
        .collect();
    for _ in 0..10 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        db.execute_sql("VACUUM").unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    let acked: Vec<i64> = writers.into_iter().flat_map(|w| w.join().unwrap()).collect();
    assert_eq!(db.table_id("t"), Some(table_id));

    for (state, db) in [("live", db.clone()), ("after crash", tmp.crash().unwrap())] {
        assert_eq!(db.verify_integrity(false), ["ok"], "{state}");
        let found: HashSet<i64> = ints(&db, "SELECT id FROM t").into_iter().collect();
        let lost = acked.iter().filter(|id| !found.contains(id)).count();
        assert_eq!(lost, 0, "{state}: lost {lost} of {} acknowledged rows", acked.len());
        assert_eq!(found.len(), acked.len() + 399, "{state}");
    }
}

#[test]
fn vacuum_with_an_open_write_transaction_survives_a_crash() {
    let tmp = TempDb::new("vacuum_open_txn");
    let db = tmp.open();
    seed(&db);
    // Rolled-back inserts leave empty leaves, which VACUUM frees.
    let mut c = Connection::new(db.clone());
    c.begin().unwrap();
    for i in 0..500 {
        c.execute_sql(&format!("INSERT INTO t VALUES ({}, 0, '{}')", 50_000 + i, "y".repeat(300)))
            .unwrap();
    }
    c.rollback().unwrap();
    db.checkpoint().unwrap();
    let count = ints(&db, "SELECT COUNT(*) FROM t");
    let mut writer = Connection::new(db.clone());
    writer.begin().unwrap();
    writer.execute_sql("UPDATE t SET v = 777 WHERE id = 0").unwrap();
    db.execute_sql("VACUUM").unwrap();
    let after = tmp.crash().unwrap();
    assert_eq!(ints(&after, "SELECT COUNT(*) FROM t"), count);
    assert_eq!(ints(&after, "SELECT v FROM t WHERE id = 0"), [0]);
    writer.commit().unwrap();
    db.execute_sql("VACUUM").unwrap();
    let after = tmp.crash().unwrap();
    assert_eq!(ints(&after, "SELECT COUNT(*) FROM t"), count);
    assert_eq!(ints(&after, "SELECT v FROM t WHERE id = 0"), [777]);
}
