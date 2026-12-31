//! Transactions that stay open while others change what they see, when old versions of rows are on disk.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct Dir(PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(name: &str, options: DatabaseOptions) -> (Dir, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let options = DatabaseOptions { sync_mode: dovetail_wal::SyncMode::Normal, ..options };
    let db = Database::open(dir.join("a.dtdb"), options).unwrap();
    (Dir(dir), Arc::new(db))
}

fn number(c: &mut Connection, sql: &str) -> i64 {
    match &c.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows[0][0] {
        Value::Int64(n) => *n,
        Value::Decimal(n) => n.to_string().parse().unwrap(),
        other => panic!("{sql}: {other:?}"),
    }
}

fn status(c: &mut Connection, name: &str) -> i64 {
    let rows = c.execute_sql("PRAGMA dovetail_stats").unwrap().rows;
    let row = rows.iter().find(|row| row[0] == Value::Text(name.into())).unwrap();
    match row[1] {
        Value::Int64(n) => n,
        _ => panic!("{row:?}"),
    }
}

#[test]
fn memory_stays_below_the_limit_and_the_disk_is_given_back() {
    const LIMIT: usize = 2 << 20;
    let (_dir, db) = open("old_disk_limit", DatabaseOptions { old_versions_bytes: LIMIT, ..Default::default() });
    let mut w = Connection::new(db.clone());
    w.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, g INT, v INT, s TEXT)").unwrap();
    w.execute_sql("CREATE INDEX t_g ON t(g)").unwrap();
    w.execute_sql("INSERT INTO t SELECT i, i % 100, 0, repeat('x', 100) || i FROM generate_series(1, 30000) i").unwrap();
    let mut r = Connection::new(db.clone());
    r.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    assert_eq!(number(&mut r, "SELECT count(*) FROM t"), 30000);
    for id in 1..=20000 {
        w.execute_sql(&format!("UPDATE t SET v = 1, g = g + 1 WHERE id = {id}")).unwrap();
    }
    w.execute_sql("UPDATE t SET v = v + 1, s = 'new'").unwrap();
    w.execute_sql("DELETE FROM t WHERE id % 3 = 0").unwrap();
    w.execute_sql("ALTER TABLE t ADD COLUMN extra INT DEFAULT 5").unwrap();
    let (memory, disk) = (status(&mut w, "version_store_bytes"), status(&mut w, "version_store_disk_bytes"));
    assert!(memory < 2 * LIMIT as i64 && disk > LIMIT as i64, "{memory} bytes in memory, {disk} on disk");

    assert_eq!(number(&mut r, "SELECT count(*) FROM t"), 30000);
    assert_eq!(number(&mut r, "SELECT sum(v) FROM t"), 0);
    assert_eq!(number(&mut r, "SELECT count(*) FROM t WHERE s = repeat('x', 100) || id"), 30000);
    for g in 0..100 {
        assert_eq!(number(&mut r, &format!("SELECT count(*) FROM t WHERE g = {g}")), 300);
    }
    for id in (1..30000).step_by(997) {
        assert_eq!(number(&mut r, &format!("SELECT g FROM t WHERE id = {id}")), id % 100);
    }
    r.execute_sql("COMMIT").unwrap();
    assert_eq!(number(&mut r, "SELECT count(*) FROM t WHERE v = 2"), 13334);
    w.execute_sql("UPDATE t SET v = 0 WHERE id = 1").unwrap();
    assert_eq!((status(&mut w, "version_store_entries"), status(&mut w, "version_store_disk_bytes")), (0, 0));
}

#[test]
fn transactions_see_one_state_while_versions_move_to_disk() {
    const ROWS: i64 = 2000;
    // Everything goes to disk at once, and is encrypted there.
    let options = DatabaseOptions { old_versions_bytes: 0, encryption_key: Some([9; 32]), lock_wait: Duration::from_millis(20), ..Default::default() };
    let (_dir, db) = open("old_disk_threads", options);
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE a(id INT PRIMARY KEY, g INT, v INT)").unwrap();
    c.execute_sql("CREATE INDEX a_g ON a(g)").unwrap();
    c.execute_sql(&format!("INSERT INTO a SELECT i, i % 20, 100 FROM generate_series(1, {ROWS}) i")).unwrap();
    let done = AtomicBool::new(false);
    let mut most_on_disk = 0;
    std::thread::scope(|scope| {
        for t in 0..3i64 {
            let (db, done) = (db.clone(), &done);
            scope.spawn(move || {
                let mut c = Connection::new(db);
                let mut n = t * 1000 + 1;
                while !done.load(Ordering::Relaxed) {
                    n = n * 7919 % 1_000_003;
                    let (from, to) = (n % ROWS + 1, n * 31 % ROWS + 1);
                    // The sum of all `v` and the number of rows of each group stay the same.
                    let changed = (|| {
                        c.execute_sql("BEGIN")?;
                        if n % 40 == 0 {
                            c.execute_sql("UPDATE a SET v = v + CASE WHEN id % 2 = 0 THEN 1 ELSE -1 END")?;
                            c.execute_sql("UPDATE a SET g = 19 - g")?;
                        }
                        c.execute_sql(&format!("UPDATE a SET v = v - 1 WHERE id = {from}"))?;
                        c.execute_sql(&format!("UPDATE a SET v = v + 1 WHERE id = {to}"))
                    })();
                    let end = if changed.is_ok() && n % 5 != 0 { "COMMIT" } else { "ROLLBACK" };
                    let _ = c.execute_sql(end);
                }
            });
        }
        let readers: Vec<_> = (0..3)
            .map(|t| {
                let db = db.clone();
                scope.spawn(move || {
                    let mut c = Connection::new(db);
                    for round in 0..15 {
                        c.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
                        let all = "SELECT string_agg(id || ':' || g || ':' || v, ',' ORDER BY id) FROM a";
                        let first = c.execute_sql(all).unwrap().rows;
                        for look in 0..10 {
                            std::thread::sleep(Duration::from_millis(5 + t));
                            assert_eq!(number(&mut c, "SELECT sum(v) FROM a"), ROWS * 100, "round {round}, look {look}");
                            let g = (round + look) % 20;
                            assert_eq!(number(&mut c, &format!("SELECT count(*) FROM a WHERE g = {g}")), ROWS / 20);
                            let by_key = number(&mut c, &format!("SELECT count(*) FROM generate_series(1, {ROWS}) i JOIN a ON a.id = i"));
                            assert_eq!(by_key, ROWS);
                        }
                        assert!(c.execute_sql(all).unwrap().rows == first, "round {round}");
                        c.execute_sql("COMMIT").unwrap();
                    }
                })
            })
            .collect();
        while !readers.iter().all(|r| r.is_finished()) {
            most_on_disk = most_on_disk.max(status(&mut c, "version_store_disk_bytes"));
            std::thread::sleep(Duration::from_millis(20));
        }
        done.store(true, Ordering::Relaxed);
    });
    assert!(most_on_disk > 20_000, "{most_on_disk}");
    assert_eq!(number(&mut c, "SELECT sum(v) FROM a"), ROWS * 100);
    assert_eq!(c.execute_sql("PRAGMA integrity_check").unwrap().rows[0][0], Value::Text("ok".into()));
}

/// A single statement that changes many rows does not keep the old ones in memory either, while it can still
/// be undone, and others see what was there before.
#[test]
fn one_large_statement_moves_old_rows_to_disk() {
    const LIMIT: usize = 2 << 20;
    const ROWS: i64 = 100_000;
    for index in ["", "CREATE INDEX t_g ON t(g)", "CREATE UNIQUE INDEX t_u ON t(s); CREATE INDEX t_j ON t USING gin (j)"] {
        let (dir, db) = open("old_disk_one", DatabaseOptions { old_versions_bytes: LIMIT, ..Default::default() });
        let (mut w, mut r) = (Connection::new(db.clone()), Connection::new(db.clone()));
        w.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, g INT, v INT, s TEXT, j JSONB)").unwrap();
        w.execute_sql(&format!("INSERT INTO t SELECT i, i % 100, 0, repeat('x', 100) || i, '{{\"a\": 1}}' FROM generate_series(1, {ROWS}) i")).unwrap();
        w.execute_sql_batch(index).unwrap();
        r.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
        let before = |c: &mut Connection| {
            assert_eq!(number(c, "SELECT count(*) FROM t WHERE v = 0 AND s = repeat('x', 100) || id AND g = id % 100"), ROWS, "{index}");
            assert_eq!(number(c, "SELECT sum(id) FROM t WHERE g = 7"), (0..ROWS / 100).map(|i| i * 100 + 7).sum::<i64>(), "{index}");
            assert_eq!(number(c, "SELECT g FROM t WHERE id = 77777"), 77);
        };
        before(&mut r);
        w.execute_sql("BEGIN").unwrap();
        w.execute_sql("UPDATE t SET v = 5 WHERE id <= 10").unwrap();
        w.execute_sql("SAVEPOINT a").unwrap();
        for change in ["UPDATE t SET v = v + 1", "UPDATE t SET g = g + 1, v = 2", "DELETE FROM t WHERE id % 5 <> 0"] {
            w.execute_sql(change).unwrap();
            // GIN indexes want each row on its own.
            if !index.contains("gin") {
                let (memory, disk) = (status(&mut w, "version_store_bytes"), status(&mut w, "version_store_disk_bytes"));
                assert!(memory < 4 * LIMIT as i64, "{change}, {index}: {memory} bytes in memory, {disk} on disk");
            }
            before(&mut r);
            w.execute_sql("ROLLBACK TO a").unwrap();
            assert_eq!(number(&mut w, "SELECT sum(v) FROM t"), 50, "{change}, {index}");
            assert_eq!(number(&mut w, "SELECT count(*) FROM t WHERE s = repeat('x', 100) || id AND g = id % 100"), ROWS, "{change}, {index}");
        }
        w.execute_sql("UPDATE t SET v = v + 1").unwrap();
        w.execute_sql("ROLLBACK").unwrap();
        before(&mut w);
        w.execute_sql("UPDATE t SET g = g + 1").unwrap();
        before(&mut r);
        assert_eq!(number(&mut w, "SELECT count(*) FROM t WHERE g = 100"), ROWS / 100);
        r.execute_sql("COMMIT").unwrap();
        assert_eq!(number(&mut r, "SELECT count(*) FROM t WHERE g = 100"), ROWS / 100);
        let check = w.execute_sql("PRAGMA integrity_check").unwrap().rows;
        assert_eq!(check, [[Value::Text("ok".into())]], "{index}");
        drop((r, w, db, dir));
    }
}
