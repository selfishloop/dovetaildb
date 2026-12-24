//! Checkpoints must also happen when there is always some transaction that writes.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

fn open(dir: &tempdir::Dir, threshold: u64) -> Arc<Database> {
    let options = DatabaseOptions { wal_checkpoint_threshold_bytes: threshold, ..DatabaseOptions::default() };
    Arc::new(Database::open(&dir.0.join("t.dtdb"), options).unwrap())
}

mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn checkpoints(db: &Database) -> i64 {
    let rows = db.execute_sql("PRAGMA dovetail_stats").unwrap().rows;
    let row = rows.into_iter().find(|r| r[0] == Value::Text("checkpoints_completed".into())).unwrap();
    if let Value::Int64(n) = row[1] { n } else { panic!() }
}

#[test]
fn overlapping_transactions_do_not_prevent_checkpoints() {
    let dir = tempdir::Dir::new("ckpt_load");
    let db = open(&dir, 64 * 1024);
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)").unwrap();
    for i in 0..4 {
        db.execute_sql(&format!("INSERT INTO t VALUES ({i}, 0)")).unwrap();
    }
    let before = checkpoints(&db);
    let stop = AtomicBool::new(false);
    let counts: Vec<AtomicU64> = (0..4).map(|_| AtomicU64::new(0)).collect();
    std::thread::scope(|scope| {
        for i in 0..4 {
            let (db, stop, count) = (db.clone(), &stop, &counts[i]);
            scope.spawn(move || {
                let mut c = Connection::new(db);
                while !stop.load(Ordering::Relaxed) {
                    c.execute_sql("BEGIN").unwrap();
                    c.execute_sql(&format!("UPDATE t SET n = n + 1 WHERE id = {i}")).unwrap();
                    // Long enough that another transaction is always writing.
                    std::thread::sleep(Duration::from_millis(3));
                    for _ in 0..20 {
                        c.execute_sql(&format!("UPDATE t SET n = n + 1 WHERE id = {i}")).unwrap();
                    }
                    c.execute_sql("COMMIT").unwrap();
                    count.fetch_add(21, Ordering::Relaxed);
                }
            });
        }
        let end = Instant::now() + Duration::from_secs(20);
        while checkpoints(&db) < before + 3 && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(10));
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert!(checkpoints(&db) >= before + 3, "no checkpoint while transactions overlap");
    // Reopened without a checkpoint at the end, every committed change is there.
    // The check waits for a checkpoint that another thread still finishes.
    assert_eq!(db.verify_integrity(false), ["ok"]);
    std::mem::forget(db);
    let copy = dir.0.join("copy.dtdb");
    for suffix in ["", ".dtwal"] {
        std::fs::copy(format!("{}{suffix}", dir.0.join("t.dtdb").display()), format!("{}{suffix}", copy.display())).unwrap();
    }
    let db = Database::open(&copy, DatabaseOptions::default()).unwrap();
    for (i, count) in counts.iter().enumerate() {
        let rows = db.execute_sql(&format!("SELECT n FROM t WHERE id = {i}")).unwrap().rows;
        assert_eq!(rows, [[Value::Int64(count.load(Ordering::Relaxed) as i64)]]);
    }
}

/// A transaction that stays open must delay the others only for a moment.
#[test]
fn an_open_transaction_does_not_block_the_others() {
    let dir = tempdir::Dir::new("ckpt_open");
    let db = open(&dir, 64 * 1024);
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, n BIGINT)").unwrap();
    db.execute_sql("INSERT INTO t VALUES (1, 0), (2, 0)").unwrap();
    let mut open = Connection::new(db.clone());
    open.execute_sql("BEGIN").unwrap();
    open.execute_sql("UPDATE t SET n = 7 WHERE id = 1").unwrap();
    let before = checkpoints(&db);
    let start = Instant::now();
    let mut c = Connection::new(db.clone());
    for _ in 0..3000 {
        c.execute_sql("BEGIN").unwrap();
        c.execute_sql("UPDATE t SET n = n + 1 WHERE id = 2").unwrap();
        c.execute_sql("COMMIT").unwrap();
    }
    assert!(start.elapsed() < Duration::from_secs(60), "{:?}", start.elapsed());
    db.checkpoint().unwrap();
    assert_eq!(checkpoints(&db), before, "a checkpoint must not contain an open transaction");
    open.execute_sql("ROLLBACK").unwrap();
    db.checkpoint().unwrap();
    assert!(checkpoints(&db) > before);
    let rows = db.execute_sql("SELECT n FROM t ORDER BY id").unwrap().rows;
    assert_eq!(rows, [[Value::Int64(0)], [Value::Int64(3000)]]);
}
