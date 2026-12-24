//! Indexes on expressions give the same rows as no index, also for old snapshots, after a rollback, after
//! a crash and in a copy. A crash is simulated by copying the files while the database is open.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::{Path, PathBuf};
use std::sync::Arc;

struct TempDb(PathBuf);

impl TempDb {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("dovetail_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn open(&self, name: &str) -> Arc<Database> {
        open(&self.0.join(name))
    }

    fn after_crash(&self, name: &str, copy: &str) -> Arc<Database> {
        for end in ["", ".dtwal"] {
            std::fs::copy(self.0.join(format!("{name}{end}")), self.0.join(format!("{copy}{end}"))).unwrap();
        }
        self.open(copy)
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(path: &Path) -> Arc<Database> {
    let options = DatabaseOptions { wal_checkpoint_threshold_bytes: 0, ..Default::default() };
    Arc::new(Database::open(path, options).unwrap())
}

const INDEXES: [&str; 5] = [
    "CREATE UNIQUE INDEX i_mail ON t (lower(mail))",
    "CREATE INDEX i_sum ON t ((a + b), id) INCLUDE (mail)",
    "CREATE INDEX i_json ON t (((doc ->> 'k')::int)) WHERE a > 3",
    "CREATE INDEX i_two ON t (b, upper(mail))",
    "CREATE INDEX i_real ON t ((a / 4.0::float8)) INCLUDE (a, b)",
];

fn create(db: &Database) {
    for table in ["t", "plain"] {
        db.execute_sql(&format!("CREATE TABLE {table} (id INT PRIMARY KEY, mail VARCHAR(40), a INT, b INT, doc JSONB)")).unwrap();
    }
    INDEXES.iter().for_each(|sql| _ = db.execute_sql(sql).unwrap());
}

const QUERIES: [(&str, &str); 7] = [
    ("i_mail", "lower(mail) = 'user17@x.com'"),
    ("i_mail", "lower(mail) >= 'user2' AND lower(mail) < 'user3'"),
    ("i_mail", "lower(mail) IN ('user5@x.com', 'user33@x.com', 'none')"),
    ("i_sum", "a + b = 9"),
    ("i_json", "(doc ->> 'k')::int = 2 AND a > 3"),
    ("i_two", "b = 2 AND upper(mail) = 'USER12@X.COM'"),
    ("i_real", "a / 4.0::float8 > 1.5 AND a / 4.0::float8 <= 2"),
];

/// Runs every query on the table with the indexes and on the one without.
fn compare(what: &str, run: &mut dyn FnMut(&str) -> Vec<Vec<Value>>) {
    for (index, condition) in QUERIES {
        let of = |table: &str| format!("SELECT id, mail, a, b FROM {table} WHERE {condition} ORDER BY id");
        assert_eq!(run(&of("t")), run(&of("plain")), "{what}: {condition}");
        let plan = format!("{:?}", run(&format!("EXPLAIN {}", of("t"))));
        assert!(plan.contains(index), "{what}: {condition} does not use {index}: {plan}");
    }
}

fn check(what: &str, db: &Database) {
    assert_eq!(db.verify_integrity(false), ["ok"], "{what}");
    compare(what, &mut |sql| db.execute_sql(sql).unwrap_or_else(|e| panic!("{what}: {sql}: {e}")).rows);
}

/// Statements for both tables. Those that fail must fail in both.
fn change(c: &mut Connection, step: u64) {
    let mut seed = step.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    let mut next = |n: u64| {
        seed = (seed ^ (seed >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB).rotate_left(31);
        seed % n
    };
    let (id, a, b) = (next(60), next(12), next(6));
    let name = if next(2) == 0 { "User" } else { "uSER" };
    let sql = match next(6) {
        0 | 1 => format!("INSERT INTO $ VALUES ({id}, '{name}{id}@x.com', {a}, {b}, '{{\"k\": {b}}}') ON CONFLICT (id) DO UPDATE SET a = excluded.a, doc = excluded.doc"),
        2 => format!("UPDATE $ SET a = {a}, b = NULLIF({b}, 0) WHERE id = {id}"),
        3 => format!("UPDATE $ SET mail = upper(mail) WHERE id % 7 = {b}"),
        4 => format!("DELETE FROM $ WHERE id = {id}"),
        _ => format!("UPDATE $ SET doc = '{{\"k\": {a}}}' WHERE b = {b}"),
    };
    for table in ["t", "plain"] {
        let sql = sql.replace('$', table);
        c.execute_sql(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

#[test]
fn indexes_on_expressions_follow_the_rows() {
    let dir = TempDb::new("expression_indexes");
    let mut db = dir.open("a.dtdb");
    create(&db);
    for round in 0..12u64 {
        let mut writer = Connection::new(db.clone());
        (0..40).for_each(|i| change(&mut writer, round * 1000 + i));
        check("after the changes", &db);

        // A snapshot from before the next changes, some of which are undone.
        let mut reader = Connection::new(db.clone());
        reader.execute_sql("BEGIN ISOLATION LEVEL REPEATABLE READ").unwrap();
        let mut old = vec![];
        compare("in a snapshot", &mut |sql| {
            let rows = reader.execute_sql(sql).unwrap().rows;
            old.push(rows.clone());
            rows
        });
        writer.begin().unwrap();
        (0..10).for_each(|i| change(&mut writer, round * 1000 + 100 + i));
        writer.savepoint("s").unwrap();
        (0..10).for_each(|i| change(&mut writer, round * 1000 + 200 + i));
        compare("in the transaction", &mut |sql| writer.execute_sql(sql).unwrap().rows);
        writer.rollback_to_savepoint("s").unwrap();
        compare("after the savepoint", &mut |sql| writer.execute_sql(sql).unwrap().rows);
        if round % 2 == 0 { writer.commit().unwrap() } else { writer.rollback().unwrap() }
        let mut old = old.into_iter();
        compare("in the old snapshot", &mut |sql| {
            let rows = reader.execute_sql(sql).unwrap().rows;
            assert_eq!(Some(&rows), old.next().as_ref(), "{sql}");
            rows
        });
        reader.commit().unwrap();
        drop(reader);
        check("after the end", &db);

        check("after a crash", &dir.after_crash("a.dtdb", &format!("crash{round}.dtdb")));
        match round % 4 {
            1 => db.checkpoint().unwrap(),
            2 => {
                let copy = format!("copy{round}.dtdb");
                db.vacuum_into(dir.0.join(&copy)).unwrap();
                check("in a copy", &dir.open(&copy));
            }
            3 => {
                drop(writer);
                drop(db);
                db = dir.open("a.dtdb");
                check("opened again", &db);
            }
            _ => _ = db.vacuum().unwrap(),
        }
    }
}

#[test]
fn schema_changes_keep_indexes_on_expressions() {
    let dir = TempDb::new("expression_index_ddl");
    let db = dir.open("a.dtdb");
    create(&db);
    let mut c = Connection::new(db.clone());
    (0..200).for_each(|i| change(&mut c, i));
    for sql in [
        "ALTER TABLE $ ADD COLUMN n INT DEFAULT 4",
        "ALTER TABLE $ DROP COLUMN n",
        "ALTER TABLE $ ALTER COLUMN mail TYPE TEXT",
        "ALTER TABLE $ ALTER COLUMN a TYPE BIGINT",
    ] {
        for table in ["t", "plain"] {
            db.execute_sql(&sql.replace('$', table)).unwrap();
        }
        check(sql, &db);
        check(sql, &dir.after_crash("a.dtdb", "crash.dtdb"));
    }
    db.execute_sql("ALTER TABLE t RENAME COLUMN mail TO address").unwrap();
    let copy = dir.after_crash("a.dtdb", "renamed.dtdb");
    for db in [&db, &copy] {
        assert_eq!(db.verify_integrity(false), ["ok"]);
        let found = db.execute_sql("SELECT count(*) FROM t WHERE lower(address) LIKE 'user%'").unwrap().rows;
        assert_eq!(found, db.execute_sql("SELECT count(*) FROM plain WHERE lower(mail) LIKE 'user%'").unwrap().rows);
        let error = db.execute_sql("INSERT INTO t(id, address) SELECT 1000, upper(address) FROM t WHERE address IS NOT NULL LIMIT 1");
        assert_eq!(error.unwrap_err().sqlstate(), "23505");
    }
}

/// The functions for whole rows commit before they change the indexes, so a row that an index cannot hold
/// must be found first.
#[test]
fn rows_that_an_index_cannot_hold_are_refused() {
    let dir = TempDb::new("expression_index_errors");
    let db = dir.open("a.dtdb");
    db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, x BIGINT)").unwrap();
    db.execute_sql("CREATE INDEX i ON t ((100 / x))").unwrap();
    db.execute_sql("CREATE INDEX p ON t (id) WHERE 100 / x > 5").unwrap();
    let table = db.table_id("t").unwrap();
    let row = |id: i64, x: i64| vec![Value::Int64(id), Value::Int64(x)];
    db.put_row_i64(table, 1, &row(1, 7)).unwrap();
    assert_eq!(db.put_row_i64(table, 2, &row(2, 0)).unwrap_err().sqlstate(), "22012");
    assert_eq!(db.put_row_i64(table, 1, &row(1, 0)).unwrap_err().sqlstate(), "22012");
    let batch = [(3, row(3, 10)), (4, row(4, 0))];
    assert_eq!(db.insert_batch_i64(table, &batch).unwrap_err().sqlstate(), "22012");
    assert_eq!(db.execute_sql("INSERT INTO t VALUES (5, 1), (6, 0)").unwrap_err().sqlstate(), "22012");
    assert_eq!(db.execute_sql("UPDATE t SET x = x - 7").unwrap_err().sqlstate(), "22012");
    let copy = dir.after_crash("a.dtdb", "crash.dtdb");
    for db in [&db, &copy] {
        assert_eq!(db.verify_integrity(false), ["ok"]);
        assert_eq!(db.execute_sql("SELECT * FROM t").unwrap().rows, [row(1, 7)]);
        assert_eq!(db.execute_sql("SELECT id FROM t WHERE 100 / x = 14").unwrap().rows, [[Value::Int64(1)]]);
    }
}

/// The details are those of PostgreSQL 18.
#[test]
fn messages_show_the_expression() {
    let dir = TempDb::new("expression_index_messages");
    let db = dir.open("a.dtdb");
    db.execute_sql("CREATE TABLE t (id INT, mail VARCHAR(20), a INT, b INT, doc JSONB)").unwrap();
    db.execute_sql("INSERT INTO t VALUES (1, 'A', 1, 2, '{\"k\": \"v\"}')").unwrap();
    let detail = |sql: &str| match db.execute_sql(sql) {
        Err(dovetail_common::DovetailError::Violation(v)) => v.detail,
        other => panic!("{sql}: {other:?}"),
    };
    for (index, insert, taken, repeated) in [
        ("(lower(mail))", "(mail) VALUES ('a')", "Key (lower(mail::text))=(a) already exists.", "Key (lower(mail::text))=(a) is duplicated."),
        ("((a + b), id)", "VALUES (1, 'b', 2, 1)", "Key ((a + b), id)=(3, 1) already exists.", "Key ((a + b), id)=(3, 1) is duplicated."),
        ("((doc ->> 'k'))", "(doc) VALUES ('{\"k\": \"v\"}')", "Key ((doc ->> 'k'::text))=(v) already exists.", "Key ((doc ->> 'k'::text))=(v) is duplicated."),
    ] {
        db.execute_sql(&format!("CREATE UNIQUE INDEX i ON t {index}")).unwrap();
        assert_eq!(detail(&format!("INSERT INTO t {insert}")), taken);
        db.execute_sql("DROP INDEX i").unwrap();
        db.execute_sql("INSERT INTO t SELECT * FROM t").unwrap();
        assert_eq!(detail(&format!("CREATE UNIQUE INDEX i ON t {index}")), repeated);
        db.execute_sql("CREATE TABLE one AS SELECT * FROM t LIMIT 1").unwrap();
        db.execute_sql("TRUNCATE t").unwrap();
        db.execute_sql("INSERT INTO t SELECT * FROM one").unwrap();
        db.execute_sql("DROP TABLE one").unwrap();
    }
}
