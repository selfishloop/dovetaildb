#![cfg_attr(not(windows), allow(unused_imports, dead_code))]
use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::time::Instant;

use dovetail_common::{ColumnDef, DataType, Value};
use dovetail_db::{Database, DatabaseOptions};
use dovetail_wal::SyncMode;

#[cfg(windows)]
mod sqlite_ffi {
    use super::*;

    #[link(name = "kernel32")]
    extern "system" {
        fn LoadLibraryA(lpLibFileName: *const c_char) -> *mut c_void;
        fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *const c_void;
    }

    pub type Sqlite3 = c_void;
    pub type Sqlite3Stmt = c_void;
    pub const SQLITE_OK: c_int = 0;
    pub const SQLITE_ROW: c_int = 100;
    pub const SQLITE_DONE: c_int = 101;
    pub const SQLITE_STATIC: isize = 0;

    pub struct SqliteApi {
        pub open: unsafe extern "C" fn(*const c_char, *mut *mut Sqlite3) -> c_int,
        pub close: unsafe extern "C" fn(*mut Sqlite3) -> c_int,
        pub exec: unsafe extern "C" fn(
            *mut Sqlite3,
            *const c_char,
            *const c_void,
            *mut c_void,
            *mut *mut c_char,
        ) -> c_int,
        pub prepare_v2: unsafe extern "C" fn(
            *mut Sqlite3,
            *const c_char,
            c_int,
            *mut *mut Sqlite3Stmt,
            *mut *const c_char,
        ) -> c_int,
        pub bind_int64: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int, i64) -> c_int,
        pub bind_text: unsafe extern "C" fn(
            *mut Sqlite3Stmt,
            c_int,
            *const c_char,
            c_int,
            isize,
        ) -> c_int,
        pub step: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
        pub reset: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
        pub finalize: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
        pub column_int64: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> i64,
        pub errmsg: unsafe extern "C" fn(*mut Sqlite3) -> *const c_char,
        pub libversion: unsafe extern "C" fn() -> *const c_char,
    }

    impl SqliteApi {
        pub fn load(dll_path: &str) -> Option<Self> {
            let cpath = CString::new(dll_path).ok()?;
            unsafe {
                let h = LoadLibraryA(cpath.as_ptr());
                if h.is_null() {
                    return None;
                }
                macro_rules! sym {
                    ($name:literal) => {{
                        let cname = CString::new($name).unwrap();
                        let p = GetProcAddress(h, cname.as_ptr());
                        assert!(!p.is_null(), "Missing symbol {}", $name);
                        std::mem::transmute(p)
                    }};
                }
                let init: unsafe extern "C" fn() -> c_int = sym!("sqlite3_initialize");
                assert_eq!(init(), SQLITE_OK);
                Some(Self {
                    open: sym!("sqlite3_open"),
                    close: sym!("sqlite3_close"),
                    exec: sym!("sqlite3_exec"),
                    prepare_v2: sym!("sqlite3_prepare_v2"),
                    bind_int64: sym!("sqlite3_bind_int64"),
                    bind_text: sym!("sqlite3_bind_text"),
                    step: sym!("sqlite3_step"),
                    reset: sym!("sqlite3_reset"),
                    finalize: sym!("sqlite3_finalize"),
                    column_int64: sym!("sqlite3_column_int64"),
                    errmsg: sym!("sqlite3_errmsg"),
                    libversion: sym!("sqlite3_libversion"),
                })
            }
        }

        pub unsafe fn exec_sql(&self, db: *mut Sqlite3, sql: &str) {
            let csql = CString::new(sql).unwrap();
            let rc = (self.exec)(
                db,
                csql.as_ptr(),
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            );
            if rc != SQLITE_OK {
                let msg = CStr::from_ptr((self.errmsg)(db)).to_string_lossy();
                panic!("SQLite exec failed ({}): {} for SQL: {}", rc, msg, sql);
            }
        }
    }
}

fn cleanup(base: &PathBuf) {
    let _ = std::fs::remove_file(base);
    for suffix in [".dtwal", "-wal", "-shm"] {
        let mut s = base.as_os_str().to_os_string();
        s.push(suffix);
        let _ = std::fs::remove_file(PathBuf::from(s));
    }
}

fn main() {
    let n_users: i64 = 10_000;
    let n_products: i64 = 1_000;
    let n_orders: i64 = 50_000;

    let dt_path = std::env::temp_dir().join("bench_sql_join_dt.dtdb");
    let sq_path = std::env::temp_dir().join("bench_sql_join_sq.db");
    cleanup(&dt_path);
    cleanup(&sq_path);

    let regions = ["EU", "NA", "APAC", "MENA", "LATAM"];
    let tiers = [
        "bronze", "silver", "silver", "gold", "gold", "gold", "bronze", "silver", "bronze",
        "platinum",
    ];
    let categories = ["Electronics", "Books", "Home", "Sports", "Fashion"];
    let cities = ["Istanbul", "Ankara", "Izmir", "Berlin", "London", "Paris", "Tokyo", "NYC"];

    println!("===================================================================================");
    println!("  DovetailDB (Faz 4 & 5: SQL + Bloom HashJoin + GIN) vs Native C SQLite 3.49.1");
    println!("  Tables: {} users | {} products | {} orders (with JSONB) | 64 MiB Cache", n_users, n_products, n_orders);
    println!("===================================================================================\n");

    // Pre-generate datasets
    let mut users_data = Vec::with_capacity(n_users as usize);
    for i in 0..n_users {
        users_data.push((
            i,
            regions[(i as usize) % regions.len()],
            tiers[(i as usize) % tiers.len()],
        ));
    }
    let mut products_data = Vec::with_capacity(n_products as usize);
    for i in 0..n_products {
        products_data.push((
            i,
            categories[(i as usize) % categories.len()],
            ((i % 200) + 10) * 5,
        ));
    }
    let mut orders_data = Vec::with_capacity(n_orders as usize);
    for i in 0..n_orders {
        let uid = (i * 7919) % n_users;
        let pid = (i * 104729) % n_products;
        let qty = (i % 5) + 1;
        let amount = qty * products_data[pid as usize].2;
        let city = cities[(i as usize) % cities.len()];
        let vip = if i % 40 == 0 { r#","vip""# } else { "" };
        let json = format!(r#"{{"city":"{}","tags":["web"{}]}}"#, city, vip);
        orders_data.push((i, uid, pid, qty, amount, json));
    }

    // ---------------- Setup DovetailDB ----------------
    let db = Database::open(
        &dt_path,
        DatabaseOptions {
            buffer_pool_pages: 4096,
            sync_mode: SyncMode::Normal,
            wal_prealloc_bytes: 32 * 1024 * 1024,
            ..DatabaseOptions::default()
        },
    )
    .unwrap();

    let u_tid = db
        .create_table(
            "users",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("region", DataType::Text, false),
                ColumnDef::new("tier", DataType::Text, false),
            ],
            0,
        )
        .unwrap();
    let p_tid = db
        .create_table(
            "products",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("category", DataType::Text, false),
                ColumnDef::new("unit_price", DataType::Int64, false),
            ],
            0,
        )
        .unwrap();
    let o_tid = db
        .create_table(
            "orders",
            vec![
                ColumnDef::new("id", DataType::Int64, false),
                ColumnDef::new("user_id", DataType::Int64, false),
                ColumnDef::new("product_id", DataType::Int64, false),
                ColumnDef::new("qty", DataType::Int64, false),
                ColumnDef::new("amount", DataType::Int64, false),
                ColumnDef::new("doc", DataType::Jsonb, false),
            ],
            0,
        )
        .unwrap();

    let u_rows: Vec<(i64, Vec<Value>)> = users_data
        .iter()
        .map(|&(id, reg, tier)| {
            (
                id,
                vec![
                    Value::Int64(id),
                    Value::Text(reg.into()),
                    Value::Text(tier.into()),
                ],
            )
        })
        .collect();
    db.insert_batch_i64(u_tid, &u_rows).unwrap();

    let p_rows: Vec<(i64, Vec<Value>)> = products_data
        .iter()
        .map(|&(id, cat, price)| {
            (
                id,
                vec![
                    Value::Int64(id),
                    Value::Text(cat.into()),
                    Value::Int64(price),
                ],
            )
        })
        .collect();
    db.insert_batch_i64(p_tid, &p_rows).unwrap();

    let o_rows: Vec<(i64, Vec<Value>)> = orders_data
        .iter()
        .map(|(id, uid, pid, qty, amt, js)| {
            (
                *id,
                vec![
                    Value::Int64(*id),
                    Value::Int64(*uid),
                    Value::Int64(*pid),
                    Value::Int64(*qty),
                    Value::Int64(*amt),
                    db.parse_json(js).unwrap(),
                ],
            )
        })
        .collect();
    db.insert_batch_i64(o_tid, &o_rows).unwrap();
    db.execute_sql("CREATE INDEX idx_orders_gin ON orders USING GIN (doc)")
        .unwrap();

    // SQL Bench 1: 3-Table INNER JOIN + GROUP BY + ORDER BY
    let sql_3join = "SELECT u.region, p.category, COUNT(*) AS cnt, SUM(o.amount) AS revenue \
                     FROM orders o \
                     INNER JOIN users u ON o.user_id = u.id \
                     INNER JOIN products p ON o.product_id = p.id \
                     WHERE o.qty >= 3 \
                     GROUP BY u.region, p.category \
                     ORDER BY revenue DESC";
    let prep_3join = db.prepare(sql_3join).unwrap();
    let t0 = Instant::now();
    let res1 = db.execute_prepared(&prep_3join, &[]).unwrap();
    let dt_3join = t0.elapsed();
    let dt_b1_sum: i64 = res1
        .rows
        .iter()
        .map(|r| match r[3] {
            Value::Int64(v) => v,
            _ => 0,
        })
        .sum();

    // SQL Bench 2: Selective 2-Table INNER JOIN (Bloom Filter Pushdown: 10% platinum users)
    let sql_bloom = "SELECT u.region, COUNT(*) AS cnt, SUM(o.amount) AS rev \
                     FROM orders o \
                     INNER JOIN users u ON o.user_id = u.id \
                     WHERE u.tier = 'platinum' \
                     GROUP BY u.region \
                     ORDER BY rev DESC";
    let prep_bloom = db.prepare(sql_bloom).unwrap();
    let t0 = Instant::now();
    let res2 = db.execute_prepared(&prep_bloom, &[]).unwrap();
    let dt_bloom = t0.elapsed();
    let dt_b2_sum: i64 = res2
        .rows
        .iter()
        .map(|r| match r[2] {
            Value::Int64(v) => v,
            _ => 0,
        })
        .sum();

    // SQL Bench 3: Hybrid Relational + JSONB GIN JOIN!
    let sql_json_join = r#"SELECT u.region, COUNT(*) AS vip_orders, SUM(o.amount) AS vip_rev
                           FROM orders o
                           INNER JOIN users u ON o.user_id = u.id
                           WHERE o.doc @> '{"city":"Istanbul","tags":["vip"]}'
                           GROUP BY u.region
                           ORDER BY vip_rev DESC"#;
    let prep_jjoin = db.prepare(sql_json_join).unwrap();
    let t0 = Instant::now();
    let res3 = db.execute_prepared(&prep_jjoin, &[]).unwrap();
    let dt_jjoin = t0.elapsed();
    let dt_b3_sum: i64 = res3
        .rows
        .iter()
        .map(|r| match r[2] {
            Value::Int64(v) => v,
            _ => 0,
        })
        .sum();

    // SQL Bench 4: 10,000 Prepared SQL PK Point Lookups
    let prep_pk = db
        .prepare("SELECT id, region, tier FROM users WHERE id = $1")
        .unwrap();
    let t0 = Instant::now();
    let mut dt_pk_hits = 0usize;
    for i in 0..10_000i64 {
        let r = db.execute_prepared(&prep_pk, &[Value::Int64(i)]).unwrap();
        dt_pk_hits += r.rows.len();
    }
    let dt_pk = t0.elapsed();
    assert_eq!(dt_pk_hits, 10_000);
    drop(db);

    // ---------------- Setup & Run Native C SQLite 3.49.1 ----------------
    #[cfg(windows)]
    {
        let dll = r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll";
        if let Some(sq) = sqlite_ffi::SqliteApi::load(dll) {
            let ver = unsafe { CStr::from_ptr((sq.libversion)()).to_string_lossy().into_owned() };
            println!("Loaded native SQLite C library: v{}\n", ver);

            unsafe {
                let mut conn: *mut sqlite_ffi::Sqlite3 = std::ptr::null_mut();
                let cpath = CString::new(sq_path.to_str().unwrap()).unwrap();
                assert_eq!((sq.open)(cpath.as_ptr(), &mut conn), sqlite_ffi::SQLITE_OK);
                sq.exec_sql(conn, "PRAGMA journal_mode=WAL;");
                sq.exec_sql(conn, "PRAGMA synchronous=NORMAL;");
                sq.exec_sql(conn, "PRAGMA cache_size=-65536;");
                sq.exec_sql(conn, "CREATE TABLE users (id INTEGER PRIMARY KEY, region TEXT NOT NULL, tier TEXT NOT NULL);");
                sq.exec_sql(conn, "CREATE TABLE products (id INTEGER PRIMARY KEY, category TEXT NOT NULL, unit_price INTEGER NOT NULL);");
                sq.exec_sql(conn, "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL, product_id INTEGER NOT NULL, qty INTEGER NOT NULL, amount INTEGER NOT NULL, doc BLOB NOT NULL);");

                // Load users
                sq.exec_sql(conn, "BEGIN IMMEDIATE;");
                {
                    let sql = CString::new("INSERT INTO users VALUES (?1, ?2, ?3)").unwrap();
                    let mut st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                    assert_eq!((sq.prepare_v2)(conn, sql.as_ptr(), -1, &mut st, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                    for &(id, reg, tier) in &users_data {
                        (sq.bind_int64)(st, 1, id);
                        (sq.bind_text)(st, 2, reg.as_ptr() as *const c_char, reg.len() as c_int, sqlite_ffi::SQLITE_STATIC);
                        (sq.bind_text)(st, 3, tier.as_ptr() as *const c_char, tier.len() as c_int, sqlite_ffi::SQLITE_STATIC);
                        assert_eq!((sq.step)(st), sqlite_ffi::SQLITE_DONE);
                        (sq.reset)(st);
                    }
                    (sq.finalize)(st);
                }
                // Load products
                {
                    let sql = CString::new("INSERT INTO products VALUES (?1, ?2, ?3)").unwrap();
                    let mut st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                    assert_eq!((sq.prepare_v2)(conn, sql.as_ptr(), -1, &mut st, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                    for &(id, cat, price) in &products_data {
                        (sq.bind_int64)(st, 1, id);
                        (sq.bind_text)(st, 2, cat.as_ptr() as *const c_char, cat.len() as c_int, sqlite_ffi::SQLITE_STATIC);
                        (sq.bind_int64)(st, 3, price);
                        assert_eq!((sq.step)(st), sqlite_ffi::SQLITE_DONE);
                        (sq.reset)(st);
                    }
                    (sq.finalize)(st);
                }
                // Load orders (using SQLite native jsonb())
                {
                    let sql = CString::new("INSERT INTO orders VALUES (?1, ?2, ?3, ?4, ?5, jsonb(?6))").unwrap();
                    let mut st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                    assert_eq!((sq.prepare_v2)(conn, sql.as_ptr(), -1, &mut st, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                    for (id, uid, pid, qty, amt, js) in &orders_data {
                        (sq.bind_int64)(st, 1, *id);
                        (sq.bind_int64)(st, 2, *uid);
                        (sq.bind_int64)(st, 3, *pid);
                        (sq.bind_int64)(st, 4, *qty);
                        (sq.bind_int64)(st, 5, *amt);
                        (sq.bind_text)(st, 6, js.as_ptr() as *const c_char, js.len() as c_int, sqlite_ffi::SQLITE_STATIC);
                        assert_eq!((sq.step)(st), sqlite_ffi::SQLITE_DONE);
                        (sq.reset)(st);
                    }
                    (sq.finalize)(st);
                }
                sq.exec_sql(conn, "COMMIT;");

                // Helper to run & sum a SQLite query's column
                let run_sq_query = |sql: &str, sum_col: c_int| -> (std::time::Duration, usize, i64) {
                    let csql = CString::new(sql).unwrap();
                    let mut st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                    assert_eq!((sq.prepare_v2)(conn, csql.as_ptr(), -1, &mut st, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                    let t0 = Instant::now();
                    let mut cnt = 0usize;
                    let mut sum = 0i64;
                    while (sq.step)(st) == sqlite_ffi::SQLITE_ROW {
                        cnt += 1;
                        sum += (sq.column_int64)(st, sum_col);
                    }
                    let dur = t0.elapsed();
                    (sq.finalize)(st);
                    (dur, cnt, sum)
                };

                let (sq_3join, sq_r1, sq_b1_sum) = run_sq_query(sql_3join, 3);
                assert_eq!((res1.rows.len(), dt_b1_sum), (sq_r1, sq_b1_sum), "3-table JOIN totals MUST match!");

                let (sq_bloom, sq_r2, sq_b2_sum) = run_sq_query(sql_bloom, 2);
                assert_eq!((res2.rows.len(), dt_b2_sum), (sq_r2, sq_b2_sum), "Bloom JOIN totals MUST match!");

                let sq_json_join_sql = "SELECT u.region, COUNT(*) AS vip_orders, SUM(o.amount) AS vip_rev \
                                        FROM orders o \
                                        INNER JOIN users u ON o.user_id = u.id \
                                        WHERE o.doc ->> '$.city' = 'Istanbul' \
                                          AND EXISTS (SELECT 1 FROM json_each(o.doc, '$.tags') WHERE value = 'vip') \
                                        GROUP BY u.region \
                                        ORDER BY vip_rev DESC";
                let (sq_jjoin, sq_r3, sq_b3_sum) = run_sq_query(sq_json_join_sql, 2);
                assert_eq!((res3.rows.len(), dt_b3_sum), (sq_r3, sq_b3_sum), "Hybrid JSON JOIN totals MUST match!");

                // SQL Bench 4: 10K Prepared SQL PK Point Lookups
                let pk_sql = CString::new("SELECT id, region, tier FROM users WHERE id = ?1").unwrap();
                let mut pk_st: *mut sqlite_ffi::Sqlite3Stmt = std::ptr::null_mut();
                assert_eq!((sq.prepare_v2)(conn, pk_sql.as_ptr(), -1, &mut pk_st, std::ptr::null_mut()), sqlite_ffi::SQLITE_OK);
                let t0 = Instant::now();
                let mut sq_pk_hits = 0usize;
                for i in 0..10_000i64 {
                    (sq.bind_int64)(pk_st, 1, i);
                    if (sq.step)(pk_st) == sqlite_ffi::SQLITE_ROW {
                        sq_pk_hits += 1;
                    }
                    (sq.reset)(pk_st);
                }
                let sq_pk = t0.elapsed();
                (sq.finalize)(pk_st);
                assert_eq!(sq_pk_hits, 10_000);

                (sq.close)(conn);

                let speedup = |sq_d: std::time::Duration, dt_d: std::time::Duration| -> f64 {
                    sq_d.as_secs_f64() / dt_d.as_secs_f64()
                };

                println!(
                    "{:<48} | {:>11} | {:>11} | {:>9}",
                    "SQL Benchmark (Prepared SQL vs SQLite 3.49)", "DovetailDB", "SQLite WAL", "Speedup"
                );
                println!("{}", "-".repeat(88));
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "1. 3-Table INNER JOIN + GROUP BY + ORDER BY",
                    dt_3join.as_secs_f64() * 1e3,
                    sq_3join.as_secs_f64() * 1e3,
                    speedup(sq_3join, dt_3join)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "2. Selective 2-Table JOIN (Bloom Filter Push)",
                    dt_bloom.as_secs_f64() * 1e3,
                    sq_bloom.as_secs_f64() * 1e3,
                    speedup(sq_bloom, dt_bloom)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "3. Hybrid Relational + JSONB @> GIN JOIN",
                    dt_jjoin.as_secs_f64() * 1e3,
                    sq_jjoin.as_secs_f64() * 1e3,
                    speedup(sq_jjoin, dt_jjoin)
                );
                println!(
                    "{:<48} | {:>8.2} ms | {:>8.2} ms | {:>7.2}x",
                    "4. 10K Prepared SQL PK Point Lookups (WHERE id=)",
                    dt_pk.as_secs_f64() * 1e3,
                    sq_pk.as_secs_f64() * 1e3,
                    speedup(sq_pk, dt_pk)
                );
                println!("{}", "-".repeat(88));
                println!(
                    "Verified exact SQL equivalence: 3-Join rev={} | Bloom rev={} | JSON-GIN rev={}",
                    dt_b1_sum, dt_b2_sum, dt_b3_sum
                );
            }
        }
    }

    cleanup(&dt_path);
    cleanup(&sq_path);
}
