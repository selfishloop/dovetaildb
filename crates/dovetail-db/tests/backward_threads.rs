//! Several threads read a large table from its end, and their rows are put together in this order.

use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

#[test]
fn rows_from_the_last_to_the_first() {
    const ROWS: i64 = 200_000;
    let path = std::env::temp_dir().join(format!("dovetail_backward_{}.dtdb", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let mut c = Connection::new(Arc::new(Database::open(&path, DatabaseOptions::default()).unwrap()));
        c.execute_sql("CREATE TABLE a(id INTEGER PRIMARY KEY, few bigint, t text)").unwrap();
        c.execute_sql(&format!("INSERT INTO a SELECT g, g % 9, 'some text ' || g FROM generate_series(1, {ROWS}) g")).unwrap();

        let found = c.execute_sql("SELECT few, id FROM (SELECT * FROM a ORDER BY id DESC) s ORDER BY few").unwrap().rows;
        let expected = (0..9).flat_map(|few| (1..=ROWS).rev().filter(move |id| id % 9 == few).map(move |id| vec![Value::Int64(few), Value::Int64(id)]));
        assert!(found.into_iter().eq(expected));

        let found = c.execute_sql("SELECT few, (array_agg(id))[1] FROM (SELECT * FROM a ORDER BY id DESC) s GROUP BY few ORDER BY few").unwrap().rows;
        let expected = (0..9).map(|few| vec![Value::Int64(few), Value::Int64((1..=ROWS).rev().find(|id| id % 9 == few).unwrap())]);
        assert!(found.iter().cloned().eq(expected), "{found:?}");
    }
    for end in ["", ".dtwal", ".dtdwb", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{end}", path.display()));
    }
}
