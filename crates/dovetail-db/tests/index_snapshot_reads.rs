//! Queries that use an index must return what the same query returns without one, while other
//! connections change the rows.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> (Self, Arc<Database>) {
        let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let opts = DatabaseOptions {
            sync_mode: dovetail_wal::SyncMode::Normal,
            ..Default::default()
        };
        let db = Database::open(dir.join("a.dtdb"), opts).unwrap();
        (Self(dir), Arc::new(db))
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const INDEXES: [(&str, &str); 5] = [
    ("btree", "CREATE INDEX ix ON t (g)"),
    ("composite", "CREATE INDEX ix ON t (g, k)"),
    ("path", "CREATE INDEX ix ON t ((d->>'g'))"),
    ("gin", "CREATE INDEX ix ON t USING gin (d)"),
    ("fts", "CREATE INDEX ix ON t USING fts (s)"),
];

fn condition(index: &str, g: i64) -> String {
    match index {
        "btree" => format!("g = {g}"),
        "composite" => format!("g = {g} AND k = 1"),
        "path" => format!("d->>'g' = '{g}'"),
        "gin" => format!("d @> '{{\"g\": \"{g}\"}}'"),
        _ => format!("fts_match(s, 'grp{g}')"),
    }
}

/// `rows` rows in ten groups of the same size.
fn setup(db: &Database, ddl: &str, rows: i64) {
    db.execute_sql(
        "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, k BIGINT, n BIGINT, s TEXT, d JSONB)",
    )
    .unwrap();
    for i in 0..rows {
        let g = i % 10;
        let sql = format!("INSERT INTO t VALUES ({i}, {g}, 1, 0, 'grp{g}', '{{\"g\": \"{g}\"}}')");
        db.execute_sql(&sql).unwrap();
    }
    db.execute_sql(ddl).unwrap();
}

fn set_group(id: i64, g: i64) -> String {
    format!("UPDATE t SET g = {g}, s = 'grp{g}', d = '{{\"g\": \"{g}\"}}' WHERE id = {id}")
}

fn ids(result: dovetail_db::QueryResult) -> Vec<i64> {
    let mut ids: Vec<i64> = result
        .rows
        .iter()
        .map(|r| match r[0] {
            Value::Int64(v) => v,
            ref other => panic!("{other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

/// Every way to query group `g` through the index.
fn queries(index: &str, g: i64) -> Vec<String> {
    let c = condition(index, g);
    let mut out = vec![format!("SELECT id FROM t WHERE {c}")];
    if index == "fts" {
        for cols in ["id", "id, s"] {
            out.push(format!(
                "SELECT {cols} FROM t WHERE {c} ORDER BY fts_rank(s, 'grp{g}') DESC LIMIT 50"
            ));
        }
    }
    out
}

#[test]
fn readers_find_the_row_versions_they_must_see() {
    // Row 3 leaves group 3, row 4 is deleted, row 15 enters group 3, row 100 is new in group 3.
    let changes = [
        set_group(3, 7),
        "DELETE FROM t WHERE id = 4".to_string(),
        set_group(15, 3),
        "INSERT INTO t VALUES (100, 3, 1, 0, 'grp3', '{\"g\": \"3\"}')".to_string(),
    ];
    let before: [(i64, Vec<i64>); 4] =
        [(3, vec![3, 13]), (4, vec![4, 14]), (5, vec![5, 15]), (7, vec![7, 17])];
    let after: [(i64, Vec<i64>); 4] =
        [(3, vec![13, 15, 100]), (4, vec![14]), (5, vec![5]), (7, vec![3, 7, 17])];

    for (index, ddl) in INDEXES {
        for end in ["COMMIT", "ROLLBACK", "autocommit"] {
            let (_tmp, db) = TempDb::new("index_versions");
            setup(&db, ddl, 20);
            let t = db.table_id("t").unwrap();
            let mut old_reader = Connection::new(db.clone());
            old_reader.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
            old_reader.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
            let mut writer = Connection::new(db.clone());

            let check_db = |expected: &[(i64, Vec<i64>)], step: &str| {
                for (g, rows) in expected {
                    for sql in queries(index, *g) {
                        assert_eq!(&ids(db.execute_sql(&sql).unwrap()), rows, "{step} {end}: {sql}");
                    }
                    let count = format!("SELECT COUNT(*) FROM t WHERE {}", condition(index, *g));
                    let n = ids(db.execute_sql(&count).unwrap());
                    assert_eq!(n, [rows.len() as i64], "{step} {end}: {count}");
                    let mut api = match index {
                        "path" => db.query_json_path_eq_str(t, "ix", &g.to_string()).unwrap(),
                        "gin" => db
                            .query_json_contains_gin(t, "ix", &format!("{{\"g\": \"{g}\"}}"))
                            .unwrap(),
                        "fts" => {
                            let hits = db.query_fts(t, "ix", &format!("grp{g}")).unwrap();
                            hits.into_iter().map(|h| h.0).collect()
                        }
                        _ => continue,
                    };
                    api.sort_unstable();
                    assert_eq!(&api, rows, "{step} {end}: {index} API, group {g}");
                }
            };
            let mut check_old = |step: &str| {
                for (g, rows) in &before {
                    for sql in queries(index, *g) {
                        let got = ids(old_reader.execute_sql(&sql).unwrap());
                        assert_eq!(&got, rows, "older snapshot, {step} {end}: {sql}");
                    }
                }
            };

            check_db(&before, "before");
            if end == "autocommit" {
                for sql in &changes {
                    db.execute_sql(sql).unwrap();
                }
            } else {
                writer.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                for sql in &changes {
                    writer.execute_sql(sql).unwrap();
                }
                check_db(&before, "uncommitted");
                check_old("uncommitted");
                for (g, rows) in &after {
                    for sql in queries(index, *g) {
                        let got = ids(writer.execute_sql(&sql).unwrap());
                        assert_eq!(&got, rows, "own changes: {sql}");
                    }
                }
                // GIN and full-text changes have reached the index by now.
                check_db(&before, "uncommitted, flushed");
                check_old("uncommitted, flushed");
                writer.execute_sql(end).unwrap();
            }
            check_db(if end == "ROLLBACK" { &before } else { &after }, "ended");
            check_old("ended");
        }
    }
}

#[test]
fn foreign_keys_see_children_that_are_still_visible() {
    let (_tmp, db) = TempDb::new("index_fk");
    db.execute_sql("CREATE TABLE p (id BIGINT PRIMARY KEY)").unwrap();
    db.execute_sql("CREATE TABLE c (id BIGINT PRIMARY KEY, pid BIGINT REFERENCES p(id))").unwrap();
    db.execute_sql("CREATE INDEX cp ON c (pid)").unwrap();
    db.execute_sql("INSERT INTO p VALUES (1)").unwrap();
    db.execute_sql("INSERT INTO c VALUES (10, 1)").unwrap();
    let mut other = Connection::new(db.clone());
    other.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
    other.execute_sql("DELETE FROM c WHERE id = 10").unwrap();
    assert!(db.execute_sql("DELETE FROM p WHERE id = 1").is_err());
    other.rollback().unwrap();
    assert_eq!(ids(db.execute_sql("SELECT id FROM c WHERE pid = 1").unwrap()), [10]);
}

#[test]
fn a_rolled_back_delete_leaves_no_version_behind() {
    for (index, ddl) in INDEXES {
        let (_tmp, db) = TempDb::new("index_rollback");
        setup(&db, ddl, 20);
        let mut reader = Connection::new(db.clone());
        let mut writer = Connection::new(db.clone());
        let insert = "INSERT INTO t VALUES (3, 3, 1, 0, 'grp3', '{\"g\": \"3\"}')";
        for change in [None, Some(insert)] {
            writer.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
            writer.execute_sql("DELETE FROM t WHERE id = 3").unwrap();
            if let Some(sql) = change {
                writer.execute_sql(sql).unwrap();
            }
            writer.rollback().unwrap();
        }
        reader.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
        reader.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
        db.execute_sql("DELETE FROM t WHERE id = 3").unwrap();
        for sql in queries(index, 3) {
            assert_eq!(ids(db.execute_sql(&sql).unwrap()), [13], "{sql}");
            assert_eq!(ids(reader.execute_sql(&sql).unwrap()), [3, 13], "{sql}");
        }
    }
}

#[test]
fn concurrent_changes_never_hide_rows_from_index_queries() {
    const ROWS: i64 = 200;
    for (index, ddl) in INDEXES {
        for mode in ["autocommit", "swap", "rollback"] {
            let (_tmp, db) = TempDb::new("index_concurrent");
            setup(&db, ddl, ROWS);
            let stop = Arc::new(AtomicBool::new(false));
            let writers: Vec<_> = (0..2)
                .map(|w| {
                    let (db, stop) = (db.clone(), stop.clone());
                    std::thread::spawn(move || {
                        let mut c = Connection::new(db.clone());
                        // This writer's row pairs, and the group each row is in.
                        let mut groups: Vec<i64> = (0..ROWS).map(|i| i % 10).collect();
                        for step in 0i64.. {
                            if stop.load(Ordering::Relaxed) {
                                break;
                            }
                            let a = (step * 7 % 50) * 2 + w * 100;
                            let b = a + 1;
                            if mode == "autocommit" {
                                let sql = format!("UPDATE t SET n = n + 1 WHERE id = {a}");
                                db.execute_sql(&sql).unwrap();
                                continue;
                            }
                            let (ga, gb) = (groups[a as usize], groups[b as usize]);
                            c.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                            c.execute_sql(&set_group(a, gb)).unwrap();
                            c.execute_sql(&set_group(b, ga)).unwrap();
                            if mode == "swap" {
                                c.commit().unwrap();
                                groups.swap(a as usize, b as usize);
                            } else {
                                c.rollback().unwrap();
                            }
                        }
                    })
                })
                .collect();
            let readers: Vec<_> = (0..2)
                .map(|reader| {
                    let (db, stop) = (db.clone(), stop.clone());
                    std::thread::spawn(move || {
                        let mut c = Connection::new(db);
                        let (mut reads, mut wrong) = (0, 0);
                        while !stop.load(Ordering::Relaxed) {
                            for sql in queries(index, reads % 10) {
                                let in_txn = reader == 0;
                                if in_txn {
                                    c.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").unwrap();
                                }
                                let got = c.execute_sql(&sql).unwrap().rows.len() as i64;
                                if in_txn {
                                    c.commit().unwrap();
                                }
                                wrong += (got != ROWS / 10) as i64;
                            }
                            reads += 1;
                        }
                        (reads, wrong)
                    })
                })
                .collect();
            std::thread::sleep(Duration::from_millis(300));
            stop.store(true, Ordering::Relaxed);
            writers.into_iter().for_each(|w| w.join().unwrap());
            for r in readers {
                let (reads, wrong) = r.join().unwrap();
                assert_eq!(wrong, 0, "{index}, {mode}: {wrong} wrong results in {reads} rounds");
            }
        }
    }
}
