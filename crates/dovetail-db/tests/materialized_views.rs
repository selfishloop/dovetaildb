//! Materialized views are still there after a new start and a crash, with their rows, indexes and text, and
//! others read the old rows while one is refreshed.

use dovetail_common::Value;
use dovetail_db::{Database, DatabaseOptions};
use std::path::{Path, PathBuf};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dovetail_materialized_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(path: &Path) -> Database {
    Database::open(path, DatabaseOptions { wal_checkpoint_threshold_bytes: 0, ..Default::default() }).unwrap()
}

fn run(db: &Database, all: &[&str]) {
    all.iter().for_each(|sql| {
        db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    });
}

fn number(db: &Database, sql: &str) -> i64 {
    match db.execute_sql(sql).unwrap().rows.remove(0).remove(0) {
        Value::Int64(n) => n,
        other => panic!("{sql}: {other:?}"),
    }
}

fn code(db: &Database, sql: &str) -> String {
    db.execute_sql(sql).map_or_else(|e| e.sqlstate().to_string(), |_| "ok".into())
}

fn fill(db: &Database) {
    run(db, &[
        "CREATE TABLE t(id INT PRIMARY KEY, n INT)",
        "INSERT INTO t SELECT i, i * 2 FROM generate_series(1, 5000) AS i",
        "CREATE MATERIALIZED VIEW m AS SELECT * FROM t WHERE n > 100",
        "CREATE UNIQUE INDEX mi ON m(id)",
        "CREATE MATERIALIZED VIEW empty AS SELECT * FROM t WITH NO DATA",
        "INSERT INTO t VALUES(6000, 6000)",
    ]);
}

fn check(db: &Database) {
    assert_eq!(number(db, "SELECT count(*) FROM m"), 4950);
    assert_eq!(number(db, "SELECT n FROM m WHERE id = 4000"), 8000);
    assert_eq!(code(db, "SELECT * FROM empty"), "55000");
    assert_eq!(code(db, "INSERT INTO m VALUES(1, 1)"), "42809");
    run(db, &["ALTER TABLE t RENAME COLUMN n TO number", "REFRESH MATERIALIZED VIEW CONCURRENTLY m", "REFRESH MATERIALIZED VIEW empty"]);
    assert_eq!(number(db, "SELECT count(*) FROM m"), 4951);
    assert_eq!(number(db, "SELECT n FROM m WHERE id = 6000"), 6000);
    assert_eq!(number(db, "SELECT count(*) FROM empty"), 5001);
    assert!(db.verify_integrity(false).is_empty() || db.verify_integrity(false) == ["ok"]);
}

#[test]
fn they_survive_a_new_start_and_a_crash() {
    let dir = folder("start");
    let (path, copy) = (dir.join("a.dtdb"), dir.join("b.dtdb"));
    {
        let db = open(&path);
        fill(&db);
        // A crash is a copy of the files while the database is open.
        for end in ["", ".dtwal"] {
            std::fs::copy(format!("{}{end}", path.display()), format!("{}{end}", copy.display())).unwrap();
        }
    }
    check(&open(&path));
    check(&open(&copy));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_backup_has_them() {
    let dir = folder("backup");
    let db = open(&dir.join("a.dtdb"));
    fill(&db);
    db.execute_sql(&format!("VACUUM INTO '{}'", dir.join("copy.dtdb").display())).unwrap();
    check(&open(&dir.join("copy.dtdb")));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn others_read_the_old_rows_during_a_refresh() {
    let dir = folder("others");
    let db = std::sync::Arc::new(open(&dir.join("a.dtdb")));
    fill(&db);
    let mut one = dovetail_db::Connection::new(db.clone());
    one.execute_sql("BEGIN").unwrap();
    one.execute_sql("REFRESH MATERIALIZED VIEW m").unwrap();
    assert_eq!(one.execute_sql("SELECT count(*) FROM m").unwrap().rows, [[Value::Int64(4951)]]);
    assert_eq!(number(&db, "SELECT count(*) FROM m"), 4950);
    one.execute_sql("ROLLBACK").unwrap();
    assert_eq!(number(&db, "SELECT count(*) FROM m"), 4950);
    drop(one);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
