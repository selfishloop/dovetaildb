use dovetail_db::{Connection,Database, DatabaseOptions};
fn main(){ let d=std::env::args().nth(1).unwrap(); let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); let db=std::sync::Arc::new(Database::open(format!("{d}/a.dtdb"),DatabaseOptions::default()).unwrap());
 for q in ["CREATE TABLE p (id BIGINT PRIMARY KEY, g BIGINT, k BIGINT)","INSERT INTO p VALUES (1,1,1)","CREATE INDEX pp ON p (g) WHERE k = 2","SELECT id FROM p WHERE g = 1","SELECT id FROM p WHERE g + 0 = 1",
 "CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT, s TEXT, d JSONB)","INSERT INTO t VALUES (1,1,'a','{\"g\": \"1\"}')","CREATE INDEX ig ON t USING gin (d)"] { println!("{q} -> {:?}", db.execute_sql(q).map(|r|r.rows).map_err(|e|e.to_string())); }
 let mut r=Connection::new(db.clone()); r.begin().unwrap(); r.execute_sql("SELECT id FROM t WHERE id = 1").unwrap();
 for q in ["UPDATE t SET k = 7, d = '{\"g\": \"2\"}' WHERE id = 1","ALTER TABLE t DROP COLUMN k","ALTER TABLE t ADD COLUMN z TEXT DEFAULT 'new'","UPDATE t SET s = 'b' WHERE id = 1","SELECT id FROM t WHERE d @> '{\"g\": \"2\"}'"] { println!("{q} -> {:?}", db.execute_sql(q).map(|r|r.rows).map_err(|e|e.to_string())); }
 let _=r.rollback(); drop(r); drop(db); let _=std::fs::remove_dir_all(&d); }
