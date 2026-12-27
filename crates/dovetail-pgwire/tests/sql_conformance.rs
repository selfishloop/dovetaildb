//! Runs the SQL in `tests/sql/*.txt` through the wire server and compares every result with
//! what PostgreSQL 18 gave for the same statements.
//!
//! A case is one line of statements separated by ` ;; `, followed by the recorded outcome:
//!
//! ```text
//! CREATE TABLE a(i INT) ;; INSERT INTO a VALUES(1),(2) ;; SELECT i FROM a ORDER BY i ;; SELECT 1/0
//! = CREATE TABLE ;; INSERT 0 2 ;; (1|2) ;; !22012
//! : 23
//! ```
//!
//! `:` lists the type OIDs of the result columns, `own` for those of `CREATE TYPE`. `~` marks a case whose result differs from run
//! to run, which is not compared. Lines starting with `setup ` run first. Cases of one file run in
//! order in one database.
//!
//! What does not match yet is listed in `known_failures.txt`. The test fails when something else
//! stops matching, and also when a listed case matches, so that the list only gets shorter.
//!
//! Outside Linux, the last digits of some functions may differ, see `last_digit`.
//!
//! - `DOVETAIL_SQL_UPDATE=1` rewrites that list.
//! - `DOVETAIL_SQL_REPORT=<file>` writes the differences to a file.
//! - `DOVETAIL_SQL_ONLY=<text>` runs only the files with that text in their name.
//! - `DOVETAIL_SQL_RECORD=1` records the expected results from the server at `DOVETAIL_PG_REF_ADDR`
//!   in database `dovetail_conformance`, whose schema `public` is dropped for every file.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

mod last_digit;
use last_digit::differs_in_last_digit;

type Io<T> = std::io::Result<T>;

struct Client {
    input: BufReader<TcpStream>,
    status: u8,
}

enum Outcome {
    Rows { rows: Vec<String>, types: Vec<i32> },
    Tag(String),
    Error(String),
}

impl Client {
    fn connect(addr: SocketAddr, user: &str, pass: &str, db: &str) -> Io<Self> {
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
        stream.set_nodelay(true)?;
        stream.set_read_timeout(Some(Duration::from_secs(20)))?;
        let mut c = Client { input: BufReader::new(stream), status: b'I' };
        let mut body = 196_608i32.to_be_bytes().to_vec();
        body.extend_from_slice(format!("user\0{user}\0database\0{db}\0\0").as_bytes());
        let mut msg = (body.len() as i32 + 4).to_be_bytes().to_vec();
        msg.extend(body);
        c.input.get_mut().write_all(&msg)?;
        loop {
            match c.read()? {
                (b'R', b) if b[..4] == [0, 0, 0, 3] => c.send(b'p', pass)?,
                (b'R', b) if b[..4] != [0; 4] => return Err(std::io::Error::other("login method")),
                (b'E', b) => return Err(std::io::Error::other(String::from_utf8_lossy(&b).into_owned())),
                (b'Z', _) => return Ok(c),
                _ => {}
            }
        }
    }

    fn send(&mut self, tag: u8, text: &str) -> Io<()> {
        let mut msg = vec![tag];
        msg.extend_from_slice(&(text.len() as i32 + 5).to_be_bytes());
        msg.extend_from_slice(text.as_bytes());
        msg.push(0);
        self.input.get_mut().write_all(&msg)
    }

    fn read(&mut self) -> Io<(u8, Vec<u8>)> {
        let mut head = [0u8; 5];
        self.input.read_exact(&mut head)?;
        let len = i32::from_be_bytes(head[1..].try_into().unwrap()) as usize;
        let mut body = vec![0u8; len - 4];
        self.input.read_exact(&mut body)?;
        Ok((head[0], body))
    }

    fn query(&mut self, sql: &str) -> Io<Outcome> {
        self.send(b'Q', sql)?;
        let (mut out, mut types, mut rows, mut has_rows) = (Outcome::Tag(String::new()), vec![], vec![], false);
        loop {
            let (tag, b) = self.read()?;
            match tag {
                b'T' => {
                    has_rows = true;
                    (types, rows) = (vec![], vec![]);
                    let mut at = 2;
                    while at < b.len() {
                        at += b[at..].iter().position(|&c| c == 0).unwrap() + 1;
                        types.push(i32::from_be_bytes(b[at + 6..at + 10].try_into().unwrap()));
                        at += 18;
                    }
                }
                b'D' => {
                    let (mut at, mut cols) = (2, vec![]);
                    while at < b.len() {
                        let len = i32::from_be_bytes(b[at..at + 4].try_into().unwrap());
                        at += 4;
                        if len < 0 {
                            cols.push("NULL".to_owned());
                        } else {
                            let text = String::from_utf8_lossy(&b[at..at + len as usize]);
                            cols.push(text.replace('\\', "\\\\").replace('\n', "\\n").replace('\r', "\\r"));
                            at += len as usize;
                        }
                    }
                    rows.push(cols.join(","));
                }
                b'C' => out = Outcome::Tag(String::from_utf8_lossy(&b[..b.len() - 1]).into_owned()),
                b'E' => {
                    let code = b.split(|&c| c == 0).find(|f| f.first() == Some(&b'C'));
                    out = Outcome::Error(code.map_or_else(String::new, |f| String::from_utf8_lossy(&f[1..]).into_owned()));
                }
                // COPY FROM STDIN waits for data.
                b'G' => self.send(b'f', "")?,
                b'Z' => {
                    self.status = b[0];
                    return Ok(match out {
                        Outcome::Tag(_) if has_rows => Outcome::Rows { rows, types },
                        other => other,
                    });
                }
                _ => {}
            }
        }
    }
}

/// Types that somebody has made have other numbers in every database.
fn type_number(oid: &i32) -> String {
    if *oid < 16384 { oid.to_string() } else { "own".to_owned() }
}

/// Results without `ORDER BY` may come in any order.
fn has_order(sql: &str) -> bool {
    sql.to_ascii_lowercase().contains("order by")
}

#[derive(Default, PartialEq)]
struct Run {
    result: String,
    codes: Vec<String>,
    types: String,
}

fn run_case(c: &mut Client, case: &str) -> Io<Run> {
    let mut run = Run::default();
    let mut results = vec![];
    for sql in case.split(" ;; ") {
        match c.query(sql)? {
            Outcome::Rows { mut rows, types } => {
                if !has_order(sql) {
                    rows.sort();
                }
                results.push(format!("({})", rows.join("|")));
                run.types = types.iter().map(type_number).collect::<Vec<_>>().join(",");
            }
            Outcome::Tag(tag) => results.push(tag),
            Outcome::Error(code) => {
                results.push(format!("!{code}"));
                run.codes.push(code);
                break;
            }
        }
    }
    run.result = results.join(" ;; ");
    if c.status != b'I' {
        c.query("ROLLBACK")?;
    }
    Ok(run)
}

/// The result with the error codes left out: whether it fails matters more than with which code.
fn without_code(result: &str) -> &str {
    result.rfind('!').filter(|&at| result.len() - at == 6).map_or(result, |at| &result[..=at])
}

/// The server runs as a process of its own, because a query that crashes it must not end the test.
struct Server {
    process: Child,
    addr: SocketAddr,
    db: PathBuf,
}

impl Server {
    fn start(db: PathBuf) -> Self {
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        let process = Command::new(env!("CARGO_BIN_EXE_dovetail-pgwire"))
            .arg(&db)
            .args(["--port", &port.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Server { process, addr: SocketAddr::from(([127, 0, 0, 1], port)), db }
    }

    fn connect(&mut self) -> Client {
        for _ in 0..100 {
            if self.process.try_wait().unwrap().is_some() {
                *self = Server::start(self.db.clone());
            }
            if let Ok(c) = Client::connect(self.addr, "postgres", "", "dovetail") {
                return c;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the server does not start");
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.process.kill().ok();
        self.process.wait().ok();
    }
}

fn is_case(line: &str) -> bool {
    !(line.is_empty() || line.starts_with(['#', '=', ':', '~']) || line.starts_with("setup "))
}

fn files() -> Vec<PathBuf> {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sql");
    let only = std::env::var("DOVETAIL_SQL_ONLY").unwrap_or_default();
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "txt"))
        .filter(|p| !p.ends_with("known_failures.txt") && p.to_string_lossy().contains(&only))
        .collect();
    files.sort();
    files
}

fn record(addr: &str) {
    let addr: SocketAddr = addr.parse().unwrap();
    let user = std::env::var("DOVETAIL_PG_REF_USER").unwrap_or_else(|_| "postgres".into());
    let pass = std::env::var("DOVETAIL_PG_REF_PASS").unwrap_or_default();
    for path in files() {
        let text = std::fs::read_to_string(&path).unwrap();
        let mut passes = vec![];
        for _ in 0..2 {
            let mut c = Client::connect(addr, &user, &pass, "dovetail_conformance").unwrap();
            c.query("SET client_min_messages = error").unwrap();
            c.query("DROP SCHEMA public CASCADE").unwrap();
            c.query("CREATE SCHEMA public").unwrap();
            c.query("SET timezone = 'UTC'").unwrap();
            c.query("SET statement_timeout = '5s'").unwrap();
            for sql in text.lines().filter_map(|l| l.strip_prefix("setup ")) {
                if let Outcome::Error(code) = c.query(sql).unwrap() {
                    panic!("{}: {code} in {sql}", path.display());
                }
            }
            let runs: Vec<Run> = text.lines().filter(|l| is_case(l)).map(|l| run_case(&mut c, l).unwrap()).collect();
            passes.push(runs);
        }
        let (mut out, mut n) = (String::new(), 0);
        for line in text.lines().filter(|l| !l.starts_with(['=', ':', '~'])) {
            writeln!(out, "{line}").unwrap();
            if is_case(line) {
                let run = &passes[0][n];
                if *run == passes[1][n] {
                    writeln!(out, "= {}", run.result).unwrap();
                    if !run.types.is_empty() {
                        writeln!(out, ": {}", run.types).unwrap();
                    }
                } else {
                    out.push_str("~\n");
                }
                n += 1;
            }
        }
        std::fs::write(&path, out).unwrap();
    }
}

#[test]
fn results_match_postgresql() {
    if std::env::var_os("DOVETAIL_SQL_RECORD").is_some() {
        return record(&std::env::var("DOVETAIL_PG_REF_ADDR").expect("DOVETAIL_PG_REF_ADDR"));
    }
    let known_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sql/known_failures.txt");
    let known: BTreeSet<String> =
        std::fs::read_to_string(&known_path).unwrap_or_default().lines().map(str::to_owned).collect();
    let (mut failed, mut ran) = (BTreeSet::new(), BTreeSet::new());
    let (mut report, mut summary) = (String::new(), String::new());
    for path in files() {
        let name = path.file_stem().unwrap().to_string_lossy().into_owned();
        let text = std::fs::read_to_string(&path).unwrap().replace('\r', "");
        let dir = std::env::temp_dir().join(format!("dovetail_sql_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let mut server = Server::start(dir.join("t.dtdb"));
        let mut c = server.connect();
        for sql in text.lines().filter_map(|l| l.strip_prefix("setup ")) {
            assert!(!matches!(c.query(sql).unwrap(), Outcome::Error(_)), "{name}: {sql}");
        }
        let lines: Vec<&str> = text.lines().collect();
        let mut wrong = [0; 3];
        let mut total = 0;
        for (i, case) in lines.iter().enumerate().filter(|(_, l)| is_case(l)) {
            let got = run_case(&mut c, case).unwrap_or_else(|e| {
                c = server.connect();
                Run { result: format!("CONNECTION LOST {e}"), ..Run::default() }
            });
            let Some(want) = lines.get(i + 1).and_then(|l| l.strip_prefix("= ")) else { continue };
            let types = lines.get(i + 2).and_then(|l| l.strip_prefix(": ")).unwrap_or("");
            total += 1;
            let kind = if got.types == types && differs_in_last_digit(&format!("{name} result {case}"), &got.result, want) {
                usize::MAX
            } else if without_code(&got.result) != without_code(want) {
                0
            } else if got.result != want {
                1
            } else if got.types != types {
                2
            } else {
                usize::MAX
            };
            for (k, label) in ["result", "code", "type"].iter().enumerate() {
                ran.insert(format!("{name} {label} {case}"));
                if k == kind {
                    wrong[k] += 1;
                    failed.insert(format!("{name} {label} {case}"));
                    writeln!(report, "{name} {label} {case}\n    want {want}  [{types}]\n    got  {}  [{}]", got.result, got.types).unwrap();
                }
            }
        }
        writeln!(summary, "{name:28} {total:4} cases, wrong: {:4} results, {:4} error codes, {:4} types", wrong[0], wrong[1], wrong[2]).unwrap();
        drop(server);
        std::fs::remove_dir_all(&dir).ok();
    }
    println!("{summary}{} of {} cases do not match", failed.len(), ran.len() / 3);
    if let Some(file) = std::env::var_os("DOVETAIL_SQL_REPORT") {
        std::fs::write(file, report).unwrap();
    }
    if std::env::var_os("DOVETAIL_SQL_UPDATE").is_some() {
        let keep = known.iter().filter(|k| !ran.contains(*k));
        let list: BTreeSet<&String> = keep.chain(&failed).collect();
        let list: String = list.into_iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&known_path, list).unwrap();
        return;
    }
    let new: Vec<_> = failed.difference(&known).collect();
    let fixed: Vec<_> = known.intersection(&ran).filter(|k| !failed.contains(*k)).collect();
    assert!(new.is_empty(), "{} cases stopped matching PostgreSQL:\n{new:#?}", new.len());
    assert!(fixed.is_empty(), "take these out of known_failures.txt, they match now:\n{fixed:#?}");
}
