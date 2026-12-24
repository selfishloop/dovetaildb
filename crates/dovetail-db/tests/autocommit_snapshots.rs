//! A transaction sees the same rows every time it looks, also next to writes outside a transaction.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ROWS: i64 = 20;

fn check(name: &str, write: impl Fn(&Database, u32, i64) + Sync) {
    let dir = std::env::temp_dir().join(format!("dovetail_autocommit_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let options =
        DatabaseOptions { sync_mode: dovetail_wal::SyncMode::Normal, ..DatabaseOptions::default() };
    let db = Arc::new(Database::open(dir.join("db"), options).unwrap());
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap();
    let table = db.table_id("t").unwrap();
    for id in 0..ROWS {
        db.put_row_i64(table, id, &[id, 0].map(Value::Int64)).unwrap();
    }
    let seconds = std::env::var("SNAPSHOT_TEST_SECONDS").ok().and_then(|s| s.parse().ok());
    let until = Instant::now() + seconds.map_or(Duration::from_millis(700), Duration::from_secs);
    let (writes, reads) = (AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|s| {
        s.spawn(|| {
            for n in 1.. {
                write(&db, table, n);
                writes.fetch_add(1, Relaxed);
                if Instant::now() >= until {
                    break;
                }
            }
        });
        for _ in 0..3 {
            s.spawn(|| {
                let mut conn = Connection::new(db.clone());
                while Instant::now() < until {
                    conn.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                    let mut look = || conn.execute_sql("SELECT id, v FROM t ORDER BY id").unwrap().rows;
                    let first = look();
                    for _ in 0..3 {
                        assert_eq!(look(), first);
                    }
                    conn.commit().unwrap();
                    reads.fetch_add(1, Relaxed);
                }
            });
        }
    });
    println!("{name}: {writes:?} writes, {reads:?} transactions");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn single_rows() {
    check("rows", |db, table, n| {
        let id = n % ROWS;
        db.put_row_i64(table, id, &[id, n].map(Value::Int64)).unwrap();
    });
}

#[test]
fn batches() {
    check("batches", |db, table, n| {
        let rows: Vec<_> = (0..ROWS).map(|id| (id, [id, n].map(Value::Int64).to_vec())).collect();
        db.insert_batch_i64(table, &rows).unwrap();
    });
}

#[test]
fn deleted_rows() {
    check("deletes", |db, table, n| {
        let id = n % ROWS;
        assert!(db.delete_row_i64(table, id).unwrap());
        db.insert_row_i64_strict(table, id, &[id, n].map(Value::Int64)).unwrap();
    });
}

#[test]
fn deleted_batches() {
    check("batch_deletes", |db, table, n| {
        let ids: Vec<i64> = (0..ROWS).filter(|id| (id + n) % 3 == 0).collect();
        assert_eq!(db.delete_batch_i64(table, &ids).unwrap(), ids.len());
        let rows: Vec<_> = ids.iter().map(|&id| (id, [id, n].map(Value::Int64).to_vec())).collect();
        db.insert_batch_i64_strict(table, &rows).unwrap();
    });
}
