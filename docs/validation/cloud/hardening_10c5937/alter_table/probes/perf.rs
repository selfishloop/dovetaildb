use dovetail_common::Value; use dovetail_db::{Database, DatabaseOptions}; use dovetail_db::Connection;
use std::{sync::{Arc, atomic::{AtomicBool, Ordering::Relaxed}}, time::{Duration, Instant}};
fn main(){ let d=std::env::args().nth(1).unwrap(); let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
 let db=Arc::new(Database::open(format!("{d}/a.dtdb"),DatabaseOptions{sync_mode:dovetail_wal::SyncMode::Normal,..Default::default()}).unwrap());
 db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, v BIGINT)").unwrap(); let t=db.table_id("t").unwrap();
 let rows:Vec<(i64,Vec<Value>)>=(0..50000).map(|i|(i,vec![Value::Int64(i),Value::Int64(i)])).collect(); for (i,r) in &rows { db.insert_row_i64_strict(t,*i,r).unwrap(); }
 for th in [1usize,8]{ for w in ["get_raw","get_prep","insert"]{ let stop=Arc::new(AtomicBool::new(false)); let s=Instant::now();
  let hs:Vec<_>=(0..th).map(|k|{let(db,stop)=(db.clone(),stop.clone());std::thread::spawn(move||{ let mut c=Connection::new(db.clone()); let q=db.prepare("SELECT v FROM t WHERE id = $1").unwrap(); let mut n=0u64; let base=(1+k as i64)*1_000_000_000+(th as i64)*100_000_000;
   while !stop.load(Relaxed){ let id=((n*7919+k as u64*31)%50000) as i64; match w {"get_raw"=>{db.fast_get_i64_col(t,id,1).unwrap();},"get_prep"=>{c.execute_prepared(&q,&[Value::Int64(id)]).unwrap();},_=>{db.insert_row_i64_strict(t,base+n as i64,&[Value::Int64(base+n as i64),Value::Int64(1)]).unwrap();}} n+=1;} n})}).collect();
  std::thread::sleep(Duration::from_millis(1200)); stop.store(true,Relaxed); let n:u64=hs.into_iter().map(|h|h.join().unwrap()).sum(); println!("{w}_{th} {:.0}",n as f64/s.elapsed().as_secs_f64()); }}
 drop(db); let _=std::fs::remove_dir_all(&d); }
