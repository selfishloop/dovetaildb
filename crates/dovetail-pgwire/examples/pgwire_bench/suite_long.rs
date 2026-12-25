//! #60 — Endurance test in three phases on one server process that is never restarted.
//!
//! 1. A quarter of the time: point reads and updates of a table of fixed size.
//! 2. Half of the time: a growing table with a secondary index, documents with GIN and full-text indexes,
//!    large texts, joins, aggregates, upserts, transactions and rollbacks.
//! 3. The last quarter: all of that next to long snapshots, transfers between a few hot rows, cancelled
//!    queries, checkpoints and frequent reconnects.
//!
//! Every client remembers what the server has acknowledged. At the end the server is killed without a
//! checkpoint, and every row of the reopened database is compared with that.

use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use dovetail_common::Value;
use dovetail_db::{Connection, Database, DatabaseOptions};
use dovetail_pgwire::wire::OID_INT8;

use crate::client::{PgClient, QueryReply};
use crate::proc_metrics::{cleanup_db, mib, summarize_us, total_db_disk_bytes, Rng64};
use crate::server_proc::ServerProcess;
use crate::types::{BenchConfig, ScenarioReport, Status};

const ACCOUNTS: i64 = 100_000;
const CLIENTS: usize = 32;
/// Keys of a client are `n * CLIENTS + client`.
const STRIDE: i64 = CLIENTS as i64;
const SEED_ITEMS: i64 = 1_000_000;
/// Per client. Beyond that, inserts become updates.
const MAX_ITEMS: usize = 20_000_000 / CLIENTS;
const DOCS: usize = 1500;
const BLOBS: usize = 60;
const GROUPS: i64 = 5000;
const HOT_ROWS: i64 = 10;
const HOT_START: i64 = 1_000_000;
/// No value gets near it.
const GONE: i32 = i32::MIN;
const KINDS: [&str; 15] = [
    "account read", "item read", "account update", "insert", "update", "delete", "upsert", "transaction",
    "document write", "large text write", "large text read", "document search", "index read", "range", "join",
];

struct Shared {
    addr: std::net::SocketAddr,
    stop: AtomicBool,
    phase: AtomicU8,
    /// Acknowledged updates of each account.
    accounts: Vec<AtomicU32>,
    ops: AtomicU64,
    conflicts: AtomicU64,
    reconnects: AtomicU64,
    cancelled: AtomicU64,
    transfers: AtomicU64,
    snapshots: AtomicU64,
    rollbacks: AtomicU64,
    problems: AtomicU64,
    first_problems: Mutex<Vec<String>>,
    reads: Mutex<Vec<f64>>,
    writes: Mutex<Vec<f64>>,
    /// Count, total and longest time in microseconds for each of `KINDS`.
    times: [[AtomicU64; 3]; KINDS.len()],
    started: Instant,
}

impl Shared {
    fn problem(&self, what: String) {
        self.problems.fetch_add(1, Relaxed);
        let mut first = self.first_problems.lock().unwrap();
        if first.len() < 100 {
            let line = format!("[{:.0}s] {what}", self.started.elapsed().as_secs_f64());
            println!("PROBLEM {line}");
            first.push(line);
        }
    }

    fn running(&self) -> bool {
        !self.stop.load(Relaxed)
    }

    /// Sleeps, but not beyond the end. Returns whether the test goes on.
    fn sleep(&self, time: Duration) -> bool {
        let end = Instant::now() + time;
        while self.running() && Instant::now() < end {
            thread::sleep(Duration::from_millis(50).min(time));
        }
        self.running()
    }
}

/// A connection that reports everything unexpected.
struct Session {
    s: Arc<Shared>,
    c: PgClient,
    who: String,
}

impl Session {
    fn open(s: &Arc<Shared>, who: String) -> Self {
        Self { c: Self::connect(s, &who), s: s.clone(), who }
    }

    fn connect(s: &Shared, who: &str) -> PgClient {
        for attempt in 0.. {
            let result = PgClient::connect(s.addr, "postgres", None, "dovetail").and_then(|mut c| {
                c.send_parse("acct", "SELECT val, chk FROM acct WHERE id = $1", &[OID_INT8])?;
                c.send_sync()?;
                c.flush()?;
                c.read_until_ready(true)?;
                Ok(c)
            });
            match result {
                Ok(c) => return c,
                Err(e) if attempt >= 20 || !s.running() => {
                    s.problem(format!("{who}: cannot connect: {e}"));
                    s.stop.store(true, Relaxed);
                    panic!("no connection");
                }
                Err(_) => thread::sleep(Duration::from_millis(100)),
            }
        }
        unreachable!()
    }

    fn reconnect(&mut self) {
        let new = Self::connect(&self.s, &self.who);
        std::mem::replace(&mut self.c, new).terminate();
        self.s.reconnects.fetch_add(1, Relaxed);
    }

    /// Runs a statement. `None` after a conflict, which has no effect; other errors are problems.
    fn try_run(&mut self, sql: &str) -> Option<QueryReply> {
        let short = |sql: &str| sql.chars().take(160).collect::<String>();
        match self.c.simple_query(sql) {
            Ok(reply) => match reply.first_error() {
                None => Some(reply),
                Some(e) if e.sqlstate == "40001" || e.sqlstate == "40P01" => {
                    self.s.conflicts.fetch_add(1, Relaxed);
                    None
                }
                Some(e) => {
                    self.s.problem(format!("{}: {} {}: {}", self.who, e.sqlstate, e.message, short(sql)));
                    None
                }
            },
            Err(e) => {
                self.s.problem(format!("{}: connection lost: {e}: {}", self.who, short(sql)));
                self.c = Self::connect(&self.s, &self.who);
                None
            }
        }
    }

    /// Repeats a single statement after conflicts. Returns whether it took effect.
    fn write(&mut self, sql: &str) -> bool {
        for attempt in 0..1000u64 {
            let before = self.s.problems.load(Relaxed);
            if let Some(reply) = self.try_run(sql) {
                let rows: u64 = reply.command_tags.iter().filter_map(|t| t.rsplit(' ').next()?.parse().ok()).next().unwrap_or(0);
                if rows == 0 {
                    self.s.problem(format!("{}: no row changed: {}", self.who, &sql[..sql.len().min(160)]));
                }
                return rows > 0;
            }
            if self.s.problems.load(Relaxed) != before {
                return false;
            }
            thread::sleep(Duration::from_micros(50 * attempt.min(40)));
        }
        self.s.problem(format!("{}: still a conflict after 1000 attempts: {}", self.who, &sql[..sql.len().min(160)]));
        false
    }

    fn ints(&mut self, sql: &str) -> Option<Vec<Vec<i64>>> {
        let reply = self.try_run(sql)?;
        let cell = |c: &Option<Vec<u8>>| c.as_deref().and_then(|b| std::str::from_utf8(b).ok()?.parse().ok());
        Some(reply.rows.iter().map(|r| r.iter().map(|c| cell(c).unwrap_or(i64::MIN)).collect()).collect())
    }

    fn expect(&self, ok: bool, what: impl FnOnce() -> String) {
        if !ok {
            self.s.problem(format!("{}: WRONG RESULT: {}", self.who, what()));
        }
    }
}

fn text_of(id: i64, version: i64) -> String {
    let mut rng = Rng64::new((id * 1_000_003 + version) as u64);
    let len = 2_000 + rng.range_u64(58_000) as usize;
    (0..len).map(|_| char::from(b'0' + (rng.next_u64() % 75) as u8)).map(|c| if c == '\\' { '_' } else { c }).collect()
}

fn doc_of(id: i64, version: i64) -> (String, String) {
    let n = id + version;
    let doc = format!(r#"{{"id":{id},"v":{version},"k":"k{}","tags":["a{}","b{}"],"n":{{"x":{n}}}}}"#, n % 200, n % 7, n % 13);
    (doc, format!("word{} common{} document number {id}", n % 500, n % 3))
}

/// What a client has written. Versions and values, or `GONE`; -1 for large texts not yet written.
struct Client {
    id: i64,
    conn: Session,
    rng: Rng64,
    items: Vec<i32>,
    docs: Vec<i32>,
    blobs: Vec<i32>,
}

impl Client {
    fn key(&self, n: usize) -> i64 {
        n as i64 * STRIDE + self.id
    }

    fn pick(&mut self, len: usize) -> usize {
        self.rng.range_u64(len as u64) as usize
    }

    /// Returns whether it was a write.
    fn step(&mut self, phase: u8) -> bool {
        let roll = self.rng.range_u64(1000);
        let start = Instant::now();
        let kind = match (phase, roll) {
            (1, 0..=699) | (_, 0..=299) => { self.read_account(); 0 }
            (1, _) | (_, 700..=749) => { self.update_account(); 2 }
            (_, 300..=699) => { self.read_item(); 1 }
            (_, 750..=799) => { self.insert_items(); 3 }
            (_, 800..=849) => { self.update_item(); 4 }
            (_, 850..=874) => { self.delete_item(); 5 }
            (_, 875..=899) => { self.upsert_item(); 6 }
            (_, 900..=919) => { self.transaction(); 7 }
            (_, 920..=939) => { self.write_doc(); 8 }
            (_, 940..=944) => { self.write_blob(); 9 }
            (_, 945..=954) => { self.read_blob(); 10 }
            (_, 955..=969) => { self.read_docs(); 11 }
            (_, 970..=984) => { self.read_group(); 12 }
            (_, 985..=996) => { self.read_range(); 13 }
            _ => { self.join(); 14 }
        };
        let us = start.elapsed().as_micros() as u64;
        let [count, total, longest] = &self.conn.s.times[kind];
        count.fetch_add(1, Relaxed);
        total.fetch_add(us, Relaxed);
        longest.fetch_max(us, Relaxed);
        (2..=9).contains(&kind)
    }

    fn read_account(&mut self) {
        let id = self.rng.skewed_id(ACCOUNTS);
        let at_least = self.conn.s.accounts[id as usize].load(Relaxed) as i64;
        let row = if id % 2 == 0 {
            self.conn.ints(&format!("SELECT val, chk FROM acct WHERE id = {id}"))
        } else {
            let c = &mut self.conn.c;
            let reply = c
                .send_bind("", "acct", &[1], &[Some(&id.to_be_bytes())], &[0])
                .and_then(|_| c.send_execute("", 0))
                .and_then(|_| c.send_sync())
                .and_then(|_| c.flush())
                .and_then(|_| c.read_until_ready(true));
            match reply {
                Ok(r) if r.errors.is_empty() && r.rows.len() == 1 => {
                    Some(vec![(0..2).map(|i| r.text_cell(0, i).and_then(|t| t.parse().ok()).unwrap_or(i64::MIN)).collect()])
                }
                other => {
                    self.conn.s.problem(format!("{}: prepared read of account {id}: {other:?}", self.conn.who));
                    self.conn.reconnect();
                    None
                }
            }
        };
        if let Some(row) = row {
            let ok = row.len() == 1 && row[0][0] >= at_least && row[0][1] == id + 7 * row[0][0];
            self.conn.expect(ok, || format!("account {id} is {row:?}, {at_least} updates were acknowledged"));
        }
    }

    fn update_account(&mut self) {
        let id = self.rng.skewed_id(ACCOUNTS);
        if self.conn.write(&format!("UPDATE acct SET val = val + 1, chk = chk + 7 WHERE id = {id}")) {
            self.conn.s.accounts[id as usize].fetch_add(1, Relaxed);
        }
    }

    fn read_item(&mut self) {
        let n = self.pick(self.items.len());
        let (id, expected) = (self.key(n), self.items[n]);
        if let Some(rows) = self.conn.ints(&format!("SELECT val, grp FROM items WHERE id = {id}")) {
            let ok = if expected == GONE { rows.is_empty() } else { rows == [[expected as i64, id % GROUPS]] };
            self.conn.expect(ok, || format!("item {id} is {rows:?} instead of {expected}"));
        }
    }

    fn insert_items(&mut self) {
        if self.items.len() >= MAX_ITEMS {
            return self.update_item();
        }
        let count = if self.pick(50) == 0 { 100 } else { 1 };
        let first = self.items.len();
        let val = self.pick(1000) as i32;
        let rows: Vec<String> = (first..first + count)
            .map(|n| self.key(n))
            .map(|id| format!("({id},{},{val},'item {id}')", id % GROUPS))
            .collect();
        if self.conn.write(&format!("INSERT INTO items VALUES {}", rows.join(","))) {
            self.items.resize(first + count, val);
        }
    }

    /// An item that exists, usually found at once.
    fn existing(&mut self) -> usize {
        loop {
            let n = self.pick(self.items.len());
            if self.items[n] != GONE {
                return n;
            }
        }
    }

    fn update_item(&mut self) {
        let n = self.existing();
        if self.conn.write(&format!("UPDATE items SET val = val + 3 WHERE id = {}", self.key(n))) {
            self.items[n] += 3;
        }
    }

    fn delete_item(&mut self) {
        let n = self.existing();
        if self.conn.write(&format!("DELETE FROM items WHERE id = {}", self.key(n))) {
            self.items[n] = GONE;
        }
    }

    fn upsert_item(&mut self) {
        let n = self.pick(self.items.len());
        let id = self.key(n);
        let sql = format!("INSERT INTO items VALUES ({id},{},1,'item {id}') ON CONFLICT (id) DO UPDATE SET val = items.val + 1", id % GROUPS);
        if self.conn.write(&sql) {
            self.items[n] = if self.items[n] == GONE { 1 } else { self.items[n] + 1 };
        }
    }

    /// Several changes that are committed or rolled back together.
    fn transaction(&mut self) {
        let (a, b, d) = (self.existing(), self.existing(), self.existing());
        if a == b || a == d || b == d {
            return;
        }
        let commit = self.pick(3) != 0;
        let (ka, kb, kd) = (self.key(a), self.key(b), self.key(d));
        let expected = [self.items[a] as i64 + 5, self.items[b] as i64 - 5];
        let ok = self.conn.try_run("BEGIN").is_some()
            && self.conn.try_run(&format!("UPDATE items SET val = val + 5 WHERE id = {ka}")).is_some()
            && self.conn.try_run(&format!("UPDATE items SET val = val - 5 WHERE id = {kb}")).is_some()
            && self.conn.try_run(&format!("DELETE FROM items WHERE id = {kd}")).is_some();
        if ok {
            let sum = self.conn.ints(&format!("SELECT SUM(val), COUNT(*) FROM items WHERE id IN ({ka},{kb},{kd})"));
            self.conn.expect(sum == Some(vec![vec![expected[0] + expected[1], 2]]), || format!("a transaction sees {sum:?}"));
        } else {
            self.conn.expect(false, || "a transaction on own rows failed".into());
        }
        if ok && commit && self.conn.try_run("COMMIT").is_some() {
            (self.items[a], self.items[b], self.items[d]) = (expected[0] as i32, expected[1] as i32, GONE);
        } else {
            self.conn.try_run("ROLLBACK");
            self.conn.s.rollbacks.fetch_add(1, Relaxed);
        }
    }

    fn write_doc(&mut self) {
        let n = self.pick(DOCS);
        let id = self.key(n);
        let new = self.docs[n] == GONE;
        let (doc, txt) = doc_of(id, if new { 0 } else { self.docs[n] as i64 + 1 });
        if new {
            if self.conn.write(&format!("INSERT INTO docs VALUES ({id},0,'{doc}','{txt}')")) {
                self.docs[n] = 0;
            }
        } else if self.pick(10) == 0 {
            if self.conn.write(&format!("DELETE FROM docs WHERE id = {id}")) {
                self.docs[n] = GONE;
            }
        } else if self.conn.write(&format!("UPDATE docs SET v = v + 1, doc = '{doc}', txt = '{txt}' WHERE id = {id}")) {
            self.docs[n] += 1;
        }
    }

    fn read_docs(&mut self) {
        let k = self.pick(200) as i64;
        let (modulus, filter) = if self.pick(2) == 0 {
            (200, format!(r#"doc @> '{{"k":"k{k}"}}'"#))
        } else {
            (500, format!("fts_match(txt, 'word{k}')"))
        };
        // An own document with this key must be found.
        let own = (0..DOCS).find(|&n| self.docs[n] != GONE && (self.key(n) + self.docs[n] as i64) % modulus == k);
        if let Some(rows) = self.conn.ints(&format!("SELECT id, v FROM docs WHERE {filter}")) {
            let ok = rows.iter().all(|r| (r[0] + r[1]) % modulus == k)
                && own.is_none_or(|n| rows.contains(&vec![self.key(n), self.docs[n] as i64]));
            self.conn.expect(ok, || format!("documents with {filter}: {} rows, own {own:?}", rows.len()));
        }
    }

    fn write_blob(&mut self) {
        let n = self.pick(BLOBS);
        let id = self.key(n);
        let version = self.blobs[n] as i64 + 1;
        let data = text_of(id, version);
        let sql = if version == 0 {
            format!("INSERT INTO blobs VALUES ({id},0,'{}')", data.replace('\'', "''"))
        } else {
            format!("UPDATE blobs SET v = {version}, data = '{}' WHERE id = {id}", data.replace('\'', "''"))
        };
        if self.conn.write(&sql) {
            self.blobs[n] += 1;
        }
    }

    fn read_blob(&mut self) {
        let n = self.pick(BLOBS);
        let (id, version) = (self.key(n), self.blobs[n] as i64);
        if let Some(reply) = self.conn.try_run(&format!("SELECT data FROM blobs WHERE id = {id}")) {
            let ok = if version < 0 { reply.rows.is_empty() } else { reply.text_cell(0, 0) == Some(text_of(id, version)) };
            self.conn.expect(ok, || format!("large text {id} is not version {version}"));
        }
    }

    fn read_group(&mut self) {
        let g = self.pick(GROUPS as usize) as i64;
        if let Some(rows) = self.conn.ints(&format!("SELECT id, grp FROM items WHERE grp = {g} LIMIT 100")) {
            let ok = rows.iter().all(|r| r[1] == g && r[0] % GROUPS == g);
            self.conn.expect(ok, || format!("group {g} is {rows:?}"));
        }
    }

    fn read_range(&mut self) {
        let n = self.pick(self.items.len());
        let from = self.key(n);
        if self.pick(2) == 0 {
            if let Some(rows) = self.conn.ints(&format!("SELECT id, grp FROM items WHERE id >= {from} AND id < {} ORDER BY id", from + 300)) {
                let ok = rows.windows(2).all(|w| w[0][0] < w[1][0])
                    && rows.iter().all(|r| r[0] >= from && r[0] < from + 300 && r[1] == r[0] % GROUPS)
                    && rows.iter().any(|r| r[0] == from) == (self.items[n] != GONE);
                self.conn.expect(ok, || format!("range from {from}: {rows:?}"));
            }
        } else {
            let sql = format!("SELECT grp % 10 AS g, COUNT(*), MIN(id), MAX(id) FROM items WHERE id >= {from} AND id < {} GROUP BY grp % 10 ORDER BY g", from + 3000);
            if let Some(rows) = self.conn.ints(&sql) {
                let ok = rows.len() <= 10
                    && rows.iter().all(|r| r[1] <= 300 && r[2] >= from && r[3] < from + 3000 && r[2] % 10 == r[0] && r[3] % 10 == r[0]);
                self.conn.expect(ok, || format!("groups from {from}: {rows:?}"));
            }
        }
    }

    fn join(&mut self) {
        let from = self.pick(self.items.len()) as i64 * STRIDE;
        let sql = format!("SELECT i.id, i.grp, a.id, a.val, a.chk FROM items i JOIN acct a ON a.id = i.grp WHERE i.id >= {from} AND i.id < {}", from + 100);
        if let Some(rows) = self.conn.ints(&sql) {
            let ok = rows.iter().all(|r| r[1] == r[2] && r[4] == r[2] + 7 * r[3] && r[0] % GROUPS == r[1]);
            self.conn.expect(ok, || format!("join from {from}: {rows:?}"));
        }
    }
}

fn client(s: Arc<Shared>, id: usize) -> Client {
    let seeded = (SEED_ITEMS / STRIDE) as usize;
    let mut c = Client {
        id: id as i64,
        conn: Session::open(&s, format!("client {id}")),
        rng: Rng64::new(0x6000_0000 + id as u64),
        items: vec![0; seeded],
        docs: vec![0; DOCS],
        blobs: vec![-1; BLOBS],
    };
    let mut opened = Instant::now();
    let mut count = 0u64;
    while s.running() {
        let phase = s.phase.load(Relaxed);
        let t = Instant::now();
        let write = c.step(phase);
        s.ops.fetch_add(1, Relaxed);
        count += 1;
        if count % 8 == 0 {
            let us = t.elapsed().as_secs_f64() * 1e6;
            if write { &s.writes } else { &s.reads }.lock().unwrap().push(us);
        }
        let keep = [600, 120, 10][phase as usize - 1] + id as u64;
        if opened.elapsed() > Duration::from_secs(keep) {
            c.conn.reconnect();
            opened = Instant::now();
        }
    }
    c
}

/// Additional clients for a short time.
fn burst(s: &Arc<Shared>, clients: usize, time: Duration) {
    let end = Instant::now() + time;
    let threads: Vec<_> = (0..clients)
        .map(|i| {
            let s = s.clone();
            thread::spawn(move || {
                let mut c = Client {
                    id: 0,
                    conn: Session::open(&s, format!("burst {i}")),
                    rng: Rng64::new(s.ops.load(Relaxed) + i as u64),
                    items: Vec::new(),
                    docs: Vec::new(),
                    blobs: Vec::new(),
                };
                while s.running() && Instant::now() < end {
                    c.step(1);
                    s.ops.fetch_add(1, Relaxed);
                }
                c.conn.c.terminate();
            })
        })
        .collect();
    for t in threads {
        if t.join().is_err() {
            s.problem("a burst client failed".into());
        }
    }
}

/// Keeps a snapshot open and compares what it sees.
fn long_snapshots(s: Arc<Shared>, hold: Duration) {
    let mut c = Session::open(&s, "snapshot".into());
    let sql = "SELECT COUNT(*), SUM(val), SUM(chk) FROM acct";
    while s.running() {
        if s.phase.load(Relaxed) < 3 {
            s.sleep(Duration::from_millis(500));
            continue;
        }
        // At the default level every statement sees what has been committed before it.
        c.try_run("BEGIN ISOLATION LEVEL REPEATABLE READ");
        let first = c.ints(sql);
        for _ in 0..5 {
            if !s.sleep(hold / 5) {
                break;
            }
            let again = c.ints(sql);
            c.expect(first.is_some() && again == first, || format!("a snapshot changed from {first:?} to {again:?}"));
        }
        c.try_run("COMMIT");
        s.snapshots.fetch_add(1, Relaxed);
        s.sleep(hold / 10);
    }
}

/// Moves amounts between a few rows; their sum never changes.
fn transfers(s: Arc<Shared>, id: u64) {
    let mut c = Session::open(&s, format!("transfer {id}"));
    let mut rng = Rng64::new(0x7000 + id);
    while s.running() {
        if s.phase.load(Relaxed) < 3 {
            s.sleep(Duration::from_millis(500));
            continue;
        }
        let (a, b, n) = (rng.range_u64(HOT_ROWS as u64), rng.range_u64(HOT_ROWS as u64), rng.range_u64(100));
        if a == b {
            continue;
        }
        let done = c.try_run("BEGIN").is_some()
            && c.try_run(&format!("UPDATE hot SET val = val - {n} WHERE id = {a}")).is_some()
            && c.try_run(&format!("UPDATE hot SET val = val + {n} WHERE id = {b}")).is_some()
            && c.try_run("COMMIT").is_some();
        if done {
            s.transfers.fetch_add(1, Relaxed);
        } else {
            c.try_run("ROLLBACK");
            thread::sleep(Duration::from_micros(rng.range_u64(2000)));
        }
        if n < 10 {
            if let Some(sum) = c.ints("SELECT SUM(val), COUNT(*) FROM hot") {
                c.expect(sum == [[HOT_ROWS * HOT_START, HOT_ROWS]], || format!("the sum of the transfers is {sum:?}"));
            }
        }
    }
}

/// Cancels long queries.
fn cancels(s: Arc<Shared>) {
    let mut c = Session::open(&s, "cancel".into());
    let mut rng = Rng64::new(0x8000);
    while s.running() {
        if s.phase.load(Relaxed) < 3 || !s.sleep(Duration::from_secs(2)) {
            s.sleep(Duration::from_millis(500));
            continue;
        }
        let (addr, pid, secret) = (s.addr, c.c.backend_pid, c.c.backend_secret);
        let wait = 20 + rng.range_u64(200);
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(wait));
            let _ = PgClient::send_cancel_request(addr, pid, secret);
        });
        // Far too much work to end before.
        let reply = c.c.simple_query("SELECT COUNT(*) FROM acct a JOIN acct b ON a.id % 5 = b.id % 5 WHERE a.val + b.val < 0");
        let _ = canceller.join();
        match reply {
            Ok(r) if r.first_error().is_some_and(|e| e.sqlstate == "57014") => {
                s.cancelled.fetch_add(1, Relaxed);
            }
            Ok(r) => s.problem(format!("a cancelled query ended with {:?}, rows {}", r.first_error(), r.rows.len())),
            Err(e) => {
                s.problem(format!("a cancelled query lost its connection: {e}"));
                c.reconnect();
            }
        }
        // The connection must still work.
        let one = c.ints("SELECT 1");
        c.expect(one == Some(vec![vec![1]]), || format!("after a cancel SELECT 1 is {one:?}"));
    }
}

fn checkpoints(s: Arc<Shared>, every: Duration) {
    let mut c = Session::open(&s, "checkpoint".into());
    while s.sleep(every) {
        if s.phase.load(Relaxed) == 3 {
            c.try_run("CHECKPOINT");
        }
    }
}

fn stats(c: &mut PgClient, sql: &str) -> HashMap<String, i64> {
    let reply = c.simple_query(sql).unwrap_or_default();
    let cells = (0..reply.rows.len()).filter_map(|i| Some((reply.text_cell(i, 0)?, reply.text_cell(i, 1)?.parse().ok()?)));
    cells.collect()
}

fn seed(path: &std::path::Path) {
    let db = Arc::new(Database::open(path, DatabaseOptions::default()).unwrap());
    let mut c = Connection::new(db.clone());
    let mut run = |sql: &str| {
        c.execute_sql(sql).unwrap_or_else(|e| panic!("{e}: {}", &sql[..sql.len().min(200)]));
    };
    run("CREATE TABLE acct (id BIGINT PRIMARY KEY, val BIGINT, chk BIGINT)");
    run("CREATE TABLE items (id BIGINT PRIMARY KEY, grp BIGINT, val BIGINT, txt TEXT)");
    run("CREATE TABLE docs (id BIGINT PRIMARY KEY, v BIGINT, doc JSONB, txt TEXT)");
    run("CREATE TABLE blobs (id BIGINT PRIMARY KEY, v BIGINT, data TEXT)");
    run("CREATE TABLE hot (id BIGINT PRIMARY KEY, val BIGINT)");
    let mut fill = |table: &str, ids: std::ops::Range<i64>, row: &dyn Fn(i64) -> String| {
        let mut from = ids.start;
        while from < ids.end {
            let to = (from + 10_000).min(ids.end);
            let rows: Vec<String> = (from..to).map(row).collect();
            run(&format!("INSERT INTO {table} VALUES {}", rows.join(",")));
            from = to;
        }
    };
    fill("acct", 1..ACCOUNTS + 1, &|i| format!("({i},0,{i})"));
    fill("items", 0..SEED_ITEMS, &|i| format!("({i},{},0,'item {i}')", i % GROUPS));
    fill("docs", 0..DOCS as i64 * STRIDE, &|i| {
        let (doc, txt) = doc_of(i, 0);
        format!("({i},0,'{doc}','{txt}')")
    });
    fill("hot", 0..HOT_ROWS, &|i| format!("({i},{HOT_START})"));
    run("CREATE INDEX items_grp ON items (grp)");
    run("CREATE INDEX docs_doc ON docs USING GIN (doc)");
    run("CREATE INDEX docs_txt ON docs USING fts (txt)");
    db.checkpoint().unwrap();
}

/// Compares every row with what the clients remember. Returns the differences and a summary.
fn verify(path: &std::path::Path, s: &Shared, clients: &[Client]) -> (Vec<String>, String) {
    let mut wrong = Vec::new();
    let t = Instant::now();
    let db = match Database::open(path, DatabaseOptions::default()) {
        Ok(db) => Arc::new(db),
        Err(e) => return (vec![format!("the database does not open: {e}")], String::new()),
    };
    let open_ms = t.elapsed().as_secs_f64() * 1e3;
    let mut c = Connection::new(db.clone());
    let int = |v: &Value| if let Value::Int64(n) = v { *n } else { panic!("{v:?} is not a bigint") };
    let mut check = |sql: &str, expected: usize, right: &dyn Fn(&[Value]) -> bool| -> usize {
        let mut count = 0;
        let mut cursor = c.open_cursor(sql, &[]).unwrap();
        while let Some(row) = cursor.next_row().unwrap() {
            count += 1;
            if !right(&row) && wrong.len() < 100 {
                wrong.push(format!("{sql}: {}", format!("{row:?}").chars().take(200).collect::<String>()));
            }
        }
        if count != expected {
            wrong.push(format!("{sql}: {count} rows instead of {expected}"));
        }
        count
    };
    let of = |id: i64| (&clients[(id % STRIDE) as usize], (id / STRIDE) as usize);
    let present = |f: &dyn Fn(&Client) -> &Vec<i32>| clients.iter().map(|c| f(c).iter().filter(|v| **v != GONE).count()).sum();
    check("SELECT id, val, chk FROM acct", ACCOUNTS as usize, &|r| {
        let (id, val) = (int(&r[0]), int(&r[1]));
        val == s.accounts[id as usize].load(Relaxed) as i64 && int(&r[2]) == id + 7 * val
    });
    let items = check("SELECT id, grp, val, txt FROM items", present(&|c| &c.items), &|r| {
        let id = int(&r[0]);
        let (c, n) = of(id);
        c.items.get(n).is_some_and(|v| *v != GONE && *v as i64 == int(&r[2]))
            && int(&r[1]) == id % GROUPS
            && r[3] == Value::Text(format!("item {id}"))
    });
    let docs = check("SELECT id, v, txt FROM docs", present(&|c| &c.docs), &|r| {
        let (id, v) = (int(&r[0]), int(&r[1]));
        let (c, n) = of(id);
        c.docs[n] as i64 == v && r[2] == Value::Text(doc_of(id, v).1)
    });
    let blobs = check("SELECT id, v, data FROM blobs", clients.iter().map(|c| c.blobs.iter().filter(|v| **v >= 0).count()).sum(), &|r| {
        let (id, v) = (int(&r[0]), int(&r[1]));
        let (c, n) = of(id);
        c.blobs[n] as i64 == v && r[2] == Value::Text(text_of(id, v))
    });
    let count = |c: &mut Connection, sql: &str| int(&c.execute_sql(sql).unwrap().rows[0][0]);
    if count(&mut c, "SELECT SUM(val)::bigint FROM hot") != HOT_ROWS * HOT_START {
        wrong.push("the sum of the transfers has changed".into());
    }
    for k in 0..200i64 {
        let own = |m: i64| {
            let all = clients.iter().flat_map(|c| c.docs.iter().enumerate().map(move |(n, v)| (c.key(n), *v)));
            all.filter(|(id, v)| *v != GONE && (id + *v as i64) % m == k).count() as i64
        };
        let gin = count(&mut c, &format!(r#"SELECT COUNT(*) FROM docs WHERE doc @> '{{"k":"k{k}"}}'"#));
        let fts = count(&mut c, &format!("SELECT COUNT(*) FROM docs WHERE txt @@ 'word{k}'"));
        if (gin, fts) != (own(200), own(500)) {
            wrong.push(format!("key {k}: GIN finds {gin} of {}, full text {fts} of {}", own(200), own(500)));
        }
    }
    let t = Instant::now();
    let check = c.execute_sql("PRAGMA integrity_check").unwrap().rows;
    if check != [[Value::Text("ok".into())]] {
        wrong.push(format!("integrity_check: {:?}", &check[..check.len().min(5)]));
    }
    let summary = format!(
        "reopen {open_ms:.0} ms, {ACCOUNTS} accounts, {items} items, {docs} documents, {blobs} large texts compared, integrity_check {:.1} s",
        t.elapsed().as_secs_f64()
    );
    (wrong, summary)
}

pub fn run_60_long_soak(cfg: &BenchConfig) -> ScenarioReport {
    let total = Duration::from_secs(cfg.soak_secs.max(60));
    fs::create_dir_all(&cfg.telemetry_dir).unwrap();
    // Kept after a failure.
    let path = cfg.telemetry_dir.join("soak60.dtdb");
    cleanup_db(&path);
    let t = Instant::now();
    seed(&path);
    println!("seeded in {:.1} s", t.elapsed().as_secs_f64());
    let mut srv = ServerProcess::spawn(&cfg.server_bin, &path, &[]).expect("server");
    let m0 = srv.metrics();
    let s = Arc::new(Shared {
        addr: srv.addr,
        stop: AtomicBool::new(false),
        phase: AtomicU8::new(1),
        accounts: (0..=ACCOUNTS).map(|_| AtomicU32::new(0)).collect(),
        ops: AtomicU64::new(0),
        conflicts: AtomicU64::new(0),
        reconnects: AtomicU64::new(0),
        cancelled: AtomicU64::new(0),
        transfers: AtomicU64::new(0),
        snapshots: AtomicU64::new(0),
        rollbacks: AtomicU64::new(0),
        problems: AtomicU64::new(0),
        first_problems: Mutex::new(Vec::new()),
        reads: Mutex::new(Vec::new()),
        writes: Mutex::new(Vec::new()),
        times: Default::default(),
        started: Instant::now(),
    });
    let clients: Vec<_> = (0..CLIENTS).map(|i| (s.clone(), i)).map(|(s, i)| thread::spawn(move || client(s, i))).collect();
    let mut others = Vec::new();
    let (hold, ckpt) = (total / 96, (total / 480).min(Duration::from_secs(60)));
    others.push(thread::spawn({ let s = s.clone(); move || long_snapshots(s, hold) }));
    others.push(thread::spawn({ let s = s.clone(); move || cancels(s) }));
    others.push(thread::spawn({ let s = s.clone(); move || checkpoints(s, ckpt) }));
    others.extend((0..4).map(|i| { let s = s.clone(); thread::spawn(move || transfers(s, i)) }));
    others.push(thread::spawn({
        let s = s.clone();
        move || {
            let mut large = false;
            while s.sleep(total / 48) {
                burst(&s, if large { 96 } else { 32 }, total / 480);
                large = !large;
            }
        }
    }));

    let mut csv = fs::File::create(cfg.telemetry_dir.join("soak60.csv")).unwrap();
    writeln!(csv, "elapsed_s,phase,ops_per_s,read_p50_us,read_p99_us,read_p999_us,write_p50_us,write_p99_us,write_p999_us,rss_mib,private_mib,cpu_pct,threads,fds,disk_mib,wal_bytes,pool_pages,versions,version_bytes,snapshots,statuses,checkpoints,checkpoint_us,sessions,conflicts,problems").unwrap();
    let mut probe = PgClient::connect(srv.addr, "postgres", None, "dovetail").unwrap();
    probe.set_read_timeout(Some(Duration::from_secs(120))).unwrap();
    let step = (total / 60).min(Duration::from_secs(10));
    let (mut last_ops, mut last_t, mut last_cpu, mut last_print) = (0, Instant::now(), m0.cpu_ms, Instant::now());
    let mut stuck = 0;
    while s.running() && s.started.elapsed() < total {
        s.sleep(step);
        let elapsed = s.started.elapsed();
        let phase = if elapsed < total / 4 { 1 } else if elapsed < total * 3 / 4 { 2 } else { 3 };
        s.phase.store(phase, Relaxed);
        let seconds = last_t.elapsed().as_secs_f64();
        last_t = Instant::now();
        let ops = s.ops.load(Relaxed);
        let rate = (ops - last_ops) as f64 / seconds;
        stuck = if ops == last_ops { stuck + 1 } else { 0 };
        last_ops = ops;
        if stuck >= 12 {
            s.problem("no operation has ended for a long time".into());
            s.stop.store(true, Relaxed);
        }
        let m = srv.metrics();
        if m.rss_bytes == 0 {
            s.problem("the server process is gone".into());
            s.stop.store(true, Relaxed);
        }
        let r = summarize_us(&mut std::mem::take(&mut *s.reads.lock().unwrap()));
        let w = summarize_us(&mut std::mem::take(&mut *s.writes.lock().unwrap()));
        let d = stats(&mut probe, "PRAGMA dovetail_stats");
        let p = stats(&mut probe, "SHOW dovetail_pgwire_stats");
        let g = |k: &str| d.get(k).copied().unwrap_or(-1);
        let cpu = (m.cpu_ms - last_cpu) / seconds / 10.0;
        last_cpu = m.cpu_ms;
        let disk = mib(total_db_disk_bytes(&path) as usize);
        writeln!(
            csv,
            "{:.0},{phase},{rate:.0},{:.0},{:.0},{:.0},{:.0},{:.0},{:.0},{:.1},{:.1},{cpu:.0},{},{},{disk:.1},{},{},{},{},{},{},{},{},{},{},{}",
            elapsed.as_secs_f64(), r.p50_us, r.p99_us, r.p999_us, w.p50_us, w.p99_us, w.p999_us,
            mib(m.rss_bytes), mib(m.private_bytes), m.threads, m.handles_or_fds,
            g("wal_bytes"), g("buffer_pool_used_pages"), g("version_store_entries"), g("version_store_bytes"),
            g("active_snapshots"), g("txn_statuses_len"), g("checkpoints_completed"), g("last_checkpoint_us"),
            p.get("active_sessions").copied().unwrap_or(-1), s.conflicts.load(Relaxed), s.problems.load(Relaxed)
        ).unwrap();
        if last_print.elapsed() > Duration::from_secs(300).min(total / 12) {
            last_print = Instant::now();
            println!("{:>6.0} s phase {phase}: {rate:.0} ops/s, read p99 {:.0} us, write p99 {:.0} us, RSS {:.0} MiB, disk {disk:.0} MiB, versions {}, problems {}",
                elapsed.as_secs_f64(), r.p99_us, w.p99_us, mib(m.rss_bytes), g("version_store_entries"), s.problems.load(Relaxed));
        }
    }
    s.stop.store(true, Relaxed);
    let elapsed_ms = s.started.elapsed().as_secs_f64() * 1e3;
    let clients: Vec<Option<Client>> = clients.into_iter().map(|c| c.join().ok()).collect();
    for t in others {
        if t.join().is_err() {
            s.problem("a helper thread failed".into());
        }
    }
    for (kind, [count, total, longest]) in KINDS.iter().zip(&s.times) {
        let (n, total) = (count.load(Relaxed), total.load(Relaxed));
        println!("{kind:>17}: {n:>10}, {:>8.0} us on average, {:>8.1} ms at most", total as f64 / n.max(1) as f64, longest.load(Relaxed) as f64 / 1e3);
    }
    let mut result = String::new();
    let mut m1 = srv.metrics();
    if clients.iter().all(Option::is_some) {
        let mut clients: Vec<Client> = clients.into_iter().flatten().collect();
        // What is left without load, before and after a checkpoint.
        thread::sleep(Duration::from_secs(2));
        let before = srv.metrics();
        let d = stats(&mut probe, "PRAGMA dovetail_stats");
        if d.get("active_snapshots") != Some(&0) {
            s.problem(format!("snapshots left after the load: {:?}", d.get("active_snapshots")));
        }
        if let Some(e) = probe.simple_query("CHECKPOINT").ok().and_then(|r| r.first_error().cloned()) {
            s.problem(format!("last checkpoint: {}", e.message));
        }
        // Memory that large queries have left is given back within seconds.
        thread::sleep(Duration::from_secs(12));
        m1 = srv.metrics();
        let d = stats(&mut probe, "PRAGMA dovetail_stats");
        // Changes that exist only in the log when the server is killed.
        for c in &mut clients {
            for _ in 0..200 {
                c.step(2);
            }
        }
        srv.stop();
        println!("server killed, comparing all rows");
        let (wrong, summary) = verify(&path, &s, &clients);
        for w in wrong {
            s.problem(format!("END: {w}"));
        }
        result = format!(
            "{summary} | RSS start {:.0}, end {:.0}, after checkpoint {:.0} MiB, versions left {}, FDs {} -> {}",
            mib(m0.rss_bytes), mib(before.rss_bytes), mib(m1.rss_bytes),
            d.get("version_store_entries").copied().unwrap_or(-1), m0.handles_or_fds, m1.handles_or_fds
        );
    } else {
        s.problem("a client failed, the rows were not compared".into());
        srv.stop();
    }
    let problems = s.problems.load(Relaxed);
    let ops = s.ops.load(Relaxed);
    let complete = s.cancelled.load(Relaxed) > 0 && s.snapshots.load(Relaxed) > 0 && s.transfers.load(Relaxed) > 0 && elapsed_ms >= total.as_secs_f64() * 1e3;
    if problems == 0 {
        cleanup_db(&path);
    }
    ScenarioReport {
        id: 60,
        name: format!("Endurance, three phases, {} s", total.as_secs()),
        category: "reliability".into(),
        status: if problems == 0 && complete { Status::Pass } else { Status::Fail },
        elapsed_ms,
        primary_metric: format!("{:.0} ops/s", ops as f64 / elapsed_ms * 1e3),
        p50_us: 0.0,
        p95_us: 0.0,
        p99_us: 0.0,
        server_rss_mib: mib(m1.rss_bytes),
        server_peak_rss_mib: mib(m1.peak_rss_bytes),
        server_cpu_ms: m1.cpu_ms - m0.cpu_ms,
        server_threads: m1.threads,
        server_handles: m1.handles_or_fds,
        details: format!(
            "{ops} ops, {problems} problems, {} conflicts repeated, {} transfers, {} rollbacks, {} cancelled, {} long snapshots, {} reconnects | {result} | first problems: {:?}",
            s.conflicts.load(Relaxed), s.transfers.load(Relaxed), s.rollbacks.load(Relaxed), s.cancelled.load(Relaxed),
            s.snapshots.load(Relaxed), s.reconnects.load(Relaxed), s.first_problems.lock().unwrap().iter().take(5).collect::<Vec<_>>()
        ),
    }
}
