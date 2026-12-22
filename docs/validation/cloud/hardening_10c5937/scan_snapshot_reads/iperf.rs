// Indexed read / write speed. args: dir. Prints ops/s per case.
use dovetail_db::{Connection, Database, DatabaseOptions}; use std::sync::Arc; use std::time::{Duration,Instant};
fn run(name:&str, mut f: impl FnMut(i64)){ let t=Instant::now(); let mut n=0i64; while t.elapsed()<Duration::from_millis(700){ f(n); n+=1; } println!("{name:28} {:.0}", n as f64/t.elapsed().as_secs_f64()); }
fn main(){ let d=std::env::args().nth(1).unwrap(); let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
 let db=Arc::new(Database::open(format!("{d}/a.dtdb"),DatabaseOptions{sync_mode:dovetail_wal::SyncMode::Normal,..Default::default()}).unwrap());
 db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, n BIGINT, s TEXT, d JSONB)").unwrap();
 for i in 0..20000i64 { let g=i%2000; db.execute_sql(&format!("INSERT INTO t VALUES ({i},{g},0,'grp{g}','{{\"g\": \"{g}\"}}')")).unwrap(); }
 for s in ["CREATE INDEX ib ON t (g)","CREATE INDEX ig ON t USING gin (d)","CREATE INDEX ix ON t USING fts (s)"] { db.execute_sql(s).unwrap(); }
 let q=|n:i64,k:&str| match k {"btree"=>format!("SELECT id FROM t WHERE g = {}",n%2000),"gin"=>format!("SELECT id FROM t WHERE d @> '{{\"g\": \"{}\"}}'",n%2000),_=>format!("SELECT id FROM t WHERE s @@ 'grp{}'",n%2000)};
 for k in ["btree","gin","fts"] { run(&format!("read_{k}_idle"),|n|{db.execute_sql(&q(n,k)).unwrap();}); }
 run("update_autocommit",|n|{db.execute_sql(&format!("UPDATE t SET n = n + 1 WHERE id = {}",n%20000)).unwrap();});
 for vers in [100i64,10000] { let mut r=Connection::new(db.clone()); r.begin().unwrap(); r.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
  for i in 0..vers { db.execute_sql(&format!("UPDATE t SET n = n + 1 WHERE id = {i}")).unwrap(); }
  for k in ["btree","gin","fts"] { run(&format!("read_{k}_{vers}_old_versions"),|n|{r.execute_sql(&q(n,k)).unwrap();}); } r.commit().unwrap(); }
 drop(db); let _=std::fs::remove_dir_all(&d); }
