use dovetail_common::Value; use dovetail_db::*; use std::sync::{Arc,atomic::{AtomicBool,Ordering::Relaxed}}; use std::time::{Duration,Instant};
fn main(){ for rows in [2000i64,20000,200000] { for readers in [0,2] {
 let d=std::env::temp_dir().join(format!("w_{}",std::process::id())); let _=std::fs::remove_dir_all(&d); std::fs::create_dir_all(&d).unwrap();
 { let db=Arc::new(Database::open(d.join("a"),DatabaseOptions{sync_mode:dovetail_wal::SyncMode::Normal,..Default::default()}).unwrap());
 db.execute_sql("CREATE TABLE t (id BIGINT PRIMARY KEY, g BIGINT, n BIGINT)").unwrap(); let t=db.table_id("t").unwrap();
 let all:Vec<_>=(0..rows).map(|i|(i,vec![Value::Int64(i),Value::Int64(i%2000),Value::Int64(0)])).collect(); db.insert_batch_i64(t,&all).unwrap();
  let stop=Arc::new(AtomicBool::new(false)); let s=Instant::now();
 let ws:Vec<_>=(0..2i64).map(|w|{let(db,stop)=(db.clone(),stop.clone());std::thread::spawn(move||{let mut n=0i64;let mut worst=0u128;while !stop.load(Relaxed){let id=(n*7%(rows/2))*2+w;let q=Instant::now();db.put_row_i64(t,id,&[Value::Int64(id),Value::Int64(id%2000),Value::Int64(n)]).unwrap();worst=worst.max(q.elapsed().as_micros());n+=1;}(n,worst)})}).collect();
 let rs:Vec<_>=(0..readers).map(|_|{let(db,stop)=(db.clone(),stop.clone());std::thread::spawn(move||{let mut n=0;while !stop.load(Relaxed){db.execute_sql("SELECT COUNT(*), SUM(g) FROM t WHERE n >= 0").unwrap();n+=1;}n})}).collect();
 std::thread::sleep(Duration::from_millis(1500)); stop.store(true,Relaxed); let sc:i64=rs.into_iter().map(|h|h.join().unwrap()).sum(); let w:Vec<_>=ws.into_iter().map(|h|h.join().unwrap()).collect(); let e=s.elapsed().as_secs_f64();
 println!("rows={rows:6} scanners={readers} writes/s={:7.0} scans/s={:6.0} worst_write_ms={:.1}",w.iter().map(|x|x.0).sum::<i64>() as f64/e,sc as f64/e,w.iter().map(|x|x.1).max().unwrap() as f64/1000.0); }
 let _=std::fs::remove_dir_all(&d); } } }
