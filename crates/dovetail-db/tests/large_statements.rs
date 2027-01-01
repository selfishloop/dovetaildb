//! Statements and transactions with more rows than are kept in memory.

use std::sync::Arc;

use dovetail_common::{DovetailError, Value};
use dovetail_db::{Connection, Database, DatabaseOptions};

fn open(path: &std::path::Path) -> Connection {
    Connection::new(Arc::new(Database::open(path, DatabaseOptions::default()).unwrap()))
}

fn with_database(name: &str, test: impl FnOnce(&std::path::Path)) {
    let dir = std::env::temp_dir().join(format!("dovetail_large_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    test(&dir.join("t.dtdb"));
    let _ = std::fs::remove_dir_all(&dir);
}

fn ask(conn: &mut Connection, sql: &str) -> String {
    let rows = conn.execute_sql(sql).unwrap().rows;
    let text = |row: Vec<Value>| match &row[..] {
        [Value::Text(text)] => text.to_string(),
        other => panic!("{sql}: {other:?}"),
    };
    rows.into_iter().map(text).collect::<Vec<_>>().join(" ")
}

const SUMS: &str = "SELECT concat_ws('|', count(*), sum(id), sum(v), count(t)) FROM a";
/// The same from the index alone.
const BY_INDEX: &str = "SELECT concat_ws('|', count(*), sum(v)) FROM a WHERE v >= -1000000000";

/// Rows, deleted rows and updated rows come back from the log, also after a part was undone.
#[test]
fn large_transactions_survive_and_go_back() {
    with_database("log", |path| {
        let (sums, by_index);
        {
            let mut conn = open(path);
            for sql in [
                "CREATE TABLE a(id bigint PRIMARY KEY, v bigint, t text)",
                "CREATE INDEX a_v ON a(v)",
                "BEGIN",
                "INSERT INTO a SELECT g, g % 1000, 'row ' || g FROM generate_series(1, 90000) g",
                "SAVEPOINT s",
                // These join the rows before them in the undo log.
                "INSERT INTO a SELECT g, -g, repeat('x', 50) FROM generate_series(90001, 200000) g",
                "DELETE FROM a WHERE id % 3 = 0",
                "UPDATE a SET v = v + 1 WHERE id % 3 = 1",
                "ROLLBACK TO s",
            ] {
                conn.execute_sql(sql).unwrap();
            }
            assert_eq!(ask(&mut conn, SUMS), "90000|4050045000|44955000|90000");
            assert_eq!(ask(&mut conn, BY_INDEX), "90000|44955000");
            for sql in ["DELETE FROM a WHERE id % 10 = 0", "UPDATE a SET v = 5000000, t = NULL WHERE id <= 20", "COMMIT"] {
                conn.execute_sql(sql).unwrap();
            }
            sums = ask(&mut conn, SUMS);
            by_index = ask(&mut conn, BY_INDEX);
            assert!(sums.starts_with("81000|"), "{sums}");
            for sql in ["BEGIN", "INSERT INTO a SELECT g, g, 'gone' FROM generate_series(100001, 300000) g", "ROLLBACK"] {
                conn.execute_sql(sql).unwrap();
            }
            assert_eq!(ask(&mut conn, SUMS), sums);
            assert_eq!(ask(&mut conn, BY_INDEX), by_index);
            // Without a clean end, so that everything comes from the log.
            std::mem::forget(conn);
        }
        let copy = path.with_file_name("copy.dtdb");
        for suffix in ["", ".dtwal", ".dtdwb"] {
            let _ = std::fs::copy(format!("{}{suffix}", path.display()), format!("{}{suffix}", copy.display()));
        }
        let mut conn = open(&copy);
        assert_eq!(ask(&mut conn, SUMS), sums);
        assert_eq!(ask(&mut conn, BY_INDEX), by_index);
        assert_eq!(ask(&mut conn, "SELECT concat_ws('|', id, v, t) FROM a WHERE id IN (1, 20, 21, 90000, 89999) ORDER BY id"), "1|5000000 21|21|row 21 89999|999|row 89999");
    });
}

/// Keys and lengths of all distances and sizes, small in memory and large in a file, come back from the log.
#[test]
fn rows_of_all_kinds_in_the_log() {
    with_database("kinds", |path| {
        for (round, rows) in [1i64, 300, 30_000].into_iter().enumerate() {
            let path = path.with_file_name(format!("k{round}.dtdb"));
            let mut conn = open(&path);
            for sql in [
                "CREATE TABLE a(id bigint PRIMARY KEY, t text)",
                "CREATE TABLE b(id bigint PRIMARY KEY, t text)",
                "INSERT INTO b SELECT g, 'old' FROM generate_series(1, 50000) g",
                "BEGIN",
                &format!("INSERT INTO a SELECT g * 100 - 5000, repeat('x', (g % 50)::int) FROM generate_series(1, {rows}) g"),
                &format!("INSERT INTO a SELECT -g * g * 1000 - 5000, repeat(md5(g::text), 2047 + g::int) FROM generate_series(1, {}) g", rows.min(4)),
                "SAVEPOINT s",
                "INSERT INTO a SELECT 90000000 + g, 'gone' FROM generate_series(1, 10) g",
                "ROLLBACK TO s",
                "INSERT INTO a VALUES (90000011, 'after'), (90000012, ''), (90000267, NULL), (90000523, 'far'), (-9223372036854775808, 'least'), (9223372036854775807, 'most')",
                "DELETE FROM b WHERE id % 3 = 0 OR id > 40000",
                "UPDATE b SET t = 'new' WHERE id % 1000 = 1",
                "COMMIT",
            ] {
                conn.execute_sql(sql).unwrap();
            }
            let sums = ["a", "b"].map(|t| format!("SELECT concat_ws('|', count(*), count(t), md5(string_agg(id || coalesce(t, 'NULL'), ',' ORDER BY id))) FROM {t}"));
            let expected = sums.each_ref().map(|sql| ask(&mut conn, sql));
            std::mem::forget(conn);
            let copy = path.with_file_name(format!("c{round}.dtdb"));
            for suffix in ["", ".dtwal", ".dtdwb"] {
                let _ = std::fs::copy(format!("{}{suffix}", path.display()), format!("{}{suffix}", copy.display()));
            }
            let mut conn = open(&copy);
            assert_eq!(sums.each_ref().map(|sql| ask(&mut conn, sql)), expected, "{rows} rows");
        }
    });
}

/// Foreign keys of a large statement are checked before its end, but a row that comes later in it counts.
#[test]
fn foreign_keys_of_large_statements() {
    with_database("keys", |path| {
        let mut conn = open(path);
        for sql in [
            "CREATE TABLE p(id bigint PRIMARY KEY)",
            "INSERT INTO p SELECT g FROM generate_series(1, 1000) g",
            "CREATE TABLE c(id bigint PRIMARY KEY, p bigint REFERENCES p(id))",
            "CREATE TABLE tree(id bigint PRIMARY KEY, above bigint REFERENCES tree(id))",
            "INSERT INTO c SELECT g, g % 1000 + 1 FROM generate_series(1, 200000) g",
            // Every row refers to one that comes only later.
            "INSERT INTO tree SELECT g, 200001 - g FROM generate_series(1, 200000) g",
        ] {
            conn.execute_sql(sql).unwrap();
        }
        for (sql, detail) in [
            ("INSERT INTO c SELECT g, CASE WHEN g = 210000 THEN 7777 ELSE 1 END FROM generate_series(200001, 400000) g", "(p)=(7777)"),
            ("INSERT INTO c SELECT g, CASE WHEN g >= 399999 THEN g ELSE 1 END FROM generate_series(200001, 400000) g", "(p)=(399999)"),
            ("INSERT INTO tree SELECT g, 600002 - g FROM generate_series(200001, 400000) g", "(above)=(400001)"),
        ] {
            let error = conn.execute_sql(sql).unwrap_err();
            assert_eq!(error.sqlstate(), "23503");
            let DovetailError::Violation(violation) = &error else { panic!("{error}") };
            assert!(violation.detail.contains(detail), "{}", violation.detail);
        }
        assert_eq!(ask(&mut conn, "SELECT concat_ws('|', (SELECT count(*) FROM c), (SELECT count(*) FROM tree))"), "200000|200000");
        // The share of the parents is there although they were checked early.
        assert_eq!(conn.execute_sql("DELETE FROM p WHERE id = 5").unwrap_err().sqlstate(), "23503");
    });
}

/// Rows of large changes are read by a second thread while the ones before are written.
#[test]
fn rows_are_read_one_step_ahead() {
    const SUMS: &str = "SELECT concat_ws('|', count(*), sum(id), sum(v), sum(length(t)), min(t), max(t)) FROM b";
    with_database("ahead", |path| {
        let mut conn = open(path);
        for sql in [
            "CREATE TABLE b(id bigint PRIMARY KEY, v bigint CHECK (v < 1000000000), t text)",
            "INSERT INTO b SELECT g, g % 1000, 'row ' || g FROM generate_series(1, 200000) g",
        ] {
            conn.execute_sql(sql).unwrap();
        }
        // Every page is split, some of them more than once.
        let longer = ask(&mut conn, "SELECT concat_ws('|', sum(v + id), sum(length(t || repeat('y', (id % 300)::int)))) FROM b");
        conn.execute_sql("UPDATE b SET v = v + id, t = t || repeat('y', (id % 300)::int)").unwrap();
        assert_eq!(ask(&mut conn, "SELECT concat_ws('|', sum(v), sum(length(t))) FROM b"), longer);
        assert_eq!(ask(&mut conn, "SELECT concat_ws('|', v, t) FROM b WHERE id = 199802"), "200604|row 199802yy");

        // An error long after the first rows were written, with and without a transaction around it.
        let sums = ask(&mut conn, SUMS);
        let code = |e: DovetailError| e.sqlstate().to_string();
        for (sql, state) in [
            ("UPDATE b SET v = 100 / (id - 190000)", "22012"),
            ("UPDATE b SET v = CASE WHEN id = 190000 THEN 1000000000 ELSE 0 END", "23514"),
            ("DELETE FROM b WHERE 100 / (id - 190000) < 1000", "22012"),
        ] {
            assert_eq!(code(conn.execute_sql(sql).unwrap_err()), state, "{sql}");
            assert_eq!(ask(&mut conn, SUMS), sums, "{sql}");
            conn.execute_sql_batch("BEGIN; UPDATE b SET v = v + 1; SAVEPOINT s").unwrap();
            let in_transaction = ask(&mut conn, SUMS);
            assert_ne!(in_transaction, sums);
            conn.execute_sql(sql).unwrap_err();
            conn.execute_sql("ROLLBACK TO s").unwrap();
            assert_eq!(ask(&mut conn, SUMS), in_transaction, "{sql}");
            conn.execute_sql("ROLLBACK").unwrap();
            assert_eq!(ask(&mut conn, SUMS), sums, "{sql}");
        }

        conn.execute_sql("SET statement_timeout = 5").unwrap();
        assert_eq!(code(conn.execute_sql("UPDATE b SET v = v + 1").unwrap_err()), "57014");
        conn.execute_sql("SET statement_timeout = 0").unwrap();
        assert_eq!(ask(&mut conn, SUMS), sums);

        // A change of somebody else near the end: whoever comes later waits for it and changes the new row.
        conn.execute_sql("UPDATE b SET v = 0").unwrap();
        let db = conn.database().clone();
        let mut other = Connection::new(db.clone());
        other.execute_sql_batch("BEGIN; UPDATE b SET v = 1000 WHERE id = 190000").unwrap();
        let mut reader = Connection::new(db.clone());
        reader.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
        let before = ask(&mut reader, SUMS);
        std::thread::scope(|scope| {
            let waits = scope.spawn(|| conn.execute_sql("UPDATE b SET v = v + 1").unwrap().rows_affected);
            std::thread::sleep(std::time::Duration::from_millis(200));
            assert!(!waits.is_finished());
            other.execute_sql("COMMIT").unwrap();
            assert_eq!(waits.join().unwrap(), 200_000);
        });
        assert_eq!(ask(&mut reader, SUMS), before);
        reader.execute_sql("COMMIT").unwrap();
        assert_eq!(ask(&mut reader, "SELECT concat_ws('|', sum(v), max(v)) FROM b"), "201000|1001");

        // Several at once in different parts of the table, while others read all of it.
        conn.execute_sql("UPDATE b SET v = 0").unwrap();
        std::thread::scope(|scope| {
            for part in 0..3 {
                let mut conn = Connection::new(db.clone());
                scope.spawn(move || {
                    let (from, to) = (part * 60_000 + 1, (part + 1) * 60_000);
                    for _ in 0..6 {
                        conn.execute_sql(&format!("UPDATE b SET v = v + 1 WHERE id BETWEEN {from} AND {to}")).unwrap();
                    }
                });
            }
            for _ in 0..2 {
                let mut conn = Connection::new(db.clone());
                scope.spawn(move || {
                    for _ in 0..20 {
                        // Whole statements only.
                        let sum: i64 = ask(&mut conn, "SELECT sum(v)::text FROM b").parse().unwrap();
                        assert_eq!(sum % 60_000, 0);
                    }
                });
            }
        });
        assert_eq!(ask(&mut conn, "SELECT concat_ws('|', sum(v), count(*) FILTER (WHERE v = 6)) FROM b"), "1080000|180000");

        // Rows are deleted in the same way.
        assert_eq!(conn.execute_sql("DELETE FROM b WHERE id % 2 = 0").unwrap().rows_affected, 100_000);
        assert_eq!(ask(&mut conn, "SELECT concat_ws('|', count(*), sum(id)) FROM b"), "100000|10000000000");
        drop((conn, other, reader, db));
        let mut conn = open(path);
        assert_eq!(ask(&mut conn, "SELECT concat_ws('|', count(*), sum(id), sum(v)) FROM b"), "100000|10000000000|540000");
        assert_eq!(ask(&mut conn, "PRAGMA integrity_check"), "ok");
    });
}
