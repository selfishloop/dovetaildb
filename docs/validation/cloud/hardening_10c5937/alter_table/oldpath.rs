use dovetail_db::{Database, DatabaseOptions};
fn main(){ let a:Vec<String>=std::env::args().collect(); let db=Database::open(format!("{}/o.dtdb",a[1]),DatabaseOptions::default()).unwrap();
 if a[2]=="make" { for q in ["CREATE TABLE t (id BIGINT PRIMARY KEY, d JSONB)","CREATE INDEX p ON t ((d->>'$.a'))","CREATE INDEX g ON t USING gin (d)"] {db.execute_sql(q).unwrap();}
  for i in 0..3000 { let v=match i%5 {0=>format!("{}",i%10),1=>format!("\"{}\"",i%10),2=>"1.5".into(),3=>"true".into(),_=>"{\"x\":1}".into()}; db.execute_sql(&format!("INSERT INTO t VALUES ({i}, '{{\"a\": {v}}}')")).unwrap(); } }
 for v in ["5","6","1.5","true","{\"x\":1}"] { let n=|db:&Database,q:String| match &db.execute_sql(&q).unwrap().rows[0][0] { dovetail_common::Value::Int64(n)=>*n, _=>-1 };
  let i=n(&db,format!("SELECT count(*) FROM t WHERE d->>'$.a' = '{v}'")); let f=n(&db,format!("SELECT count(*) FROM t WHERE (d->>'$.a') || '' = '{v}'")); println!("{} {v}: index {i} scan {f}", if i==f {"ok "} else {"BAD"}); }
 println!("{:?}", db.verify_integrity(false)); }
