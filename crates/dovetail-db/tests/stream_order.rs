//! Streams must give the rows of their snapshot in key order while other transactions change the table.

use dovetail_common::{Value, ValueRef};
use dovetail_db::{Connection, Database, DatabaseOptions, SqlRowCursor};
use std::sync::Arc;

const ROWS: i64 = 4000;

fn setup(name: &str, extra_columns: usize) -> (std::path::PathBuf, Arc<Database>) {
    let dir = std::env::temp_dir().join(format!("dovetail_stream_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let extra: String = (0..extra_columns).map(|i| format!(", c{i} BIGINT")).collect();
    db.execute_sql(&format!("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT, s TEXT{extra})")).unwrap();
    let table = db.table_id("t").unwrap();
    let rows: Vec<_> = (0..ROWS)
        .map(|i| {
            let mut row = vec![Value::Int64(i), Value::Int64(i % 10), Value::Text(format!("row {i}"))];
            row.extend((0..extra_columns).map(|c| Value::Int64(c as i64)));
            (i, row)
        })
        .collect();
    db.insert_batch_i64(table, &rows).unwrap();
    (dir, db)
}

/// Leaves a transaction open that changed, deleted and added rows.
fn change(db: &Arc<Database>) -> Connection {
    let mut c = Connection::new(db.clone());
    c.execute_sql("BEGIN").unwrap();
    c.execute_sql("UPDATE t SET v = -1, s = 'new' WHERE id % 7 = 3").unwrap();
    c.execute_sql("DELETE FROM t WHERE id >= 1000 AND id < 1500").unwrap();
    c.execute_sql("INSERT INTO t (id, v, s) VALUES (100000, 1, 'added')").unwrap();
    c
}

fn owned(row: &[ValueRef<'_>]) -> Vec<Value> {
    row.iter().map(|v| ValueRef::to_owned(v.clone())).collect()
}

fn visit_all(mut cursor: SqlRowCursor) -> Vec<Vec<Value>> {
    let mut rows = Vec::new();
    while cursor.visit_rows(|row| rows.push(owned(row))).unwrap() > 0 {}
    rows
}

const QUERIES: [&str; 7] = [
    "SELECT * FROM t ORDER BY id",
    "SELECT s, id FROM t",
    "SELECT id, s FROM t WHERE v = 3",
    "SELECT id + 1, s FROM t",
    "SELECT * FROM t WHERE id >= 900 AND id < 1700",
    "SELECT id FROM t ORDER BY id LIMIT 600 OFFSET 700",
    "SELECT v, COUNT(*) FROM t GROUP BY v ORDER BY v",
];

fn check(name: &str, extra_columns: usize) {
    let (dir, db) = setup(name, extra_columns);
    let expected: Vec<_> = QUERIES.iter().map(|q| db.execute_sql(q).unwrap().rows).collect();
    let mut writer = change(&db);
    for (query, expected) in QUERIES.iter().zip(&expected) {
        let mut rows = Vec::new();
        db.execute_sql_stream_refs(query, &[], |row| {
            rows.push(owned(row));
            true
        })
        .unwrap();
        assert!(rows == *expected, "execute_sql_stream_refs: {query}");
        rows.clear();
        db.execute_sql_stream_refs(query, &[], |row| {
            rows.push(owned(row));
            rows.len() < 5
        })
        .unwrap();
        assert_eq!(rows, expected[..5], "stopped: {query}");
        let cursor = Database::open_cursor_arc(db.clone(), query, &[]).unwrap();
        assert!(visit_all(cursor) == *expected, "visit_rows: {query}");
    }
    // A cursor keeps its snapshot when the change is committed between two pages.
    let mut cursor = Database::open_cursor_arc(db.clone(), QUERIES[0], &[]).unwrap();
    let mut rows = vec![cursor.next_row().unwrap().unwrap()];
    writer.execute_sql("COMMIT").unwrap();
    rows.extend(visit_all(cursor));
    assert!(rows == expected[0], "committed between two pages");
    drop((writer, db));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn streams_follow_key_order_of_their_snapshot() {
    check("few", 0);
    check("many", 20);
}
