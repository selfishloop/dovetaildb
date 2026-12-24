//! The same SQL in DovetailDB and in SQLite, both inside the process, with prepared statements and
//! every commit on disk. The answers are compared too.
//!
//! `cargo run --release --example compare_sqlite -- <directory> [rows]`

#[path = "../bench_harness/platform.rs"]
#[allow(dead_code)]
mod platform;
#[path = "../bench_harness/sqlite_ffi.rs"]
#[allow(dead_code)]
mod sqlite_ffi;

use std::ffi::{c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dovetail_common::{Result, SqlType, Value};
use dovetail_db::{Args, Connection, Database, DatabaseOptions, PreparedStatement, Sink};
use dovetail_query::cast::Names;
use sqlite_ffi::{SqliteApi, SQLITE_DONE, SQLITE_ROW, SQLITE_TRANSIENT};

/// Page cache of both.
const CACHE_MB: usize = 64;

#[derive(Clone, Copy)]
enum Param<'a> {
    Int(i64),
    Text(&'a str),
}

/// A hash of all values as text, and how many rows there were.
struct Answer {
    hash: u64,
    rows: u64,
}

impl Answer {
    fn new() -> Answer {
        Answer { hash: 0xcbf2_9ce4_8422_2325, rows: 0 }
    }

    fn add(&mut self, bytes: &[u8]) {
        for b in bytes.iter().chain(b"|") {
            self.hash = (self.hash ^ *b as u64).wrapping_mul(0x100_0000_01b3);
        }
    }

    fn end_row(&mut self) {
        self.rows += 1;
        self.add(b"\n");
    }
}

trait Session {
    fn batch(&mut self, sql: &str);
    /// The number of a statement for `run`.
    fn prepare(&mut self, sql: &str) -> usize;
    fn run(&mut self, statement: usize, params: &[Param], answer: &mut Answer);

    fn ask(&mut self, sql: &str) -> Answer {
        let statement = self.prepare(sql);
        let mut answer = Answer::new();
        self.run(statement, &[], &mut answer);
        answer
    }
}

trait Engine: Sync {
    fn session(&self) -> Box<dyn Session + '_>;
}

struct Dovetail(Arc<Database>);
struct DovetailSession(Connection, Vec<PreparedStatement>);

impl Sink for Answer {
    fn start(&mut self, _: &[(String, SqlType)]) -> Result<()> {
        Ok(())
    }

    fn row(&mut self, row: &mut Vec<Value>, _: &dyn Names) -> Result<bool> {
        use std::io::Write;
        let mut text = [0u8; 32];
        for value in row.iter() {
            match value {
                Value::Text(s) => self.add(s.as_bytes()),
                Value::Null => self.add(b""),
                other => {
                    let mut left = &mut text[..];
                    match other {
                        Value::Int64(n) => write!(left, "{n}").unwrap(),
                        Value::Float64(x) => write!(left, "{x:?}").unwrap(),
                        Value::Decimal(d) => write!(left, "{d}").unwrap(),
                        other => panic!("no text for {other:?}"),
                    }
                    let len = 32 - left.len();
                    self.add(&text[..len]);
                }
            }
        }
        self.end_row();
        Ok(true)
    }
}

impl Engine for Dovetail {
    fn session(&self) -> Box<dyn Session + '_> {
        Box::new(DovetailSession(Connection::new(self.0.clone()), vec![]))
    }
}

impl Session for DovetailSession {
    fn batch(&mut self, sql: &str) {
        self.0.execute_sql_batch(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }

    fn prepare(&mut self, sql: &str) -> usize {
        self.1.push(self.0.prepare(sql).unwrap_or_else(|e| panic!("{sql}: {e}")));
        self.1.len() - 1
    }

    fn run(&mut self, statement: usize, params: &[Param], answer: &mut Answer) {
        let value = |p: &Param| match p {
            Param::Int(n) => Value::Int64(*n),
            Param::Text(s) => Value::Text((*s).to_owned()),
        };
        let values: Vec<Value> = params.iter().map(value).collect();
        self.0.run(&self.1[statement], Args::Values(&values), answer).unwrap();
    }
}

struct Sqlite<'a> {
    api: &'a SqliteApi,
    path: PathBuf,
}

struct SqliteSession<'a> {
    api: &'a SqliteApi,
    db: *mut c_void,
    statements: Vec<*mut c_void>,
}

impl Engine for Sqlite<'_> {
    fn session(&self) -> Box<dyn Session + '_> {
        // SAFETY: The path is valid, and the connection is used by one thread only.
        let db = unsafe { self.api.open_wal(self.path.to_str().unwrap(), true, CACHE_MB as i64 * 1024, 1000) };
        unsafe { self.api.exec_sql(db, "PRAGMA case_sensitive_like=ON") };
        Box::new(SqliteSession { api: self.api, db, statements: vec![] })
    }
}

impl Session for SqliteSession<'_> {
    fn batch(&mut self, sql: &str) {
        // SAFETY: The connection is open.
        unsafe { self.api.exec_sql(self.db, sql) }
    }

    fn prepare(&mut self, sql: &str) -> usize {
        // SQLite gives `$1` a number by where it stands, but takes the number of `?1`.
        // SAFETY: The connection is open.
        self.statements.push(unsafe { self.api.prepare(self.db, &sql.replace('$', "?")) });
        self.statements.len() - 1
    }

    fn run(&mut self, statement: usize, params: &[Param], answer: &mut Answer) {
        let (api, stmt) = (self.api, self.statements[statement]);
        // SAFETY: The statement belongs to this connection, and its texts are read before the next step.
        unsafe {
            for (i, param) in params.iter().enumerate() {
                match param {
                    Param::Int(n) => (api.bind_int64)(stmt, i as c_int + 1, *n),
                    Param::Text(s) => (api.bind_text)(stmt, i as c_int + 1, s.as_ptr().cast(), s.len() as c_int, SQLITE_TRANSIENT),
                };
            }
            loop {
                match (api.step)(stmt) {
                    SQLITE_ROW => {
                        for column in 0..(api.column_count)(stmt) {
                            let text = (api.column_text)(stmt, column);
                            let len = (api.column_bytes)(stmt, column) as usize;
                            answer.add(if text.is_null() { b"" } else { std::slice::from_raw_parts(text, len) });
                        }
                        answer.end_row();
                    }
                    SQLITE_DONE => break,
                    code => panic!("SQLite: {code} {}", std::ffi::CStr::from_ptr((api.errmsg)(self.db)).to_string_lossy()),
                }
            }
            (api.reset)(stmt);
        }
    }
}

impl Drop for SqliteSession<'_> {
    fn drop(&mut self) {
        // SAFETY: Nobody uses them after this.
        unsafe {
            self.statements.iter().for_each(|s| drop((self.api.finalize)(*s)));
            (self.api.close)(self.db);
        }
    }
}

/// The same numbers for both engines.
struct Random(u64);

impl Random {
    fn below(&mut self, n: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as i64
    }
}

fn report(name: &str, value: f64, unit: &str, answer: Option<&Answer>) {
    let answer = answer.map_or("-".to_owned(), |a| format!("{:016x}/{}", a.hash, a.rows));
    println!("RESULT {name} {value:.3} {unit} {answer}");
}

const QUERIES: [(&str, &str); 14] = [
    ("count_sum", "SELECT count(*), sum(qty) FROM li"),
    ("filter", "SELECT count(*) FROM li WHERE qty = 3 AND price > 100"),
    ("group", "SELECT tag, count(*), sum(qty) FROM li GROUP BY tag ORDER BY tag"),
    ("group_many", "SELECT count(*) FROM (SELECT o, sum(qty) FROM li GROUP BY o) s"),
    ("topk", "SELECT id, price FROM li ORDER BY price DESC, id LIMIT 10"),
    ("order_pk_limit", "SELECT id, tag FROM li ORDER BY id LIMIT 10"),
    ("order_pk_desc", "SELECT id, tag FROM li ORDER BY id DESC LIMIT 10"),
    ("join2", "SELECT count(*), sum(li.qty) FROM li JOIN o ON li.o = o.id WHERE o.amount < 100"),
    ("join3", "SELECT cu.city, sum(li.qty) FROM li JOIN o ON li.o = o.id JOIN cu ON o.cu = cu.id GROUP BY cu.city ORDER BY cu.city"),
    ("distinct", "SELECT count(DISTINCT o) FROM li"),
    ("window", "SELECT max(r) FROM (SELECT row_number() OVER (PARTITION BY cu ORDER BY amount, id) r FROM o) s"),
    ("like", "SELECT count(*) FROM li WHERE tag LIKE '%g7%'"),
    ("exists", "SELECT count(*) FROM cu WHERE EXISTS (SELECT 1 FROM o WHERE o.cu = cu.id AND o.amount > 990)"),
    ("read_all", "SELECT id, qty, price, tag FROM li WHERE id <= 200000 ORDER BY id"),
];

/// Threads that do `work` with a session of their own for some time. Gives the calls per second.
fn together(engine: &dyn Engine, works: &[(usize, &(dyn Fn(&mut dyn Session, &mut Random, &AtomicBool) -> u64 + Sync))]) -> Vec<f64> {
    const TIME: Duration = Duration::from_secs(3);
    let stop = AtomicBool::new(false);
    let counts: Vec<AtomicU64> = works.iter().map(|_| AtomicU64::new(0)).collect();
    std::thread::scope(|scope| {
        for (n, (threads, work)) in works.iter().enumerate() {
            for t in 0..*threads {
                let (stop, count) = (&stop, &counts[n]);
                scope.spawn(move || {
                    let mut session = engine.session();
                    count.fetch_add(work(&mut *session, &mut Random(77 + (n * 100 + t) as u64), stop), Ordering::Relaxed);
                });
            }
        }
        std::thread::sleep(TIME);
        stop.store(true, Ordering::Relaxed);
    });
    counts.iter().map(|c| c.load(Ordering::Relaxed) as f64 / TIME.as_secs_f64()).collect()
}

fn run_all(engine: &dyn Engine, rows: i64) {
    let mut session = engine.session();
    let s = &mut *session;
    let time = Instant::now();
    s.batch(
        "CREATE TABLE cu(id INTEGER PRIMARY KEY, name text, city text);
         CREATE TABLE o(id INTEGER PRIMARY KEY, cu bigint, amount bigint, note text);
         CREATE TABLE li(id INTEGER PRIMARY KEY, o bigint, qty bigint, price double precision, tag text);
         CREATE TABLE w(id INTEGER PRIMARY KEY, v bigint, t text);",
    );
    let mut nothing = Answer::new();
    let (cus, os) = (rows / 100, rows / 10);
    s.batch("BEGIN");
    let insert = s.prepare("INSERT INTO cu VALUES ($1, $2, $3)");
    for i in 1..=cus {
        s.run(insert, &[Param::Int(i), Param::Text(&format!("cust{i}")), Param::Text(&format!("city{}", i % 50))], &mut nothing);
    }
    let insert = s.prepare("INSERT INTO o VALUES ($1, $2, $3, $4)");
    for i in 1..=os {
        s.run(insert, &[Param::Int(i), Param::Int(i % cus + 1), Param::Int(i * 7 % 1000), Param::Text(&format!("note {i}"))], &mut nothing);
    }
    let insert = s.prepare("INSERT INTO li VALUES ($1, $2, $3, $4 * 0.5, $5)");
    for i in 1..=rows {
        let values = [Param::Int(i), Param::Int(i % os + 1), Param::Int(i % 17), Param::Int(i % 1000), Param::Text(&format!("tag{}", i % 100))];
        s.run(insert, &values, &mut nothing);
    }
    let insert = s.prepare("INSERT INTO w VALUES ($1, 0, $2)");
    for i in 1..=os {
        s.run(insert, &[Param::Int(i), Param::Text(&format!("some text {i}"))], &mut nothing);
    }
    s.batch("COMMIT");
    report("load", time.elapsed().as_secs_f64() * 1e3, "ms", None);
    let time = Instant::now();
    s.batch("CREATE INDEX o_cu ON o(cu)");
    report("create_index", time.elapsed().as_secs_f64() * 1e3, "ms", None);
    s.batch("ANALYZE");

    for (name, sql) in QUERIES {
        let statement = s.prepare(sql);
        let mut times = vec![];
        let mut last = Answer::new();
        for _ in 0..5 {
            let time = Instant::now();
            last = Answer::new();
            s.run(statement, &[], &mut last);
            times.push(time.elapsed().as_secs_f64() * 1e3);
        }
        report(name, platform::median_f64(times), "ms", Some(&last));
    }

    // One connection.
    let mut random = Random(4711);
    let mut many = |s: &mut dyn Session, name: &str, sql: &str, count: i64, params: &mut dyn FnMut(&mut Random, i64) -> Vec<i64>| {
        let statement = s.prepare(sql);
        let mut answer = Answer::new();
        let time = Instant::now();
        for i in 0..count {
            let params: Vec<Param> = params(&mut random, i).into_iter().map(Param::Int).collect();
            s.run(statement, &params, &mut answer);
        }
        report(name, count as f64 / time.elapsed().as_secs_f64(), "/s", Some(&answer));
    };
    many(s, "read_by_id", "SELECT id, cu, amount, note FROM o WHERE id = $1", 200_000, &mut |r, _| vec![r.below(os) + 1]);
    many(s, "read_by_index", "SELECT count(*), sum(amount) FROM o WHERE cu = $1", 50_000, &mut |r, _| vec![r.below(cus) + 1]);
    many(s, "read_range", "SELECT id, amount FROM o WHERE id BETWEEN $1 AND $2 ORDER BY id", 20_000, &mut |r, _| {
        let from = r.below(os - 100) + 1;
        vec![from, from + 100]
    });
    many(s, "insert", "INSERT INTO w VALUES ($1, $2, 'new')", 2_000, &mut |_, i| vec![os + 1 + i, i]);
    many(s, "update", "UPDATE w SET v = v + 1 WHERE id = $1", 2_000, &mut |r, _| vec![r.below(os) + 1]);
    many(s, "delete", "DELETE FROM w WHERE id = $1", 2_000, &mut |_, i| vec![os + 1 + i]);
    for (name, sql, from) in [
        ("insert_in_txn", "INSERT INTO w VALUES ($1, $2, 'new')", os + 1),
        ("update_in_txn", "UPDATE w SET v = v + $2 WHERE id = $1", 1),
        ("delete_in_txn", "DELETE FROM w WHERE id = $1 + $2 * 0", os + 1),
    ] {
        s.batch("BEGIN");
        many(s, name, sql, 100_000.min(os), &mut |_, i| vec![from + i, i % 10]);
        s.batch("COMMIT");
    }
    let time = Instant::now();
    s.batch("UPDATE w SET v = v + 1");
    report("update_all", time.elapsed().as_secs_f64() * 1e3, "ms", None);
    let time = Instant::now();
    s.batch("DELETE FROM w WHERE id % 2 = 0");
    report("delete_half", time.elapsed().as_secs_f64() * 1e3, "ms", None);
    report("table_after_writes", 0.0, "-", Some(&s.ask("SELECT id, v, t FROM w ORDER BY id")));

    // Several connections.
    let read_id = |s: &mut dyn Session, r: &mut Random, stop: &AtomicBool| {
        let (statement, mut answer) = (s.prepare("SELECT id, cu, amount, note FROM o WHERE id = $1"), Answer::new());
        while !stop.load(Ordering::Relaxed) {
            s.run(statement, &[Param::Int(r.below(os) + 1)], &mut answer);
        }
        answer.rows
    };
    let scan = |s: &mut dyn Session, _: &mut Random, stop: &AtomicBool| {
        let (statement, mut count) = (s.prepare("SELECT count(*), sum(amount) FROM o"), 0);
        while !stop.load(Ordering::Relaxed) {
            s.run(statement, &[], &mut Answer::new());
            count += 1;
        }
        count
    };
    let write = |s: &mut dyn Session, r: &mut Random, stop: &AtomicBool| {
        let (statement, mut count) = (s.prepare("UPDATE w SET v = v + 1 WHERE id = $1"), 0);
        while !stop.load(Ordering::Relaxed) {
            // Only odd numbers are left.
            s.run(statement, &[Param::Int(r.below(os / 2) * 2 + 1)], &mut Answer::new());
            count += 1;
        }
        count
    };
    report("4_read_by_id", together(engine, &[(4, &read_id)])[0], "/s", None);
    report("4_scan", together(engine, &[(4, &scan)])[0], "/s", None);
    report("8_write", together(engine, &[(8, &write)])[0], "/s", None);
    let both = together(engine, &[(2, &read_id), (2, &write)]);
    report("2_read_by_id_next_to_2_write", both[0], "/s", None);
    report("2_write_next_to_2_read_by_id", both[1], "/s", None);
    let both = together(engine, &[(2, &scan), (2, &write)]);
    report("2_scan_next_to_2_write", both[0], "/s", None);
    report("2_write_next_to_2_scan", both[1], "/s", None);
}

fn child(engine: &str, dir: &Path, rows: i64) {
    let path = dir.join(engine).join("db");
    if engine == "sqlite" {
        let api = SqliteApi::load_default().expect("no SQLite library, set SQLITE3_LIB");
        println!("RESULT version 0 {} -", api.version());
        run_all(&Sqlite { api: &api, path: path.clone() }, rows);
    } else {
        let options = DatabaseOptions { buffer_pool_pages: CACHE_MB * 64, ..DatabaseOptions::default() };
        run_all(&Dovetail(Arc::new(Database::open(&path, options).unwrap())), rows);
    }
    let (now, peak, _) = platform::current_process_memory();
    report("ram_end", now as f64 / 1048576.0, "MB", None);
    report("ram_peak", peak as f64 / 1048576.0, "MB", None);
    report("disk", platform::total_db_disk_bytes(&path) as f64 / 1048576.0, "MB", None);
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let dir = PathBuf::from(args.get(1).expect("which directory?"));
    let rows: i64 = args.get(2).map_or(1_000_000, |n| n.parse().unwrap());
    if let Some(engine) = args.get(3) {
        return child(engine, &dir, rows);
    }
    let mut results: Vec<Vec<(String, f64, String, String)>> = vec![];
    for engine in ["dovetail", "sqlite"] {
        std::fs::create_dir(dir.join(engine)).expect("the directory must exist and be empty");
        let output = std::process::Command::new(&args[0]).args([&args[1], &rows.to_string(), engine]).output().unwrap();
        assert!(output.status.success(), "{engine}: {}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
        let text = String::from_utf8(output.stdout).unwrap();
        let line = |l: &str| {
            let parts: Vec<&str> = l.strip_prefix("RESULT ")?.split(' ').collect();
            Some((parts[0].to_owned(), parts[1].parse().ok()?, parts[2].to_owned(), parts[3].to_owned()))
        };
        results.push(text.lines().filter_map(line).collect());
    }
    println!("| job | unit | DovetailDB | SQLite | answers |\n|---|---|---:|---:|---|");
    let mut differ = 0;
    for (name, value, unit, answer) in &results[0] {
        let other = results[1].iter().find(|r| r.0 == *name).expect("SQLite has a result for everything");
        let same = match answer.as_str() {
            "-" => "",
            a if a == other.3 => "same",
            _ => {
                differ += 1;
                "DIFFERENT"
            }
        };
        println!("| {name} | {unit} | {value:.1} | {:.1} | {same} |", other.1);
    }
    println!("SQLite {}", results[1][0].2);
    assert_eq!(differ, 0, "answers differ");
}
