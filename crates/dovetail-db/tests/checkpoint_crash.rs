//! Crashes in the middle of a checkpoint. Run with `--features failpoints`.
#![cfg(feature = "failpoints")]

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::Path;
use std::process::Command;
use std::sync::Arc;

const CRASH_DB: &str = "DOVETAIL_CHECKPOINT_CRASH_DB";

fn open(path: &Path, encrypted: bool) -> Arc<Database> {
    let options = DatabaseOptions {
        wal_checkpoint_threshold_bytes: 0,
        encryption_key: encrypted.then_some([7; 32]),
        ..Default::default()
    };
    Arc::new(Database::open(path, options).unwrap())
}

fn insert(db: &Arc<Database>, ids: impl Iterator<Item = i64>) {
    let mut conn = Connection::new(db.clone());
    let stmt = db.prepare("INSERT INTO t VALUES ($1, $2)").unwrap();
    conn.begin().unwrap();
    for id in ids {
        let row = [Value::Int64(id), Value::Text(format!("row_{id:0100}"))];
        conn.execute_prepared(&stmt, &row).unwrap();
    }
    conn.commit().unwrap();
}

fn assert_state(db: &Database, rows: i64, step: &str) {
    assert_eq!(db.verify_integrity(false), ["ok"], "{step}");
    let count = db.execute_sql("SELECT COUNT(*) FROM t").unwrap().rows;
    assert_eq!(count, [[Value::Int64(rows)]], "{step}");
}

/// Text that does not get smaller by compression.
fn noise(seed: u64, len: usize) -> String {
    let mut x = seed * 7919 + 1;
    let letters = (0..len).map(|_| {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        char::from(b'a' + (x % 26) as u8)
    });
    letters.collect()
}

/// The part that crashes, run by the test below in its own process.
#[test]
fn child_that_crashes() {
    let Ok(path) = std::env::var(CRASH_DB) else { return };
    let (path, failpoint) = path.split_once('|').unwrap();
    let db = open(Path::new(path), failpoint.starts_with("encrypted "));
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, s TEXT)").unwrap();
    db.execute_sql("CREATE TABLE large (id BIGINT PRIMARY KEY, s TEXT)").unwrap();
    insert(&db, (0..20_000).step_by(10));
    for id in 0..60 {
        db.execute_sql(&format!("INSERT INTO large VALUES ({id}, '{}')", noise(id, 60_000))).unwrap();
    }
    db.checkpoint().unwrap();
    // Fills the free list, from which the rows below then take their pages.
    db.execute_sql("UPDATE large SET s = 'small'").unwrap();
    db.checkpoint().unwrap();
    insert(&db, (1..20_000).step_by(2));
    if failpoint.contains("fresh") {
        // More than the free list has.
        for id in 60..260 {
            db.execute_sql(&format!("INSERT INTO large VALUES ({id}, '{}')", noise(id, 60_000))).unwrap();
        }
    }
    std::env::set_var("DOVETAIL_FAILPOINT", failpoint.trim_start_matches("encrypted "));
    let _ = db.checkpoint();
    panic!("did not crash");
}

#[test]
fn a_crash_during_a_checkpoint_loses_nothing() {
    for failpoint in [
        "dwb_mid_write",
        "dwb_after_sync_mid_data_flush",
        "encrypted dwb_after_sync_mid_data_flush",
        "ckpt_after_data_before_wal_reset",
        "flush_torn_fresh_pages",
        "encrypted flush_torn_fresh_pages",
        "flush_after_fresh_pages",
        "encrypted flush_after_fresh_pages",
    ] {
        let dir = std::env::temp_dir().join(format!("dovetail_ckpt_crash_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.dtdb");
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["child_that_crashes", "--exact", "--nocapture"])
            .env(CRASH_DB, format!("{}|{failpoint}", path.display()))
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(99), "{failpoint}");

        let encrypted = failpoint.starts_with("encrypted ");
        let db = open(&path, encrypted);
        assert_state(&db, 12_000, &format!("{failpoint}: reopened"));
        if failpoint.contains("fresh") {
            let rows = db.execute_sql("SELECT s FROM large WHERE id >= 60 ORDER BY id").unwrap().rows;
            assert_eq!(rows.len(), 200, "{failpoint}");
            for (id, row) in (60..).zip(&rows) {
                assert!(row[0] == Value::Text(noise(id, 60_000)), "{failpoint}: {id}");
            }
        }
        insert(&db, 100_000..130_000);
        assert_state(&db, 42_000, &format!("{failpoint}: more rows"));
        db.checkpoint().unwrap();
        drop(db);
        assert_state(&open(&path, encrypted), 42_000, &format!("{failpoint}: reopened again"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

const CRASH_LOAD_DB: &str = "DOVETAIL_CHECKPOINT_CRASH_LOAD_DB";
const CLIENTS: i64 = 4;

/// New pages have a way of their own to the file if there are many of them.
fn text_len(failpoint: &str) -> usize {
    if failpoint.contains("fresh") { 5000 } else { 500 }
}

/// Commits go on while the checkpoint waits for the disk. Each client notes what was confirmed to it.
#[test]
fn child_that_crashes_under_load() {
    use std::io::Write;
    let Ok(path) = std::env::var(CRASH_LOAD_DB) else { return };
    let (path, failpoint) = path.split_once('|').unwrap();
    let options = DatabaseOptions {
        wal_checkpoint_threshold_bytes: 128 * text_len(failpoint) as u64,
        encryption_key: failpoint.starts_with("encrypted ").then_some([7; 32]),
        ..Default::default()
    };
    let db = Arc::new(Database::open(path, options).unwrap());
    db.execute_sql("CREATE TABLE t (client INT, n INT, s TEXT, PRIMARY KEY (client, n))").unwrap();
    db.execute_sql("CREATE TABLE last (client INT PRIMARY KEY, n INT)").unwrap();
    std::thread::scope(|scope| {
        for client in 0..CLIENTS {
            let db = db.clone();
            scope.spawn(move || {
                let mut confirmed = std::fs::File::create(format!("{path}.{client}")).unwrap();
                let mut c = Connection::new(db);
                c.execute_sql(&format!("INSERT INTO last VALUES ({client}, 0)")).unwrap();
                for n in 1.. {
                    c.execute_sql("BEGIN").unwrap();
                    c.execute_sql(&format!("INSERT INTO t VALUES ({client}, {n}, '{}')", noise(n as u64, text_len(failpoint)))).unwrap();
                    c.execute_sql(&format!("DELETE FROM t WHERE client = {client} AND n = {n} - 500")).unwrap();
                    c.execute_sql(&format!("UPDATE last SET n = {n} WHERE client = {client}")).unwrap();
                    c.execute_sql("COMMIT").unwrap();
                    confirmed.write_all(b".").unwrap();
                }
            });
        }
        // The file only grows at the start.
        let wait = if failpoint.contains("fresh") { 0 } else { 500 };
        std::thread::sleep(std::time::Duration::from_millis(wait));
        std::env::set_var("DOVETAIL_FAILPOINT", failpoint.trim_start_matches("encrypted "));
        std::thread::sleep(std::time::Duration::from_secs(60));
        std::process::exit(1);
    });
}

#[test]
fn a_crash_while_others_commit_loses_nothing() {
    for failpoint in [
        "ckpt_begun",
        "dwb_mid_write",
        "flush_after_fresh_pages",
        "flush_torn_fresh_pages",
        "dwb_after_sync_mid_data_flush",
        "ckpt_after_data_before_wal_reset",
        "wal_front_free",
        "wal_front_written",
        "wal_front_used",
    ] {
        for (round, encrypted) in [false, true, false].into_iter().enumerate() {
            let name = format!("{}{failpoint}", if encrypted { "encrypted " } else { "" });
            let dir = std::env::temp_dir().join(format!("dovetail_ckpt_crash_load_{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("a.dtdb");
            let status = Command::new(std::env::current_exe().unwrap())
                .args(["child_that_crashes_under_load", "--exact", "--nocapture"])
                .env(CRASH_LOAD_DB, format!("{}|{name}", path.display()))
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(99), "{name}");
            // The second time after a checkpoint and more rows.
            for reopened in 0..2 {
                let db = open(&path, encrypted);
                let step = format!("{name}, round {round}, reopened {reopened}");
                assert_eq!(db.verify_integrity(false), ["ok"], "{step}");
                for client in 0..CLIENTS {
                    let number = |sql: &str| match db.execute_sql(sql).unwrap().rows[0][0] {
                        Value::Int64(n) => n,
                        ref other => panic!("{other:?}"),
                    };
                    let confirmed = std::fs::metadata(format!("{}.{client}", path.display())).unwrap().len() as i64;
                    let last = number(&format!("SELECT n FROM last WHERE client = {client}"));
                    assert!(last == confirmed || last == confirmed + 1, "{step}: {last} of {confirmed}");
                    let rows = number(&format!("SELECT count(*) FROM t WHERE client = {client} AND n > {last} - 500 AND n <= {last}"));
                    let all = number(&format!("SELECT count(*) FROM t WHERE client = {client}"));
                    assert_eq!((rows, all), (last.min(500), last.min(500)), "{step}");
                    let texts = db.execute_sql(&format!("SELECT n, s FROM t WHERE client = {client}")).unwrap().rows;
                    for row in texts {
                        let Value::Int64(n) = row[0] else { panic!("{row:?}") };
                        assert!(row[1] == Value::Text(noise(n as u64, text_len(failpoint))), "{step}: {n}");
                    }
                }
                db.execute_sql("CREATE TABLE IF NOT EXISTS more (n INT)").unwrap();
                db.checkpoint().unwrap();
                db.execute_sql("INSERT INTO more VALUES (1)").unwrap();
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }
}
