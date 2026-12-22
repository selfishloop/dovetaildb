// First index query after old versions piled up, memory, ALTER TABLE next to an open snapshot. args: dir
use dovetail_db::{Connection, Database, DatabaseOptions}; use std::sync::Arc; use std::time::Instant;
fn main(){ let d=std::env::args().nth(1).unwrap(); let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
 let db=Arc::new(Database::open(format!("{d}/a.dtdb"),DatabaseOptions{sync_mode:dovetail_wal::SyncMode::Normal,..Default::default()}).unwrap());
 db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, s TEXT, d JSONB)").unwrap();
 let mut w=Connection::new(db.clone()); w.begin().unwrap();
 for i in 0..100000i64 { w.execute_sql(&format!("INSERT INTO t VALUES ({i},{i},'some text for row grp{i}','{{\"g\": \"{i}\"}}')")).unwrap(); } w.commit().unwrap();
 for s in ["CREATE INDEX ib ON t (g)","CREATE INDEX ig ON t USING gin (d)","CREATE INDEX ix ON t USING fts (s)","CREATE INDEX ip ON t ((d->>'$.g'))"] { db.execute_sql(s).unwrap(); }
 let mut done=0; for n in [1000i64,10000,100000] { let mut r=Connection::new(db.clone()); r.begin().unwrap(); r.execute_sql("SELECT id FROM t WHERE id = 0").unwrap();
  w.begin().unwrap(); for i in 0..n { w.execute_sql(&format!("UPDATE t SET g = g + 1000000 WHERE id = {i}")).unwrap(); } w.commit().unwrap(); done+=1;
  for (k,q) in [("btree","SELECT id FROM t WHERE g = 777777777"),("gin","SELECT id FROM t WHERE d @> '{\"g\": \"77\"}'"),("fts","SELECT id FROM t WHERE s @@ 'grp77'")] { let mut v=vec![]; for _ in 0..3 { let t=Instant::now(); r.execute_sql(q).unwrap(); v.push(format!("{:.3}ms",t.elapsed().as_secs_f64()*1e3)); } println!("{n} versions {k}: first/2nd/3rd {}", v.join(" ")); }
  r.commit().unwrap(); } let _=done;
 // numeric JSON value through the text path index vs a scan
 db.execute_sql("INSERT INTO t VALUES (900001, 1, 'x', '{\"g\": 5550001}')").unwrap();
 println!("numeric json: index={} scan={}", db.execute_sql("SELECT id FROM t WHERE d->>'$.g' = '5550001'").unwrap().rows.len(), db.execute_sql("SELECT id FROM t WHERE (d->>'$.g') || '' = '5550001'").unwrap().rows.len());
 let mut r=Connection::new(db.clone()); r.begin().unwrap(); println!("before alter {:?}", r.execute_sql("SELECT id FROM t WHERE s @@ 'grp7'").map(|x|x.rows));
 db.execute_sql("UPDATE t SET s = 'gone' WHERE id = 7").unwrap(); println!("alter add: {:?}", db.execute_sql("ALTER TABLE t ADD COLUMN z BIGINT").map(|_|()).map_err(|e|e.to_string()));
 for q in ["SELECT id FROM t WHERE s @@ 'grp7'","SELECT id FROM t WHERE s || '' = 'some text for row grp7'"] { println!("after alter {:?}", r.execute_sql(q).map(|x|x.rows).map_err(|e|e.to_string())); }
 println!("other conn {:?}", db.execute_sql("SELECT id FROM t WHERE s @@ 'gone'").map(|x|x.rows).map_err(|e|e.to_string()));
 drop(r); drop(w); drop(db); let _=std::fs::remove_dir_all(&d); }
