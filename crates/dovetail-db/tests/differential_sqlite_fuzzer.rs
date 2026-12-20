//! Deterministic Seeded Differential SQL Fuzzer: DovetailDB vs SQLite.
//!
//! Runs identical randomized schemas, DML, transactions (`BEGIN`/`SAVEPOINT`/`ROLLBACK`/`COMMIT`),
//! constraint rejections (`UNIQUE`, `CHECK`, `FOREIGN KEY CASCADE`), and 250+ randomized analytical
//! SQL queries (`JOIN`, `LEFT JOIN`, `NULL`/`IN`/`NOT IN`, `CASE`, `GROUP BY`/`HAVING`, `ORDER BY`
//! `NULLS FIRST`/`LAST`, `DISTINCT`, `UNION`/`EXCEPT`/`INTERSECT`, `LIMIT`/`OFFSET`, Window funcs)
//! on BOTH DovetailDB and SQLite, asserting exact row-by-row & value-by-value equivalence!

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::path::PathBuf;
use std::sync::Arc;

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn LoadLibraryA(lpLibFileName: *const c_char) -> *mut c_void;
    fn GetProcAddress(hModule: *mut c_void, lpProcName: *const c_char) -> *const c_void;
}

#[cfg(unix)]
extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
}

type Sqlite3 = c_void;
type Sqlite3Stmt = c_void;
const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_INTEGER: c_int = 1;
const SQLITE_FLOAT: c_int = 2;
const SQLITE_TEXT: c_int = 3;
const SQLITE_NULL: c_int = 5;

struct SqApi {
    open: unsafe extern "C" fn(*const c_char, *mut *mut Sqlite3) -> c_int,
    close: unsafe extern "C" fn(*mut Sqlite3) -> c_int,
    exec: unsafe extern "C" fn(
        *mut Sqlite3,
        *const c_char,
        *const c_void,
        *mut c_void,
        *mut *mut c_char,
    ) -> c_int,
    prepare_v2: unsafe extern "C" fn(
        *mut Sqlite3,
        *const c_char,
        c_int,
        *mut *mut Sqlite3Stmt,
        *mut *const c_char,
    ) -> c_int,
    step: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    finalize: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    column_count: unsafe extern "C" fn(*mut Sqlite3Stmt) -> c_int,
    column_type: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> c_int,
    column_int64: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> i64,
    column_double: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> f64,
    column_text: unsafe extern "C" fn(*mut Sqlite3Stmt, c_int) -> *const u8,
    errmsg: unsafe extern "C" fn(*mut Sqlite3) -> *const c_char,
}

impl SqApi {
    fn load_default() -> Option<Self> {
        for var in ["SQLITE3_LIB", "SQLITE3_DLL"] {
            if let Ok(p) = std::env::var(var) {
                if let Some(api) = Self::load(&p) {
                    return Some(api);
                }
            }
        }
        #[cfg(windows)]
        let candidates = {
            let mut v: Vec<String> = Vec::new();
            if let Ok(la) = std::env::var("LOCALAPPDATA") {
                for py in ["Python314", "Python313", "Python312", "Python311"] {
                    v.push(format!(r"{}\Programs\Python\{}\DLLs\sqlite3.dll", la, py));
                }
            }
            v.extend([
                r"C:\Users\Serkan\AppData\Local\Programs\Python\Python312\DLLs\sqlite3.dll".into(),
                r"C:\Python313\DLLs\sqlite3.dll".into(),
                r"C:\Python312\DLLs\sqlite3.dll".into(),
                "sqlite3.dll".into(),
            ]);
            v
        };
        #[cfg(unix)]
        let candidates: Vec<String> = vec![
            "libsqlite3.so.0".into(),
            "libsqlite3.so".into(),
            "/usr/lib/x86_64-linux-gnu/libsqlite3.so.0".into(),
            "/usr/lib64/libsqlite3.so.0".into(),
            "libsqlite3.dylib".into(),
        ];
        for p in &candidates {
            if let Some(api) = Self::load(p) {
                return Some(api);
            }
        }
        None
    }

    fn load(path: &str) -> Option<Self> {
        unsafe {
            let cpath = CString::new(path).ok()?;
            #[cfg(windows)]
            let h = LoadLibraryA(cpath.as_ptr());
            #[cfg(unix)]
            let h = dlopen(cpath.as_ptr(), 2);
            if h.is_null() {
                return None;
            }
            macro_rules! sym {
                ($name:literal) => {{
                    let cn = CString::new($name).ok()?;
                    #[cfg(windows)]
                    let p = GetProcAddress(h, cn.as_ptr());
                    #[cfg(unix)]
                    let p = dlsym(h, cn.as_ptr()) as *const c_void;
                    if p.is_null() {
                        return None;
                    }
                    std::mem::transmute(p)
                }};
            }
            let init: unsafe extern "C" fn() -> c_int = sym!("sqlite3_initialize");
            if init() != SQLITE_OK {
                return None;
            }
            Some(Self {
                open: sym!("sqlite3_open"),
                close: sym!("sqlite3_close"),
                exec: sym!("sqlite3_exec"),
                prepare_v2: sym!("sqlite3_prepare_v2"),
                step: sym!("sqlite3_step"),
                finalize: sym!("sqlite3_finalize"),
                column_count: sym!("sqlite3_column_count"),
                column_type: sym!("sqlite3_column_type"),
                column_int64: sym!("sqlite3_column_int64"),
                column_double: sym!("sqlite3_column_double"),
                column_text: sym!("sqlite3_column_text"),
                errmsg: sym!("sqlite3_errmsg"),
            })
        }
    }

    unsafe fn exec_sql(&self, db: *mut Sqlite3, sql: &str) -> Result<(), String> {
        let csql = CString::new(sql).unwrap();
        let mut errmsg: *mut c_char = std::ptr::null_mut();
        let rc = (self.exec)(db, csql.as_ptr(), std::ptr::null(), std::ptr::null_mut(), &mut errmsg);
        if rc == SQLITE_OK {
            Ok(())
        } else {
            let msg = if !errmsg.is_null() {
                CStr::from_ptr(errmsg).to_string_lossy().into_owned()
            } else {
                CStr::from_ptr((self.errmsg)(db)).to_string_lossy().into_owned()
            };
            Err(msg)
        }
    }

    unsafe fn query_rows(&self, db: *mut Sqlite3, sql: &str) -> Result<Vec<Vec<NormVal>>, String> {
        let csql = CString::new(sql).unwrap();
        let mut stmt: *mut Sqlite3Stmt = std::ptr::null_mut();
        let rc = (self.prepare_v2)(db, csql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
        if rc != SQLITE_OK || stmt.is_null() {
            return Err(CStr::from_ptr((self.errmsg)(db)).to_string_lossy().into_owned());
        }
        let ncols = (self.column_count)(stmt);
        let mut rows = Vec::new();
        while (self.step)(stmt) == SQLITE_ROW {
            let mut row = Vec::with_capacity(ncols as usize);
            for c in 0..ncols {
                let val = match (self.column_type)(stmt, c) {
                    SQLITE_NULL => NormVal::Null,
                    SQLITE_INTEGER => NormVal::Int((self.column_int64)(stmt, c)),
                    SQLITE_FLOAT => NormVal::Float(((self.column_double)(stmt, c) * 1000.0).round() as i64),
                    SQLITE_TEXT => {
                        let p = (self.column_text)(stmt, c);
                        let s = if p.is_null() {
                            String::new()
                        } else {
                            CStr::from_ptr(p as *const c_char).to_string_lossy().into_owned()
                        };
                        NormVal::Text(s)
                    }
                    _ => NormVal::Null,
                };
                row.push(val);
            }
            rows.push(row);
        }
        (self.finalize)(stmt);
        Ok(rows)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum NormVal {
    Null,
    Int(i64),
    Float(i64), // scaled x1000 for stable cross-engine float comparison
    Text(String),
}

fn norm_dt(v: &Value) -> NormVal {
    match v {
        Value::Null => NormVal::Null,
        Value::Bool(b) => NormVal::Int(if *b { 1 } else { 0 }),
        Value::Int64(n) => NormVal::Int(*n),
        Value::Float64(f) => NormVal::Float((*f * 1000.0).round() as i64),
        Value::Text(s) => NormVal::Text(s.clone()),
        other => NormVal::Text(format!("{:?}", other)),
    }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn range(&mut self, bound: usize) -> usize {
        (self.next() as usize) % bound
    }
    fn opt_i64(&mut self, lo: i64, hi: i64, null_pct: usize) -> String {
        if self.range(100) < null_pct {
            "NULL".into()
        } else {
            let span = (hi - lo + 1) as u64;
            format!("{}", lo + (self.next() % span) as i64)
        }
    }
}

fn temp_db(tag: &str) -> PathBuf {
    let p = std::env::temp_dir().join(format!("dt_diff_fuzz_{}_{}.dtdb", tag, std::process::id()));
    for suf in ["", ".dtwal", ".dtdwb", ".dtspill", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", p.display(), suf));
    }
    p
}

fn cleanup(p: &PathBuf) {
    for suf in ["", ".dtwal", ".dtdwb", ".dtspill", ".lock"] {
        let _ = std::fs::remove_file(format!("{}{}", p.display(), suf));
    }
}

#[test]
fn differential_sql_fuzzer_matches_sqlite_across_250_queries_and_txns() {
    let Some(sq) = SqApi::load_default() else {
        eprintln!("SKIP differential_sql_fuzzer: sqlite3 shared library not found");
        return;
    };

    let dt_path = temp_db("main");
    let db = Arc::new(Database::open(&dt_path, DatabaseOptions::default()).unwrap());
    let mut dt = Connection::new(db.clone());

    unsafe {
        let mem = CString::new(":memory:").unwrap();
        let mut sqdb: *mut Sqlite3 = std::ptr::null_mut();
        assert_eq!((sq.open)(mem.as_ptr(), &mut sqdb), SQLITE_OK);
        sq.exec_sql(sqdb, "PRAGMA foreign_keys = ON;").unwrap();

        let exec_both = |dt: &mut Connection, sql: &str, expect_same_ok: bool| {
            let r_dt = dt.execute_sql(sql);
            let r_sq = sq.exec_sql(sqdb, sql);
            if expect_same_ok {
                assert_eq!(
                    r_dt.is_ok(),
                    r_sq.is_ok(),
                    "DML status mismatch!\nSQL: {}\nDT: {:?}\nSQ: {:?}",
                    sql,
                    r_dt,
                    r_sq
                );
            }
        };

        // 1. Setup multi-table schema with PK, UNIQUE, CHECK, FK ON DELETE CASCADE, Secondary Indexes
        let ddl = [
            "CREATE TABLE depts (id INTEGER PRIMARY KEY, code TEXT UNIQUE NOT NULL, budget INTEGER CHECK (budget IS NULL OR budget >= 0))",
            "CREATE TABLE emps (id INTEGER PRIMARY KEY, dept_id INTEGER REFERENCES depts(id) ON DELETE CASCADE, grp INTEGER, salary INTEGER, tag TEXT)",
            "CREATE INDEX idx_emps_dept ON emps(dept_id)",
            "CREATE INDEX idx_emps_grp ON emps(grp)",
        ];
        for s in ddl {
            exec_both(&mut dt, s, true);
        }

        let mut rng = Rng(0xD1FF_F022_2026_1220);
        let tags = ["'alpha'", "'beta'", "'gamma'", "'delta'", "NULL"];

        // 2. Seed initial data with NULLs, edge values, duplicates across non-unique cols
        for d in 1..=12i64 {
            let bud = if d % 4 == 0 { "NULL".into() } else { format!("{}", d * 1000) };
            let sql = format!("INSERT INTO depts VALUES ({}, 'D{:02}', {})", d, d, bud);
            exec_both(&mut dt, &sql, true);
        }
        for e in 1..=120i64 {
            let dept = if e % 10 == 0 { "NULL".into() } else { format!("{}", 1 + (rng.range(12) as i64)) };
            let grp = rng.opt_i64(1, 6, 20);
            let sal = rng.opt_i64(-50, 500, 15);
            let tag = tags[rng.range(tags.len())];
            let sql = format!("INSERT INTO emps VALUES ({}, {}, {}, {}, {})", e, dept, grp, sal, tag);
            exec_both(&mut dt, &sql, true);
        }

        // 3. Randomized DML + Transaction + SAVEPOINT + Constraint Violation Chaos (60 ops)
        let mut next_emp_id = 200i64;
        for step in 0..60 {
            match step % 6 {
                0 => {
                    // Explicit transaction with SAVEPOINT -> mutate -> ROLLBACK TO SAVEPOINT -> COMMIT
                    exec_both(&mut dt, "BEGIN", true);
                    let id1 = next_emp_id;
                    next_emp_id += 1;
                    let id2 = next_emp_id;
                    next_emp_id += 1;
                    let s1 = format!("INSERT INTO emps VALUES ({}, 1, 2, 333, 'alpha')", id1);
                    exec_both(&mut dt, &s1, true);
                    exec_both(&mut dt, "SAVEPOINT sp1", true);
                    let s2 = format!("INSERT INTO emps VALUES ({}, 2, 3, 444, 'beta')", id2);
                    exec_both(&mut dt, &s2, true);
                    let u1 = format!("UPDATE emps SET salary = 999 WHERE id = {}", id1);
                    exec_both(&mut dt, &u1, true);
                    exec_both(&mut dt, "ROLLBACK TO SAVEPOINT sp1", true);
                    exec_both(&mut dt, "RELEASE SAVEPOINT sp1", true);
                    exec_both(&mut dt, "COMMIT", true);
                }
                1 => {
                    // Full transaction ROLLBACK
                    exec_both(&mut dt, "BEGIN", true);
                    let target = 1 + (rng.range(100) as i64);
                    exec_both(&mut dt, &format!("UPDATE emps SET salary = -9999 WHERE id = {}", target), true);
                    exec_both(&mut dt, &format!("DELETE FROM emps WHERE id = {}", target + 1), true);
                    exec_both(&mut dt, "ROLLBACK", true);
                }
                2 => {
                    // Constraint violations (must BOTH reject identically!)
                    exec_both(&mut dt, "INSERT INTO depts VALUES (999, 'D01', 100)", true); // UNIQUE
                    exec_both(&mut dt, "INSERT INTO depts VALUES (998, 'D998', -50)", true); // CHECK
                    exec_both(&mut dt, "INSERT INTO emps VALUES (9999, 9999, 1, 100, 'alpha')", true); // FK
                }
                3 => {
                    // Random UPDATE with NULL transitions
                    let target = 1 + (rng.range(120) as i64);
                    let sal = rng.opt_i64(-20, 600, 25);
                    let grp = rng.opt_i64(1, 6, 20);
                    let sql = format!("UPDATE emps SET salary = {}, grp = {} WHERE id = {}", sal, grp, target);
                    exec_both(&mut dt, &sql, true);
                }
                4 => {
                    // Random DELETE of a single employee
                    let target = 100 + (rng.range(20) as i64);
                    exec_both(&mut dt, &format!("DELETE FROM emps WHERE id = {}", target), true);
                }
                _ => {
                    // Cascade delete of one high department once
                    if step == 35 {
                        exec_both(&mut dt, "DELETE FROM depts WHERE id = 12", true);
                    }
                }
            }
        }

        // 4. Run 250+ randomized complex SELECT queries and assert EXACT row/value parity!
        let mut checked_queries = 0usize;
        let assert_same_query = |dt: &mut Connection, sql: &str, ordered: bool, count: &mut usize| {
            let dt_res = dt.execute_sql(sql).unwrap_or_else(|e| {
                panic!("DovetailDB failed on valid SQL:\n  {}\n  err: {}", sql, e)
            });
            let mut dt_rows: Vec<Vec<NormVal>> = dt_res
                .rows
                .iter()
                .map(|r| r.iter().map(norm_dt).collect())
                .collect();
            let mut sq_rows = sq.query_rows(sqdb, sql).unwrap_or_else(|e| {
                panic!("SQLite failed on SQL:\n  {}\n  err: {}", sql, e)
            });
            if !ordered {
                dt_rows.sort();
                sq_rows.sort();
            }
            assert_eq!(
                dt_rows, sq_rows,
                "DIFFERENTIAL MISMATCH!\nSQL: {}\nDT ({} rows): {:?}\nSQ ({} rows): {:?}",
                sql,
                dt_rows.len(),
                &dt_rows[..dt_rows.len().min(5)],
                sq_rows.len(),
                &sq_rows[..sq_rows.len().min(5)]
            );
            *count += 1;
        };

        let preds = [
            "e.salary IS NULL",
            "e.salary IS NOT NULL AND e.salary >= 100",
            "e.grp IN (1, 3, 5)",
            "e.grp NOT IN (2, 4)",
            "e.grp NOT IN (2, NULL)",
            "e.tag IS NOT NULL AND e.tag LIKE 'a%'",
            "e.salary BETWEEN 50 AND 300",
            "COALESCE(e.salary, 0) > 150",
            "e.dept_id IS NULL OR e.dept_id <= 5",
        ];

        // 4a. 60 randomized filtered SELECT + ORDER BY NULLS FIRST/LAST + LIMIT/OFFSET
        for i in 0..60 {
            let p1 = preds[rng.range(preds.len())];
            let p2 = preds[rng.range(preds.len())];
            let comb = if i % 2 == 0 { "AND" } else { "OR" };
            let dir = if i % 2 == 0 { "ASC" } else { "DESC" };
            let nulls = if i % 3 == 0 { "NULLS FIRST" } else { "NULLS LAST" };
            let lim = 5 + rng.range(25);
            let off = rng.range(10);
            let sql = format!(
                "SELECT e.id, e.grp, e.salary, e.tag FROM emps e WHERE ({}) {} ({}) ORDER BY e.salary {} {}, e.id ASC LIMIT {} OFFSET {}",
                p1, comb, p2, dir, nulls, lim, off
            );
            assert_same_query(&mut dt, &sql, true, &mut checked_queries);
        }

        // 4b. 50 randomized INNER JOIN & LEFT JOIN queries
        for i in 0..50 {
            let jtype = if i % 2 == 0 { "INNER JOIN" } else { "LEFT JOIN" };
            let p = preds[rng.range(preds.len())];
            let sql = format!(
                "SELECT e.id, d.code, COALESCE(e.salary, -1), CASE WHEN d.budget IS NULL THEN 0 ELSE 1 END \
                 FROM emps e {} depts d ON e.dept_id = d.id \
                 WHERE {} ORDER BY e.id ASC",
                jtype, p
            );
            assert_same_query(&mut dt, &sql, true, &mut checked_queries);
        }

        // 4c. 50 randomized GROUP BY + HAVING + aggregates + NULLS FIRST/LAST
        for i in 0..50 {
            let p = preds[rng.range(preds.len())];
            let grp_col = match i % 3 {
                0 => "e.grp",
                1 => "e.tag",
                _ => "e.dept_id",
            };
            let min_cnt = 1 + (rng.range(4) as i64);
            let nulls = if i % 2 == 0 { "NULLS FIRST" } else { "NULLS LAST" };
            let sql = format!(
                "SELECT {g}, COUNT(*), COUNT(e.salary), SUM(e.salary), MIN(e.salary), MAX(e.salary) \
                 FROM emps e WHERE {p} GROUP BY {g} HAVING COUNT(*) >= {mc} \
                 ORDER BY {g} ASC {n}",
                g = grp_col,
                p = p,
                mc = min_cnt,
                n = nulls
            );
            assert_same_query(&mut dt, &sql, true, &mut checked_queries);
        }

        // 4d. 40 randomized DISTINCT + Set Operations (UNION / UNION ALL / INTERSECT / EXCEPT)
        for i in 0..40 {
            let op = match i % 4 {
                0 => "UNION",
                1 => "UNION ALL",
                2 => "INTERSECT",
                _ => "EXCEPT",
            };
            let g1 = 1 + (rng.range(4) as i64);
            let g2 = 2 + (rng.range(4) as i64);
            let sql = format!(
                "SELECT id FROM emps WHERE grp = {} {} SELECT id FROM emps WHERE salary > {}",
                g1,
                op,
                g2 * 60
            );
            assert_same_query(&mut dt, &sql, false, &mut checked_queries);
        }

        // 4e. 30 randomized Window Functions (ROW_NUMBER, RANK, running SUM)
        for i in 0..30 {
            let p = preds[rng.range(preds.len())];
            let sql = if i % 2 == 0 {
                format!(
                    "SELECT id, grp, salary, ROW_NUMBER() OVER (PARTITION BY grp ORDER BY salary DESC, id ASC) AS rn \
                     FROM emps e WHERE {} ORDER BY id ASC",
                    p
                )
            } else {
                format!(
                    "SELECT id, grp, SUM(COALESCE(salary, 0)) OVER (PARTITION BY grp) AS gsum \
                     FROM emps e WHERE {} ORDER BY id ASC",
                    p
                )
            };
            assert_same_query(&mut dt, &sql, true, &mut checked_queries);
        }

        // 4f. 25 randomized Subqueries & Correlated/IN checks
        for i in 0..25 {
            let thresh = 2000 + (rng.range(8) as i64) * 1000;
            let sql = if i % 2 == 0 {
                format!(
                    "SELECT id, dept_id FROM emps WHERE dept_id IN (SELECT id FROM depts WHERE budget >= {}) ORDER BY id ASC",
                    thresh
                )
            } else {
                format!(
                    "SELECT id, code FROM depts d WHERE EXISTS (SELECT 1 FROM emps e WHERE e.dept_id = d.id AND e.salary > {}) ORDER BY id ASC",
                    (i as i64) * 15
                )
            };
            assert_same_query(&mut dt, &sql, true, &mut checked_queries);
        }

        assert!(checked_queries >= 250, "expected >= 250 differential queries");
        assert_eq!(db.verify_integrity(false), vec!["ok".to_string()]);
        (sq.close)(sqdb);
    }

    drop(dt);
    drop(db);
    cleanup(&dt_path);
}
