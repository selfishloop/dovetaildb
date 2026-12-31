//! Large tables are read by several threads. The answers must be the same as with one, and so must the
//! order of rows without ORDER BY as long as the groups fit in memory.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const ROWS: i64 = 120_000;

/// `random() < 2` is always true, but keeps the rows of a table in one thread.
const QUERIES: [&str; 34] = [
    "SELECT count(*), sum(v), min(v), max(s), avg(v), bool_and(v >= 0), bit_or(v) FROM t WHERE {}",
    "SELECT g, count(*), sum(v), min(s), any_value(s) FROM t WHERE {} GROUP BY g",
    "SELECT s, count(*) FROM t WHERE {} GROUP BY s",
    "SELECT g, v % 3, count(*) FROM t WHERE {} GROUP BY ROLLUP (g, v % 3)",
    "SELECT count(*), sum(n) FROM t WHERE id > 1000 AND id <= 110000 AND {}",
    "SELECT count(*), sum(v) FROM t WHERE v < 0 AND {}",
    "SELECT p.name, count(*), sum(t.v) FROM t JOIN p ON p.id = t.g WHERE {} GROUP BY p.name",
    "SELECT p.name, count(*) FROM t LEFT JOIN p ON p.id = t.g AND p.id < 20 WHERE {} GROUP BY p.name",
    "SELECT x, count(*) FROM (SELECT g + 1 AS x, v FROM t WHERE {}) q WHERE v > 5 GROUP BY x",
    "SELECT id, v FROM t WHERE {} ORDER BY v DESC, id LIMIT 20",
    "SELECT id, g FROM t WHERE {} ORDER BY g LIMIT 50 OFFSET 7",
    "SELECT id, v, s FROM t WHERE v % 7 = 1 AND {} ORDER BY v + 1, s",
    "SELECT p.id, (SELECT count(*) FROM t WHERE t.g = p.id AND {}) FROM p ORDER BY p.id",
    "SELECT count(DISTINCT v), sum(DISTINCT g), count(DISTINCT s), max(id), avg(DISTINCT n) FROM t WHERE {}",
    "SELECT g, count(DISTINCT v % 50), string_agg(DISTINCT s, ',') FROM t WHERE {} GROUP BY g",
    "SELECT s, count(DISTINCT g), count(*) FILTER (WHERE v > 500), array_agg(v ORDER BY v DESC, id) FROM t WHERE {} GROUP BY s",
    "SELECT g, v % 3, count(DISTINCT s) FROM t WHERE {} GROUP BY CUBE (g, v % 3)",
    "SELECT string_agg(DISTINCT s, ',' ORDER BY s) FROM t WHERE {}",
    "SELECT id, count(*) FROM t WHERE {} GROUP BY id",
    // The table of a hash join.
    "SELECT a.id, b.id, b.s FROM p a JOIN (SELECT id, s, v FROM t WHERE {}) b ON b.v = a.id",
    "SELECT count(*), sum(a.v), sum(b.id), max(b.s) FROM t a LEFT JOIN (SELECT id, s, nullif(v, 5) AS v FROM t WHERE v < 40 AND {}) b ON b.v = a.id",
    "SELECT count(*), count(a.id), sum(b.id), max(b.s) FROM p a FULL JOIN (SELECT id, s, nullif(v, 5) AS v FROM t WHERE {}) b ON b.v = a.id",
    // Most rows have no partner, and are left out early.
    "SELECT count(*), sum(a.v), sum(b.v), max(c.name) FROM t a JOIN (SELECT id, v FROM t WHERE g = 3 AND {}) b ON b.id = a.v JOIN p c ON c.id = a.g",
    "SELECT a.id, b.id FROM (SELECT nullif(v, 5) AS v, id FROM t WHERE id % 2 = 0) a RIGHT JOIN (SELECT id FROM t WHERE id > 119990 AND {}) b ON b.id = a.v",
    "SELECT p.id, (SELECT sum(a.id) FROM t a JOIN t b ON b.id = a.v WHERE b.id = p.id AND b.g < 20 AND {}) FROM p",
    "SELECT count(*), sum(id) FROM t a WHERE EXISTS (SELECT 1 FROM t b WHERE b.v = a.id AND b.g < 9 AND {})",
    "SELECT id, row_number() OVER (PARTITION BY g ORDER BY v DESC, id), rank() OVER (ORDER BY s) FROM t WHERE {} ORDER BY id",
    "SELECT count(DISTINCT nullif(v, 5)), count(DISTINCT v) FILTER (WHERE id > 100000) FROM t WHERE {}",
    // Rows whose values are taken apart.
    "SELECT count(*), sum(x.a), min(t.id) FROM t, json_table(j, '$.items[*]' COLUMNS (n FOR ORDINALITY, a int PATH '$.a', b text PATH '$.b')) x WHERE x.a > 3 AND {}",
    "SELECT x.b, count(*), sum(p.id) FROM t LEFT JOIN json_table(j, '$.items[*]' COLUMNS (a int PATH '$.a', b text PATH '$.b')) x ON x.a > 5 JOIN p ON p.id = t.g WHERE {} GROUP BY x.b",
    "SELECT t.id, e.key, e.value FROM t, jsonb_each(j) e WHERE t.v < 50 AND {} ORDER BY t.id, e.key",
    "SELECT u, count(*) FROM t, unnest(ARRAY[g, v % 4, NULL]) u WHERE {} GROUP BY u",
    "SELECT count(*), sum(i) FROM t, jsonb_array_elements(j->'items') WITH ORDINALITY e(e, i), jsonb_object_keys(e) k WHERE k = 'a' AND {}",
    "SELECT g, sum(y) FROM t, generate_series(1, g % 3) y WHERE {} GROUP BY g",
];

fn check(c: &mut Connection, when: &str) {
    for (query, memory) in QUERIES.iter().flat_map(|q| [(q, "1GB"), (q, "16MB"), (q, "256kB")]) {
        c.execute_sql(&format!("SET work_mem = '{memory}'")).unwrap();
        let mut many = c.execute_sql(&query.replace("{}", "true")).unwrap().rows;
        let mut one = c.execute_sql(&query.replace("{}", "random() < 2")).unwrap().rows;
        if memory != "1GB" && !query.contains("} ORDER BY") {
            many.sort_by_cached_key(|r| format!("{r:?}"));
            one.sort_by_cached_key(|r| format!("{r:?}"));
        }
        let when = format!("{when}, {memory}");
        assert!(many == one, "{when}: {query}: {} and {} rows", many.len(), one.len());
        assert!(!many.is_empty(), "{when}: {query}");
    }
}

#[test]
fn several_threads_give_the_same_answers_as_one() {
    let dir = std::env::temp_dir().join(format!("dovetail_parallel_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, v BIGINT, s TEXT, n NUMERIC, j JSONB)").unwrap();
    db.execute_sql(&format!(
        "INSERT INTO t SELECT i, i * 7 % 30, i * 13 % 1000, 's' || i % 5000, i / 7.0 FROM generate_series(1, {ROWS}) i"
    ))
    .unwrap();
    let j = "jsonb_build_object('items', CASE WHEN id % 9 > 0 THEN jsonb_build_array(jsonb_build_object('a', v % 11, 'b', 'b' || g), jsonb_build_object('a', id % 7)) ELSE '[]' END)";
    db.execute_sql(&format!("UPDATE t SET j = {j}")).unwrap();
    db.execute_sql("CREATE TABLE p (id BIGINT PRIMARY KEY, name TEXT); INSERT INTO p SELECT i, 'p' || i % 11 FROM generate_series(0, 24) i").unwrap();
    db.execute_sql("ANALYZE").unwrap();

    let mut reader = Connection::new(db.clone());
    check(&mut reader, "alone");
    let count = |c: &mut Connection| c.execute_sql("SELECT count(*), sum(v) FROM t").unwrap().rows;
    assert_eq!(count(&mut reader)[0][0], Value::Int64(ROWS));

    reader.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
    let before = count(&mut reader);
    let mut writer = Connection::new(db.clone());
    writer.execute_sql("BEGIN; UPDATE t SET v = v + 1000000 WHERE id % 3 = 0; DELETE FROM t WHERE id % 1000 < 5").unwrap();
    writer.execute_sql(&format!("INSERT INTO t SELECT i, 1, 1, 'new', 1 FROM generate_series({ROWS} + 1, {ROWS} + 5000) i")).unwrap();
    check(&mut writer, "own changes");
    check(&mut reader, "next to a writer");
    assert_eq!(count(&mut reader), before);
    writer.execute_sql("COMMIT").unwrap();
    check(&mut reader, "old snapshot");
    assert_eq!(count(&mut reader), before);
    reader.execute_sql("COMMIT").unwrap();
    check(&mut reader, "new snapshot");

    // An error in any part is the error of the query.
    db.execute_sql(&format!("UPDATE t SET v = 0 WHERE id = {}", ROWS - 11)).unwrap();
    for sql in ["SELECT sum(100 / v) FROM t WHERE id > 119000", "SELECT sum(100 / nullif(v, 13)) FROM t"] {
        assert!(db.execute_sql(sql).unwrap_err().to_string().contains("division by zero"), "{sql}");
    }

    // Sums stay the same while others move amounts between rows and pages split.
    // Transfers must find both rows.
    db.execute_sql("INSERT INTO t SELECT i, 1, 1, 's', 1 FROM generate_series(1, 120000) i ON CONFLICT DO NOTHING").unwrap();
    db.execute_sql("UPDATE t SET v = 10").unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        for w in 0..2i64 {
            let (db, stop) = (db.clone(), &stop);
            scope.spawn(move || {
                let mut c = Connection::new(db);
                let mut i = w;
                while !stop.load(Ordering::Relaxed) {
                    i += 2;
                    let (a, b) = (i * 7919 % 50_000 * 2 + w + 1, i * 104_729 % 50_000 * 2 + w + 1);
                    let text = "x".repeat((i % 300) as usize);
                    let _ = c.execute_sql(&format!(
                        "BEGIN; UPDATE t SET v = v - 3, s = '{text}' WHERE id = {a}; UPDATE t SET v = v + 3 WHERE id = {b}; COMMIT"
                    ));
                    let _ = c.execute_sql("ROLLBACK");
                }
            });
        }
        let mut readers = vec![];
        for _ in 0..3 {
            let db = db.clone();
            readers.push(scope.spawn(move || {
                let mut c = Connection::new(db);
                for _ in 0..40 {
                    let row = c.execute_sql("SELECT count(*) * 10 = sum(v), max(id) FROM t").unwrap().rows.remove(0);
                    assert_eq!(row[0], Value::Bool(true), "a transfer was seen in part");
                }
            }));
        }
        let results: Vec<_> = readers.into_iter().map(|r| r.join()).collect();
        stop.store(true, Ordering::Relaxed);
        results.into_iter().for_each(|r| r.unwrap());
    });
    drop((reader, writer, db));
    std::fs::remove_dir_all(&dir).unwrap();
}
