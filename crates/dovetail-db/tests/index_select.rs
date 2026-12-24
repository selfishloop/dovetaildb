//! `SELECT columns FROM table WHERE column = constant` has its own short path. It must return exactly
//! what the general executor returns, which is used as soon as the condition is written twice.

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn open(name: &str, buffer_pool_pages: usize) -> (PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_ixsel_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let sync_mode = dovetail_wal::SyncMode::Normal;
    let options = DatabaseOptions { sync_mode, buffer_pool_pages, ..Default::default() };
    let db = Arc::new(Database::open(dir.join("a.dtdb"), options).unwrap());
    (dir, db)
}

const COLUMNS: &str = "id BIGINT PRIMARY KEY, i BIGINT, t TEXT, b BOOLEAN, d DATE, ts TIMESTAMP, \
    m DECIMAL, c1 BIGINT, c2 TEXT, p BIGINT, body TEXT";

fn row(id: i64) -> String {
    let or_null = |every: i64, value: String| if id % every == 0 { "NULL".into() } else { value };
    let len = if id % 40 == 0 { 30_000 } else { 20 + id % 700 };
    let body: String = (0..len).map(|n| (b'a' + ((n * n + id * 7) % 26) as u8) as char).collect();
    format!(
        "({id}, {}, {}, {}, '2024-01-{:02}', '2024-02-{:02} 10:00:00', {}.50, {}, 'c{}', {}, '{body}')",
        or_null(11, (id % 30 - 5).to_string()),
        or_null(13, format!("'text{}'", id % 25)),
        or_null(17, (id % 2 == 0).to_string()),
        id % 20 + 1,
        id % 15 + 1,
        id % 12,
        id % 9,
        id % 4,
        id % 10,
    )
}

fn create(db: &Database, table: &str, indexed: bool, rows: i64) {
    db.execute_sql(&format!("CREATE TABLE {table} ({COLUMNS})")).unwrap();
    for start in (0..rows).step_by(100) {
        let values: Vec<String> = (start..(start + 100).min(rows)).map(row).collect();
        db.execute_sql(&format!("INSERT INTO {table} VALUES {}", values.join(","))).unwrap();
    }
    if indexed {
        for column in ["i", "t", "b", "d", "ts", "m"] {
            db.execute_sql(&format!("CREATE INDEX {table}_{column} ON {table} ({column})")).unwrap();
        }
        db.execute_sql(&format!("CREATE INDEX {table}_c ON {table} (c1, c2)")).unwrap();
        db.execute_sql(&format!("CREATE INDEX {table}_p ON {table} (p) WHERE p = 3")).unwrap();
    }
}

const CONDITIONS: [&str; 26] = [
    "i = 7", "7 = i", "i = -5", "i = 999", "x.i = 7", "X.I = 7", "i = NULL", "i = '7'", "i = 7.0",
    "i = 7.5", "t = 'text4'", "t = ''", "t = 4", "b = true", "b = false", "d = '2024-01-05'",
    "ts = '2024-02-05 10:00:00'", "m = 4.5", "m = '4.50'", "c1 = 3", "p = 3", "p = 4", "id = 12",
    "other.i = 7", "missing = 7", "i = i",
];
const PROJECTIONS: [&str; 8] =
    ["id", "i", "i, id, i", "*", "id AS n, x.t, body", "I", "*, id", "id, missing"];

/// Without `ORDER BY` the order may change with the row versions that exist.
fn sorted(mut rows: Vec<Vec<Value>>) -> Vec<Vec<Value>> {
    rows.sort_by_key(|row| match row[0] {
        Value::Int64(id) => id,
        _ => panic!("{row:?}"),
    });
    rows
}

type Outcome = Result<(Vec<String>, Vec<Vec<Value>>), String>;

/// Compares the short path with the general one for all conditions and projections.
fn compare(run: &mut dyn FnMut(&str) -> Result<dovetail_db::QueryResult, DovetailError>, when: &str) {
    let mut found = 0;
    for condition in CONDITIONS {
        for projection in PROJECTIONS {
            let mut query = |condition: &str| -> Outcome {
                let sql = format!("SELECT {projection} FROM a x WHERE {condition}");
                run(&sql).map(|r| (r.columns, r.rows)).map_err(|e| e.to_string())
            };
            let short = query(condition);
            let general = query(&format!("{condition} AND {condition}"));
            assert_eq!(short, general, "{when}: SELECT {projection} WHERE {condition}");
            found += short.map_or(0, |(_, rows)| rows.len());
        }
    }
    assert!(found > 1000, "{when}: only {found} rows");
}

#[test]
fn same_result_as_the_general_executor() {
    // The large rows do not fit in the smaller buffer pool.
    for pages in [64, 4096] {
        let (dir, db) = open(&format!("same{pages}"), pages);
        create(&db, "a", true, 900);
        compare(&mut |sql| db.execute_sql(sql), "after loading");

        let mut old = Connection::new(db.clone());
        old.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        let read = "SELECT id, body FROM a WHERE i = 7";
        let before = sorted(old.execute_sql(read).unwrap().rows);
        assert!(before.len() > 20);

        let mut open = Connection::new(db.clone());
        open.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        for sql in [
            "UPDATE a SET i = 7 WHERE id > 100 AND id < 160",
            "UPDATE a SET i = 8, t = 'text4' WHERE i = 7 AND id > 300",
            "UPDATE a SET body = 'short' WHERE id > 400 AND id < 700",
            "DELETE FROM a WHERE c1 = 3 AND id < 500",
            "INSERT INTO a (id, i, t, c1, c2, p) VALUES (5000, 7, 'text4', 3, 'c1', 3)",
        ] {
            open.execute_sql(sql).unwrap();
        }
        compare(&mut |sql| open.execute_sql(sql), "own changes");
        compare(&mut |sql| db.execute_sql(sql), "changes of others");
        assert_eq!(sorted(db.execute_sql(read).unwrap().rows), before);
        open.commit().unwrap();
        compare(&mut |sql| old.execute_sql(sql), "old snapshot");
        assert_eq!(sorted(old.execute_sql(read).unwrap().rows), before);
        compare(&mut |sql| db.execute_sql(sql), "after the commit");
        assert_ne!(sorted(db.execute_sql(read).unwrap().rows), before);
        old.commit().unwrap();
        compare(&mut |sql| db.execute_sql(sql), "without old versions");

        open.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        open.execute_sql("UPDATE a SET i = 7, c1 = 3 WHERE id < 300").unwrap();
        open.rollback().unwrap();
        compare(&mut |sql| db.execute_sql(sql), "after a rollback");
        drop((old, open, db));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn parameters_views_and_changed_tables() {
    let (dir, db) = open("params", 4096);
    create(&db, "a", true, 300);
    let short = db.prepare("SELECT id, t FROM a WHERE i = $1").unwrap();
    let general = db.prepare("SELECT id, t FROM a WHERE i = $1 AND i = $1").unwrap();
    let compare = || {
        for param in [Value::Int64(7), Value::Text("7".into()), Value::Float64(7.0), Value::Null] {
            let run = |p| db.execute_prepared(p, &[param.clone()]).map(|r| (r.columns, r.rows));
            assert_eq!(run(&short).unwrap(), run(&general).unwrap(), "{param:?}");
        }
        assert!(db.execute_prepared(&short, &[]).is_err());
    };
    compare();
    db.execute_sql("ALTER TABLE a ADD COLUMN extra BIGINT DEFAULT 5").unwrap();
    assert_eq!(db.execute_sql("SELECT extra FROM a WHERE i = 7").unwrap().rows[0], [Value::Int64(5)]);
    compare();
    db.execute_sql("DROP INDEX a_i").unwrap();
    compare();
    db.execute_sql("CREATE VIEW v AS SELECT id AS i, i AS id FROM a").unwrap();
    let rows = |sql: &str| db.execute_sql(sql).unwrap().rows;
    assert_eq!(rows("SELECT id FROM v WHERE i = 8"), rows("SELECT i FROM a WHERE id = 8"));
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Every group keeps its sum while amounts move within it and rows move between two groups.
#[test]
fn groups_are_consistent_next_to_writers() {
    const GROUPS: i64 = 40;
    const PER_GROUP: i64 = 30;
    let (dir, db) = open("writers", 4096);
    db.execute_sql("CREATE TABLE g (id BIGINT PRIMARY KEY, g BIGINT, v BIGINT)").unwrap();
    let table = db.table_id("g").unwrap();
    for id in 0..GROUPS * PER_GROUP {
        db.put_row_i64(table, id, &[id, id % GROUPS, 100].map(Value::Int64)).unwrap();
    }
    db.execute_sql("CREATE INDEX gg ON g (g)").unwrap();
    let seconds = std::env::var("INDEX_TEST_SECONDS").ok().and_then(|s| s.parse().ok());
    let until = Instant::now() + seconds.map_or(Duration::from_millis(1500), Duration::from_secs);
    let (commits, reads) = (AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|s| {
        for w in 0..2i64 {
            let (db, commits) = (&db, &commits);
            s.spawn(move || {
                let mut conn = Connection::new(db.clone());
                let mut n = w;
                while Instant::now() < until {
                    n += 2;
                    let group = n * 7 % GROUPS;
                    let row = |k: i64| group + GROUPS * (k % PER_GROUP);
                    conn.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                    let result = [
                        format!("UPDATE g SET v = v - 5 WHERE id = {}", row(n)),
                        format!("UPDATE g SET v = v + 5 WHERE id = {}", row(n + 1)),
                        // Two rows leave the group, and come back.
                        format!("UPDATE g SET g = 1000 + g WHERE id = {}", row(n + 2)),
                        format!("UPDATE g SET g = g - 1000 WHERE id = {}", row(n + 2)),
                    ]
                    .iter()
                    .try_for_each(|sql| conn.execute_sql(sql).map(|_| ()));
                    match result {
                        Ok(()) if n % 5 != 0 => {
                            conn.commit().unwrap();
                            commits.fetch_add(1, Relaxed);
                        }
                        Ok(()) => conn.rollback().unwrap(),
                        Err(e) if e.sqlstate() == "40001" => conn.rollback().unwrap(),
                        Err(e) => panic!("{e:?}"),
                    }
                }
            });
        }
        for r in 0..2 {
            let (db, reads) = (&db, &reads);
            s.spawn(move || {
                let mut group = r;
                while Instant::now() < until {
                    group = (group + 1) % GROUPS;
                    let ids = db.execute_sql(&format!("SELECT id FROM g WHERE g = {group}")).unwrap();
                    let expected: Vec<_> =
                        (0..PER_GROUP).map(|k| vec![Value::Int64(group + GROUPS * k)]).collect();
                    assert_eq!(sorted(ids.rows), expected);
                    let rows = db.execute_sql(&format!("SELECT v FROM g WHERE g = {group}")).unwrap().rows;
                    let sum = rows.iter().map(|row| match row[0] {
                        Value::Int64(v) => v,
                        _ => panic!("{row:?}"),
                    });
                    assert_eq!((rows.len() as i64, sum.sum::<i64>()), (PER_GROUP, PER_GROUP * 100));
                    reads.fetch_add(2, Relaxed);
                }
            });
        }
    });
    println!("{commits:?} commits, {reads:?} reads");
    assert_eq!(db.verify_integrity(false), ["ok"]);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The index alone answers `SELECT id`, also next to writers that do not touch its column. Every other
/// way to change its keys must be noticed.
#[test]
fn keys_that_change_are_noticed() {
    let (dir, db) = open("settled", 4096);
    db.execute_sql("CREATE TABLE s (id BIGINT PRIMARY KEY, g BIGINT, v BIGINT)").unwrap();
    let table = db.table_id("s").unwrap();
    let put = |id: i64, g: i64, v: i64| db.put_row_i64(table, id, &[id, g, v].map(Value::Int64)).unwrap();
    for id in 0..10 {
        put(id, 1, 0);
    }
    let sql = "SELECT id FROM s WHERE g = 1";
    let ids = |rows: Vec<Vec<Value>>| -> Vec<i64> {
        let id = |row: Vec<Value>| match row[0] {
            Value::Int64(id) => id,
            _ => panic!("{row:?}"),
        };
        let mut ids: Vec<i64> = rows.into_iter().map(id).collect();
        ids.sort_unstable();
        ids
    };
    let now = || {
        let first = ids(db.execute_sql(sql).unwrap().rows);
        assert_eq!(ids(db.execute_sql(sql).unwrap().rows), first);
        first
    };
    let seen_by = |conn: &mut Connection| ids(conn.execute_sql(sql).unwrap().rows);
    let conn = || Connection::new(db.clone());

    // A transaction that began before the index has uncommitted rows in it.
    let mut early = conn();
    early.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    early.execute_sql("INSERT INTO s VALUES (100, 1, 0)").unwrap();
    early.execute_sql("UPDATE s SET g = 2 WHERE id = 0").unwrap();
    std::thread::scope(|scope| {
        // Waits for the transaction.
        let index = scope.spawn(|| db.execute_sql("CREATE INDEX sg ON s (g)").map(|_| ()));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!index.is_finished());
        early.rollback().unwrap();
        index.join().unwrap().unwrap();
    });
    assert_eq!(now(), (0..10).collect::<Vec<_>>());

    // Open transactions: with another column, with the indexed one, and a savepoint.
    let (mut old, mut other, mut writer) = (conn(), conn(), conn());
    old.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    assert_eq!(seen_by(&mut old).len(), 10);
    other.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    other.execute_sql("UPDATE s SET v = 7 WHERE id = 1").unwrap();
    assert_eq!(now().len(), 10);
    writer.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    writer.execute_sql("UPDATE s SET v = 8 WHERE id = 2").unwrap();
    writer.execute_sql("SAVEPOINT a").unwrap();
    writer.execute_sql("UPDATE s SET g = 2 WHERE id = 2").unwrap();
    writer.execute_sql("DELETE FROM s WHERE id = 3").unwrap();
    writer.execute_sql("INSERT INTO s VALUES (50, 1, 0)").unwrap();
    assert_eq!(now(), (0..10).collect::<Vec<_>>());
    assert_eq!(seen_by(&mut writer), [0, 1, 4, 5, 6, 7, 8, 9, 50]);
    writer.execute_sql("ROLLBACK TO SAVEPOINT a").unwrap();
    assert_eq!(seen_by(&mut writer), (0..10).collect::<Vec<_>>());
    writer.execute_sql("DELETE FROM s WHERE id = 4").unwrap();
    assert_eq!(now(), (0..10).collect::<Vec<_>>());
    writer.commit().unwrap();
    let after = vec![0, 1, 2, 3, 5, 6, 7, 8, 9];
    assert_eq!(now(), after);
    assert_eq!(seen_by(&mut other), (0..10).collect::<Vec<_>>());
    other.commit().unwrap();
    assert_eq!(now(), after);

    // Autocommit writes, while `old` still sees everything as it was.
    put(5, 2, 0);
    assert_eq!(now(), [0, 1, 2, 3, 6, 7, 8, 9]);
    db.delete_row_i64(table, 6).unwrap();
    assert_eq!(now(), [0, 1, 2, 3, 7, 8, 9]);
    db.delete_batch_i64(table, &[7, 8]).unwrap();
    assert_eq!(now(), [0, 1, 2, 3, 9]);
    let row = |id: i64, g: i64| (id, [id, g, 0].map(Value::Int64).to_vec());
    db.insert_batch_i64(table, &[row(9, 2), row(60, 1), row(4, 1)]).unwrap();
    assert_eq!(now(), [0, 1, 2, 3, 4, 60]);
    put(60, 1, 5);
    assert_eq!(now(), [0, 1, 2, 3, 4, 60]);
    assert_eq!(seen_by(&mut old), (0..10).collect::<Vec<_>>());
    old.commit().unwrap();
    db.execute_sql("ALTER TABLE s DROP COLUMN v").unwrap();
    assert_eq!(now(), [0, 1, 2, 3, 4, 60]);
    assert_eq!(db.verify_integrity(false), ["ok"]);
    drop((old, other, writer, early));
    let _ = conn;
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Rows move between two groups with autocommit writes and in transactions, next to writers that change
/// other columns, so that the index is settled now and then. No reader may see a row twice or miss one.
#[test]
fn rows_that_move_between_groups() {
    const ROWS: i64 = 40;
    let (dir, db) = open("moving", 4096);
    db.execute_sql("CREATE TABLE m (id BIGINT PRIMARY KEY, g BIGINT, v BIGINT)").unwrap();
    db.execute_sql("CREATE INDEX mg ON m (g)").unwrap();
    let table = db.table_id("m").unwrap();
    for id in 0..ROWS {
        db.put_row_i64(table, id, &[id, id % 2, 0].map(Value::Int64)).unwrap();
    }
    let seconds = std::env::var("INDEX_TEST_SECONDS").ok().and_then(|s| s.parse().ok());
    let until = Instant::now() + seconds.map_or(Duration::from_millis(1500), Duration::from_secs);
    let (moves, reads) = (AtomicU64::new(0), AtomicU64::new(0));
    std::thread::scope(|s| {
        // Swaps the groups of two rows at once: each group always has the same number of rows.
        let (db, moves, reads) = (&db, &moves, &reads);
        s.spawn(move || {
            let mut conn = Connection::new(db.clone());
            let mut n = 0i64;
            while Instant::now() < until {
                n += 1;
                let a = n * 2 % ROWS;
                let swapped = n / (ROWS / 2) % 2;
                let rows = [(a, 1 - swapped), (a + 1, swapped)];
                if n % 3 == 0 {
                    let row = |(id, g): (i64, i64)| (id, [id, g, n].map(Value::Int64).to_vec());
                    db.insert_batch_i64(table, &rows.map(row)).unwrap();
                } else {
                    conn.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                    for (id, g) in rows {
                        conn.execute_sql(&format!("UPDATE m SET g = {g} WHERE id = {id}")).unwrap();
                    }
                    conn.commit().unwrap();
                }
                moves.fetch_add(1, Relaxed);
                if n % 4 == 0 {
                    std::thread::sleep(Duration::from_micros(200));
                }
            }
        });
        s.spawn(move || {
            let mut conn = Connection::new(db.clone());
            db.execute_sql("INSERT INTO m VALUES (1000, 77, 0)").unwrap();
            while Instant::now() < until {
                conn.execute_sql("UPDATE m SET v = v + 1 WHERE id = 1000").unwrap();
            }
        });
        for r in 0..2 {
            s.spawn(move || {
                let mut conn = Connection::new(db.clone());
                while Instant::now() < until {
                    for columns in ["id", "id, v"] {
                        let sql = |g: i64| format!("SELECT {columns} FROM m WHERE g = {g}");
                        let one = db.execute_sql(&sql(r)).unwrap().rows;
                        assert_eq!(one.len() as i64, ROWS / 2, "{columns}");
                        conn.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                        let mut both = conn.execute_sql(&sql(0)).unwrap().rows;
                        both.extend(conn.execute_sql(&sql(1)).unwrap().rows);
                        conn.commit().unwrap();
                        let ids: Vec<_> = sorted(both).into_iter().map(|row| row[0].clone()).collect();
                        assert_eq!(ids, (0..ROWS).map(Value::Int64).collect::<Vec<_>>());
                        reads.fetch_add(3, Relaxed);
                    }
                }
            });
        }
    });
    println!("{moves:?} moves, {reads:?} reads");
    assert_eq!(db.verify_integrity(false), ["ok"]);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
