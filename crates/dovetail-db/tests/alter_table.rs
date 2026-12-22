//! `ALTER TABLE` with indexes, constraints, open transactions and reopening.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions, SqlRowCursor};
use std::path::PathBuf;
use std::sync::Arc;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dovetail_alter_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn open(&self) -> Arc<Database> {
        let opts = DatabaseOptions {
            sync_mode: dovetail_wal::SyncMode::Normal,
            ..Default::default()
        };
        Arc::new(Database::open(self.0.join("a.dtdb"), opts).unwrap())
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run(db: &Database, sql: &str) {
    db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn fails(db: &Database, sql: &str) {
    assert!(db.execute_sql(sql).is_err(), "should fail: {sql}");
}

fn ids(db: &Database, sql: &str) -> Vec<i64> {
    let rows = db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows;
    let mut ids: Vec<i64> = rows
        .iter()
        .map(|r| match r[0] {
            Value::Int64(v) => v,
            ref other => panic!("{sql}: {other:?}"),
        })
        .collect();
    ids.sort_unstable();
    ids
}

#[test]
fn drop_column_keeps_the_indexes_of_other_columns() {
    let dir = TempDb::new("drop_indexes");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT, g BIGINT, h BIGINT, s TEXT, d JSONB)");
    for sql in [
        "CREATE INDEX i1 ON t (g)",
        "CREATE INDEX i2 ON t (g, h)",
        "CREATE INDEX i3 ON t USING fts (s)",
        "CREATE INDEX i4 ON t USING gin (d)",
        "CREATE INDEX i5 ON t ((d->>'$.a'))",
        "CREATE INDEX i6 ON t (h) WHERE k = 2",
        "CREATE INDEX i7 ON t (k, h)",
        "CREATE INDEX i8 ON t (h) WHERE g = 10",
    ] {
        run(&db, sql);
    }
    run(&db, "INSERT INTO t VALUES (1, 0, 10, 20, 'red', '{\"a\": \"x\"}')");
    run(&db, "ALTER TABLE t DROP COLUMN k");
    for round in 0..2 {
        let id = 2 + round;
        run(&db, &format!("INSERT INTO t VALUES ({id}, 11, 21, 'blue', '{{\"a\": \"y\"}}')"));
        run(&db, "UPDATE t SET h = 20 WHERE id = 1");
        assert_eq!(ids(&db, "SELECT id FROM t WHERE g = 10"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE h = 20"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE h = 20 AND g = 10"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE g = 11 AND h = 21").len(), 1 + round);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE s @@ 'red'"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE d @> '{\"a\": \"x\"}'"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE d->>'$.a' = 'x'"), [1]);
        assert_eq!(ids(&db, "SELECT id FROM t WHERE d->>'$.a' = 'y'").len(), 1 + round);
        drop(db);
        db = dir.open();
    }
    // Indexes that need the dropped column are gone, the others are still there.
    for (name, exists) in [("i1", true), ("i2", true), ("i6", false), ("i7", false), ("i8", true)] {
        assert_eq!(db.execute_sql(&format!("DROP INDEX {name}")).is_ok(), exists, "{name}");
    }
}

#[test]
fn constraints_follow_their_columns() {
    let dir = TempDb::new("constraints");
    let mut db = dir.open();
    run(
        &db,
        "CREATE TABLE t (id BIGINT PRIMARY KEY, a BIGINT, b BIGINT UNIQUE, c BIGINT, e BIGINT, \
         CHECK (a > 0), CHECK (c < 100), UNIQUE (c, e))",
    );
    run(&db, "CREATE TABLE child (id BIGINT PRIMARY KEY, p BIGINT REFERENCES t (b) ON DELETE CASCADE)");
    run(&db, "INSERT INTO t VALUES (1, 1, 10, 20, 30)");
    run(&db, "INSERT INTO child VALUES (1, 10)");
    fails(&db, "ALTER TABLE t DROP COLUMN b");
    run(&db, "ALTER TABLE t DROP COLUMN a");
    run(&db, "ALTER TABLE t RENAME COLUMN c TO cc");
    run(&db, "ALTER TABLE t RENAME COLUMN b TO bb");
    for round in 0..2 {
        fails(&db, "INSERT INTO t VALUES (2, 10, 21, 30)"); // bb
        fails(&db, "INSERT INTO t VALUES (2, 11, 20, 30)"); // cc, e
        fails(&db, "INSERT INTO t VALUES (2, 11, 100, 30)"); // cc < 100
        run(&db, &format!("INSERT INTO t VALUES ({}, {}, 20, {})", 3 + round, 13 + round, 40 + round));
        fails(&db, "INSERT INTO child VALUES (2, 999)");
        drop(db);
        db = dir.open();
    }
    run(&db, "DELETE FROM t WHERE id = 1");
    assert_eq!(ids(&db, "SELECT id FROM child"), []);
}

#[test]
fn partial_indexes_follow_renamed_columns() {
    let dir = TempDb::new("rename_partial");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, k BIGINT)");
    run(&db, "CREATE INDEX ip ON t (g) WHERE k = 2");
    run(&db, "INSERT INTO t VALUES (1, 5, 2)");
    run(&db, "ALTER TABLE t RENAME COLUMN k TO kk");
    for id in 2..4 {
        run(&db, &format!("INSERT INTO t VALUES ({id}, 5, 2)"));
        assert_eq!(ids(&db, "SELECT id FROM t WHERE g = 5 AND kk = 2").len() as i64, id);
        drop(db);
        db = dir.open();
    }
}

#[test]
fn failed_add_column_changes_nothing() {
    let dir = TempDb::new("add_fails");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT)");
    run(&db, "INSERT INTO t VALUES (1, 10), (2, 20)");
    fails(&db, "ALTER TABLE t ADD COLUMN u BIGINT UNIQUE DEFAULT 5");
    fails(&db, "ALTER TABLE t ADD COLUMN n BIGINT NOT NULL");
    for id in 3..5 {
        run(&db, &format!("INSERT INTO t VALUES ({id}, 30)"));
        assert_eq!(ids(&db, "SELECT id FROM t").len() as i64, id);
        assert_eq!(db.execute_sql("SELECT * FROM t").unwrap().columns, ["id", "g"]);
        drop(db);
        db = dir.open();
    }
}

#[test]
fn open_transactions_and_cursors_survive_alter_table() {
    let dir = TempDb::new("open_txn");
    let db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, s TEXT, d JSONB)");
    run(&db, "CREATE INDEX i_s ON t USING fts (s)");
    for id in 0..5000 {
        run(&db, &format!("INSERT INTO t VALUES ({id}, {id}, 'text grp{id}', '{{\"g\": \"{id}\"}}')"));
    }
    let mut old = Connection::new(db.clone());
    old.begin().unwrap();
    old.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
    run(&db, "UPDATE t SET s = 'changed' WHERE id = 7");
    run(&db, "DELETE FROM t WHERE id = 8");
    let mut cursor: SqlRowCursor =
        Database::open_cursor_arc(db.clone(), "SELECT id, s FROM t WHERE g >= 0", &[]).unwrap();
    assert!(cursor.next_row().unwrap().is_some());
    run(&db, "ALTER TABLE t ADD COLUMN z BIGINT DEFAULT 5");
    run(&db, "ALTER TABLE t DROP COLUMN g");
    for sql in [
        "SELECT id, s, z FROM t WHERE s @@ 'grp7'",
        "SELECT id, s, z FROM t WHERE s || '' = 'text grp7'",
        "SELECT id, s, z FROM t WHERE id = 7",
    ] {
        let rows = old.execute_sql(sql).unwrap().rows;
        assert_eq!(rows, [[Value::Int64(7), Value::Text("text grp7".into()), Value::Int64(5)]], "{sql}");
    }
    assert_eq!(old.execute_sql("SELECT COUNT(*) FROM t").unwrap().rows, [[Value::Int64(5000)]]);
    // The cursor may finish or report an error, but must not return rows it misread.
    let mut rows = 1;
    loop {
        match cursor.next_row() {
            Ok(Some(row)) => {
                assert!(matches!(&row[1], Value::Text(s) if s.starts_with("text grp") || s == "changed"));
                rows += 1;
            }
            Ok(None) => break assert_eq!(rows, 4999),
            Err(_) => break,
        }
    }
}

#[test]
fn renames_survive_a_reopen() {
    let dir = TempDb::new("renames");
    let mut db = dir.open();
    run(&db, "CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)");
    // The checkpoint of the first change leaves nothing else for the second one to write.
    run(&db, "ALTER TABLE t ADD COLUMN b BIGINT");
    run(&db, "ALTER TABLE t RENAME COLUMN a TO c");
    run(&db, "ALTER TABLE t RENAME TO u");
    run(&db, "INSERT INTO u VALUES (1, 'x', 2)");
    drop(db);
    db = dir.open();
    assert_eq!(ids(&db, "SELECT id FROM u WHERE c = 'x' AND b = 2"), [1]);
}
