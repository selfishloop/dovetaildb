//! One client: login, simple and extended queries, and COPY.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use dovetail_common::unicode::Charset;
use dovetail_common::{DovetailError, QueryCancelGuard, Result, SqlType, Value};
use dovetail_db::{Activity, Args, Connection, Notice, Notification, PreparedStatement, Sink, SqlRowCursor};
use dovetail_query::cast::Names;
use dovetail_sql::{parse_sql_batch, CopyDirection, CopyStmt, Expr, Statement, TransactionModes};

use crate::value;
use crate::wire::{self, put, StartupPacket};
use crate::{CancelRegistry, Databases, PgServerConfig};

/// The output is sent when it is longer than this, or when the client waits for it.
const FULL: usize = 60 << 10;
/// What a connection keeps of its buffers when it has nothing to do.
const KEPT: usize = 8 << 10;

/// Settings whose values clients are told, also when they change.
const REPORTED: &[&str] = &[
    "server_version", "server_encoding", "client_encoding", "DateStyle", "TimeZone", "IntervalStyle", "integer_datetimes",
    "standard_conforming_strings", "is_superuser", "application_name", "default_transaction_read_only", "search_path",
];

const ABORTED: &str = "current transaction is aborted, commands ignored until end of transaction block";

fn error<T>(code: &'static str, message: impl Into<String>) -> Result<T> {
    Err(DovetailError::sql(code, message))
}

/// A message that does not follow the protocol.
fn violation(e: io::Error) -> DovetailError {
    DovetailError::sql("08P01", e.to_string())
}

/// What is sent to the client.
struct Output<W> {
    buf: Vec<u8>,
    line: Arc<Mutex<Line<W>>>,
    /// The client is gone.
    is_broken: bool,
}

struct Line<W> {
    to: W,
    /// The client has its turn outside of a transaction. Only then may a [`Messenger`] write.
    is_idle: bool,
    /// For the messages of a [`Messenger`].
    charset: Option<Charset>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

impl<W: Write> Line<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<()> {
        self.to.write_all(bytes).and_then(|()| self.to.flush())
    }
}

/// What a [`Messenger`] waits for.
#[derive(Default)]
struct Signal {
    /// If there are messages, and if the connection ends.
    state: Mutex<(bool, bool)>,
    changed: Condvar,
}

impl Signal {
    fn set(&self, f: impl FnOnce(&mut (bool, bool))) {
        f(&mut lock(&self.state));
        self.changed.notify_one();
    }

    /// Returns false at the end.
    fn wait(&self) -> bool {
        let mut state = lock(&self.state);
        while !state.0 && !state.1 {
            state = self.changed.wait(state).unwrap_or_else(|e| e.into_inner());
        }
        state.0 = false;
        !state.1
    }
}

/// A thread that sends messages of `NOTIFY` to a client that listens and has nothing else to do, while
/// the thread of the connection waits for the client. Without `LISTEN` there is none.
struct Messenger {
    signal: Arc<Signal>,
    thread: Option<JoinHandle<()>>,
}

impl Messenger {
    fn start<W: Write + Send + 'static>(conn: &mut Connection, line: Arc<Mutex<Line<W>>>) -> io::Result<Messenger> {
        let signal = Arc::new(Signal::default());
        let (inbox, own) = (conn.inbox(), signal.clone());
        let work = move || {
            while own.wait() {
                let mut line = lock(&line);
                // Else the connection itself sends them before the next turn of the client.
                if line.is_idle {
                    // If the client is gone, the other thread notices it.
                    let messages = messages(inbox.take(), line.charset);
                    let _ = line.write(&messages);
                }
            }
        };
        let thread = std::thread::Builder::new().name("dovetail-notify".into()).stack_size(256 << 10).spawn(work)?;
        let wake = signal.clone();
        conn.on_notification(Arc::new(move || wake.set(|state| state.0 = true)));
        Ok(Messenger { signal, thread: Some(thread) })
    }
}

impl Drop for Messenger {
    fn drop(&mut self) {
        self.signal.set(|state| state.1 = true);
        self.thread.take().map(JoinHandle::join);
    }
}

fn messages(all: Vec<Notification>, charset: Option<Charset>) -> Vec<u8> {
    let mut out = vec![];
    all.iter().for_each(|message| wire::put_notification(&mut out, message, charset));
    out
}

impl<W: Write> Output<W> {
    fn send(&mut self) -> io::Result<()> {
        let result = lock(&self.line).write(&self.buf);
        self.buf.clear();
        self.is_broken |= result.is_err();
        result
    }
}

/// A statement that was parsed.
struct Parsed {
    /// The catalog for which the types are right
    version: Cell<u64>,
    /// `None` for an empty text.
    prepared: Option<PreparedStatement>,
    /// The types that the client has given.
    declared: Vec<SqlType>,
    params: RefCell<Vec<SqlType>>,
    columns: Vec<(String, SqlType)>,
}

enum State {
    New,
    /// The client takes the rows in parts.
    Open(SqlRowCursor),
    Done,
}

struct Portal {
    parsed: Rc<Parsed>,
    values: Vec<Value>,
    /// If the columns are binary
    formats: Vec<bool>,
    state: State,
}

/// Sends rows.
struct Rows<'a, W> {
    out: &'a mut Output<W>,
    /// The columns that the client knows, or `None` if it has to be told.
    known: Option<&'a [(String, SqlType)]>,
    formats: &'a [bool],
    charset: Option<Charset>,
    types: Vec<SqlType>,
    count: u64,
    /// The statement gives rows only to programs that embed the database.
    is_silent: bool,
}

/// The plan was made again, and the client expects something else.
fn check_columns(known: &[(String, SqlType)], columns: &[(String, SqlType)]) -> Result<()> {
    if known != columns {
        return error("0A000", "cached plan must not change result type");
    }
    Ok(())
}

fn put_row(out: &mut Vec<u8>, row: &[Value], types: &[SqlType], formats: &[bool], names: &dyn Names, charset: Option<Charset>) -> Result<()> {
    wire::message(out, b'D', |out| {
        out.extend((row.len() as i16).to_be_bytes());
        for (i, (value, ty)) in row.iter().zip(types).enumerate() {
            value::write_sized(out, value, |out| match formats.get(i) {
                Some(true) => value::write_binary(out, value, ty, names, charset),
                _ => {
                    let start = out.len();
                    value::write_text(out, value, ty, names);
                    wire::recode(out, start, charset)
                }
            })?;
        }
        Ok(())
    })
}

impl<W: Write> Sink for Rows<'_, W> {
    fn start(&mut self, columns: &[(String, SqlType)]) -> Result<()> {
        if self.is_silent {
            return Ok(());
        }
        match self.known {
            Some(known) => check_columns(known, columns)?,
            None => wire::put_row_description(&mut self.out.buf, columns, self.formats, self.charset)?,
        }
        self.types = columns.iter().map(|c| c.1.clone()).collect();
        Ok(())
    }

    fn row(&mut self, row: &mut Vec<Value>, names: &dyn Names) -> Result<bool> {
        if !self.is_silent {
            put_row(&mut self.out.buf, row, &self.types, self.formats, names, self.charset)?;
            self.count += 1;
        }
        Ok(true)
    }

    fn is_full(&self) -> bool {
        self.out.buf.len() >= FULL
    }

    fn flush(&mut self) -> Result<()> {
        Ok(self.out.send()?)
    }
}

/// Gives every call of `write` to the client as a line of COPY.
struct CopyOut<'a, W>(&'a mut Output<W>);

impl<W: Write> Write for CopyOut<'_, W> {
    fn write(&mut self, line: &[u8]) -> io::Result<usize> {
        put(&mut self.0.buf, b'd', line);
        Ok(line.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.send()
    }
}

/// Reads what the client sends for COPY.
struct CopyIn<'a, R> {
    from: &'a mut BufReader<R>,
    charset: Option<Charset>,
    data: Vec<u8>,
    at: usize,
    is_done: bool,
    /// Why it has ended too early
    failure: Option<DovetailError>,
}

impl<R: Read> CopyIn<'_, R> {
    fn fail<T>(&mut self, code: &'static str, message: String) -> io::Result<T> {
        self.is_done = true;
        self.failure = Some(DovetailError::sql(code, message));
        Err(io::Error::other("COPY has ended"))
    }
}

impl<R: Read> Read for CopyIn<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let count = self.fill_buf()?.read(buf)?;
        self.consume(count);
        Ok(count)
    }
}

impl<R: Read> BufRead for CopyIn<'_, R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        while self.at == self.data.len() && !self.is_done {
            self.at = 0;
            match wire::read_frontend_message_into(self.from, &mut self.data)? {
                Some(b'd') => {}
                Some(b'c') => {
                    self.data.clear();
                    self.is_done = true;
                }
                Some(b'f') => {
                    let reason = read_text(&self.data, &mut 0, self.charset).unwrap_or_default();
                    return self.fail("57014", format!("COPY from stdin failed: {reason}"));
                }
                Some(b'H' | b'S') => self.data.clear(),
                Some(tag) => return self.fail("08P01", format!("unexpected message type 0x{tag:02X} during COPY from stdin")),
                None => return Err(io::ErrorKind::UnexpectedEof.into()),
            }
        }
        Ok(&self.data[self.at..])
    }

    fn consume(&mut self, count: usize) {
        self.at += count;
    }
}

/// A text of the client that ends with a zero byte.
fn read_text(body: &[u8], pos: &mut usize, charset: Option<Charset>) -> Result<String> {
    match charset {
        Some(charset) => charset.decode(wire::read_until_zero(body, pos).map_err(violation)?),
        None => wire::read_cstr(body, pos).map_err(violation),
    }
}

struct ActiveConnGuard(Arc<AtomicUsize>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CancelRegGuard {
    cancels: CancelRegistry,
    pid: i32,
}

impl Drop for CancelRegGuard {
    fn drop(&mut self) {
        self.cancels.lock().unwrap().remove(&self.pid);
    }
}

/// A stream that others can set up while this one reads.
struct Shared<S>(Arc<S>);

impl<S> Read for Shared<S>
where
    for<'s> &'s S: Read,
{
    fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
        (&*self.0).read(to)
    }
}

/// Serves a client until it goes away.
pub fn handle_client(stream: TcpStream, databases: Arc<Databases>, config: Arc<PgServerConfig>, active: Arc<AtomicUsize>, cancels: CancelRegistry) {
    let _ = stream.set_nodelay(true);
    let Ok(input) = stream.try_clone() else { return };
    // On Windows a time limit holds only for the handle on which it is set, not for clones.
    let timer = Arc::new(input);
    let input = Shared(timer.clone());
    handle_client_io(BufReader::new(input), stream, &move |limit| drop(timer.set_read_timeout(limit)), databases, config, active, cancels);
}

#[cfg(unix)]
pub fn handle_unix_client(
    stream: std::os::unix::net::UnixStream,
    databases: Arc<Databases>,
    config: Arc<PgServerConfig>,
    active: Arc<AtomicUsize>,
    cancels: CancelRegistry,
) {
    let Ok(input) = stream.try_clone() else { return };
    // On Windows a time limit holds only for the handle on which it is set, not for clones.
    let timer = Arc::new(input);
    let input = Shared(timer.clone());
    handle_client_io(BufReader::new(input), stream, &move |limit| drop(timer.set_read_timeout(limit)), databases, config, active, cancels);
}

/// Serves a client on any kind of stream. `set_limit` sets how long reading may take.
pub fn handle_client_io<R: Read, W: Write + Send + 'static>(
    mut input: BufReader<R>,
    to: W,
    set_limit: &dyn Fn(Option<Duration>),
    databases: Arc<Databases>,
    config: Arc<PgServerConfig>,
    active: Arc<AtomicUsize>,
    cancels: CancelRegistry,
) {
    let line = Arc::new(Mutex::new(Line { to, is_idle: false, charset: None }));
    let mut out = Output { buf: vec![], line, is_broken: false };
    let (minor, params) = loop {
        match wire::read_startup_packet(&mut input) {
            Ok(Some(StartupPacket::SslRequest | StartupPacket::GssEncRequest)) => {
                // There is no encryption, and the client may go on without it.
                out.buf.push(b'N');
                if out.send().is_err() {
                    return;
                }
            }
            Ok(Some(StartupPacket::CancelRequest { pid, secret })) => {
                let cancels = cancels.lock().unwrap();
                if let Some((_, flag)) = cancels.get(&pid).filter(|(own, _)| *own == secret) {
                    flag.store(true, Ordering::Relaxed);
                }
                return;
            }
            Ok(Some(StartupPacket::Startup { minor, params })) => break (minor, params),
            Ok(None) | Err(_) => return,
        }
    };
    let _active = ActiveConnGuard(active.clone());
    let is_full = active.fetch_add(1, Ordering::AcqRel) >= config.max_connections;
    let login = match is_full {
        true => error("53300", "sorry, too many clients already"),
        false => log_in(&mut input, &mut out, &databases, &config, minor, params),
    };
    let (conn, user) = match login {
        Ok(login) => login,
        Err(e) => {
            wire::put_problem(&mut out.buf, b'E', "FATAL", &e, None);
            let _ = out.send();
            return;
        }
    };

    let pid = conn.id() as i32;
    // The keys of the hasher are random.
    let secret = RandomState::new().hash_one(pid) as i32;
    let cancel = Arc::new(AtomicBool::new(false));
    cancels.lock().unwrap().insert(pid, (secret, cancel.clone()));
    let _registered = CancelRegGuard { cancels: cancels.clone(), pid };

    let activity = conn.show(cancel.clone());

    put(&mut out.buf, b'R', &[0; 4]);
    wire::put_parameter_status(&mut out.buf, "session_authorization", &user, conn.charset());
    wire::put_parameter_status(&mut out.buf, "in_hot_standby", "off", None);
    let mut session = Session {
        messenger: None,
        is_ready: false,
        portals: HashMap::new(),
        parsed: HashMap::new(),
        conn,
        databases,
        input,
        out,
        aborted: None,
        is_skipping: false,
        is_lost: false,
        activity,
        cancel,
        cancels,
        active,
        reported: vec![String::new(); REPORTED.len()],
        reported_version: u64::MAX,
        charset: None,
        charset_version: u64::MAX,
        log_queries: config.log_queries,
    };
    session.report_settings();
    put(&mut session.out.buf, b'K', &[pid.to_be_bytes(), secret.to_be_bytes()].concat());
    session.ready();
    session.serve(set_limit);
}

/// Checks who it is and applies the settings that a client may send with its name.
fn log_in<R: Read, W: Write>(
    input: &mut BufReader<R>,
    out: &mut Output<W>,
    databases: &Arc<Databases>,
    config: &PgServerConfig,
    minor: u32,
    params: Vec<(String, String)>,
) -> Result<(Connection, String)> {
    let find = |name: &str| params.iter().find(|p| p.0 == name).map(|p| p.1.clone()).filter(|v| !v.is_empty());
    let Some(user) = find("user") else { return error("28000", "no PostgreSQL user name specified in startup packet") };
    let unknown: Vec<&String> = params.iter().map(|p| &p.0).filter(|name| name.starts_with("_pq_.")).collect();
    if minor > 0 || !unknown.is_empty() {
        // The newest version that is understood, and what is not.
        let mut body = [0i32.to_be_bytes(), (unknown.len() as i32).to_be_bytes()].concat();
        unknown.iter().for_each(|name| body.extend(name.bytes().chain([0])));
        put(&mut out.buf, b'v', &body);
    }
    if let Some(password) = &config.password {
        put(&mut out.buf, b'R', &3i32.to_be_bytes());
        out.send()?;
        let given = match wire::read_frontend_message(input)? {
            Some((b'p', body)) => wire::read_cstr(&body, &mut 0).unwrap_or_default(),
            _ => return error("08P01", "expected password response"),
        };
        if !wire::constant_time_eq(given.as_bytes(), password.as_bytes()) || user != config.username {
            return error("28P01", format!("password authentication failed for user \"{user}\""));
        }
    } else if user != config.username {
        return error("28000", format!("role \"{user}\" does not exist"));
    }
    let database = find("database").unwrap_or_else(|| user.clone());
    let mut conn = Connection::for_client(databases.find(&database)?, &user, &database);
    let all = databases.clone();
    conn.set_databases(Arc::new(move || all.names()));
    conn.start_as("server_version", &config.server_version);
    if config.read_only {
        conn.start_as("default_transaction_read_only", "on");
        conn.start_as("transaction_read_only", "on");
    }
    for (name, value) in &params {
        match &name[..] {
            "user" | "database" => {}
            "replication" if ["false", "off", "no", "0"].contains(&&value[..]) => {}
            "replication" => return Err(DovetailError::unsupported("replication")),
            "options" => {
                for (name, value) in options(value)? {
                    conn.start_with(&name, &value)?;
                }
            }
            name if name.starts_with("_pq_.") => {}
            name => conn.start_with(name, value)?,
        }
    }
    Ok((conn, user))
}

/// The settings in `-c name=value --name=value`. A backslash stands before a space in a value.
fn options(text: &str) -> Result<Vec<(String, String)>> {
    let (mut words, mut word, mut chars) = (vec![], String::new(), text.chars());
    while let Some(c) = chars.next() {
        match c {
            '\\' => word.extend(chars.next()),
            c if c.is_whitespace() => words.push(std::mem::take(&mut word)),
            c => word.push(c),
        }
    }
    words.push(word);
    let mut words = words.into_iter().filter(|w| !w.is_empty());
    let mut found = vec![];
    while let Some(word) = words.next() {
        let setting = match (word.strip_prefix("--"), word.strip_prefix("-c")) {
            (Some(setting), _) => setting.to_owned(),
            (_, Some("")) => words.next().unwrap_or_default(),
            (_, Some(setting)) => setting.to_owned(),
            _ => String::new(),
        };
        let Some((name, value)) = setting.split_once('=') else {
            return error("42601", format!("invalid command-line argument for server process: {word}"));
        };
        found.push((name.replace('-', "_"), value.to_owned()));
    }
    Ok(found)
}

/// If the statement ends an aborted transaction, or a part of it.
fn is_exit(stmt: &Statement) -> bool {
    matches!(stmt, Statement::Commit { .. } | Statement::Rollback { .. } | Statement::RollbackToSavepoint(_))
}

/// If only messages follow until Sync that run nothing, so that the statement is a transaction of its own.
fn ends_here(mut waiting: &[u8]) -> bool {
    loop {
        let [tag, a, b, c, d, ..] = *waiting else { return false };
        match tag {
            b'S' => return true,
            b'C' | b'H' => {}
            _ => return false,
        }
        let len = u32::from_be_bytes([a, b, c, d]) as usize + 1;
        waiting = waiting.get(len..).unwrap_or_default();
    }
}

struct Session<R, W> {
    /// Before `conn`, whose messages it takes.
    messenger: Option<Messenger>,
    /// The client has got the message that it is its turn, and has said nothing since.
    is_ready: bool,
    /// Before `conn`, so that open cursors are gone before it.
    portals: HashMap<String, Portal>,
    parsed: HashMap<String, Rc<Parsed>>,
    conn: Connection,
    databases: Arc<Databases>,
    input: BufReader<R>,
    out: Output<W>,
    /// After an error in a transaction: what the transaction was like. Only its end is accepted.
    aborted: Option<TransactionModes>,
    /// After an error in the extended protocol, until Sync
    is_skipping: bool,
    /// Nobody knows what the client expects next.
    is_lost: bool,
    activity: Arc<Activity>,
    cancel: Arc<AtomicBool>,
    cancels: CancelRegistry,
    active: Arc<AtomicUsize>,
    /// The values of `REPORTED` that the client knows, and when they were compared.
    reported: Vec<String>,
    reported_version: u64,
    /// What the client's texts are in, and when that was looked up.
    charset: Option<Charset>,
    charset_version: u64,
    log_queries: bool,
}

impl<R: Read, W: Write + Send + 'static> Session<R, W> {
    /// What the client's texts are in now, or `None` for UTF8.
    fn charset(&mut self) -> Option<Charset> {
        let version = self.conn.settings_version();
        if version != self.charset_version {
            self.charset_version = version;
            self.charset = self.conn.charset();
        }
        self.charset
    }

    fn text(&mut self, body: &[u8], pos: &mut usize) -> Result<String> {
        read_text(body, pos, self.charset())
    }

    fn serve(&mut self, set_limit: &dyn Fn(Option<Duration>)) {
        let mut body = vec![];
        while !self.out.is_broken {
            let is_open = self.aborted.is_some() || self.conn.in_transaction();
            let limit = if is_open { self.conn.time_limit("idle_in_transaction_session_timeout") } else { None };
            if limit.is_some() {
                set_limit(limit);
            }
            let may_get_messages = self.messenger.is_some() && self.is_ready && !is_open;
            if may_get_messages {
                let charset = self.charset();
                let mut line = lock(&self.out.line);
                line.is_idle = true;
                line.charset = charset;
                // Some may have come since the last look, when the other thread was not allowed to send them.
                let waiting = messages(self.conn.take_notifications(), charset);
                if !waiting.is_empty() && line.write(&waiting).is_err() {
                    return;
                }
            }
            let read = wire::read_frontend_message_into(&mut self.input, &mut body);
            if may_get_messages {
                lock(&self.out.line).is_idle = false;
            }
            self.is_ready = false;
            if limit.is_some() {
                set_limit(None);
            }
            let tag = match read {
                Ok(Some(tag)) => tag,
                Ok(None) => return,
                Err(e) => {
                    let reason = match e.kind() {
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
                            DovetailError::sql("25P03", "terminating connection due to idle-in-transaction timeout")
                        }
                        io::ErrorKind::InvalidData => violation(e),
                        _ => return,
                    };
                    return self.end(&reason);
                }
            };
            if self.is_skipping && !matches!(tag, b'S' | b'X') {
                continue;
            }
            let result = match tag {
                b'Q' => {
                    self.simple(&body);
                    Ok(())
                }
                b'P' => self.parse(&body),
                b'B' => self.bind(&body),
                b'D' => self.describe(&body),
                b'E' => self.execute(&body),
                b'C' => self.close(&body),
                b'H' => {
                    let _ = self.out.send();
                    Ok(())
                }
                b'S' => {
                    self.sync();
                    Ok(())
                }
                b'X' => return,
                // What is left of a COPY that has failed.
                b'd' | b'c' | b'f' => Ok(()),
                b'F' => {
                    self.fail(&DovetailError::unsupported("the function call message"));
                    self.ready();
                    Ok(())
                }
                tag => return self.end(&DovetailError::sql("08P01", format!("invalid frontend message type {tag}"))),
            };
            if let Err(e) = result {
                self.fail(&e);
                self.is_skipping = true;
                // The client may wait for it before it sends Sync.
                let _ = self.out.send();
            }
            if self.out.buf.len() >= FULL {
                let _ = self.out.send();
            }
            if body.capacity() > 2 * KEPT {
                body = vec![];
            }
        }
    }

    /// Tells the client why its connection ends.
    fn end(&mut self, reason: &DovetailError) {
        let charset = self.charset();
        wire::put_problem(&mut self.out.buf, b'E', "FATAL", reason, charset);
        let _ = self.out.send();
    }

    /// Reports an error and undoes the transaction in which it happened.
    fn fail(&mut self, e: &DovetailError) {
        if self.log_queries {
            eprintln!("[pgwire #{}] ERROR {}: {e}", self.conn.id(), e.sqlstate());
        }
        self.put_notices();
        let charset = self.charset();
        wire::put_problem(&mut self.out.buf, b'E', "ERROR", e, charset);
        if self.is_lost {
            self.end(&DovetailError::sql("08P01", "terminating connection because protocol synchronization was lost"));
            self.out.is_broken = true;
        }
        if self.aborted.is_some() {
            return;
        }
        if self.conn.in_transaction() {
            self.aborted = Some(TransactionModes {
                read_only: Some(self.conn.setting("transaction_read_only").as_deref() == Some("on")),
                isolation: ["read uncommitted", "read committed", "repeatable read", "serializable"]
                    .into_iter()
                    .find(|level| self.conn.setting("transaction_isolation").as_deref() == Some(level)),
                is_start: false,
            });
            // Its locks are free from now on, unless it can still go back to a savepoint.
            if !self.conn.has_savepoints() {
                self.portals.clear();
                let _ = self.conn.rollback();
            }
        } else if let Err(e) = self.conn.end_implicit(false) {
            wire::put_problem(&mut self.out.buf, b'N', "WARNING", &e, charset);
        }
    }

    fn put_notices(&mut self) {
        let notices = self.conn.take_notices();
        if notices.is_empty() || self.conn.setting("client_min_messages").as_deref() == Some("error") {
            return;
        }
        let charset = self.charset();
        for (code, message) in notices as Vec<Notice> {
            let severity = if code.starts_with("25") { "WARNING" } else { "NOTICE" };
            if severity == "WARNING" || self.conn.setting("client_min_messages").as_deref() != Some("warning") {
                wire::put_problem(&mut self.out.buf, b'N', severity, &DovetailError::sql(code, message), charset);
            }
        }
    }

    fn report_settings(&mut self) {
        let version = self.conn.settings_version();
        if version == self.reported_version {
            return;
        }
        self.reported_version = version;
        let charset = self.charset();
        for (name, told) in REPORTED.iter().zip(&mut self.reported) {
            let value = self.conn.setting(&name.to_ascii_lowercase()).unwrap_or_default();
            if *told != value || version == 0 {
                wire::put_parameter_status(&mut self.out.buf, name, &value, charset);
                *told = value;
            }
        }
    }

    /// Tells the client that it is its turn.
    fn ready(&mut self) {
        if self.out.is_broken {
            return;
        }
        self.report_settings();
        let state = match self.aborted {
            Some(_) => b'E',
            None if self.conn.in_transaction() => b'T',
            None => b'I',
        };
        self.activity.wait(match state {
            b'E' => "idle in transaction (aborted)",
            b'T' => "idle in transaction",
            _ => "idle",
        });
        if state == b'I' && self.conn.is_listening() {
            if self.messenger.is_none() {
                // Without the thread, messages come with the next answer.
                self.messenger = Messenger::start(&mut self.conn, self.out.line.clone()).ok();
            }
            let charset = self.charset();
            self.out.buf.extend(messages(self.conn.take_notifications(), charset));
        }
        put(&mut self.out.buf, b'Z', &[state]);
        let _ = self.out.send();
        self.out.buf.shrink_to(KEPT);
        self.is_ready = true;
    }

    // -----------------------------------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------------------------------

    /// Runs a statement and sends its result. `known` are the columns that the client already knows.
    fn run(&mut self, prepared: &PreparedStatement, args: Args, known: Option<&[(String, SqlType)]>, formats: &[bool]) -> Result<()> {
        let stmt = &prepared.stmt;
        if self.aborted.is_some() {
            return self.run_aborted(prepared);
        }
        if let Statement::Execute { name, args } = stmt {
            let (target, values) = self.executed(name, args)?;
            let Some(prepared) = &target.prepared else { return Ok(()) };
            let types = target.params.borrow().clone();
            let args = Args::Typed { declared: &target.declared, types: &types, values: &values };
            return self.run(prepared, args, known, formats);
        }
        self.activity.begin(&prepared.sql);
        self.cancel.store(false, Ordering::Relaxed);
        let _cancel = QueryCancelGuard::enter(self.cancel.clone());
        let charset = self.charset();
        let tag = match stmt {
            Statement::Copy(copy) if copy.path.is_none() => stmt.command_tag(self.copy(copy)?),
            Statement::Prepare { name, types, statement } => {
                let prepared = PreparedStatement::new((**statement).clone(), "");
                let types = self.conn.known_types(types)?;
                self.keep(name.clone(), Some(prepared), types)?;
                stmt.command_tag(0)
            }
            Statement::Deallocate(Some(name)) => {
                if self.parsed.remove(name).is_none() {
                    return error("26000", format!("prepared statement \"{name}\" does not exist"));
                }
                stmt.command_tag(0)
            }
            Statement::CreateDatabase { name } => {
                self.conn.check_no_transaction("CREATE DATABASE")?;
                self.databases.create(name)?;
                stmt.command_tag(0)
            }
            Statement::DropDatabase { name, if_exists } => {
                self.conn.check_no_transaction("DROP DATABASE")?;
                if !self.databases.remove(name, *if_exists, self.conn.database_name())? {
                    self.conn.notice("00000", format!("database \"{name}\" does not exist, skipping"));
                }
                stmt.command_tag(0)
            }
            Statement::ShowSetting(name) if name == "dovetail_pgwire_stats" => {
                let sessions = Value::Int64(self.active.load(Ordering::Relaxed) as i64);
                let cancels = Value::Int64(self.cancels.lock().unwrap().len() as i64);
                let columns = [("metric".to_owned(), SqlType::Text), ("value".to_owned(), SqlType::Int8)];
                let mut rows = Rows { out: &mut self.out, known, formats, charset, types: vec![], count: 0, is_silent: false };
                self.conn.with_names(|names| {
                    rows.start(&columns)?;
                    rows.row(&mut vec![Value::Text("active_sessions".into()), sessions], names)?;
                    rows.row(&mut vec![Value::Text("cancel_registry_size".into()), cancels], names)
                })?;
                stmt.command_tag(2)
            }
            stmt => {
                let is_silent = is_silent(stmt);
                let mut rows = Rows { out: &mut self.out, known, formats, charset, types: vec![], count: 0, is_silent };
                let changed = self.conn.run(prepared, args, &mut rows)?;
                stmt.command_tag(if matches!(stmt, Statement::Select(_)) { rows.count } else { changed })
            }
        };
        match stmt {
            Statement::Commit { .. } | Statement::Rollback { .. } => self.portals.clear(),
            Statement::Deallocate(None) => self.parsed.clear(),
            Statement::DiscardAll => {
                self.parsed.clear();
                self.portals.clear();
            }
            _ => {}
        }
        self.put_notices();
        wire::put_command_complete(&mut self.out.buf, &tag);
        Ok(())
    }

    fn run_aborted(&mut self, prepared: &PreparedStatement) -> Result<()> {
        match &prepared.stmt {
            Statement::Commit { chain } | Statement::Rollback { chain } => {
                self.portals.clear();
                if self.conn.in_transaction() {
                    self.conn.rollback()?;
                }
                let modes = self.aborted.take().unwrap_or_default();
                if *chain {
                    self.conn.execute_stmt(&Statement::Begin(modes), &[])?;
                }
            }
            Statement::RollbackToSavepoint(name) if self.conn.in_transaction() => {
                self.conn.rollback_to_savepoint(name)?;
                self.aborted = None;
            }
            Statement::RollbackToSavepoint(name) => return error("3B001", format!("savepoint \"{name}\" does not exist")),
            _ => return error("25P02", ABORTED),
        }
        wire::put_command_complete(&mut self.out.buf, "ROLLBACK");
        Ok(())
    }

    /// Returns the number of rows.
    fn copy(&mut self, copy: &CopyStmt) -> Result<u64> {
        let columns = self.conn.copy_columns(copy)?.len();
        // Text for all together, and for every column.
        let head = [&[0][..], &(columns as i16).to_be_bytes(), &vec![0; 2 * columns]].concat();
        if copy.direction == CopyDirection::To {
            put(&mut self.out.buf, b'H', &head);
            let count = self.conn.copy_to(copy, &mut CopyOut(&mut self.out))?;
            put(&mut self.out.buf, b'c', &[]);
            return Ok(count);
        }
        put(&mut self.out.buf, b'G', &head);
        self.out.send()?;
        let charset = self.charset();
        let mut from = CopyIn { from: &mut self.input, charset, data: vec![], at: 0, is_done: false, failure: None };
        let mut result = self.conn.copy_from(copy, &mut from);
        // The data may have ended with a line `\.`.
        while result.is_ok() && !from.is_done {
            match from.fill_buf().map(<[u8]>::len) {
                Ok(len) => from.consume(len),
                Err(e) => result = Err(e.into()),
            }
        }
        match from.failure {
            Some(e) => {
                self.is_lost = e.sqlstate() == "08P01";
                Err(e)
            }
            None => result,
        }
    }

    // -----------------------------------------------------------------------------------------
    // Simple queries
    // -----------------------------------------------------------------------------------------

    fn simple(&mut self, body: &[u8]) {
        self.parsed.remove("");
        self.portals.remove("");
        if let Err(e) = self.simple_text(body).and_then(|()| self.conn.end_implicit(true)) {
            self.fail(&e);
        }
        if self.aborted.is_none() && !self.conn.in_transaction() {
            self.portals.clear();
        }
        self.ready();
    }

    fn simple_text(&mut self, body: &[u8]) -> Result<()> {
        let sql = self.text(body, &mut 0)?;
        if self.log_queries {
            eprintln!("[pgwire #{}] {}", self.conn.id(), sql.trim());
        }
        let statements = parse_sql_batch(&sql)?;
        if statements.is_empty() {
            put(&mut self.out.buf, b'I', &[]);
        }
        let is_many = statements.len() > 1;
        for (stmt, sql) in statements {
            if is_many && self.aborted.is_none() {
                self.conn.begin_implicit()?;
            }
            self.run(&PreparedStatement::new(stmt, sql), Args::Values(&[]), None, &[])?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Extended queries
    // -----------------------------------------------------------------------------------------

    fn parse(&mut self, body: &[u8]) -> Result<()> {
        let mut pos = 0;
        let name = self.text(body, &mut pos)?;
        let sql = self.text(body, &mut pos)?;
        let count = wire::read_i16(body, &mut pos).map_err(violation)? as u16;
        let mut declared = vec![];
        for _ in 0..count {
            let oid = wire::read_i32(body, &mut pos).map_err(violation)?;
            declared.push(match SqlType::from_oid(oid, -1) {
                Some(ty) => ty,
                None if oid == 0 => SqlType::Unknown,
                None => match self.conn.type_with_oid(oid)? {
                    Some(ty) => ty,
                    None => return Err(DovetailError::unsupported(&format!("the parameter type with OID {oid}"))),
                },
            });
        }
        if self.log_queries {
            eprintln!("[pgwire #{}] prepare \"{name}\": {}", self.conn.id(), sql.trim());
        }
        let mut statements = parse_sql_batch(&sql)?;
        if statements.len() > 1 {
            return error("42601", "cannot insert multiple commands into a prepared statement");
        }
        let prepared = statements.pop().map(|(stmt, sql)| PreparedStatement::new(stmt, sql));
        if self.aborted.is_some() && !prepared.as_ref().is_some_and(|p| is_exit(&p.stmt)) {
            return error("25P02", ABORTED);
        }
        if name.is_empty() {
            self.parsed.remove("");
        }
        self.keep(name, prepared, declared)?;
        put(&mut self.out.buf, b'1', &[]);
        Ok(())
    }

    /// Keeps a statement under a name.
    fn keep(&mut self, name: String, prepared: Option<PreparedStatement>, declared: Vec<SqlType>) -> Result<()> {
        if self.parsed.contains_key(&name) {
            return error("42P05", format!("prepared statement \"{name}\" already exists"));
        }
        let (mut params, mut columns) = (vec![], vec![]);
        if let Some(prepared) = &prepared {
            let description = self.conn.describe(prepared, &declared)?;
            params = description.params;
            if let Statement::Execute { name, .. } = &prepared.stmt {
                columns = self.parsed.get(name).map_or(vec![], |target| target.columns.clone());
            } else if !is_silent(&prepared.stmt) {
                columns = description.columns;
            }
        }
        self.parsed.insert(name, Rc::new(Parsed { version: Cell::new(self.conn.catalog_version()), prepared, declared, params: RefCell::new(params), columns }));
        Ok(())
    }

    /// The statement that `EXECUTE` runs, and the values for its parameters.
    fn executed(&mut self, name: &str, args: &[Expr]) -> Result<(Rc<Parsed>, Vec<Value>)> {
        let mut target = self.find(name)?;
        self.check_types(&target)?;
        let mut values = self.conn.argument_values(name, args, &target.params.borrow())?;
        // It may be an EXECUTE too, even of itself.
        for _ in 0..100 {
            let Some(PreparedStatement { stmt: Statement::Execute { name, args }, .. }) = &target.prepared else {
                return Ok((target, values));
            };
            let next = self.find(name)?;
            self.check_types(&next)?;
            values = self.conn.argument_values(name, args, &next.params.borrow())?;
            target = next;
        }
        error("54001", "stack depth limit exceeded")
    }

    fn find(&self, name: &str) -> Result<Rc<Parsed>> {
        match self.parsed.get(name) {
            Some(parsed) => Ok(parsed.clone()),
            None if name.is_empty() => error("26000", "unnamed prepared statement does not exist"),
            None => error("26000", format!("prepared statement \"{name}\" does not exist")),
        }
    }

    /// The client knows the types from when the statement was parsed. Tables may have changed since.
    fn check_types(&mut self, parsed: &Parsed) -> Result<()> {
        let version = self.conn.catalog_version();
        let Some(prepared) = &parsed.prepared else { return Ok(()) };
        if self.aborted.is_some() || parsed.version.get() == version {
            return Ok(());
        }
        let now = self.conn.describe(prepared, &parsed.declared)?;
        if now.params != *parsed.params.borrow() {
            return error("0A000", "cached plan must not change the types of its parameters");
        }
        if !is_silent(&prepared.stmt) && !matches!(prepared.stmt, Statement::Execute { .. }) {
            check_columns(&parsed.columns, &now.columns)?;
        }
        // An enumeration may have other labels.
        parsed.params.replace(now.params);
        parsed.version.set(version);
        Ok(())
    }

    fn bind(&mut self, body: &[u8]) -> Result<()> {
        let mut pos = 0;
        let name = self.text(body, &mut pos)?;
        let statement = self.text(body, &mut pos)?;
        let formats = read_formats(body, &mut pos)?;
        let count = wire::read_i16(body, &mut pos).map_err(violation)? as u16 as usize;
        let mut raw = Vec::with_capacity(count);
        for _ in 0..count {
            raw.push(match wire::read_i32(body, &mut pos).map_err(violation)? {
                -1 => None,
                len => Some(wire::read_bytes(body, &mut pos, len as u32 as usize).map_err(violation)?),
            });
        }
        let results = read_formats(body, &mut pos)?;

        let parsed = self.find(&statement)?;
        let is_allowed = parsed.prepared.as_ref().is_some_and(|p| is_exit(&p.stmt));
        if self.aborted.is_some() && !is_allowed {
            return error("25P02", ABORTED);
        }
        if formats.len() > 1 && formats.len() != count {
            return error("08P01", format!("bind message has {} parameter formats but {count} parameters", formats.len()));
        }
        if count != parsed.params.borrow().len() {
            let wanted = parsed.params.borrow().len();
            return error("08P01", format!("bind message supplies {count} parameters, but prepared statement \"{statement}\" requires {wanted}"));
        }
        self.check_types(&parsed)?;
        let columns = parsed.columns.len();
        if results.len() > 1 && results.len() != columns {
            return error("08P01", format!("bind message has {} result formats but query has {columns} columns", results.len()));
        }
        let charset = self.charset();
        let mut values = Vec::with_capacity(count);
        for (i, (raw, ty)) in raw.into_iter().zip(&*parsed.params.borrow()).enumerate() {
            let is_binary = *formats.get(i).or(formats.first()).unwrap_or(&false);
            values.push(match raw {
                None => Value::Null,
                Some(raw) if value::needs_names(ty, is_binary) => self.conn.with_names(|names| value::read(raw, ty, is_binary, Some(names), charset))?,
                Some(raw) => value::read(raw, ty, is_binary, None, charset)?,
            });
        }
        if !name.is_empty() && self.portals.contains_key(&name) {
            return error("42P03", format!("cursor \"{name}\" already exists"));
        }
        let formats = if results.len() == 1 { vec![results[0]; columns] } else { results };
        self.portals.insert(name, Portal { parsed, values, formats, state: State::New });
        put(&mut self.out.buf, b'2', &[]);
        Ok(())
    }

    fn describe(&mut self, body: &[u8]) -> Result<()> {
        let charset = self.charset();
        let mut pos = 1;
        let name = self.text(body, &mut pos)?;
        let (parsed, formats) = match body[0] {
            b'S' => {
                let parsed = self.find(&name)?;
                wire::put_parameter_description(&mut self.out.buf, &parsed.params.borrow());
                (parsed, &[][..])
            }
            b'P' => match self.portals.get(&name) {
                Some(portal) => (portal.parsed.clone(), &portal.formats[..]),
                None => return error("34000", format!("portal \"{name}\" does not exist")),
            },
            kind => return error("08P01", format!("invalid DESCRIBE message subtype {kind}")),
        };
        if parsed.columns.is_empty() {
            put(&mut self.out.buf, b'n', &[]);
        } else if self.aborted.is_some() {
            return error("25P02", ABORTED);
        } else {
            wire::put_row_description(&mut self.out.buf, &parsed.columns, formats, charset)?;
        }
        Ok(())
    }

    fn execute(&mut self, body: &[u8]) -> Result<()> {
        let mut pos = 0;
        let name = self.text(body, &mut pos)?;
        let limit = wire::read_i32(body, &mut pos).map_err(violation)?.max(0) as usize;
        let Some(mut portal) = self.portals.remove(&name) else {
            return error("34000", format!("portal \"{name}\" does not exist"));
        };
        if let (Some(PreparedStatement { stmt: Statement::Execute { name, args }, .. }), None) = (&portal.parsed.prepared, &self.aborted) {
            let (target, values) = self.executed(name, args)?;
            check_columns(&portal.parsed.columns, &target.columns)?;
            (portal.parsed, portal.values) = (target, values);
        }
        let parsed = portal.parsed.clone();
        let Some(prepared) = &parsed.prepared else {
            put(&mut self.out.buf, b'I', &[]);
            self.portals.insert(name, portal);
            return Ok(());
        };
        self.begin_with(&prepared.stmt)?;
        let types = parsed.params.borrow().clone();
        let args = Args::Typed { declared: &parsed.declared, types: &types, values: &portal.values };
        match portal.state {
            State::New if limit == 0 || parsed.columns.is_empty() || self.aborted.is_some() => {
                self.run(prepared, args, Some(&parsed.columns), &portal.formats)?;
                portal.state = State::Done;
            }
            State::New => {
                self.activity.begin(&prepared.sql);
                self.cancel.store(false, Ordering::Relaxed);
                let _cancel = QueryCancelGuard::enter(self.cancel.clone());
                let cursor = self.conn.open_cursor_with(prepared, args)?;
                let is_same = cursor.columns().iter().zip(cursor.types()).eq(parsed.columns.iter().map(|(name, ty)| (name, ty)));
                if !is_same {
                    return error("0A000", "cached plan must not change result type");
                }
                portal.state = State::Open(cursor);
                self.fetch(&prepared.stmt, &mut portal, limit)?;
            }
            State::Open(_) => self.fetch(&prepared.stmt, &mut portal, limit)?,
            State::Done if parsed.columns.is_empty() => return error("55000", format!("portal \"{name}\" cannot be run")),
            State::Done => wire::put_command_complete(&mut self.out.buf, &prepared.stmt.command_tag(0)),
        }
        // The end of a transaction is also that of its portals.
        if !matches!(prepared.stmt, Statement::Commit { .. } | Statement::Rollback { .. }) {
            self.portals.insert(name, portal);
        }
        Ok(())
    }

    /// Everything until Sync is one transaction. It is opened only if more may follow.
    fn begin_with(&mut self, stmt: &Statement) -> Result<()> {
        let is_alone = match stmt {
            Statement::Begin(_) | Statement::Commit { .. } | Statement::Rollback { .. } => true,
            Statement::Vacuum(_) | Statement::VacuumInto(_) | Statement::DiscardAll => true,
            Statement::CreateDatabase { .. } | Statement::DropDatabase { .. } => true,
            _ => ends_here(self.input.buffer()),
        };
        if is_alone || self.aborted.is_some() { Ok(()) } else { self.conn.begin_implicit() }
    }

    /// Sends the next `limit` rows of a cursor, or all if it is 0.
    fn fetch(&mut self, stmt: &Statement, portal: &mut Portal, limit: usize) -> Result<()> {
        if self.aborted.is_some() {
            return error("25P02", ABORTED);
        }
        let charset = self.charset();
        let State::Open(cursor) = &mut portal.state else { return Ok(()) };
        let limit = if limit == 0 { usize::MAX } else { limit };
        let mut count = 0;
        while count < limit {
            let rows = cursor.next_chunk((limit - count).min(1024))?;
            if rows.is_empty() {
                break;
            }
            count += rows.len();
            let (out, types) = (&mut self.out.buf, cursor.types());
            self.conn.with_names(|names| rows.iter().try_for_each(|row| put_row(out, row, types, &portal.formats, names, charset)))?;
            if self.out.buf.len() >= FULL {
                self.out.send()?;
            }
        }
        if count == limit {
            put(&mut self.out.buf, b's', &[]);
            return Ok(());
        }
        portal.state = State::Done;
        let tag = stmt.command_tag(count as u64);
        self.put_notices();
        wire::put_command_complete(&mut self.out.buf, &tag);
        Ok(())
    }

    fn close(&mut self, body: &[u8]) -> Result<()> {
        let mut pos = 1;
        let name = self.text(body, &mut pos)?;
        match body[0] {
            b'S' => drop(self.parsed.remove(&name)),
            b'P' => drop(self.portals.remove(&name)),
            kind => return error("08P01", format!("invalid CLOSE message subtype {kind}")),
        }
        put(&mut self.out.buf, b'3', &[]);
        Ok(())
    }

    fn sync(&mut self) {
        self.is_skipping = false;
        if let Err(e) = self.conn.end_implicit(true) {
            self.fail(&e);
        }
        if self.aborted.is_none() && !self.conn.in_transaction() {
            self.portals.clear();
        }
        self.ready();
    }
}

/// Statements whose rows are not what a client of PostgreSQL expects.
fn is_silent(stmt: &Statement) -> bool {
    matches!(stmt, Statement::Vacuum(_) | Statement::Analyze { .. })
}

/// A list of format codes, of which 1 stands for binary.
fn read_formats(body: &[u8], pos: &mut usize) -> Result<Vec<bool>> {
    let count = wire::read_i16(body, pos).map_err(violation)? as u16;
    let mut formats = vec![];
    for _ in 0..count {
        formats.push(match wire::read_i16(body, pos).map_err(violation)? {
            0 => false,
            1 => true,
            code => return error("22023", format!("unsupported format code: {code}")),
        });
    }
    Ok(formats)
}
