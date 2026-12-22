use dovetail_db::{Database, DatabaseOptions};
fn main(){ let d=std::env::args().nth(1).unwrap(); 
 for (name,qs) in [("rename only",vec!["CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)","INSERT INTO t VALUES (1,'x')","ALTER TABLE t RENAME COLUMN a TO b"]),
  ("add, rename",vec!["CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)","ALTER TABLE t ADD COLUMN c DOUBLE DEFAULT 6.5","ALTER TABLE t RENAME COLUMN c TO b"]),
  ("vacuum, rename",vec!["CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)","INSERT INTO t VALUES (1,'x')","VACUUM","ALTER TABLE t RENAME COLUMN a TO b"]),
  ("vacuum, add",vec!["CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)","INSERT INTO t VALUES (1,'x')","VACUUM","ALTER TABLE t ADD COLUMN b BIGINT"]),
  ("rename table and column",vec!["CREATE TABLE q (id BIGINT PRIMARY KEY, a TEXT)","INSERT INTO q VALUES (1,'x')","ALTER TABLE q RENAME TO t","ALTER TABLE t RENAME COLUMN a TO b"]),
  ("rename, 10 inserts",vec!["CREATE TABLE t (id BIGINT PRIMARY KEY, a TEXT)","ALTER TABLE t RENAME COLUMN a TO b","INSERT INTO t VALUES (1,'x')","INSERT INTO t VALUES (2,'x')","INSERT INTO t VALUES (3,'x')"])] {
  let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); let open=||Database::open(format!("{d}/a.dtdb"),DatabaseOptions::default()).unwrap(); let db=open(); for q in qs { db.execute_sql(q).unwrap(); } let a=db.execute_sql("SELECT id, b FROM t").map(|r|r.rows.len()).map_err(|e|e.to_string()); drop(db); let db=open(); println!("{name}: before {a:?} after reopen {:?} {:?}", db.execute_sql("SELECT id, b FROM t").map(|r|r.rows.len()).map_err(|e|e.to_string()), db.execute_sql("SELECT * FROM t").map(|r|r.columns).map_err(|e|e.to_string())); }
 let _=std::fs::remove_dir_all(&d); }
