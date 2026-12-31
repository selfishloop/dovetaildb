//! `JSON_TABLE`, `JSON_VALUE` and the like in what a database keeps, and statements that go very deep.

use dovetail_common::Value;
use dovetail_db::{Database, DatabaseOptions};
use std::path::{Path, PathBuf};

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dovetail_json_syntax_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(path: &Path) -> Database {
    Database::open(path, DatabaseOptions::default()).unwrap()
}

fn number(db: &Database, sql: &str) -> i64 {
    match db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows.remove(0).remove(0) {
        Value::Int64(n) => n,
        other => panic!("{sql}: {other:?}"),
    }
}

fn code(db: &Database, sql: &str) -> String {
    db.execute_sql(sql).map_or_else(|e| e.sqlstate().to_string(), |_| "ok".into())
}

#[test]
fn views_checks_and_indexes_keep_it_after_a_new_start() {
    let dir = folder("start");
    let path = dir.join("db");
    {
        let db = open(&path);
        for sql in [
            "CREATE TABLE orders(id INT PRIMARY KEY, doc JSONB CHECK (doc IS JSON OBJECT WITH UNIQUE KEYS),
             total INT GENERATED ALWAYS AS (json_value(doc, '$.total' RETURNING int)) STORED)",
            "INSERT INTO orders(id, doc) SELECT i, json_object('total': i * 2, 'items': json_array(i, i + 1) RETURNING jsonb)
             FROM generate_series(1, 2000) AS i",
            "CREATE INDEX by_total ON orders((json_value(doc, '$.total' RETURNING int)))",
            "CREATE VIEW items AS SELECT o.id, i.n, i.item FROM orders AS o,
             json_table(o.doc, '$.items[*]' COLUMNS (n FOR ORDINALITY, item int PATH '$')) AS i",
        ] {
            assert_eq!(code(&db, sql), "ok", "{sql}");
        }
    }
    let db = open(&path);
    assert_eq!(number(&db, "SELECT count(*) FROM items"), 4000);
    assert_eq!(number(&db, "SELECT item FROM items WHERE id = 1500 AND n = 2"), 1501);
    assert_eq!(number(&db, "SELECT id FROM orders WHERE json_value(doc, '$.total' RETURNING int) = 300"), 150);
    assert_eq!(number(&db, "SELECT total FROM orders WHERE id = 150"), 300);
    assert_eq!(code(&db, "INSERT INTO orders(id, doc) VALUES(0, '[]')"), "23514");
    assert_eq!(code(&db, "ALTER TABLE orders RENAME COLUMN doc TO document"), "ok");
    assert_eq!(number(&db, "SELECT count(*) FROM items"), 4000);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// Each level of these once took as long as all levels inside it together, or twice that. So with a mistake
/// here, this test does not end.
#[test]
fn work_does_not_double_with_each_level() {
    let dir = folder("double");
    let db = open(&dir.join("db"));
    assert_eq!(code(&db, "CREATE TABLE t(id INT PRIMARY KEY, x INT)"), "ok");
    assert_eq!(code(&db, "INSERT INTO t VALUES(1, 1)"), "ok");
    for depth in [2, 50, 300] {
        let nested = |open: &str, middle: &str, close: &str| format!("{}{middle}{}", open.repeat(depth), close.repeat(depth));
        let chain = |step: &dyn Fn(usize) -> String| {
            let steps: String = (1..=depth).map(|i| format!(", c{i} AS ({})", step(i - 1))).collect();
            format!("WITH c0 AS (SELECT 1 AS x){steps} SELECT x FROM c{depth}")
        };
        for (sql, expected) in [
            (nested("WITH a AS (", "SELECT 1 AS x", ") SELECT * FROM a"), 1),
            (nested("WITH RECURSIVE a AS (", "SELECT 1 AS x", ") SELECT * FROM a"), 1),
            (nested("WITH RECURSIVE a AS (", "SELECT 1 AS x", " UNION SELECT x + 1 FROM a WHERE x < 2) SELECT max(x) AS x FROM a"), 2),
            (nested("WITH RECURSIVE a AS (", "SELECT 1 AS x", " UNION SELECT 3) SELECT max(x) AS x FROM a"), 3),
            (nested("WITH RECURSIVE a AS (SELECT 1 AS x UNION (", "SELECT 4 AS x", ")) SELECT max(x) AS x FROM a"), 4),
            (nested("WITH a AS (", "SELECT 1 AS x", ") SELECT x FROM a UNION SELECT x FROM a"), 1),
            (chain(&|i| format!("SELECT p.x FROM c{i} AS p JOIN c{i} AS q ON p.x = q.x")), 1),
            (chain(&|i| format!("SELECT x FROM c{i} WHERE x IN (SELECT x FROM c{i})")), 1),
            (format!("SELECT {} FROM t", nested("nullif(", "x", ", 5)")), 1),
            (format!("SELECT count(*) FROM t WHERE {}", nested("(", "(x = 1)", " BETWEEN false AND true)")), 1),
        ] {
            assert_eq!(number(&db, &sql), expected, "{depth} {}", &sql[..40]);
            assert_eq!(code(&db, &format!("EXPLAIN {sql}")), "ok", "{depth} {}", &sql[..40]);
        }
    }
    // The quotes double with each level, in PostgreSQL as well.
    let rows = |depth| format!("SELECT length(({}1{})::text)", "ROW(".repeat(depth), ")".repeat(depth));
    assert_eq!((number(&db, &rows(3)), number(&db, &rows(4))), (13, 23));
    assert_eq!(code(&db, &rows(100)), "54000");
    // Two of these reach the limit within seconds only with optimization.
    for (open, close) in [("to_json(", "::text)::text"), ("ARRAY[", "::text]::text")] {
        let sql = format!("SELECT length({}'\"'::text{})", open.repeat(20), close.repeat(20));
        assert_eq!(code(&db, &sql), "ok", "{sql}");
    }
    // Every use of a kept query sees the same rows, also of one inside another.
    for sql in [
        "WITH a AS (SELECT random() AS r) SELECT count(*) FROM a AS p JOIN a AS q ON p.r = q.r",
        "WITH a AS (SELECT random() AS r), b AS (SELECT r FROM a), c AS (SELECT r FROM a) SELECT count(*) FROM b JOIN c ON b.r = c.r",
        "WITH a AS (SELECT random() AS r) SELECT count(*) FROM a WHERE r IN (SELECT r FROM a) AND r = (SELECT max(r) FROM a)",
        "SELECT count(*) FROM t WHERE (SELECT p.r = q.r FROM (WITH a AS (SELECT random() AS r) SELECT a.r, b.r AS s FROM a, a AS b) AS p(r, s) JOIN t ON true, LATERAL (SELECT p.s) AS q(r))",
    ] {
        assert_eq!(number(&db, sql), 1, "{sql}");
    }
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// Either an answer or an error, but not the end of the process, and not after minutes.
#[test]
fn deep_statements_end() {
    let dir = folder("deep");
    let db = open(&dir.join("db"));
    for depth in [30, 200, 5000, 100_000] {
        let nested = |open: &str, middle: &str, close: &str| format!("SELECT {}{middle}{}", open.repeat(depth), close.repeat(depth));
        for sql in [
            nested("json_object('a': ", "1", ")"),
            nested("json_object(", "'{a,1}'", ")"),
            nested("json_array(", "1", ")"),
            nested("json_array(SELECT ", "1", ")"),
            nested("json_scalar(", "1", ")"),
            nested("json_query(", "'1'", ", '$')"),
            format!("SELECT 1 FROM json_table('1', '$' COLUMNS ({}x int PATH '$'{}))", "NESTED '$' COLUMNS (".repeat(depth), ")".repeat(depth)),
        ] {
            let found = code(&db, &sql);
            assert!(["ok", "42883", "42804", "54001", "0A000"].contains(&&found[..]), "{depth} {}: {found}", &sql[..40]);
        }
    }
    // Up to the limit of the parser, on the smallest stack that a program is likely to have.
    let most = dovetail_common::stack::MAX_LEVELS;
    std::thread::scope(|scope| {
        let small = std::thread::Builder::new().stack_size(1 << 20);
        let work = || {
            for depth in [1, 2, 4, 6, 8, 11, 14, 17, 19].map(|part| most * part / 20) {
                let nested = |open: &str, middle: &str, close: &str| format!("SELECT 1 FROM {}{middle}{}", open.repeat(depth), close.repeat(depth));
                for sql in [
                    format!("SELECT 1 FROM json_table('1', '$' COLUMNS ({}x int PATH '$'{}))", "NESTED '$' COLUMNS (".repeat(depth), ")".repeat(depth)),
                    nested("(", "(SELECT 1)", " CROSS JOIN (SELECT 1))"),
                    nested("((SELECT 1) CROSS JOIN ", "(SELECT 1)", ")"),
                    nested("(SELECT 1 FROM ", "(SELECT 1)", ")"),
                    nested("(SELECT 1) JOIN ", "(SELECT 1)", " ON true"),
                ] {
                    let found = code(&db, &sql);
                    assert!(["ok", "54001"].contains(&&found[..]), "{depth} {}: {found}", &sql[..60]);
                }
            }
        };
        small.spawn_scoped(scope, work).unwrap().join().unwrap();
    });
    let deep = format!("SELECT '{}{}' IS JSON WITH UNIQUE KEYS", "[".repeat(5000), "]".repeat(5000));
    assert_eq!(code(&db, &deep), "ok");
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}
