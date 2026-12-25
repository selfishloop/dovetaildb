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

const QUERIES: [&str; 9] = [
    "SELECT * FROM t ORDER BY id",
    "SELECT s, id FROM t",
    "SELECT id, s FROM t WHERE v = 3",
    "SELECT id + 1, s FROM t",
    "SELECT * FROM t WHERE id >= 900 AND id < 1700",
    "SELECT id FROM t ORDER BY id LIMIT 600 OFFSET 700",
    "SELECT v, COUNT(*) FROM t GROUP BY v ORDER BY v",
    "SELECT * FROM t ORDER BY id DESC",
    "SELECT id, s FROM t WHERE id >= 900 AND id < 1700 ORDER BY id DESC LIMIT 600 OFFSET 100",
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

/// `id + 0` is not the key of the table, so those queries sort their rows.
#[test]
fn rows_read_in_key_order_are_the_same_as_sorted_ones() {
    let (dir, db) = setup("sorted", 0);
    db.execute_sql("CREATE TABLE p (id BIGINT PRIMARY KEY, t BIGINT); INSERT INTO p SELECT g, g % 50 FROM generate_series(1, 300) g").unwrap();
    db.execute_sql("INSERT INTO t (id, v, s) VALUES (-5, 1, 'low'), (-9223372036854775808, 2, 'first'), (9223372036854775807, 3, 'last')").unwrap();
    db.execute_sql("DELETE FROM t WHERE id BETWEEN 2000 AND 2900").unwrap();
    let queries = [
        "SELECT id, v, s FROM t",
        "SELECT s, id FROM t WHERE v = 3",
        "SELECT id FROM t WHERE id > 990 AND id <= 3100",
        "SELECT id FROM t WHERE id < 0",
        "SELECT id FROM t WHERE id >= 9223372036854775807",
        "SELECT id FROM t WHERE id > 5 AND id < 3",
        "SELECT id, (SELECT count(*) FROM p WHERE p.t = t.v) FROM t WHERE id < 40",
        "SELECT t.id, a.id FROM t LEFT JOIN p a ON a.id = t.id",
        "SELECT t.id, a.t FROM t JOIN p a ON a.id = t.id WHERE a.t > 10",
        "SELECT t.id, a.t FROM p a RIGHT JOIN t ON a.id = t.id",
        "SELECT t.id, a.id FROM t FULL JOIN p a ON t.id = a.id + 100",
        "SELECT t.id FROM p a JOIN t ON a.t = t.id",
    ];
    let check = |c: &mut Connection, when: &str| {
        for query in queries {
            let column = if query.contains("JOIN") { "t.id" } else { "id" };
            for order in ["", " DESC"] {
                for limit in ["", " LIMIT 7", " LIMIT 40 OFFSET 990"] {
                    let read = c.execute_sql(&format!("{query} ORDER BY {column}{order}{limit}")).unwrap().rows;
                    // Without an overflow for the last id.
                    let sorted = c.execute_sql(&format!("{query} ORDER BY {column} + 0{order}{limit}")).unwrap().rows;
                    assert!(read == sorted, "{when}: {query}{order}{limit}: {} and {} rows", read.len(), sorted.len());
                }
            }
        }
    };
    let mut reader = Connection::new(db.clone());
    reader.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    check(&mut reader, "before");
    let before = reader.execute_sql("SELECT * FROM t ORDER BY id DESC").unwrap().rows;
    let mut writer = change(&db);
    check(&mut reader, "next to a writer");
    check(&mut writer, "own changes");
    writer.execute_sql("COMMIT").unwrap();
    check(&mut reader, "old snapshot");
    assert!(reader.execute_sql("SELECT * FROM t ORDER BY id DESC").unwrap().rows == before);
    drop((reader, writer, db));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_first_rows_are_those_of_the_whole_order() {
    let (dir, db) = setup("first", 0);
    db.execute_sql("UPDATE t SET v = NULL WHERE id % 11 = 5").unwrap();
    // Subqueries run only for rows that may be among the first.
    let filters = [
        "",
        "WHERE id % 3 <> 1",
        "WHERE NOT EXISTS (SELECT 1 FROM generate_series(1, 2) g HAVING count(*) = t.id % 3)",
        "WHERE v > 2 AND NOT EXISTS (SELECT 1 FROM generate_series(1, 2) g HAVING count(*) = t.id % 3)",
        "WHERE NOT (v > 2 AND NOT EXISTS (SELECT 1 FROM generate_series(1, t.id % 4) g HAVING count(*) > 1))",
    ];
    for filter in filters {
        for order in ["v, id", "v DESC, id DESC", "v NULLS FIRST, s", "v DESC NULLS LAST, s DESC", "v", "s, v", "v % 3, id", "s::char(6) DESC, id"] {
            let all = db.execute_sql(&format!("SELECT s, v, id FROM t {filter} ORDER BY {order}")).unwrap().rows;
            for (limit, offset) in [(1, 0), (10, 0), (40, 7), (500, 390), (3990, 5)] {
                let sql = format!("SELECT s, v, id FROM t {filter} ORDER BY {order} LIMIT {limit} OFFSET {offset}");
                let right = &all[offset..(offset + limit).min(all.len())];
                assert!(db.execute_sql(&sql).unwrap().rows[..] == *right, "{sql}");
            }
        }
    }
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}
