//! `UPDATE OF` and `WHEN` of triggers.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

struct Dir(std::path::PathBuf);

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn dir(name: &str) -> Dir {
    let dir = std::env::temp_dir().join(format!("dovetail_trigger_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    Dir(dir)
}

fn open(dir: &Dir) -> Connection {
    Connection::new(Arc::new(Database::open(dir.0.join("db"), DatabaseOptions::default()).unwrap()))
}

fn run(c: &mut Connection, statements: &[&str]) {
    for sql in statements {
        c.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn code(c: &mut Connection, sql: &str) -> String {
    c.execute_sql(sql).map(|_| ()).expect_err(sql).sqlstate().to_owned()
}

/// What the triggers have written since the last call.
fn log(c: &mut Connection) -> String {
    let rows = c.execute_sql("SELECT m FROM log ORDER BY n").unwrap().rows;
    c.execute_sql("DELETE FROM log").unwrap();
    let text = |v: &Value| if let Value::Text(s) = v { s.to_string() } else { panic!("{v:?}") };
    rows.iter().map(|r| text(&r[0])).collect::<Vec<_>>().join(" ")
}

const TABLES: [&str; 2] = [
    "CREATE TABLE log (n BIGSERIAL PRIMARY KEY, m TEXT)",
    "CREATE TABLE t (id INT PRIMARY KEY, a INT, b INT, note TEXT, twice INT GENERATED ALWAYS AS (a * 2) STORED)",
];

#[test]
fn update_of_columns() {
    let dir = dir("of");
    let mut c = open(&dir);
    run(&mut c, &TABLES);
    run(&mut c, &[
        "CREATE TRIGGER ta AFTER UPDATE OF a ON t BEGIN INSERT INTO log (m) VALUES ('a' || NEW.id); END",
        "CREATE TRIGGER tb BEFORE UPDATE OF b, note ON t FOR EACH ROW BEGIN INSERT INTO log (m) VALUES ('b' || OLD.id); END",
        "CREATE TRIGGER tg AFTER UPDATE OF twice ON t BEGIN INSERT INTO log (m) VALUES ('g' || NEW.twice); END",
        "INSERT INTO t (id, a, b) VALUES (1, 1, 1), (2, 2, 2)",
    ]);
    assert_eq!(log(&mut c), "");
    for (sql, expected) in [
        ("UPDATE t SET a = 5 WHERE id = 1", "a1 g10"),
        // It counts what the statement sets, not if the value is another one.
        ("UPDATE t SET a = a WHERE id = 1", "a1 g10"),
        ("UPDATE t SET b = 7 WHERE id = 1", "b1"),
        ("UPDATE t SET note = 'x'", "b1 b2"),
        ("UPDATE t SET note = 'x', a = 3 WHERE id > 0", "b1 b2 a1 g6 a2 g6"),
        ("UPDATE t SET id = id + 10 WHERE id = 2", ""),
        ("INSERT INTO t (id, a) VALUES (1, 4) ON CONFLICT (id) DO UPDATE SET a = excluded.a", "a1 g8"),
        ("INSERT INTO t (id, a) VALUES (1, 4) ON CONFLICT (id) DO UPDATE SET b = excluded.a", "b1"),
        ("MERGE INTO t USING (SELECT 1 AS i) s ON t.id = s.i WHEN MATCHED THEN UPDATE SET b = 9", "b1"),
        ("MERGE INTO t USING (SELECT 1 AS i) s ON t.id = s.i WHEN MATCHED THEN UPDATE SET a = 9", "a1 g18"),
        ("DELETE FROM t WHERE id = 12", ""),
    ] {
        c.execute_sql(sql).unwrap();
        assert_eq!(log(&mut c), expected, "{sql}");
    }
}

#[test]
fn foreign_keys_set_their_columns() {
    let dir = dir("fk");
    let mut c = open(&dir);
    run(&mut c, &[
        TABLES[0],
        "CREATE TABLE p (id INT PRIMARY KEY)",
        "CREATE TABLE k (id INT PRIMARY KEY, p INT REFERENCES p ON UPDATE CASCADE ON DELETE SET NULL, x INT)",
        "CREATE TRIGGER kp AFTER UPDATE OF p ON k BEGIN INSERT INTO log (m) VALUES ('p' || coalesce(NEW.p, 0)); END",
        "CREATE TRIGGER kx AFTER UPDATE OF x ON k BEGIN INSERT INTO log (m) VALUES ('x'); END",
        "INSERT INTO p VALUES (1)",
        "INSERT INTO k VALUES (1, 1, 1)",
        "UPDATE p SET id = 2",
    ]);
    assert_eq!(log(&mut c), "p2");
    run(&mut c, &["DELETE FROM p"]);
    assert_eq!(log(&mut c), "p0");
}

#[test]
fn conditions() {
    let dir = dir("when");
    let mut c = open(&dir);
    run(&mut c, &TABLES);
    run(&mut c, &[
        "CREATE TRIGGER ti AFTER INSERT ON t WHEN (NEW.a > 5) BEGIN INSERT INTO log (m) VALUES ('i' || NEW.id); END",
        // Without parentheses, as in SQLite.
        "CREATE TRIGGER tu BEFORE UPDATE ON t FOR EACH ROW WHEN OLD.a IS DISTINCT FROM NEW.a AND NEW.b = 1 BEGIN INSERT INTO log (m) VALUES ('u' || NEW.id); END",
        "CREATE TRIGGER td AFTER DELETE ON t WHEN (CASE WHEN OLD.note = 'keep' THEN true ELSE false END) BEGIN INSERT INTO log (m) VALUES ('d' || OLD.id); END",
        "CREATE TRIGGER tq AFTER UPDATE OF note ON t WHEN ((SELECT count(*) FROM t) > 3) BEGIN INSERT INTO log (m) VALUES ('q'); END",
    ]);
    for (sql, expected) in [
        ("INSERT INTO t (id, a, b) VALUES (1, 5, 1), (2, 6, 1), (3, NULL, 1), (4, 7, 2)", "i2 i4"),
        ("UPDATE t SET a = 6", "u1 u3"),
        ("UPDATE t SET a = 8, b = 1 WHERE id = 4", "u4"),
        ("UPDATE t SET note = 'keep' WHERE id <= 2", "q q"),
        ("DELETE FROM t WHERE id IN (1, 3)", "d1"),
        ("UPDATE t SET note = 'keep' WHERE id = 2", ""),
    ] {
        c.execute_sql(sql).unwrap();
        assert_eq!(log(&mut c), expected, "{sql}");
    }
}

#[test]
fn several_events() {
    let dir = dir("events");
    {
        let mut c = open(&dir);
        run(&mut c, &TABLES);
        run(&mut c, &[
            "CREATE TRIGGER s AFTER UPDATE OF a, b OR INSERT ON t WHEN (NEW.a > 1) BEGIN INSERT INTO log (m) VALUES (coalesce('u' || OLD.id, 'i' || NEW.id)); END",
            "CREATE TRIGGER x BEFORE INSERT OR DELETE OR UPDATE ON t BEGIN INSERT INTO log (m) VALUES (coalesce('' || OLD.id, '-') || '>' || coalesce('' || NEW.id, '-')); END",
        ]);
        let body = "BEGIN INSERT INTO log (m) VALUES ('w'); END";
        for (head, expected) in [
            ("AFTER INSERT OR INSERT ON t", "42601"),
            ("AFTER INSERT OR ON t", "42601"),
            ("AFTER INSERT OR UPDATE ON t WHEN (OLD.a = 1)", "42P17"),
            ("AFTER DELETE OR UPDATE ON t WHEN (NEW.a = 1)", "42P17"),
        ] {
            assert_eq!(code(&mut c, &format!("CREATE TRIGGER w {head} {body}")), expected, "{head}");
        }
        let rows = c.execute_sql("SELECT event_manipulation FROM information_schema.triggers WHERE trigger_name = 'x'").unwrap().rows;
        assert_eq!(rows.len(), 3);
        let rows = c.execute_sql("SELECT tgtype, pg_get_triggerdef(oid) FROM pg_trigger ORDER BY tgname").unwrap().rows;
        let kinds: Vec<_> = rows.iter().map(|r| format!("{:?}", r[0]).replace(|c: char| !c.is_ascii_digit(), "")).collect();
        assert!(kinds[0].ends_with("21") && kinds[1].ends_with("31"), "{kinds:?}");
        assert!(format!("{:?}", rows[0][1]).contains(" AFTER INSERT OR UPDATE OF a, b ON "), "{:?}", rows[0][1]);
    }
    // From the log first, then from the pages.
    for _ in 0..2 {
        let mut c = open(&dir);
        for (sql, expected) in [
            ("INSERT INTO t (id, a) VALUES (1, 1), (2, 2)", "->1 ->2 i2"),
            ("UPDATE t SET a = a + 1", "1>1 2>2 u1 u2"),
            ("UPDATE t SET note = 'x' WHERE id = 1", "1>1"),
            ("DELETE FROM t", "1>- 2>-"),
        ] {
            c.execute_sql(sql).unwrap();
            assert_eq!(log(&mut c), expected, "{sql}");
        }
        c.execute_sql("CHECKPOINT").unwrap();
    }
}

#[test]
fn definitions_are_checked_and_stay() {
    let dir = dir("ddl");
    {
        let mut c = open(&dir);
        run(&mut c, &TABLES);
        let body = "BEGIN INSERT INTO log (m) VALUES ('w' || NEW.id); END";
        for (head, expected) in [
            ("AFTER UPDATE OF nothing ON t", "42703"),
            ("AFTER UPDATE OF a, a ON t", "42701"),
            ("AFTER INSERT OF a ON t", "42601"),
            ("AFTER UPDATE OF ON t", "42601"),
            ("AFTER INSERT ON t WHEN (NEW.a)", "42804"),
            ("AFTER INSERT ON t WHEN (NEW.nothing = 1)", "42703"),
            ("AFTER INSERT ON t WHEN (a = 1)", "42703"),
            ("AFTER INSERT ON t WHEN ()", "42601"),
        ] {
            assert_eq!(code(&mut c, &format!("CREATE TRIGGER w {head} {body}")), expected, "{head}");
        }
        run(&mut c, &[
            &format!("CREATE TRIGGER w AFTER UPDATE OF a ON t WHEN (NEW.b > 1) {body}"),
            "ALTER TABLE t RENAME COLUMN b TO \"B x\"",
            "INSERT INTO t (id, a, \"B x\") VALUES (1, 1, 1), (2, 2, 2)",
        ]);
        assert_eq!(code(&mut c, "ALTER TABLE t DROP COLUMN \"B x\""), "2BP01");
        assert_eq!(code(&mut c, "ALTER TABLE t ALTER COLUMN \"B x\" TYPE TEXT"), "0A000");
        run(&mut c, &["ALTER TABLE t DROP COLUMN twice", "ALTER TABLE t RENAME COLUMN a TO c"]);
        assert_eq!(code(&mut c, "ALTER TABLE t DROP COLUMN c"), "2BP01");
        assert_eq!(code(&mut c, "ALTER TABLE t ALTER COLUMN c TYPE BIGINT"), "0A000");
        let rows = c.execute_sql("SELECT event_object_column FROM information_schema.triggered_update_columns").unwrap().rows;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0][0], Value::Text("c".into()));
        // What describes the trigger makes the same one.
        let text = c.execute_sql("SELECT pg_get_triggerdef(oid) FROM pg_trigger").unwrap().rows[0][0].clone();
        let Value::Text(text) = text else { panic!("{text:?}") };
        run(&mut c, &["DROP TRIGGER w ON t", &text]);
        let again = c.execute_sql("SELECT pg_get_triggerdef(oid) FROM pg_trigger").unwrap().rows[0][0].clone();
        assert_eq!(again, Value::Text(text));
    }
    // From the log first, then from the pages.
    for _ in 0..2 {
        let mut c = open(&dir);
        c.execute_sql("UPDATE t SET c = c + 1").unwrap();
        assert_eq!(log(&mut c), "w2");
        c.execute_sql("UPDATE t SET note = 'x'").unwrap();
        assert_eq!(log(&mut c), "");
        c.execute_sql("CHECKPOINT").unwrap();
    }
}

#[test]
fn every_row_sees_what_the_ones_before_have_done() {
    let dir = dir("kept");
    let mut c = open(&dir);
    run(&mut c, &TABLES);
    run(&mut c, &[
        "CREATE SCHEMA s2",
        "CREATE TABLE seen (n INT)",
        "CREATE TABLE s2.seen (n INT)",
        "CREATE TABLE p (id INT PRIMARY KEY, uses INT DEFAULT 0)",
        "CREATE TABLE k (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE)",
        // The plans of the inner triggers stay as well, but not what they have found.
        "CREATE TRIGGER t1 AFTER INSERT ON t WHEN ((SELECT count(*) FROM log) < 6) BEGIN
            INSERT INTO log (m) VALUES (NEW.id || ':' || (SELECT count(*) FROM log));
            INSERT INTO p (id) VALUES (NEW.a) ON CONFLICT (id) DO NOTHING;
            INSERT INTO k VALUES (NEW.id, NEW.a);
         END",
        "CREATE TRIGGER k1 AFTER INSERT ON k BEGIN
            UPDATE p SET uses = uses + 1 WHERE id = NEW.p;
            INSERT INTO log (m) SELECT 'p' || id || '=' || uses FROM p WHERE id = NEW.p;
         END",
    ]);
    run(&mut c, &["INSERT INTO t (id, a) VALUES (1, 7), (2, 8), (3, 7), (4, 7)"]);
    assert_eq!(log(&mut c), "1:0 p7=1 2:2 p8=1 3:4 p7=2 4:6 p7=3");
    // A body may change where names are looked up.
    run(&mut c, &[
        "CREATE TRIGGER t2 AFTER DELETE ON t BEGIN
            INSERT INTO seen VALUES (OLD.id);
            SELECT set_config('search_path', CASE WHEN OLD.id = 2 THEN 's2' ELSE 'public' END, false);
         END",
        "DELETE FROM t",
        "SET search_path = public",
    ]);
    let rows = c.execute_sql("SELECT (SELECT string_agg(n::text, ',' ORDER BY n) FROM public.seen), (SELECT string_agg(n::text, ',' ORDER BY n) FROM s2.seen)").unwrap().rows;
    assert_eq!(rows[0], [Value::Text("1,2,4".into()), Value::Text("3".into())]);
}

/// A session keeps the statements of its triggers. What they mean may change meanwhile.
#[test]
fn later_statements_use_the_tables_that_are_there() {
    let dir = dir("later");
    let mut c = open(&dir);
    let mut other = Connection::new(c.database().clone());
    run(&mut c, &[
        "CREATE TABLE t (id INT PRIMARY KEY, a INT)",
        "CREATE TABLE log (n BIGSERIAL PRIMARY KEY, m TEXT)",
        "CREATE TRIGGER t_log AFTER INSERT ON t FOR EACH ROW WHEN (NEW.a > 0) BEGIN INSERT INTO log (m) VALUES ('a' || NEW.a); END",
        "INSERT INTO t VALUES (1, 1)",
        "INSERT INTO t VALUES (2, 2), (3, 0)",
    ]);
    assert_eq!(log(&mut c), "a1 a2");
    // The columns get other places.
    run(&mut other, &["ALTER TABLE t ADD COLUMN b INT DEFAULT 7", "ALTER TABLE t DROP COLUMN id", "ALTER TABLE log ADD COLUMN x INT DEFAULT 5"]);
    run(&mut c, &["INSERT INTO t (a) VALUES (3)"]);
    assert_eq!(c.execute_sql("SELECT x FROM log").unwrap().rows, [[Value::Int64(5)]]);
    assert_eq!(log(&mut c), "a3");
    // Another table with the same name.
    run(&mut other, &["DROP TABLE log", "CREATE TABLE log (m TEXT, n BIGSERIAL PRIMARY KEY)"]);
    run(&mut c, &["INSERT INTO t (a) VALUES (4)"]);
    assert_eq!(log(&mut c), "a4");
    run(&mut other, &["DROP TABLE log"]);
    assert_eq!(code(&mut c, "INSERT INTO t (a) VALUES (5)"), "42P01");
    run(&mut other, &["CREATE TABLE log (m TEXT, n BIGSERIAL PRIMARY KEY)"]);
    // One that only a transaction has seen.
    run(&mut c, &["BEGIN", "DROP TABLE log", "CREATE TABLE log (n BIGSERIAL PRIMARY KEY, y INT, m TEXT)", "INSERT INTO t (a) VALUES (6)", "ROLLBACK"]);
    run(&mut c, &["INSERT INTO t (a) VALUES (7)"]);
    assert_eq!(log(&mut c), "a7");
    // A temporary table and another schema hide it, as they do in a statement.
    run(&mut c, &["CREATE TEMP TABLE log (n BIGSERIAL PRIMARY KEY, m TEXT)", "INSERT INTO t (a) VALUES (8)"]);
    assert_eq!(log(&mut c), "a8");
    run(&mut other, &["INSERT INTO t (a) VALUES (9)"]);
    assert_eq!(log(&mut other), "a9");
    run(&mut c, &["DROP TABLE pg_temp.log", "CREATE SCHEMA s", "CREATE TABLE s.log (n BIGSERIAL PRIMARY KEY, m TEXT)"]);
    run(&mut c, &["INSERT INTO t (a) VALUES (10)", "SET search_path = s, public", "INSERT INTO t (a) VALUES (11)"]);
    assert_eq!(log(&mut c), "a11");
    assert_eq!(log(&mut other), "a10");
    // Another trigger with the same name.
    run(&mut other, &[
        "DROP TRIGGER t_log ON t",
        "CREATE TRIGGER t_log AFTER INSERT ON t FOR EACH ROW BEGIN INSERT INTO log (m) VALUES ('b' || NEW.a); END",
    ]);
    run(&mut c, &["INSERT INTO t (a) VALUES (0)"]);
    assert_eq!(log(&mut c), "b0");
}

/// A serializable transaction has also read what its triggers read.
#[test]
fn serializable_transactions_know_what_triggers_read() {
    let dir = dir("serializable");
    let mut c = open(&dir);
    let mut other = Connection::new(c.database().clone());
    run(&mut c, &[
        "CREATE TABLE t (id INT PRIMARY KEY)",
        "CREATE TABLE source (n INT)",
        "CREATE TABLE copies (n INT)",
        "INSERT INTO source VALUES (1)",
        "CREATE TRIGGER t_copy AFTER INSERT ON t FOR EACH ROW BEGIN INSERT INTO copies SELECT n FROM source; END",
    ]);
    // The second time the statement of the trigger is known already.
    for i in 1..=2 {
        run(&mut c, &["BEGIN ISOLATION LEVEL SERIALIZABLE", &format!("INSERT INTO t VALUES ({i})")]);
        run(&mut other, &["BEGIN ISOLATION LEVEL SERIALIZABLE", "UPDATE source SET n = n + 1", "COMMIT"]);
        assert_eq!(code(&mut c, "COMMIT"), "40001", "{i}");
    }
}

#[test]
fn triggers_can_be_switched_off_also_after_opening_again() {
    let dir = dir("off");
    let marks = |c: &mut Connection| match &c.execute_sql("SELECT coalesce(string_agg(m, ',' ORDER BY id), '') FROM log").unwrap().rows[0][0] {
        Value::Text(t) => t.to_string(),
        other => panic!("{other:?}"),
    };
    let firing = |c: &mut Connection| match &c.execute_sql("SELECT string_agg(tgenabled::text, '' ORDER BY tgname) FROM pg_trigger").unwrap().rows[0][0] {
        Value::Text(t) => t.to_string(),
        other => panic!("{other:?}"),
    };
    let mut c = open(&dir);
    run(&mut c, &[
        "CREATE TABLE log (id serial PRIMARY KEY, m text)",
        "CREATE TABLE t (id int PRIMARY KEY)",
        "CREATE TRIGGER ta AFTER INSERT ON t BEGIN INSERT INTO log (m) VALUES ('a' || NEW.id); END",
        "CREATE TRIGGER tb BEFORE INSERT ON t WHEN (NEW.id > 0) BEGIN INSERT INTO log (m) VALUES ('b' || NEW.id); END",
        "INSERT INTO t VALUES (1)",
        "ALTER TABLE t DISABLE TRIGGER ta",
        "INSERT INTO t VALUES (2)",
        "ALTER TABLE t DISABLE TRIGGER USER",
        "INSERT INTO t VALUES (3)",
        "ALTER TABLE t ENABLE TRIGGER ta",
    ]);
    assert_eq!(firing(&mut c), "OD");
    drop(c);

    let mut c = open(&dir);
    assert_eq!(firing(&mut c), "OD");
    run(&mut c, &[
        "INSERT INTO t VALUES (4)",
        "ALTER TABLE t ENABLE REPLICA TRIGGER ta",
        "ALTER TABLE t ENABLE ALWAYS TRIGGER tb",
        "INSERT INTO t VALUES (5)",
        "BEGIN",
        "ALTER TABLE t DISABLE TRIGGER ALL",
        "INSERT INTO t VALUES (6)",
        "ROLLBACK",
    ]);
    assert_eq!(firing(&mut c), "RA");
    run(&mut c, &["ALTER TABLE t ENABLE TRIGGER ALL", "INSERT INTO t VALUES (7)"]);
    assert_eq!(marks(&mut c), "b1,a1,b2,a4,b5,b7,a7");
}
