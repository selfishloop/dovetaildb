//! Errors that tell what to do instead, in the words of PostgreSQL.

use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

#[test]
fn a_type_that_needs_a_cast() {
    let dir = std::env::temp_dir().join(format!("dovetail_hints_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    c.execute_sql("CREATE TABLE t (id INT PRIMARY KEY, name TEXT, \"Two words\" TEXT); INSERT INTO t VALUES (1, '{\"a\": 1}', '2')").unwrap();
    for (sql, message, hint) in [
        ("name TYPE JSONB", "column \"name\" cannot be cast automatically to type jsonb", "You might need to specify \"USING name::jsonb\"."),
        (
            "\"Two words\" TYPE INT",
            "column \"Two words\" cannot be cast automatically to type integer",
            "You might need to specify \"USING \"Two words\"::integer\".",
        ),
        (
            "name TYPE JSONB USING name || 'x'",
            "result of USING clause for column \"name\" cannot be cast automatically to type jsonb",
            "You might need to add an explicit cast.",
        ),
    ] {
        let error = c.execute_sql(&format!("ALTER TABLE t ALTER COLUMN {sql}")).unwrap_err();
        assert_eq!((error.sqlstate(), &*error.to_string(), error.hint()), ("42804", message, Some(hint)));
    }
    // What the hint says works.
    c.execute_sql("ALTER TABLE t ALTER COLUMN name TYPE JSONB USING name::jsonb").unwrap();
    c.execute_sql("ALTER TABLE t ALTER COLUMN \"Two words\" TYPE INT USING \"Two words\"::integer").unwrap();
    assert!(c.execute_sql("SELECT nothing FROM t").unwrap_err().hint().is_none());
    drop((c, db));
    let _ = std::fs::remove_dir_all(dir);
}
