//! Conditions on `char(n)` columns use indexes. What they find is compared with PostgreSQL in
//! `dovetail-pgwire/tests/sql/queries_char.txt`.

use dovetail_db::{Connection, Database, DatabaseOptions};
use std::sync::Arc;

#[test]
fn conditions_on_char_columns_use_an_index() {
    let dir = std::env::temp_dir().join(format!("dovetail_char_index_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    {
        let mut c = Connection::new(Arc::new(Database::open(dir.join("db"), DatabaseOptions::default()).unwrap()));
        for sql in [
            "CREATE TABLE a (id CHAR(40) PRIMARY KEY, n INT)",
            "CREATE TABLE b (n INT PRIMARY KEY, a CHAR(40))",
            "INSERT INTO a SELECT md5(i::text), i FROM generate_series(1, 3000) i",
            "INSERT INTO b SELECT i, md5(i::text) FROM generate_series(1, 3000) i",
        ] {
            c.execute_sql(sql).unwrap();
        }
        for (condition, count) in [
            ("a WHERE id = md5('7')", 1),
            ("a WHERE id = md5('7')::char(40)", 1),
            ("a WHERE id = md5('7')::varchar", 1),
            ("a WHERE id IN (md5('7'), md5('8'), 'x')", 2),
            ("a WHERE id = ANY(ARRAY[md5('7'), md5('9')])", 2),
            ("a WHERE id >= md5('7') AND id <= md5('7')", 1),
            ("b JOIN a ON a.id = b.a WHERE b.n = 7", 1),
        ] {
            let plan = format!("{:?}", c.execute_sql(&format!("EXPLAIN SELECT * FROM {condition}")).unwrap().rows);
            assert!(plan.contains("a_pkey"), "{condition}: {plan}");
            assert_eq!(c.execute_sql(&format!("SELECT * FROM {condition}")).unwrap().rows.len(), count, "{condition}");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}
