//! Foreign keys and unique keys that are checked at the end of a transaction, next to others and after opening again.

use std::sync::Arc;
use std::time::Duration;

use dovetail_db::{Connection, Database, DatabaseOptions};

fn open(path: &std::path::Path) -> Arc<Database> {
    Arc::new(Database::open(path, DatabaseOptions::default()).unwrap())
}

mod tempdir {
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};

    pub struct Dir(PathBuf);

    impl Dir {
        pub fn new() -> Dir {
            static NEXT: AtomicU32 = AtomicU32::new(0);
            let name = format!("dovetail_deferred_{}_{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed));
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

fn code(result: dovetail_common::Result<impl Sized>) -> String {
    result.err().map_or("ok".into(), |e| e.sqlstate().to_string())
}

fn count(conn: &mut Connection, sql: &str) -> i64 {
    match conn.execute_sql(sql).unwrap().rows[0][0] {
        dovetail_common::Value::Int64(n) => n,
        ref other => panic!("{other:?}"),
    }
}

const TABLES: &str = "create table p (id int primary key); insert into p values (1), (2);
    create table c (id int primary key, p int references p deferrable initially deferred);";

#[test]
fn commit_fails_and_undoes_everything_and_the_definition_is_kept() {
    let dir = tempdir::Dir::new();
    let path = dir.path("t.dtdb");
    for round in 0..2 {
        let db = open(&path);
        let mut conn = Connection::new(db.clone());
        if round == 0 {
            conn.execute_sql(TABLES).unwrap();
            conn.execute_sql("alter table c add constraint ck check (id > 0) not valid").unwrap();
        }
        conn.begin().unwrap();
        conn.execute_sql("insert into c values (1, 9)").unwrap();
        assert_eq!(code(conn.commit()), "23503");
        assert!(!conn.in_transaction());
        assert_eq!(count(&mut conn, "select count(*) from c"), 0);
        assert_eq!(code(conn.execute_sql("insert into c values (1, 9)")), "23503");
        assert_eq!(code(db.execute_sql("insert into c values (1, 9)")), "23503");
        assert_eq!(count(&mut conn, "select count(*) from pg_constraint where conname = 'ck' and not convalidated"), 1);
        assert_eq!(count(&mut conn, "select count(*) from c"), 0);
    }
}

#[test]
fn others_cannot_make_a_waiting_check_wrong() {
    let dir = tempdir::Dir::new();
    let db = open(&dir.path("t.dtdb"));
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    a.execute_sql(TABLES).unwrap();

    // The parent is gone before the child is checked.
    a.begin().unwrap();
    a.execute_sql("insert into c values (1, 1)").unwrap();
    b.execute_sql("delete from p where id = 1").unwrap();
    assert_eq!(code(a.commit()), "23503");

    // The parent comes from somebody else.
    a.begin().unwrap();
    a.execute_sql("insert into c values (1, 1)").unwrap();
    b.execute_sql("insert into p values (1)").unwrap();
    a.commit().unwrap();

    // The commit waits for whoever deletes the parent.
    a.begin().unwrap();
    a.execute_sql("insert into c values (2, 2)").unwrap();
    b.begin().unwrap();
    b.execute_sql("delete from p where id = 2").unwrap();
    let waiting = std::thread::spawn(move || {
        let result = code(a.commit());
        (a, result)
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(!waiting.is_finished());
    b.rollback().unwrap();
    let (mut a, result) = waiting.join().unwrap();
    assert_eq!(result, "ok");

    // A child that comes while the check of a deleted parent waits.
    a.execute_sql("insert into p values (3)").unwrap();
    a.begin().unwrap();
    a.execute_sql("delete from p where id = 3").unwrap();
    b.begin().unwrap();
    b.execute_sql("insert into c values (3, 3)").unwrap();
    a.commit().unwrap();
    assert_eq!(code(b.commit()), "23503");
    assert_eq!(count(&mut b, "select count(*) from c left join p on p.id = c.p where p.id is null"), 0);
}

const UNIQUE: &str = "create table u (id int primary key deferrable initially deferred, a int unique deferrable);
    insert into u values (1, 1), (2, 2), (3, 3);";

#[test]
fn unique_keys_can_wait_also_after_opening_again() {
    let dir = tempdir::Dir::new();
    let path = dir.path("t.dtdb");
    for round in 0..2 {
        let db = open(&path);
        let mut conn = Connection::new(db.clone());
        if round == 0 {
            conn.execute_sql(UNIQUE).unwrap();
        }
        conn.execute_sql("update u set id = id + 1, a = a + 1").unwrap();
        conn.execute_sql("update u set id = id - 1, a = a - 1").unwrap();
        conn.begin().unwrap();
        conn.execute_sql("insert into u values (1, 9)").unwrap();
        assert_eq!(count(&mut conn, "select count(*) from u where id = 1"), 2);
        assert_eq!(code(conn.commit()), "23505");
        assert!(!conn.in_transaction());
        // A statement of its own is a transaction of its own, prepared or not and however often it runs.
        for _ in 0..5 {
            assert_eq!(code(conn.execute_sql("insert into u values (1, 9)")), "23505");
            assert_eq!(code(db.execute_sql("insert into u values (1, 9)")), "23505");
            assert_eq!(code(conn.execute_sql("insert into u values (9, 1)")), "23505");
        }
        conn.begin().unwrap();
        for _ in 0..5 {
            conn.execute_sql("insert into u values (1, null)").unwrap();
        }
        assert_eq!(code(conn.commit()), "23505");
        assert_eq!(count(&mut conn, "select count(*) from u"), 3);
        assert_eq!(count(&mut conn, "select sum(id * 10 + a)::bigint from u"), 66);
        conn.execute_sql("vacuum").unwrap();
        assert_eq!(code(conn.execute_sql("insert into u values (9, 1)")), "23505");
        conn.execute_sql("pragma integrity_check").unwrap();
    }
}

#[test]
fn others_wait_for_a_unique_key_that_is_not_checked_yet() {
    let dir = tempdir::Dir::new();
    let db = open(&dir.path("t.dtdb"));
    let (mut a, mut b) = (Connection::new(db.clone()), Connection::new(db.clone()));
    a.execute_sql(UNIQUE).unwrap();
    for commits in [true, false] {
        a.begin().unwrap();
        a.execute_sql("insert into u values (7, 7)").unwrap();
        let waiting = std::thread::spawn(move || {
            let result = code(b.execute_sql("insert into u values (7, 8)"));
            (b, result)
        });
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiting.is_finished());
        if commits { a.commit().unwrap() } else { a.rollback().unwrap() }
        let (other, result) = waiting.join().unwrap();
        b = other;
        assert_eq!(result, if commits { "23505" } else { "ok" });
        a.execute_sql("delete from u where id = 7").unwrap();
    }

    // Both give away what the other wants, one after the other.
    a.begin().unwrap();
    a.execute_sql("insert into u values (1, 11)").unwrap();
    let waiting = std::thread::spawn(move || {
        let result = code(b.execute_sql("delete from u where a = 1"));
        (b, result)
    });
    std::thread::sleep(Duration::from_millis(100));
    assert!(!waiting.is_finished());
    assert_eq!(code(a.commit()), "23505");
    let (mut b, result) = waiting.join().unwrap();
    assert_eq!(result, "ok");
    assert_eq!(count(&mut b, "select count(*) from u where id = 1"), 0);
}
