// DROP COLUMN in front of an indexed column. args: dir
use dovetail_db::{Database, DatabaseOptions};
fn main(){ let d=std::env::args().nth(1).unwrap(); let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap(); let open=||Database::open(format!("{d}/a.dtdb"),DatabaseOptions::default()).unwrap();
 let run=|db:&Database,q:&str| println!("{q} -> {:?}", db.execute_sql(q).map(|r|r.rows).map_err(|e|e.to_string()));
 let db=open(); for q in ["CREATE TABLE t (id BIGINT PRIMARY KEY, k BIGINT, g BIGINT, h BIGINT)","CREATE INDEX ig ON t (g)","INSERT INTO t VALUES (1,0,10,20)","ALTER TABLE t DROP COLUMN k","INSERT INTO t VALUES (2,11,21)","SELECT id FROM t WHERE g = 11","SELECT id FROM t WHERE g + 0 = 11","SELECT id FROM t WHERE h = 20","SELECT id FROM t WHERE h + 0 = 20","PRAGMA integrity_check"] { run(&db,q); }
 drop(db); let db=open(); println!("-- reopened"); for q in ["SELECT id FROM t WHERE g = 11","SELECT id FROM t WHERE h = 20"] { run(&db,q); } drop(db); let _=std::fs::remove_dir_all(&d); }
