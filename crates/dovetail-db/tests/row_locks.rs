//! What transactions see of each other, and how they wait for the rows of others, as in PostgreSQL.

use std::sync::{Arc, Barrier};
use std::thread;
use std::time::{Duration, Instant};

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

fn open(dir: &tempdir::Dir, setup: &str) -> Arc<Database> {
    let options = DatabaseOptions { lock_wait: Duration::from_secs(20), ..Default::default() };
    let db = Arc::new(Database::open(dir.path("locks.dtdb"), options).unwrap());
    Connection::new(db.clone()).execute_sql_batch(setup).unwrap();
    db
}

mod tempdir {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub struct Dir(PathBuf);

    impl Dir {
        pub fn new() -> Dir {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!("dovetail_row_locks_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
            let path = std::env::temp_dir().join(name);
            std::fs::create_dir_all(&path).unwrap();
            Dir(path)
        }

        pub fn path(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn number(conn: &mut Connection, sql: &str) -> i64 {
    match conn.execute_sql(sql).unwrap().rows[0][0] {
        Value::Int64(n) => n,
        ref other => panic!("{sql}: {other:?}"),
    }
}

fn run(conn: &mut Connection, statements: &[&str]) {
    for sql in statements {
        conn.execute_sql(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

fn code(conn: &mut Connection, sql: &str) -> String {
    match conn.execute_sql(sql) {
        Ok(_) => "ok".into(),
        Err(e) => e.sqlstate().to_string(),
    }
}

const COUNTER: &str = "CREATE TABLE t(id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0), (2, 0)";

#[test]
fn every_statement_or_every_transaction_has_its_snapshot() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, COUNTER);
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db));
    let read = "SELECT n FROM t WHERE id = 1";

    run(&mut a, &["BEGIN", "UPDATE t SET n = 5 WHERE id = 2"]);
    assert_eq!(number(&mut a, read), 0);
    run(&mut b, &["UPDATE t SET n = 1 WHERE id = 1"]);
    assert_eq!(number(&mut a, read), 1);
    assert_eq!(number(&mut a, "SELECT n FROM t WHERE id = 2"), 5);
    assert_eq!(number(&mut b, "SELECT n FROM t WHERE id = 2"), 0);
    // Going back works although the snapshot is a new one.
    run(&mut a, &["SAVEPOINT s", "UPDATE t SET n = 6 WHERE id = 2"]);
    run(&mut b, &["UPDATE t SET n = 2 WHERE id = 1"]);
    run(&mut a, &["ROLLBACK TO s"]);
    assert_eq!(number(&mut a, "SELECT sum(n) FROM t"), 7);
    run(&mut a, &["ROLLBACK"]);
    assert_eq!(number(&mut a, "SELECT sum(n) FROM t"), 2);

    // The snapshot is that of the first query, not of BEGIN.
    run(&mut a, &["BEGIN ISOLATION LEVEL REPEATABLE READ"]);
    run(&mut b, &["UPDATE t SET n = 3 WHERE id = 1"]);
    assert_eq!(number(&mut a, read), 3);
    run(&mut b, &["UPDATE t SET n = 4 WHERE id = 1"]);
    assert_eq!(number(&mut a, read), 3);
    assert_eq!(code(&mut a, "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"), "25001");
    assert_eq!(code(&mut a, "UPDATE t SET n = n + 1 WHERE id = 1"), "40001");
    run(&mut a, &["ROLLBACK"]);
}

/// Runs `sql` in another thread and checks that it waits until `free` has run.
fn waits(db: &Arc<Database>, before: &[&str], sql: &str, free: impl FnOnce()) -> (String, Connection) {
    let mut conn = Connection::new(db.clone());
    run(&mut conn, before);
    let sql = sql.to_owned();
    let waiting = thread::spawn(move || (code(&mut conn, &sql), conn));
    thread::sleep(Duration::from_millis(150));
    assert!(!waiting.is_finished(), "it should have waited");
    free();
    waiting.join().unwrap()
}

#[test]
fn a_change_waits_for_the_other_transaction() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, COUNTER);
    let mut a = Connection::new(db.clone());
    let change = "UPDATE t SET n = n + 1 WHERE id = 1";
    for before in [&["BEGIN"][..], &[]] {
        run(&mut a, &["UPDATE t SET n = 0", "BEGIN", change]);
        let (result, mut b) = waits(&db, before, change, || run(&mut a, &["COMMIT"]));
        assert_eq!(result, "ok");
        assert_eq!(number(&mut b, "SELECT n FROM t WHERE id = 1"), 2);
    }
    // The condition is checked again for the new row.
    run(&mut a, &["UPDATE t SET n = 0", "BEGIN", change]);
    let (result, mut b) = waits(&db, &["BEGIN"], "DELETE FROM t WHERE n = 0", || run(&mut a, &["COMMIT"]));
    assert_eq!(result, "ok");
    assert_eq!(number(&mut b, "SELECT id FROM t"), 1);
    drop(b);
    // Somebody else inserts the same key.
    run(&mut a, &["BEGIN", "INSERT INTO t VALUES (7, 7)"]);
    assert_eq!(waits(&db, &["BEGIN"], "INSERT INTO t VALUES (7, 8)", || run(&mut a, &["COMMIT"])).0, "23505");
    run(&mut a, &["BEGIN", "INSERT INTO t VALUES (8, 7)"]);
    assert_eq!(waits(&db, &["BEGIN"], "INSERT INTO t VALUES (8, 8)", || run(&mut a, &["ROLLBACK"])).0, "ok");
}

#[test]
fn repeatable_read_waits_and_then_goes_on_only_after_a_rollback() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, COUNTER);
    let mut a = Connection::new(db.clone());
    let change = "UPDATE t SET n = n + 1 WHERE id = 1";
    let before = ["BEGIN ISOLATION LEVEL REPEATABLE READ", "SELECT * FROM t"];
    run(&mut a, &["BEGIN", change]);
    assert_eq!(waits(&db, &before, change, || run(&mut a, &["ROLLBACK"])).0, "ok");
    run(&mut a, &["BEGIN", change]);
    assert_eq!(waits(&db, &before, change, || run(&mut a, &["COMMIT"])).0, "40001");
}

#[test]
fn counters_lose_nothing() {
    const THREADS: i64 = 4;
    const ROUNDS: i64 = 150;
    let dir = tempdir::Dir::new();
    let db = open(&dir, COUNTER);
    let workers: Vec<_> = (0..THREADS)
        .map(|_| {
            let mut conn = Connection::new(db.clone());
            thread::spawn(move || {
                for _ in 0..ROUNDS {
                    run(&mut conn, &["BEGIN", "UPDATE t SET n = n + 1 WHERE id = 1"]);
                    let n = number(&mut conn, "SELECT n FROM t WHERE id = 2 FOR UPDATE");
                    run(&mut conn, &[&format!("UPDATE t SET n = {} WHERE id = 2", n + 1), "COMMIT"]);
                }
            })
        })
        .collect();
    workers.into_iter().for_each(|w| w.join().unwrap());
    let mut conn = Connection::new(db);
    for id in 1..=2 {
        assert_eq!(number(&mut conn, &format!("SELECT n FROM t WHERE id = {id}")), THREADS * ROUNDS);
    }
}

#[test]
fn one_transaction_in_a_circle_gives_up() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, "CREATE TABLE t(id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (0, 0), (1, 0), (2, 0)");
    for size in [2, 3] {
        let barrier = Arc::new(Barrier::new(size));
        let start = Instant::now();
        let workers: Vec<_> = (0..size)
            .map(|i| {
                let (mut conn, barrier) = (Connection::new(db.clone()), barrier.clone());
                thread::spawn(move || {
                    run(&mut conn, &["BEGIN", &format!("UPDATE t SET n = n + 1 WHERE id = {i}")]);
                    barrier.wait();
                    let result = code(&mut conn, &format!("UPDATE t SET n = n + 1 WHERE id = {}", (i + 1) % size));
                    run(&mut conn, &[if result == "ok" { "COMMIT" } else { "ROLLBACK" }]);
                    result
                })
            })
            .collect();
        let mut results: Vec<String> = workers.into_iter().map(|w| w.join().unwrap()).collect();
        results.sort();
        let mut expected = vec!["ok".to_string(); size];
        expected[0] = "40P01".into();
        assert_eq!(results, expected);
        assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
    }
}

/// Runs what is after `;` in threads of their own at the same time, and returns their sorted results.
fn at_once(db: &Arc<Database>, both: [(&str, &str); 2]) -> Vec<String> {
    let barrier = Arc::new(Barrier::new(2));
    let start = Instant::now();
    let workers = both.map(|(before, then)| {
        let (mut conn, barrier) = (Connection::new(db.clone()), barrier.clone());
        let (before, then) = (before.to_owned(), then.to_owned());
        thread::spawn(move || {
            before.split("; ").for_each(|sql| run(&mut conn, &[sql]));
            barrier.wait();
            let result = code(&mut conn, &then);
            if before.starts_with("BEGIN") {
                run(&mut conn, &[if result == "ok" { "COMMIT" } else { "ROLLBACK" }]);
            }
            result
        })
    });
    let mut results: Vec<String> = workers.into_iter().map(|w| w.join().unwrap()).collect();
    results.sort();
    assert!(start.elapsed() < Duration::from_secs(5), "{both:?}: {:?}", start.elapsed());
    results
}

#[test]
fn circles_with_tables_and_the_schema_end_too() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, "CREATE TABLE t(id INT PRIMARY KEY, n INT); CREATE TABLE u(id INT PRIMARY KEY, n INT);
        INSERT INTO t VALUES (1, 0); INSERT INTO u VALUES (1, 0)");
    let (t, u) = ("BEGIN; UPDATE t SET n = n + 1", "BEGIN; UPDATE u SET n = n + 1");
    // Each waits until the other one is done with its rows. Only one can change the schema.
    assert_eq!(at_once(&db, [(t, "LOCK TABLE u IN EXCLUSIVE MODE"), (u, "LOCK TABLE t IN EXCLUSIVE MODE")]), ["40P01", "ok"]);
    assert_eq!(at_once(&db, [(t, "ALTER TABLE u ADD COLUMN a INT"), (u, "ALTER TABLE t ADD COLUMN a INT")]), ["40P01", "ok"]);
    // One has the table, the other one a row.
    let locked = "BEGIN; LOCK TABLE t IN EXCLUSIVE MODE";
    assert_eq!(at_once(&db, [(locked, "UPDATE u SET n = n + 1"), (u, "UPDATE t SET n = n + 1")]), ["40P01", "ok"]);
    assert_eq!(at_once(&db, [(locked, "UPDATE u SET n = n + 1"), (u, "CREATE TABLE v(id INT)")]), ["40P01", "ok"]);
}

#[test]
fn changes_wait_for_changes_of_the_table_and_the_schema() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, COUNTER);
    let mut a = Connection::new(db.clone());
    for before in [&["BEGIN"][..], &[]] {
        run(&mut a, &["BEGIN", "LOCK TABLE t IN EXCLUSIVE MODE"]);
        assert_eq!(waits(&db, before, "UPDATE t SET n = n + 1", || run(&mut a, &["COMMIT"])).0, "ok");
        run(&mut a, &["DROP TABLE IF EXISTS v", "BEGIN", "CREATE TABLE v(id INT)"]);
        assert_eq!(waits(&db, before, "ALTER TABLE t ALTER COLUMN n SET DEFAULT 1", || run(&mut a, &["COMMIT"])).0, "ok");
        run(&mut a, &["BEGIN", "UPDATE t SET n = n + 1"]);
        assert_eq!(waits(&db, before, "ALTER TABLE t ALTER COLUMN n SET DEFAULT 2", || run(&mut a, &["COMMIT"])).0, "ok");
    }
    // Who waits does not keep out others that need the database for themselves, or the one it waits for.
    run(&mut a, &["BEGIN", "LOCK TABLE t IN EXCLUSIVE MODE"]);
    let mut c = Connection::new(db.clone());
    let free = || {
        let vacuum = thread::spawn(move || code(&mut c, "VACUUM"));
        thread::sleep(Duration::from_millis(150));
        run(&mut a, &["COMMIT"]);
        assert_eq!(vacuum.join().unwrap(), "ok");
    };
    let start = Instant::now();
    assert_eq!(waits(&db, &["BEGIN"], "UPDATE t SET n = n + 1", free).0, "ok");
    assert!(start.elapsed() < Duration::from_secs(5), "{:?}", start.elapsed());
}

#[test]
fn waiting_ends_when_the_session_or_the_option_says_so() {
    let dir = tempdir::Dir::new();
    let options = DatabaseOptions { lock_wait: Duration::MAX, ..Default::default() };
    let db = Arc::new(Database::open(dir.path("locks.dtdb"), options).unwrap());
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    a.execute_sql_batch(COUNTER).unwrap();
    let change = "UPDATE t SET n = n + 1 WHERE id = 1";
    run(&mut a, &["BEGIN", change, "CREATE TABLE v(id INT)"]);
    // Without an end
    assert_eq!(waits(&db, &["BEGIN"], change, || run(&mut a, &["COMMIT"])).0, "ok");
    run(&mut a, &["BEGIN", change, "CREATE TABLE w(id INT)"]);
    run(&mut b, &["SET lock_timeout = '100ms'"]);
    for sql in [change, "CREATE TABLE x(id INT)", "LOCK TABLE t IN EXCLUSIVE MODE"] {
        run(&mut b, &["BEGIN"]);
        assert_eq!(code(&mut b, sql), "55P03", "{sql}");
        run(&mut b, &["ROLLBACK", "SET lock_timeout = 0", "BEGIN"]);
        assert_eq!(code(&mut b, "LOCK TABLE t IN EXCLUSIVE MODE NOWAIT"), "55P03");
        run(&mut b, &["ROLLBACK", "SET lock_timeout = '100ms'"]);
    }
    run(&mut a, &["COMMIT"]);
    assert_eq!(code(&mut b, change), "ok");
}

#[test]
fn a_queue_gives_every_job_to_one_worker() {
    const JOBS: usize = 300;
    let dir = tempdir::Dir::new();
    let db = open(&dir, "CREATE TABLE jobs(id INT PRIMARY KEY, state TEXT, worker INT)");
    Connection::new(db.clone()).execute_sql(&format!("INSERT INTO jobs SELECT i, 'new', NULL FROM generate_series(1, {JOBS}) i")).unwrap();
    let take = "UPDATE jobs SET state = 'done', worker = $1 WHERE id = \
        (SELECT id FROM jobs WHERE state = 'new' ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id";
    let workers: Vec<_> = (0..4)
        .map(|w| {
            let mut conn = Connection::new(db.clone());
            thread::spawn(move || {
                let mut taken = vec![];
                loop {
                    let rows = conn.execute_sql_params(take, &[Value::Int64(w)]).unwrap().rows;
                    assert!(rows.len() < 2);
                    let Some(row) = rows.first() else { return taken };
                    taken.push(row[0].clone());
                }
            })
        })
        .collect();
    let mut all: Vec<i64> = vec![];
    for worker in workers {
        all.extend(worker.join().unwrap().iter().map(|v| if let Value::Int64(n) = v { *n } else { panic!() }));
    }
    all.sort();
    assert_eq!(all, (1..=JOBS as i64).collect::<Vec<_>>());
}

#[test]
fn locked_rows_are_skipped_or_refused() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, "CREATE TABLE t(id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0), (2, 0), (3, 0)");
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    run(&mut a, &["BEGIN"]);
    // Only the rows of the result are locked.
    assert_eq!(number(&mut a, "SELECT id FROM t ORDER BY id LIMIT 1 FOR UPDATE"), 1);
    run(&mut b, &["BEGIN"]);
    assert_eq!(number(&mut b, "SELECT id FROM t ORDER BY id LIMIT 1 FOR UPDATE SKIP LOCKED"), 2);
    assert_eq!(code(&mut b, "SELECT * FROM t FOR UPDATE NOWAIT"), "55P03");
    assert_eq!(number(&mut b, "SELECT id FROM t WHERE id = 3 FOR UPDATE NOWAIT"), 3);
    run(&mut b, &["SET LOCAL lock_timeout = '50ms'"]);
    assert_eq!(code(&mut b, "UPDATE t SET n = 1 WHERE id = 1"), "55P03");
    // Readers do not care.
    assert_eq!(number(&mut b, "SELECT count(*) FROM t"), 3);
    run(&mut a, &["ROLLBACK"]);
    run(&mut b, &["UPDATE t SET n = 1 WHERE id = 1", "COMMIT"]);
    // A view and a subquery stand for their tables.
    run(&mut a, &["CREATE VIEW v(k) AS SELECT id FROM t WHERE id < 3"]);
    let schema = "SELECT * FROM public.t WHERE id = 1 FOR UPDATE OF t";
    for sql in [schema, "SELECT * FROM v w(x) WHERE x = 1 FOR UPDATE", "SELECT * FROM (SELECT * FROM t) q WHERE id = 1 FOR UPDATE"] {
        run(&mut a, &["BEGIN", sql]);
        assert_eq!(code(&mut b, "SELECT * FROM t WHERE id = 1 FOR UPDATE NOWAIT"), "55P03");
        run(&mut a, &["COMMIT"]);
    }
    // Nothing stays locked.
    run(&mut a, &["BEGIN", "SELECT * FROM t FOR UPDATE NOWAIT", "SAVEPOINT s", "ROLLBACK"]);
    run(&mut b, &["BEGIN", "SAVEPOINT s", "SELECT * FROM t FOR UPDATE NOWAIT", "ROLLBACK TO s"]);
    run(&mut a, &["SELECT * FROM t FOR UPDATE NOWAIT"]);
    assert_eq!(code(&mut a, "BEGIN READ ONLY"), "ok");
    assert_eq!(code(&mut a, "SELECT * FROM t FOR UPDATE"), "25006");
}

#[test]
fn references_and_locks_know_each_other() {
    let dir = tempdir::Dir::new();
    let setup = "CREATE TABLE p(id INT PRIMARY KEY, n INT); INSERT INTO p VALUES (1, 0), (2, 0); \
        CREATE TABLE c(id INT PRIMARY KEY, p INT REFERENCES p(id))";
    let db = open(&dir, setup);
    let mut a = Connection::new(db.clone());
    run(&mut a, &["BEGIN", "SELECT * FROM p WHERE id = 1 FOR UPDATE"]);
    assert_eq!(waits(&db, &["BEGIN"], "INSERT INTO c VALUES (1, 1)", || run(&mut a, &["COMMIT"])).0, "ok");
    run(&mut a, &["BEGIN", "INSERT INTO c VALUES (2, 1)"]);
    assert_eq!(waits(&db, &["BEGIN"], "SELECT * FROM p FOR UPDATE", || run(&mut a, &["COMMIT"])).0, "ok");
    run(&mut a, &["DELETE FROM c", "BEGIN", "INSERT INTO c VALUES (3, 1)"]);
    assert_eq!(waits(&db, &["BEGIN"], "DELETE FROM p WHERE id = 1", || run(&mut a, &["COMMIT"])).0, "23503");
    // Neither of these gets in the way of a reference.
    let mut b = Connection::new(db.clone());
    run(&mut b, &["SET lock_timeout = '1s'"]);
    for free in ["UPDATE p SET n = 1", "SELECT * FROM p FOR KEY SHARE", "SELECT * FROM p FOR NO KEY UPDATE"] {
        run(&mut a, &["DELETE FROM c", "BEGIN", free]);
        run(&mut b, &["INSERT INTO c VALUES (4, 2)"]);
        run(&mut a, &["COMMIT"]);
    }
    run(&mut a, &["BEGIN", "SELECT * FROM p FOR KEY SHARE"]);
    run(&mut b, &["UPDATE p SET n = 2"]);
    assert_eq!(code(&mut b, "SELECT * FROM p FOR UPDATE"), "55P03");
    run(&mut a, &["COMMIT"]);
}

#[test]
fn serializable_transactions_do_not_overlook_each_other() {
    let dir = tempdir::Dir::new();
    let db = open(&dir, "CREATE TABLE doctors(id INT PRIMARY KEY, on_call BOOL)");
    let both = |level: &str| {
        let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
        run(&mut a, &["DELETE FROM doctors", "INSERT INTO doctors VALUES (1, true), (2, true)"]);
        for conn in [&mut a, &mut b] {
            run(conn, &[&format!("BEGIN ISOLATION LEVEL {level}")]);
            assert_eq!(number(conn, "SELECT count(*) FROM doctors WHERE on_call"), 2);
        }
        run(&mut a, &["UPDATE doctors SET on_call = false WHERE id = 1", "COMMIT"]);
        let second = match code(&mut b, "UPDATE doctors SET on_call = false WHERE id = 2") {
            result if result == "ok" => code(&mut b, "COMMIT"),
            result => result,
        };
        (second, number(&mut a, "SELECT count(*) FROM doctors WHERE on_call"))
    };
    assert_eq!(both("REPEATABLE READ"), ("ok".into(), 0));
    assert_eq!(both("SERIALIZABLE"), ("40001".into(), 1));
    // Alone it has no reason to fail, whatever others read.
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    run(&mut b, &["BEGIN ISOLATION LEVEL SERIALIZABLE", "SELECT * FROM doctors"]);
    run(&mut a, &["BEGIN ISOLATION LEVEL SERIALIZABLE", "UPDATE doctors SET on_call = true", "COMMIT"]);
    run(&mut b, &["COMMIT"]);
}

#[test]
fn merge_and_statements_in_with_lose_nothing() {
    const THREADS: i64 = 4;
    const ROUNDS: i64 = 100;
    let dir = tempdir::Dir::new();
    let db = open(&dir, "CREATE TABLE t(id INT PRIMARY KEY, n INT); INSERT INTO t VALUES (1, 0), (2, 1000000); CREATE TABLE log(n INT)");
    let merge = "MERGE INTO t USING (VALUES (1)) s(id) ON t.id = s.id WHEN MATCHED THEN UPDATE SET n = t.n + 1";
    let with = "WITH taken AS (UPDATE t SET n = n - 1 WHERE id = 2 RETURNING n) INSERT INTO log SELECT n FROM taken";
    let workers: Vec<_> = (0..THREADS)
        .map(|_| {
            let mut conn = Connection::new(db.clone());
            thread::spawn(move || (0..ROUNDS).for_each(|_| run(&mut conn, &[merge, with])))
        })
        .collect();
    workers.into_iter().for_each(|w| w.join().unwrap());
    let mut conn = Connection::new(db.clone());
    assert_eq!(number(&mut conn, "SELECT n FROM t WHERE id = 1"), THREADS * ROUNDS);
    assert_eq!(number(&mut conn, "SELECT n FROM t WHERE id = 2"), 1_000_000 - THREADS * ROUNDS);
    assert_eq!(number(&mut conn, "SELECT count(DISTINCT n) FROM log"), THREADS * ROUNDS);
    // An error in one part undoes all of them.
    assert_eq!(code(&mut conn, "WITH x AS (DELETE FROM log) INSERT INTO t VALUES (1, 1)"), "23505");
    assert_eq!(number(&mut conn, "SELECT count(*) FROM log"), THREADS * ROUNDS);
    assert_eq!(db.verify_integrity(false), ["ok"]);
}
