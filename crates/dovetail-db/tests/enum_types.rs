//! Types of CREATE TYPE .. AS ENUM stay right after a rollback, a crash and a new start, and next to
//! transactions that are open. A crash is simulated by copying the files while the database is open.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::path::PathBuf;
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
        let options = DatabaseOptions { wal_checkpoint_threshold_bytes: 0, ..Default::default() };
        Arc::new(Database::open(self.0.join(name), options).unwrap())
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

fn text(s: &str) -> Value {
    Value::Text(s.into())
}

/// The first column of all rows.
fn column(db: &Database, sql: &str) -> Vec<Value> {
    db.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows.into_iter().map(|mut r| r.remove(0)).collect()
}

fn code(result: dovetail_common::Result<dovetail_db::QueryResult>) -> String {
    result.map(|r| panic!("{:?}", r.rows)).unwrap_err().sqlstate().to_owned()
}

const SCHEMA: &str = "CREATE TYPE state AS ENUM ('new', 'paid', 'done');
    CREATE TABLE o (id INT PRIMARY KEY, s state NOT NULL DEFAULT 'new', all_s state[], n INT,
        CHECK (s <> 'paid' OR n > 0), g state GENERATED ALWAYS AS (CASE WHEN n = 1 THEN 'done'::state ELSE s END) STORED);
    CREATE INDEX o_s ON o (s);
    CREATE UNIQUE INDEX o_open ON o (n) WHERE s = 'new';
    CREATE INDEX o_e ON o ((coalesce(s, 'done')));
    CREATE VIEW open AS SELECT id, s, 'paid'::state AS next FROM o WHERE s = 'new' OR s = ANY('{paid}');
    INSERT INTO o (id, s, all_s, n) VALUES (1, 'new', '{new,done}', 1), (2, 'paid', NULL, 2), (3, 'done', '{}', 3)";

const CHANGES: &str = "ALTER TYPE state ADD VALUE 'sent' BEFORE 'done';
    ALTER TYPE state ADD VALUE 'first' BEFORE 'new';
    INSERT INTO o (id, s, n) VALUES (4, 'sent', 4), (5, 'first', 5);
    ALTER TYPE state RENAME VALUE 'new' TO 'open''ed';
    ALTER TYPE state RENAME VALUE 'paid' TO 'settled';
    ALTER TYPE state RENAME VALUE 'done' TO 'closed';
    CREATE SCHEMA shop; ALTER TYPE state SET SCHEMA shop; ALTER TYPE shop.state RENAME TO \"State\";
    INSERT INTO o (id, n) VALUES (6, 6)";

fn check(what: &str, db: &Database) {
    assert_eq!(db.verify_integrity(false), ["ok"], "{what}");
    let all = db.execute_sql("SELECT id, s, all_s::text, g FROM o ORDER BY s, id").unwrap().rows;
    let row = |id, s: &str, list: Option<&str>, g: &str| vec![Value::Int64(id), text(s), list.map_or(Value::Null, text), text(g)];
    assert_eq!(all, [
        row(5, "first", None, "first"),
        row(1, "open'ed", Some("{open'ed,closed}"), "closed"),
        row(6, "open'ed", None, "open'ed"),
        row(2, "settled", None, "settled"),
        row(4, "sent", None, "sent"),
        row(3, "closed", Some("{}"), "closed"),
    ], "{what}");
    assert_eq!(column(db, "SELECT id FROM o WHERE s > 'settled' ORDER BY id"), [Value::Int64(3), Value::Int64(4)], "{what}");
    assert_eq!(column(db, "SELECT id FROM o WHERE coalesce(s, 'closed') = 'sent'"), [Value::Int64(4)], "{what}");
    assert_eq!(column(db, "SELECT id FROM open ORDER BY id"), [1, 2, 6].map(Value::Int64), "{what}");
    assert_eq!(column(db, "SELECT next FROM open LIMIT 1"), [text("settled")], "{what}");
    // The conditions of the check and of the unique index
    assert_eq!(code(db.execute_sql("INSERT INTO o (id, s, n) VALUES (9, 'settled', 0)")), "23514", "{what}");
    assert_eq!(code(db.execute_sql("INSERT INTO o (id, n) VALUES (9, 6)")), "23505", "{what}");
    assert_eq!(code(db.execute_sql("INSERT INTO o (id, s) VALUES (9, 'paid')")), "22P02", "{what}");
    assert_eq!(code(db.execute_sql("SELECT 'sent'::state")), "42704", "{what}");
    assert_eq!(code(db.execute_sql("DROP TYPE shop.\"State\"")), "2BP01", "{what}");
    let index = column(db, "SELECT indexdef FROM pg_indexes WHERE indexname = 'o_open'");
    assert_eq!(index, [text("CREATE UNIQUE INDEX o_open ON public.o USING btree (n) WHERE (s = 'open''ed'::shop.\"State\")")], "{what}");
}

#[test]
fn changes_last_after_a_crash_and_a_new_start() {
    let dir = TempDb::new("enum_crash");
    let db = dir.open("a.dtdb");
    db.execute_sql_batch(SCHEMA).unwrap();
    db.checkpoint().unwrap();
    db.execute_sql_batch(CHANGES).unwrap();
    check("before", &db);
    check("only the log", &dir.after_crash("a.dtdb", "b.dtdb"));
    db.checkpoint().unwrap();
    check("after a checkpoint", &dir.after_crash("a.dtdb", "c.dtdb"));
    db.execute_sql("VACUUM").unwrap();
    check("after VACUUM", &db);
    db.execute_sql(&format!("VACUUM INTO '{}'", dir.0.join("d.dtdb").display())).unwrap();
    check("a backup", &dir.open("d.dtdb"));
    drop(db);
    let db = dir.open("a.dtdb");
    check("opened again", &db);
    // Numbers of types are not given out twice.
    db.execute_sql_batch("CREATE TYPE other AS ENUM ('x'); CREATE TABLE last (o other)").unwrap();
    assert_eq!(column(&db, "SELECT count(*) - count(DISTINCT oid) FROM (SELECT oid FROM pg_type UNION ALL SELECT oid FROM pg_class) a"), [Value::Int64(0)]);
    db.execute_sql_batch("DROP TYPE shop.\"State\" CASCADE; DROP TABLE last; DROP TYPE other").unwrap();
    assert_eq!(column(&db, "SELECT count(*) FROM pg_enum"), [Value::Int64(0)]);
    drop(db);
    let db = dir.open("a.dtdb");
    assert_eq!(column(&db, "SELECT count(*) FROM pg_type WHERE oid >= 16384 AND typrelid = 0 AND typelem NOT IN (SELECT reltype FROM pg_class)"), [Value::Int64(0)]);
    assert_eq!(column(&db, "SELECT count(*) FROM o"), [Value::Int64(6)]);
}

#[test]
fn undone_changes_leave_nothing() {
    let dir = TempDb::new("enum_undo");
    let db = dir.open("a.dtdb");
    db.execute_sql_batch(SCHEMA).unwrap();
    let mut c = Connection::new(db.clone());
    let before = c.execute_sql("SELECT * FROM o ORDER BY id").unwrap().rows;
    c.execute_sql_batch("BEGIN; SAVEPOINT a; ALTER TYPE state RENAME VALUE 'new' TO 'x'").unwrap();
    assert_eq!(c.execute_sql("SELECT s FROM o WHERE id = 1").unwrap().rows, [[text("x")]]);
    c.execute_sql_batch("ROLLBACK TO a; ALTER TYPE state ADD VALUE 'y'; INSERT INTO o (id, s, n) VALUES (7, 'y', 7)").unwrap();
    assert_eq!(c.execute_sql("SELECT max(s) FROM o").unwrap().rows, [[text("y")]]);
    // Others do not know it yet.
    assert_eq!(code(db.execute_sql("SELECT 'y'::state")), "22P02");
    c.execute_sql("ROLLBACK").unwrap();
    assert_eq!(c.execute_sql("SELECT * FROM o ORDER BY id").unwrap().rows, before);
    assert_eq!(code(c.execute_sql("SELECT 'y'::state")), "22P02");
    c.execute_sql_batch("BEGIN; DROP TYPE state CASCADE").unwrap();
    assert_eq!(c.execute_sql("SELECT * FROM o ORDER BY id").unwrap().columns, ["id", "n"]);
    c.execute_sql("ROLLBACK").unwrap();
    assert_eq!(c.execute_sql("SELECT * FROM o ORDER BY id").unwrap().rows, before);
    assert_eq!(db.verify_integrity(false), ["ok"]);
}

#[test]
fn a_new_label_does_not_wait_for_open_transactions() {
    let dir = TempDb::new("enum_open");
    let db = dir.open("a.dtdb");
    db.execute_sql_batch("CREATE TYPE k AS ENUM ('a', 'b'); CREATE TABLE t (id INT PRIMARY KEY, k k); INSERT INTO t VALUES (1, 'a')").unwrap();
    let mut writer = Connection::new(db.clone());
    let mut old = Connection::new(db.clone());
    let insert = writer.prepare("INSERT INTO t VALUES ($1, $2) RETURNING k").unwrap();
    writer.execute_sql("BEGIN").unwrap();
    writer.execute_prepared(&insert, &[Value::Int64(2), text("b")]).unwrap();
    old.execute_sql_batch("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT * FROM t").unwrap();

    db.execute_sql("ALTER TYPE k ADD VALUE 'between' BEFORE 'b'").unwrap();
    db.execute_sql("INSERT INTO t VALUES (3, 'between')").unwrap();
    // The prepared statement knows the new label at once.
    let rows = writer.execute_prepared(&insert, &[Value::Int64(4), text("between")]).unwrap().rows;
    assert_eq!(rows, [[text("between")]]);
    assert_eq!(old.execute_sql("SELECT k FROM t").unwrap().rows, [[text("a")]]);
    writer.execute_sql("COMMIT").unwrap();
    old.execute_sql("COMMIT").unwrap();
    assert_eq!(column(&db, "SELECT k FROM t ORDER BY k, id"), ["a", "between", "between", "b"].map(text));
    let rows = column(&dir.after_crash("a.dtdb", "b.dtdb"), "SELECT id FROM t ORDER BY k, id");
    assert_eq!(rows, [1, 3, 4, 2].map(Value::Int64));
}

#[test]
fn labels_are_added_while_others_write() {
    let dir = TempDb::new("enum_writers");
    let db = dir.open("a.dtdb");
    db.execute_sql_batch("CREATE TYPE k AS ENUM ('l0'); CREATE TABLE t (id SERIAL PRIMARY KEY, k k, n INT); CREATE INDEX t_k ON t (k)").unwrap();
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| for i in 0..200 {
                db.execute_sql(&format!("INSERT INTO t (k, n) SELECT max(e), {i} FROM unnest(enum_range(NULL::k)) e")).unwrap();
                for row in db.execute_sql("SELECT k FROM t ORDER BY id DESC LIMIT 5").unwrap().rows {
                    assert!(matches!(&row[0], Value::Text(label) if label.starts_with('l')), "{row:?}");
                }
            });
        }
        for i in 1..40 {
            db.execute_sql(&format!("ALTER TYPE k ADD VALUE 'l{i}'")).unwrap();
        }
    });
    assert_eq!(column(&db, "SELECT count(*) FROM t"), [Value::Int64(600)]);
    assert_eq!(db.verify_integrity(false), ["ok"]);
}

#[test]
fn programs_get_and_give_labels_as_texts() {
    let dir = TempDb::new("enum_api");
    let db = dir.open("a.dtdb");
    db.execute_sql_batch("CREATE TYPE k AS ENUM ('a', 'b', 'c'); CREATE TABLE t (id INT PRIMARY KEY, k k, ks k[])").unwrap();
    let list = |labels: &str| db.execute_sql(&format!("SELECT '{labels}'::text[]")).unwrap().rows.remove(0).remove(0);
    let insert = "INSERT INTO t VALUES ($1, $2, $3)";
    db.execute_sql_params(insert, &[Value::Int64(1), text("b"), text("{a,c}")]).unwrap();
    db.execute_sql_params(insert, &[Value::Int64(2), Value::Null, list("{b,NULL}")]).unwrap();
    assert_eq!(code(db.execute_sql_params(insert, &[Value::Int64(3), text("x"), Value::Null])), "22P02");
    assert_eq!(code(db.execute_sql_params(insert, &[Value::Int64(3), Value::Null, list("{x}")])), "22P02");
    assert!(db.execute_sql_params(insert, &[Value::Int64(3), Value::Int64(1 << 32), Value::Null]).is_err());

    let want = [vec![text("b"), list("{a,c}")], vec![Value::Null, list("{b,NULL}")]];
    let query = "SELECT k, ks FROM t ORDER BY id";
    assert_eq!(db.execute_sql(query).unwrap().rows, want);
    let mut rows = vec![];
    db.execute_sql_stream(query, &[], |row| { rows.push(row); true }).unwrap();
    assert_eq!(rows, want);
    let mut cursor = Database::open_cursor_arc(db.clone(), query, &[]).unwrap();
    assert_eq!([cursor.next_row().unwrap().unwrap(), cursor.next_row().unwrap().unwrap()], want);
    let found = db.execute_sql_params("SELECT id FROM t WHERE k = $1 OR $2 = ANY(ks)", &[text("b"), text("b")]).unwrap();
    assert_eq!(found.rows, [[Value::Int64(1)], [Value::Int64(2)]]);

    // Many rows are read by a thread while they are taken.
    db.execute_sql("INSERT INTO t SELECT i, 'c' FROM generate_series(10, 20000) i").unwrap();
    let mut cursor = Database::open_cursor_arc(db.clone(), "SELECT k FROM t WHERE id >= 10", &[]).unwrap();
    assert!(cursor.is_streaming());
    let mut count = 0;
    while let Some(row) = cursor.next_row().unwrap() {
        assert_eq!(row, [text("c")]);
        count += 1;
    }
    assert_eq!(count, 19991);
}

#[test]
fn there_is_room_between_two_labels_or_a_clear_error() {
    let dir = TempDb::new("enum_room");
    let db = dir.open("a.dtdb");
    db.execute_sql("CREATE TYPE k AS ENUM ('first', 'last')").unwrap();
    let mut added = vec![];
    let error = loop {
        let label = format!("l{}", added.len());
        match db.execute_sql(&format!("ALTER TYPE k ADD VALUE '{label}' BEFORE 'last'")) {
            Ok(_) => added.push(label),
            Err(e) => break e,
        }
    };
    assert_eq!((added.len(), error.sqlstate()), (32, "0A000"));
    let want: Vec<Value> = ["first"].into_iter().chain(added.iter().map(|l| &l[..])).chain(["last"]).map(text).collect();
    assert_eq!(column(&db, "SELECT unnest(enum_range(NULL::k))"), want);
}
