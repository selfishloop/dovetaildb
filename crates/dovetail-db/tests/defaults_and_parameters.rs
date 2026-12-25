//! Statements with parameters that leave out columns with a DEFAULT, as every ORM writes them.

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

#[test]
fn left_out_columns_get_their_defaults() {
    let path = std::env::temp_dir().join(format!("dovetail_defaults_{}.dtdb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut c = Connection::new(Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap()));
        c.execute_sql("CREATE TABLE t(id serial PRIMARY KEY, name text, n int NOT NULL DEFAULT 2 + 3, at timestamptz NOT NULL DEFAULT now(), code text DEFAULT upper('x'))").unwrap();
        let rows = c.execute_sql_params("INSERT INTO t(name) VALUES ($1), ($2) RETURNING id, name, n, at IS NOT NULL, code", &[Value::Text("a".into()), Value::Text("b".into())]).unwrap().rows;
        let row = |id, name: &str| vec![Value::Int64(id), Value::Text(name.into()), Value::Int64(5), Value::Bool(true), Value::Text("X".into())];
        assert_eq!(rows, [row(1, "a"), row(2, "b")]);
        let rows = c.execute_sql_params("INSERT INTO t(id, name) VALUES ($1, 'c') ON CONFLICT (id) DO UPDATE SET n = DEFAULT, name = $2 RETURNING name, n", &[Value::Int64(1), Value::Text("d".into())]).unwrap().rows;
        assert_eq!(rows, [[Value::Text("d".into()), Value::Int64(5)]]);
        let rows = c.execute_sql_params("UPDATE t SET n = DEFAULT, code = DEFAULT WHERE id = $1 RETURNING n, code", &[Value::Int64(2)]).unwrap().rows;
        assert_eq!(rows, [[Value::Int64(5), Value::Text("X".into())]]);
        for sql in ["ALTER TABLE t ALTER n SET DEFAULT $1", "CREATE TABLE u(n int DEFAULT $1)"] {
            assert_eq!(c.execute_sql_params(sql, &[Value::Int64(1)]).unwrap_err().sqlstate(), "42P02", "{sql}");
        }
    }
    for end in ["", ".dtwal", ".dtdwb", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{end}", path.display()));
    }
}
