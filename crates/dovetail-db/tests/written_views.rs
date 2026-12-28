//! Rows written through views: the option WITH CHECK OPTION is still there after a new start and after changes
//! of the table, and statements that run many times keep to it.

use dovetail_common::Value;
use dovetail_db::{Database, DatabaseOptions};

fn folder(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("dovetail_written_views_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn code(db: &Database, sql: &str) -> String {
    match db.execute_sql(sql) {
        Ok(_) => "ok".into(),
        Err(e) => e.sqlstate().to_string(),
    }
}

fn count(db: &Database, sql: &str) -> Value {
    db.execute_sql(sql).unwrap().rows.remove(0).remove(0)
}

#[test]
fn the_check_option_survives() {
    let dir = folder("reopened");
    let open = || Database::open(dir.join("a.dtdb"), DatabaseOptions::default()).unwrap();
    {
        let db = open();
        for sql in [
            "CREATE TABLE t(id INT PRIMARY KEY, n INT, extra TEXT)",
            "CREATE VIEW plain AS SELECT id, n FROM t WHERE n > 0",
            "CREATE VIEW low AS SELECT * FROM plain WHERE n < 100 WITH LOCAL CHECK OPTION",
            "CREATE VIEW strict AS SELECT * FROM plain WHERE n < 100 WITH CASCADED CHECK OPTION",
        ] {
            db.execute_sql(sql).unwrap();
        }
    }
    let check = |db: &Database| {
        assert_eq!(code(db, "INSERT INTO plain VALUES(1, -1)"), "ok");
        assert_eq!(code(db, "INSERT INTO low VALUES(2, -1)"), "ok");
        assert_eq!(code(db, "INSERT INTO low VALUES(3, 100)"), "44000");
        assert_eq!(code(db, "INSERT INTO strict VALUES(4, -1)"), "44000");
        assert_eq!(code(db, "INSERT INTO strict VALUES(5, 5)"), "ok");
        assert_eq!(code(db, "UPDATE strict SET n = 100 WHERE id = 5"), "44000");
        assert_eq!(count(db, "SELECT count(*) FROM t"), Value::Int64(3));
        assert_eq!(count(db, "SELECT n FROM t WHERE id = 5"), Value::Int64(5));
        assert_eq!(code(db, "DELETE FROM t"), "ok");
    };
    check(&open());
    {
        let db = open();
        // Both write the views again.
        db.execute_sql("ALTER TABLE t RENAME COLUMN n TO number").unwrap();
        db.execute_sql("ALTER TABLE t RENAME TO t2").unwrap();
        db.execute_sql("ALTER TABLE t2 RENAME TO t").unwrap();
        db.execute_sql("ALTER TABLE t RENAME COLUMN number TO n").unwrap();
        check(&db);
    }
    check(&open());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn repeated_statements_are_checked() {
    let dir = folder("repeated");
    let db = Database::open(dir.join("a.dtdb"), DatabaseOptions::default()).unwrap();
    db.execute_sql("CREATE TABLE t(id INT PRIMARY KEY, n INT)").unwrap();
    db.execute_sql("CREATE VIEW v AS SELECT * FROM t WHERE n < 100 WITH CHECK OPTION").unwrap();
    let insert = |id: i64, n: i64| db.execute_sql_params("INSERT INTO v VALUES($1, $2)", &[Value::Int64(id), Value::Int64(n)]);
    let update = |id: i64, n: i64| db.execute_sql_params("UPDATE v SET n = $2 WHERE id = $1", &[Value::Int64(id), Value::Int64(n)]);
    for id in 0..50 {
        insert(id, id).unwrap();
        update(id, id + 1).unwrap();
    }
    assert_eq!(insert(1000, 100).unwrap_err().sqlstate(), "44000");
    assert_eq!(update(7, 100).unwrap_err().sqlstate(), "44000");
    assert_eq!(code(&db, "UPDATE v SET n = n + 60"), "44000");
    assert_eq!(count(&db, "SELECT sum(n) FROM t"), count(&db, "SELECT sum(id + 1) FROM t"));
    // A row outside of the view is not there for it.
    db.execute_sql("UPDATE t SET n = 500 WHERE id = 7").unwrap();
    assert_eq!(update(7, 1).unwrap().rows_affected, 0);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
