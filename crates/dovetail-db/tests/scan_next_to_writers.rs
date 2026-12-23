//! Scans run at the same time as commits and rollbacks, and must still see one point in time.

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ROWS: i64 = 6000;
const TOTAL: i64 = ROWS * 100;

/// Moves an amount between two rows and moves one row to another key, sometimes rolled back.
fn write(db: &Arc<Database>, seed: u64, until: Instant, commits: &AtomicU64) {
    let mut conn = Connection::new(db.clone());
    let mut x = seed;
    while Instant::now() < until {
        let mut next = |n: i64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x % n as u64) as i64
        };
        let (a, b, amount) = (next(ROWS), next(ROWS), next(50));
        let (undo, moved) = (next(4) == 0, next(5) == 0);
        conn.begin().unwrap();
        let result = (|| -> Result<(), DovetailError> {
            conn.execute_sql(&format!("UPDATE t SET v = v - {amount} WHERE k = {a}"))?;
            conn.execute_sql(&format!("UPDATE t SET v = v + {amount} WHERE k = {b}"))?;
            if moved {
                let rows = conn.execute_sql(&format!("SELECT id, v FROM t WHERE k = {a}"))?.rows;
                let [Value::Int64(id), Value::Int64(v)] = rows[0][..] else { panic!("{rows:?}") };
                conn.execute_sql(&format!("DELETE FROM t WHERE id = {id}"))?;
                let id = (id + 10_000) % 1_000_000;
                conn.execute_sql(&format!("INSERT INTO t VALUES ({id}, {a}, {v}, {})", a % 7))?;
            }
            Ok(())
        })();
        match result {
            Ok(()) if !undo => {
                conn.commit().unwrap();
                commits.fetch_add(1, Relaxed);
            }
            Ok(()) => conn.rollback().unwrap(),
            Err(DovetailError::TxnAborted(_) | DovetailError::DuplicateKey) => conn.rollback().unwrap(),
            Err(e) => panic!("{e:?}"),
        }
    }
}

fn int(v: &Value) -> i64 {
    match v {
        Value::Int64(n) => *n,
        Value::Decimal(d) => d.to_string().parse::<f64>().unwrap() as i64,
        Value::Float64(f) => *f as i64,
        other => panic!("{other:?}"),
    }
}

/// Row count and sum of `v` as seen by different ways to execute a scan.
fn read(n: usize, query: &mut dyn FnMut(&str) -> Vec<Vec<Value>>) -> (i64, i64) {
    let sum = |rows: Vec<Vec<Value>>, count: usize, v: usize| {
        rows.iter().fold((0, 0), |s, row| (s.0 + int(&row[count]), s.1 + int(&row[v])))
    };
    match n % 5 {
        0 => sum(query("SELECT COUNT(*), SUM(v) FROM t"), 0, 1),
        1 => sum(query("SELECT COUNT(*), SUM(v) FROM t WHERE k >= 0"), 0, 1),
        2 => sum(query("SELECT g, COUNT(*), SUM(v) FROM t GROUP BY g"), 1, 2),
        3 => sum(query("SELECT 1, v FROM t ORDER BY v, id"), 0, 1),
        _ => sum(query("SELECT 1, a.v FROM t a JOIN t b ON a.id = b.id"), 0, 1),
    }
}

fn run(duration: Duration) {
    let dir = std::env::temp_dir().join(format!("dovetail_scan_writers_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let options = DatabaseOptions { sync_mode: dovetail_wal::SyncMode::Normal, ..Default::default() };
    let db = Arc::new(Database::open(dir.join("a.dtdb"), options).unwrap());
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT UNIQUE, v BIGINT, g BIGINT)").unwrap();
    let table = db.table_id("t").unwrap();
    let rows: Vec<_> = (0..ROWS).map(|i| (i, [i, i, 100, i % 7].map(Value::Int64).to_vec())).collect();
    db.insert_batch_i64(table, &rows).unwrap();

    let until = Instant::now() + duration;
    let (commits, reads) = (AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|s| {
        for w in 1..4 {
            let (db, commits) = (&db, &commits);
            s.spawn(move || write(db, w * 0x9E37_79B9, until, commits));
        }
        for r in 0..3 {
            let (db, reads) = (&db, &reads);
            s.spawn(move || {
                let mut n = r;
                while Instant::now() < until {
                    // Outside a transaction, and twice inside one.
                    let seen = read(n, &mut |sql| db.execute_sql(sql).unwrap().rows);
                    assert_eq!(seen, (ROWS, TOTAL), "query {}", n % 5);
                    let mut conn = Connection::new(db.clone());
                    conn.begin().unwrap();
                    for n in [n + 1, n + 2] {
                        let seen = read(n, &mut |sql| conn.execute_sql(sql).unwrap().rows);
                        assert_eq!(seen, (ROWS, TOTAL), "query {} in a transaction", n % 5);
                    }
                    conn.commit().unwrap();
                    n += 1;
                    reads.fetch_add(3, Relaxed);
                }
            });
        }
    });
    println!("{commits:?} commits, {reads:?} scans");
    assert_eq!(read(0, &mut |sql| db.execute_sql(sql).unwrap().rows), (ROWS, TOTAL));
    assert_eq!(db.verify_integrity(false), ["ok"]);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn scans_see_one_point_in_time() {
    let seconds = std::env::var("SCAN_TEST_SECONDS").ok().and_then(|s| s.parse().ok());
    run(seconds.map_or(Duration::from_millis(1500), Duration::from_secs));
}
