//! A server for clients of PostgreSQL.

mod databases;
pub mod session;
pub mod value;
pub mod wire;

use std::collections::HashMap;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use dovetail_db::Database;

pub use databases::Databases;

/// For every session its secret key and the flag that cancels its statement.
pub type CancelRegistry = Arc<Mutex<HashMap<i32, (i32, Arc<AtomicBool>)>>>;

/// Configuration for DovetailDB's zero-dependency PostgreSQL Wire Protocol v3.0 server.
#[derive(Debug, Clone)]
pub struct PgServerConfig {
    /// Local bind address (default: `"127.0.0.1"`).
    pub host: String,
    /// TCP port to listen on (default: `5432`; pass `0` for OS-assigned ephemeral port).
    pub port: u16,
    /// Expected PostgreSQL username (default: `"postgres"`).
    pub username: String,
    /// Optional cleartext password (`None` = trust local connections without password prompt).
    pub password: Option<String>,
    /// Reported `server_version` parameter (default: `"18.0 (DovetailDB <CARGO_PKG_VERSION>)"`).
    pub server_version: String,
    /// Log incoming client SQL statements & errors to stderr for live debugging.
    pub log_queries: bool,
    /// Maximum concurrent client sessions before rejecting with SQLSTATE `53300` (default: `1024`).
    pub max_connections: usize,
    /// Reflects `--read-only` database mode in `transaction_read_only` GUCs.
    pub read_only: bool,
    /// Optional Unix Domain Socket path (Linux/Unix only, e.g. `/tmp/.s.PGSQL.5432`).
    pub unix_socket: Option<PathBuf>,
}

impl Default for PgServerConfig {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: 5432,
            username: "postgres".into(),
            password: None,
            server_version: concat!("18.0 (DovetailDB ", env!("CARGO_PKG_VERSION"), ")").into(),
            log_queries: false,
            max_connections: 1024,
            read_only: false,
            unix_socket: None,
        }
    }
}

/// Multi-threaded PostgreSQL Wire Protocol v3.0 Server (TCP + optional Unix Domain Socket)
/// backed by an embedded `Database`.
pub struct PgWireServer {
    listener: TcpListener,
    #[cfg(unix)]
    unix_listener: Option<(std::os::unix::net::UnixListener, PathBuf)>,
    databases: Arc<Databases>,
    config: Arc<PgServerConfig>,
    shutdown: Arc<AtomicBool>,
    next_conn_id: Arc<AtomicI32>,
    active_conns: Arc<AtomicUsize>,
    cancels: CancelRegistry,
}

#[cfg(unix)]
impl Drop for PgWireServer {
    fn drop(&mut self) {
        if let Some((_, ref path)) = self.unix_listener {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Background server handle supporting clean shutdown on demand or on `Drop`.
pub struct PgServerHandle {
    addr: SocketAddr,
    unix_socket: Option<PathBuf>,
    shutdown: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl PgServerHandle {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn unix_socket_path(&self) -> Option<&std::path::Path> {
        self.unix_socket.as_deref()
    }

    /// Signals the accept loop to stop and wakes it with a local connect probe.
    pub fn stop(&mut self) {
        if !self.shutdown.swap(true, Ordering::AcqRel) {
            let _ = TcpStream::connect(self.addr);
            #[cfg(unix)]
            if let Some(ref p) = self.unix_socket {
                let _ = std::os::unix::net::UnixStream::connect(p);
            }
        }
        if let Some(j) = self.join.take() {
            let _ = j.join();
        }
        #[cfg(unix)]
        if let Some(ref p) = self.unix_socket {
            let _ = std::fs::remove_file(p);
        }
    }
}

impl Drop for PgServerHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

impl PgWireServer {
    /// Binds the TCP listener on `config.host:config.port` with a high OS listen backlog (`SOMAXCONN`),
    /// and optionally binds a Unix Domain Socket listener on Unix/Linux when `config.unix_socket` is set.
    pub fn bind(db: Arc<Database>, config: PgServerConfig) -> io::Result<Self> {
        let addr_str = format!("{}:{}", config.host, config.port);
        let listener = bind_high_backlog(&addr_str)?;
        #[cfg(unix)]
        let unix_listener = if let Some(ref sock_path) = config.unix_socket {
            if let Some(parent) = sock_path.parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = std::fs::create_dir_all(parent);
                }
            }
            if sock_path.exists() {
                let _ = std::fs::remove_file(sock_path);
            }
            let ul = std::os::unix::net::UnixListener::bind(sock_path)?;
            Some((ul, sock_path.clone()))
        } else {
            None
        };
        #[cfg(not(unix))]
        if config.unix_socket.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Unix domain sockets (--unix-socket) are only supported on Unix/Linux platforms",
            ));
        }

        Ok(Self {
            listener,
            #[cfg(unix)]
            unix_listener,
            databases: Arc::new(Databases::new(db)),
            config: Arc::new(config),
            shutdown: Arc::new(AtomicBool::new(false)),
            next_conn_id: Arc::new(AtomicI32::new(1000)),
            active_conns: Arc::new(AtomicUsize::new(0)),
            cancels: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }

    pub fn unix_socket_path(&self) -> Option<&std::path::Path> {
        self.config.unix_socket.as_deref()
    }

    /// Runs the accept loop on the current thread, spawning one OS thread per client connection.
    pub fn serve(&self) -> io::Result<()> {
        #[cfg(unix)]
        let unix_join = if let Some((ref ul, _)) = self.unix_listener {
            let ul_clone = ul.try_clone()?;
            let _ = ul_clone.set_nonblocking(false);
            let databases = self.databases.clone();
            let cfg = self.config.clone();
            let shutdown = self.shutdown.clone();
            let next_cid = self.next_conn_id.clone();
            let active = self.active_conns.clone();
            let cancels = self.cancels.clone();
            Some(
                thread::Builder::new()
                    .name("pgwire-uds-accept".into())
                    .spawn(move || {
                        for incoming in ul_clone.incoming() {
                            if shutdown.load(Ordering::Acquire) {
                                break;
                            }
                            match incoming {
                                Ok(stream) => {
                                    if shutdown.load(Ordering::Acquire) {
                                        break;
                                    }
                                    let databases = databases.clone();
                                    let cfg = cfg.clone();
                                    let cid = next_cid.fetch_add(1, Ordering::AcqRel);
                                    let active = active.clone();
                                    let cancels = cancels.clone();
                                    let _ = thread::Builder::new()
                                        .name(format!("pgwire-uds-{}", cid))
                                        .stack_size(2 * 1024 * 1024)
                                        .spawn(move || {
                                            session::handle_unix_client(
                                                stream, databases, cfg, active, cancels,
                                            );
                                        });
                                }
                                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                    thread::sleep(Duration::from_millis(5));
                                }
                                Err(_) => {
                                    if shutdown.load(Ordering::Acquire) {
                                        break;
                                    }
                                    break;
                                }
                            }
                        }
                    })?,
            )
        } else {
            None
        };

        let _ = self.listener.set_nonblocking(false);
        for incoming in self.listener.incoming() {
            if self.shutdown.load(Ordering::Acquire) {
                break;
            }
            match incoming {
                Ok(stream) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    let databases = self.databases.clone();
                    let cfg = self.config.clone();
                    let cid = self.next_conn_id.fetch_add(1, Ordering::AcqRel);
                    let active = self.active_conns.clone();
                    let cancels = self.cancels.clone();
                    let builder = thread::Builder::new()
                        .name(format!("pgwire-{}", cid))
                        .stack_size(2 * 1024 * 1024);
                    let _ = builder.spawn(move || {
                        session::handle_client(stream, databases, cfg, active, cancels);
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => {
                    if self.shutdown.load(Ordering::Acquire) {
                        break;
                    }
                    return Err(e);
                }
            }
        }
        #[cfg(unix)]
        if let Some(j) = unix_join {
            if let Some((_, ref p)) = self.unix_listener {
                let _ = std::os::unix::net::UnixStream::connect(p);
            }
            let _ = j.join();
        }
        Ok(())
    }

    /// Starts the accept loop on a dedicated background thread and returns a stoppable handle.
    pub fn spawn_background(self) -> io::Result<PgServerHandle> {
        let addr = self.listener.local_addr()?;
        let unix_socket = self.config.unix_socket.clone();
        let shutdown = self.shutdown.clone();
        let join = thread::spawn(move || {
            let _ = self.serve();
        });
        Ok(PgServerHandle {
            addr,
            unix_socket,
            shutdown,
            join: Some(join),
        })
    }
}

/// Binds a TCP listener with a large kernel listen backlog (`SOMAXCONN` on Windows / `2048` on Unix)
/// so simultaneous connection bursts (`#30 Connection Storm`) do not overflow std's default `128` queue.
fn bind_high_backlog(addr_str: &str) -> io::Result<TcpListener> {
    #[cfg(windows)]
    {
        use std::net::{Ipv4Addr, SocketAddrV4, ToSocketAddrs};
        use std::os::windows::io::FromRawSocket;

        // Ensure Winsock2 is initialized via std before calling raw ws2_32 APIs.
        if let Ok(mut addrs) = addr_str.to_socket_addrs() {
            if let Some(SocketAddr::V4(v4)) = addrs.next() {
                // Trigger std's one-time WSAStartup safely
                let _ = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0));

                const AF_INET: i32 = 2;
                const SOCK_STREAM: i32 = 1;
                const IPPROTO_TCP: i32 = 6;
                const SOL_SOCKET: i32 = 0xFFFF;
                const SO_REUSEADDR: i32 = 0x0004;
                const INVALID_SOCKET: usize = !0usize;
                const SOMAXCONN: i32 = 0x7fff_ffff;

                #[repr(C)]
                struct SockAddrIn {
                    sin_family: u16,
                    sin_port: u16,
                    sin_addr: [u8; 4],
                    sin_zero: [u8; 8],
                }

                #[link(name = "ws2_32")]
                extern "system" {
                    fn socket(af: i32, kind: i32, proto: i32) -> usize;
                    fn setsockopt(s: usize, level: i32, optname: i32, optval: *const u8, optlen: i32) -> i32;
                    fn bind(s: usize, name: *const SockAddrIn, namelen: i32) -> i32;
                    fn listen(s: usize, backlog: i32) -> i32;
                    fn closesocket(s: usize) -> i32;
                }

                unsafe {
                    let s = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
                    if s != INVALID_SOCKET {
                        let one: i32 = 1;
                        let _ = setsockopt(
                            s,
                            SOL_SOCKET,
                            SO_REUSEADDR,
                            (&one as *const i32).cast::<u8>(),
                            std::mem::size_of::<i32>() as i32,
                        );
                        let sa = SockAddrIn {
                            sin_family: AF_INET as u16,
                            sin_port: v4.port().to_be(),
                            sin_addr: v4.ip().octets(),
                            sin_zero: [0u8; 8],
                        };
                        if bind(s, &sa, std::mem::size_of::<SockAddrIn>() as i32) == 0
                            && listen(s, SOMAXCONN) == 0
                        {
                            return Ok(TcpListener::from_raw_socket(s as u64));
                        }
                        let _ = closesocket(s);
                    }
                }
            }
        }
        TcpListener::bind(addr_str)
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        extern "C" {
            fn listen(sockfd: i32, backlog: i32) -> i32;
        }
        let listener = TcpListener::bind(addr_str)?;
        unsafe {
            let _ = listen(listener.as_raw_fd(), 2048);
        }
        Ok(listener)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use dovetail_db::DatabaseOptions;

    use crate::wire::{
        read_cstr, read_frontend_message, read_i16, read_i32, OID_INT8, OID_TEXT,
        PG_PROTOCOL_V3, PG_SSL_REQUEST_CODE,
    };

    fn send_ssl_request(s: &mut TcpStream) -> u8 {
        let mut buf = [0u8; 8];
        buf[0..4].copy_from_slice(&8u32.to_be_bytes());
        buf[4..8].copy_from_slice(&PG_SSL_REQUEST_CODE.to_be_bytes());
        s.write_all(&buf).unwrap();
        let mut resp = [0u8; 1];
        s.read_exact(&mut resp).unwrap();
        resp[0]
    }

    fn send_startup(s: &mut impl Write, user: &str, db: &str) {
        let mut body = Vec::new();
        body.extend_from_slice(&PG_PROTOCOL_V3.to_be_bytes());
        body.extend_from_slice(b"user\0");
        body.extend_from_slice(user.as_bytes());
        body.push(0);
        body.extend_from_slice(b"database\0");
        body.extend_from_slice(db.as_bytes());
        body.push(0);
        body.push(0);
        let len = (body.len() + 4) as u32;
        s.write_all(&len.to_be_bytes()).unwrap();
        s.write_all(&body).unwrap();
    }

    fn send_msg(s: &mut impl Write, tag: u8, payload: &[u8]) {
        let len = (payload.len() + 4) as u32;
        s.write_all(&[tag]).unwrap();
        s.write_all(&len.to_be_bytes()).unwrap();
        s.write_all(payload).unwrap();
    }

    fn send_simple_query(s: &mut impl Write, sql: &str) {
        let mut p = sql.as_bytes().to_vec();
        p.push(0);
        send_msg(s, b'Q', &p);
    }

    fn read_until_ready(s: &mut impl Read) -> (Vec<(u8, Vec<u8>)>, u8) {
        let mut msgs = Vec::new();
        loop {
            let (tag, body) = read_frontend_message(s).unwrap().expect("unexpected EOF");
            if tag == b'Z' {
                return (msgs, body[0]);
            }
            msgs.push((tag, body));
        }
    }

    fn decode_text_rows(msgs: &[(u8, Vec<u8>)]) -> Vec<Vec<Option<String>>> {
        let mut rows = Vec::new();
        for (tag, body) in msgs {
            if *tag == b'D' {
                let mut pos = 0usize;
                let ncols = read_i16(body, &mut pos).unwrap() as usize;
                let mut row = Vec::with_capacity(ncols);
                for _ in 0..ncols {
                    let len = read_i32(body, &mut pos).unwrap();
                    if len < 0 {
                        row.push(None);
                    } else {
                        let ulen = len as usize;
                        row.push(Some(
                            String::from_utf8_lossy(&body[pos..pos + ulen]).into_owned(),
                        ));
                        pos += ulen;
                    }
                }
                rows.push(row);
            }
        }
        rows
    }

    #[test]
    fn pgwire_v3_end_to_end_simple_extended_auth_txns_and_catalog() {
        let db_path = std::env::temp_dir().join("dovetail_pgwire_e2e.dtdb");
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}.dtwal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.lock", db_path.display()));

        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let cfg = PgServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            username: "postgres".into(),
            password: Some("s3cret".into()),
            ..Default::default()
        };
        let server = PgWireServer::bind(db.clone(), cfg).unwrap();
        let mut handle = server.spawn_background().unwrap();
        let addr = handle.local_addr();

        // 1. Bad password must be rejected with SQLSTATE 28P01
        {
            let mut c = TcpStream::connect(addr).unwrap();
            assert_eq!(send_ssl_request(&mut c), b'N');
            send_startup(&mut c, "postgres", "dovetail");
            let (tag, body) = read_frontend_message(&mut c).unwrap().unwrap();
            assert_eq!(tag, b'R');
            assert_eq!(i32::from_be_bytes(body[0..4].try_into().unwrap()), 3); // Cleartext
            send_msg(&mut c, b'p', b"wrong_pw\0");
            let (etag, ebody) = read_frontend_message(&mut c).unwrap().unwrap();
            assert_eq!(etag, b'E');
            let err_str = String::from_utf8_lossy(&ebody);
            assert!(err_str.contains("28P01"), "Expected 28P01, got {}", err_str);
        }

        // 2. Successful SSL decline + Auth + ParameterStatus + Simple Query (batch, types, GUC, pg_catalog)
        let mut client = TcpStream::connect(addr).unwrap();
        assert_eq!(send_ssl_request(&mut client), b'N');
        send_startup(&mut client, "postgres", "dovetail");
        let (rtag, _) = read_frontend_message(&mut client).unwrap().unwrap();
        assert_eq!(rtag, b'R');
        send_msg(&mut client, b'p', b"s3cret\0");
        let (startup_msgs, ready) = read_until_ready(&mut client);
        assert_eq!(ready, b'I');
        assert!(startup_msgs.iter().any(|(t, b)| *t == b'R' && b == &0i32.to_be_bytes()));
        assert!(startup_msgs.iter().any(|(t, _)| *t == b'S'));
        assert!(startup_msgs.iter().any(|(t, _)| *t == b'K'));

        // Driver startup GUCs: SET / SHOW / version()
        send_simple_query(
            &mut client,
            "SET application_name = 'DBeaver'; SET TimeZone = 'UTC'; SHOW application_name; SELECT version(), current_database(), current_schema();",
        );
        let (msgs, state) = read_until_ready(&mut client);
        assert_eq!(state, b'I');
        let rows = decode_text_rows(&msgs);
        assert_eq!(rows[0], vec![Some("DBeaver".into())]);
        assert!(rows[1][0].as_deref().unwrap().contains("DovetailDB"));
        assert_eq!(rows[1][1], Some("dovetail".into()));
        assert_eq!(rows[1][2], Some("public".into()));

        // DDL + Rich types (DECIMAL, DATE, TIME, UUID, JSONB, ARRAY)
        send_simple_query(
            &mut client,
            r#"
            CREATE TABLE orders (
                id BIGINT PRIMARY KEY,
                customer TEXT,
                total DECIMAL(12, 2),
                d DATE,
                uid UUID,
                meta JSONB,
                tags TEXT[]
            );
            INSERT INTO orders VALUES
                (1, 'Ada', DECIMAL '19.95', DATE '2026-06-15', UUID '550e8400-e29b-41d4-a716-446655440000', '{"vip":true}', ARRAY['fast','rust']),
                (2, 'Grace', DECIMAL '42.05', DATE '2026-06-16', UUID '11111111-2222-4333-8444-555555555555', '{"vip":false}', ARRAY['sql']);
            SELECT id, customer, total, d, uid, meta, tags FROM orders ORDER BY id ASC;
            "#,
        );
        let (msgs, state) = read_until_ready(&mut client);
        assert_eq!(state, b'I');
        let rows = decode_text_rows(&msgs);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0][0], Some("1".into()));
        assert_eq!(rows[0][1], Some("Ada".into()));
        assert_eq!(rows[0][2], Some("19.95".into()));
        assert_eq!(rows[0][3], Some("2026-06-15".into()));
        assert_eq!(rows[0][4], Some("550e8400-e29b-41d4-a716-446655440000".into()));
        assert_eq!(rows[0][5], Some("{\"vip\": true}".into()));
        assert_eq!(rows[0][6], Some("{fast,rust}".into()));

        // pg_catalog metadata queries used by DBeaver / DataGrip / psql
        send_simple_query(
            &mut client,
            "SELECT relname, relkind FROM pg_catalog.pg_class WHERE relnamespace = 2200 ORDER BY relname ASC;",
        );
        let (msgs, _) = read_until_ready(&mut client);
        assert_eq!(
            decode_text_rows(&msgs),
            vec![
                vec![Some("orders".into()), Some("r".into())],
                vec![Some("orders_pkey".into()), Some("i".into())],
            ]
        );

        // 3. Extended Query Protocol: Parse + Bind (binary INT8 + text TEXT) + Describe + Execute (with max_rows=1 cursor!) + Sync
        {
            // Without a transaction the portal would end with the first Sync.
            send_simple_query(&mut client, "BEGIN");
            assert_eq!(read_until_ready(&mut client).1, b'T');

            // Parse statement `s1`: SELECT id, customer FROM orders WHERE id >= $1 ORDER BY id ASC
            let mut p_body = Vec::new();
            p_body.extend_from_slice(b"s1\0");
            p_body.extend_from_slice(b"SELECT id, customer FROM orders WHERE id >= $1 ORDER BY id ASC\0");
            p_body.extend_from_slice(&1i16.to_be_bytes());
            p_body.extend_from_slice(&OID_INT8.to_be_bytes());
            send_msg(&mut client, b'P', &p_body);

            // Describe statement `s1`
            send_msg(&mut client, b'D', b"Ss1\0");

            // Bind portal `p1` with binary INT8 param = 1, text results
            let mut b_body = Vec::new();
            b_body.extend_from_slice(b"p1\0");
            b_body.extend_from_slice(b"s1\0");
            b_body.extend_from_slice(&1i16.to_be_bytes());
            b_body.extend_from_slice(&1i16.to_be_bytes()); // param 1 format = binary
            b_body.extend_from_slice(&1i16.to_be_bytes()); // 1 param
            b_body.extend_from_slice(&8i32.to_be_bytes());
            b_body.extend_from_slice(&1i64.to_be_bytes());
            b_body.extend_from_slice(&0i16.to_be_bytes()); // default text result format
            send_msg(&mut client, b'B', &b_body);

            // Execute `p1` with max_rows = 1 -> expects 1 DataRow + PortalSuspended ('s')!
            let mut e1 = Vec::new();
            e1.extend_from_slice(b"p1\0");
            e1.extend_from_slice(&1i32.to_be_bytes());
            send_msg(&mut client, b'E', &e1);
            send_msg(&mut client, b'S', &[]);

            let (msgs1, state1) = read_until_ready(&mut client);
            assert_eq!(state1, b'T');
            assert!(msgs1.iter().any(|(t, _)| *t == b'1')); // ParseComplete
            assert!(msgs1.iter().any(|(t, _)| *t == b't')); // ParameterDescription
            assert!(msgs1.iter().any(|(t, _)| *t == b'T')); // RowDescription
            assert!(msgs1.iter().any(|(t, _)| *t == b'2')); // BindComplete
            assert!(msgs1.iter().any(|(t, _)| *t == b's')); // PortalSuspended!
            assert_eq!(
                decode_text_rows(&msgs1),
                vec![vec![Some("1".into()), Some("Ada".into())]]
            );

            // Fetch remaining row from portal `p1` -> expects 2nd DataRow + CommandComplete ('C')!
            let mut e2 = Vec::new();
            e2.extend_from_slice(b"p1\0");
            e2.extend_from_slice(&10i32.to_be_bytes());
            send_msg(&mut client, b'E', &e2);
            send_msg(&mut client, b'C', b"Pp1\0");
            send_msg(&mut client, b'C', b"Ss1\0");
            send_msg(&mut client, b'S', &[]);

            let (msgs2, _) = read_until_ready(&mut client);
            assert_eq!(
                decode_text_rows(&msgs2),
                vec![vec![Some("2".into()), Some("Grace".into())]]
            );
            assert!(msgs2.iter().any(|(t, b)| {
                let mut pos = 0;
                // The rows of this Execute, not of all together
                *t == b'C' && read_cstr(b, &mut pos).ok().as_deref() == Some("SELECT 1")
            }));
            assert_eq!(msgs2.iter().filter(|(t, _)| *t == b'3').count(), 2); // 2x CloseComplete
            send_simple_query(&mut client, "COMMIT");
            assert_eq!(read_until_ready(&mut client).1, b'I');
        }

        // 4. Extended Query INSERT with text params & binary result retrieval
        {
            let mut p_body = Vec::new();
            p_body.extend_from_slice(b"ins1\0");
            p_body.extend_from_slice(b"INSERT INTO orders (id, customer, total) VALUES ($1, $2, $3) RETURNING id\0");
            p_body.extend_from_slice(&2i16.to_be_bytes());
            p_body.extend_from_slice(&OID_INT8.to_be_bytes());
            p_body.extend_from_slice(&OID_TEXT.to_be_bytes());
            send_msg(&mut client, b'P', &p_body);

            let mut b_body = Vec::new();
            b_body.extend_from_slice(b"\0");
            b_body.extend_from_slice(b"ins1\0");
            b_body.extend_from_slice(&0i16.to_be_bytes()); // all text params
            b_body.extend_from_slice(&3i16.to_be_bytes());
            b_body.extend_from_slice(&1i32.to_be_bytes());
            b_body.extend_from_slice(b"3");
            b_body.extend_from_slice(&4i32.to_be_bytes());
            b_body.extend_from_slice(b"Alan");
            b_body.extend_from_slice(&5i32.to_be_bytes());
            b_body.extend_from_slice(b"12.50");
            b_body.extend_from_slice(&1i16.to_be_bytes());
            b_body.extend_from_slice(&1i16.to_be_bytes()); // binary result format!
            send_msg(&mut client, b'B', &b_body);

            let mut e_body = Vec::new();
            e_body.extend_from_slice(b"\0");
            e_body.extend_from_slice(&0i32.to_be_bytes());
            send_msg(&mut client, b'E', &e_body);
            send_msg(&mut client, b'S', &[]);

            let (msgs, _) = read_until_ready(&mut client);
            let data_msg = msgs.iter().find(|(t, _)| *t == b'D').expect("missing binary DataRow");
            let mut pos = 0;
            assert_eq!(read_i16(&data_msg.1, &mut pos).unwrap(), 1);
            assert_eq!(read_i32(&data_msg.1, &mut pos).unwrap(), 8);
            assert_eq!(
                i64::from_be_bytes(data_msg.1[pos..pos + 8].try_into().unwrap()),
                3
            );
        }

        // 5. Duplicate PRIMARY KEY over PG Wire (Simple + Extended Prepared) must return 23505 and preserve row!
        {
            send_simple_query(&mut client, "INSERT INTO orders (id, customer, total) VALUES (1, 'Overwrite', 99.99);");
            let (dup_msgs, dup_st) = read_until_ready(&mut client);
            assert_eq!(dup_st, b'I');
            assert!(
                dup_msgs.iter().any(|(t, b)| *t == b'E' && String::from_utf8_lossy(b).contains("23505")),
                "Expected SQLSTATE 23505 on duplicate PK Simple INSERT"
            );

            // Extended prepared INSERT duplicate PK -> 23505
            let mut b_body = Vec::new();
            b_body.extend_from_slice(b"\0");
            b_body.extend_from_slice(b"ins1\0");
            b_body.extend_from_slice(&0i16.to_be_bytes());
            b_body.extend_from_slice(&3i16.to_be_bytes());
            b_body.extend_from_slice(&1i32.to_be_bytes());
            b_body.extend_from_slice(b"1");
            b_body.extend_from_slice(&7i32.to_be_bytes());
            b_body.extend_from_slice(b"BadPrep");
            b_body.extend_from_slice(&4i32.to_be_bytes());
            b_body.extend_from_slice(b"1.00");
            b_body.extend_from_slice(&0i16.to_be_bytes());
            send_msg(&mut client, b'B', &b_body);
            let mut e_body = Vec::new();
            e_body.extend_from_slice(b"\0");
            e_body.extend_from_slice(&0i32.to_be_bytes());
            send_msg(&mut client, b'E', &e_body);
            send_msg(&mut client, b'S', &[]);
            let (ext_dup, ext_st) = read_until_ready(&mut client);
            assert_eq!(ext_st, b'I');
            assert!(
                ext_dup.iter().any(|(t, b)| *t == b'E' && String::from_utf8_lossy(b).contains("23505")),
                "Expected SQLSTATE 23505 on duplicate PK Extended INSERT"
            );

            // Verify original row 1 ('Ada') was NEVER overwritten!
            send_simple_query(&mut client, "SELECT customer FROM orders WHERE id = 1;");
            let (chk_msgs, _) = read_until_ready(&mut client);
            assert_eq!(decode_text_rows(&chk_msgs), vec![vec![Some("Ada".into())]]);
        }

        // 6. Transaction state machine: BEGIN -> 'T', error -> 'E' (25P02 until ROLLBACK) -> 'I'
        send_simple_query(&mut client, "BEGIN ISOLATION LEVEL REPEATABLE READ;");
        let (_, st) = read_until_ready(&mut client);
        assert_eq!(st, b'T');

        send_simple_query(&mut client, "SELECT * FROM no_such_table;");
        let (err_msgs, st_err) = read_until_ready(&mut client);
        assert_eq!(st_err, b'E');
        assert!(err_msgs.iter().any(|(t, b)| *t == b'E' && String::from_utf8_lossy(b).contains("42P01")));

        // Subsequent command in failed txn gets 25P02
        send_simple_query(&mut client, "SELECT 1;");
        let (aborted_msgs, st_still_err) = read_until_ready(&mut client);
        assert_eq!(st_still_err, b'E');
        assert!(aborted_msgs.iter().any(|(t, b)| *t == b'E' && String::from_utf8_lossy(b).contains("25P02")));

        send_simple_query(&mut client, "ROLLBACK;");
        let (_, st_idle) = read_until_ready(&mut client);
        assert_eq!(st_idle, b'I');

        // Clean Terminate
        send_msg(&mut client, b'X', &[]);
        drop(client);
        handle.stop();
        drop(db);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}.dtwal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.lock", db_path.display()));
    }

    #[test]
    fn dbeaver_jdbc_and_psql_introspection_compatibility() {
        let db_path = std::env::temp_dir().join("dovetail_pgwire_dbeaver_compat.dtdb");
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}.dtwal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.lock", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.dtdwb", db_path.display()));

        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let cfg = PgServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            username: "postgres".into(),
            password: None,
            ..Default::default()
        };
        let server = PgWireServer::bind(db.clone(), cfg).unwrap();
        let mut handle = server.spawn_background().unwrap();
        let addr = handle.local_addr();

        let mut c = TcpStream::connect(addr).unwrap();
        assert_eq!(send_ssl_request(&mut c), b'N');
        send_startup(&mut c, "postgres", "dovetail");
        let (_, ready) = read_until_ready(&mut c);
        assert_eq!(ready, b'I');

        // Seed schema using `public.` schema qualifier
        send_simple_query(
            &mut c,
            r#"
            CREATE TABLE public.users (id BIGINT PRIMARY KEY, name TEXT NOT NULL, profile JSONB);
            CREATE INDEX idx_users_gin ON public.users USING GIN (profile);
            CREATE VIEW public.active_users AS SELECT id, name FROM public.users;
            INSERT INTO public.users VALUES (1, 'Ada', '{"tier":1}'), (2, 'Grace', '{"tier":2}');
            "#,
        );
        let (msgs, st) = read_until_ready(&mut c);
        assert_eq!(st, b'I');
        assert!(!msgs.iter().any(|(t, _)| *t == b'E'));

        // Critical JDBC + DBeaver + psql queries
        let probes = [
            "SHOW transaction_read_only;",
            "SHOW TRANSACTION ISOLATION LEVEL;",
            "SELECT setting FROM pg_catalog.pg_settings WHERE name='max_index_keys';",
            "SELECT t.typlen FROM pg_catalog.pg_type t, pg_catalog.pg_namespace n WHERE t.typnamespace=n.oid AND t.typname='name' AND n.nspname='pg_catalog';",
            "SELECT nspname FROM pg_catalog.pg_namespace WHERE nspname <> 'pg_toast' AND (nspname !~ '^pg_temp_' OR nspname = (pg_catalog.current_schemas(true))[1]);",
            "SELECT n.oid,n.*,d.description FROM pg_catalog.pg_namespace n LEFT OUTER JOIN pg_catalog.pg_description d ON d.objoid=n.oid AND d.objsubid=0 AND d.classoid='pg_namespace'::regclass;",
            "SELECT c.oid,c.*,d.description,pg_catalog.pg_get_expr(c.relpartbound, c.oid) as partition_expr, pg_catalog.pg_get_partkeydef(c.oid) as partition_key FROM pg_catalog.pg_class c LEFT OUTER JOIN pg_catalog.pg_description d ON d.objoid=c.oid AND d.objsubid=0 AND d.classoid='pg_class'::regclass WHERE c.relnamespace=2200;",
            "SELECT c.relname,a.*,pg_catalog.pg_get_expr(ad.adbin, ad.adrelid, true) as def_value,dsc.description FROM pg_catalog.pg_attribute a INNER JOIN pg_catalog.pg_class c ON (a.attrelid=c.oid) LEFT OUTER JOIN pg_catalog.pg_attrdef ad ON (a.attrelid=ad.adrelid AND a.attnum = ad.adnum) LEFT OUTER JOIN pg_catalog.pg_description dsc ON (c.oid=dsc.objoid AND a.attnum = dsc.objsubid) WHERE NOT a.attisdropped AND c.relkind not in ('i','I','c') AND c.relnamespace=2200 ORDER BY a.attnum;",
            "SELECT a.attname, pg_catalog.format_type(a.atttypid, a.atttypmod), (SELECT pg_catalog.pg_get_expr(d.adbin, d.adrelid, true) FROM pg_catalog.pg_attrdef d WHERE d.adrelid = a.attrelid AND d.adnum = a.attnum AND a.atthasdef), a.attnotnull FROM pg_catalog.pg_attribute a WHERE a.attrelid = (SELECT oid FROM pg_catalog.pg_class WHERE relname = 'users') AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum;",
            "SELECT x.* FROM public.users x ORDER BY x.id LIMIT 200;",
            "UPDATE public.users SET name = 'Ada Lovelace' WHERE id = 1;",
            "SELECT t.oid, t.*, pg_tablespace_location(t.oid) loc FROM pg_catalog.pg_tablespace t ORDER BY t.oid;",
            "SELECT string_agg(word, ',') FROM pg_catalog.pg_get_keywords() WHERE word <> ALL ('{select,from}'::text[]);",
        ];
        for sql in probes {
            send_simple_query(&mut c, sql);
            let (m, s) = read_until_ready(&mut c);
            assert_eq!(s, b'I', "Query failed state: {}", sql);
            assert!(
                !m.iter().any(|(t, _)| *t == b'E'),
                "Query returned PG Error: {} -> {:?}",
                sql,
                m.iter()
                    .filter(|(t, _)| *t == b'E')
                    .map(|(_, b)| String::from_utf8_lossy(b).into_owned())
                    .collect::<Vec<_>>()
            );
        }

        // Verify `SHOW transaction_read_only` specifically reports `off`
        send_simple_query(&mut c, "SHOW transaction_read_only;");
        let (m, _) = read_until_ready(&mut c);
        assert_eq!(decode_text_rows(&m), vec![vec![Some("off".into())]]);

        send_msg(&mut c, b'X', &[]);
        drop(c);
        handle.stop();
        drop(db);

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}.dtwal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.lock", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.dtdwb", db_path.display()));
    }

    #[test]
    fn pgwire_login_limits_and_read_only() {
        // max_connections (53300), trust username check (28000), and read_only GUC
        let db_path = std::env::temp_dir().join("dovetail_pgwire_hardening.dtdb");
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}.dtwal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.lock", db_path.display()));

        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let cfg = PgServerConfig {
            host: "127.0.0.1".into(),
            port: 0,
            username: "admin".into(),
            password: None,
            max_connections: 1,
            read_only: true,
            ..Default::default()
        };
        let server = PgWireServer::bind(db.clone(), cfg).unwrap();
        let mut handle = server.spawn_background().unwrap();
        let addr = handle.local_addr();

        // Wrong user in trust mode -> 28000
        {
            let mut bad = TcpStream::connect(addr).unwrap();
            send_startup(&mut bad, "intruder", "dovetail");
            let (tag, body) = read_frontend_message(&mut bad).unwrap().unwrap();
            assert_eq!(tag, b'E');
            assert!(String::from_utf8_lossy(&body).contains("28000"));
        }

        // First valid connection occupies the 1 allowed slot
        // (the rejected connection gives it back a moment after its last message)
        let started = std::time::Instant::now();
        let mut c1 = loop {
            let mut c1 = TcpStream::connect(addr).unwrap();
            send_startup(&mut c1, "admin", "dovetail");
            let (tag, body) = read_frontend_message(&mut c1).unwrap().unwrap();
            if tag != b'E' {
                break c1;
            }
            assert!(String::from_utf8_lossy(&body).contains("53300"));
            assert!(started.elapsed().as_secs() < 30, "the slot is still taken");
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        let (_, ready) = read_until_ready(&mut c1);
        assert_eq!(ready, b'I');

        // Read-only GUC must report `on`
        send_simple_query(&mut c1, "SHOW transaction_read_only;");
        let (m, _) = read_until_ready(&mut c1);
        assert_eq!(decode_text_rows(&m), vec![vec![Some("on".into())]]);

        // Second concurrent connection must be rejected with 53300
        {
            let mut c2 = TcpStream::connect(addr).unwrap();
            send_startup(&mut c2, "admin", "dovetail");
            let (tag, body) = read_frontend_message(&mut c2).unwrap().unwrap();
            assert_eq!(tag, b'E');
            assert!(String::from_utf8_lossy(&body).contains("53300"));
        }

        send_msg(&mut c1, b'X', &[]);
        drop(c1);
        handle.stop();
        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}.dtwal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.lock", db_path.display()));
    }

    /// Arrays in the binary format, as drivers send them for `= ANY($1)`, against the text format.
    #[test]
    fn arrays_survive_the_binary_format() {
        use crate::value::{read, write_binary, write_text};
        use dovetail_common::SqlType;

        let binary = |item_oid: i32, items: &[Option<&[u8]>]| {
            let mut raw = Vec::new();
            for n in [1, items.contains(&None) as i32, item_oid, items.len() as i32, 1] {
                raw.extend(n.to_be_bytes());
            }
            for item in items {
                raw.extend(item.map_or(-1, |i| i.len() as i32).to_be_bytes());
                raw.extend(item.unwrap_or_default());
            }
            raw
        };
        let db_path = std::env::temp_dir().join(format!("dovetail_pgwire_arrays_{}.dtdb", std::process::id()));
        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let mut conn = dovetail_db::Connection::new(db);
        for (array_oid, raw, want) in [
            (1007, binary(23, &[Some(&7i32.to_be_bytes()), Some(&(-1i32).to_be_bytes())]), "{7,-1}"),
            (1016, binary(20, &[Some(&(1i64 << 40).to_be_bytes())]), "{1099511627776}"),
            (1015, binary(1043, &[Some(b"a"), Some(b"b,c")]), "{a,\"b,c\"}"),
            (1009, binary(25, &[Some(b"fast"), None, Some(b"NULL"), Some(b"")]), "{fast,NULL,\"NULL\",\"\"}"),
            (1182, binary(1082, &[Some(&0i32.to_be_bytes())]), "{2000-01-01}"),
            (2951, binary(2950, &[Some(&[0x11; 16])]), "{11111111-1111-1111-1111-111111111111}"),
        ] {
            let ty = SqlType::from_oid(array_oid, -1).unwrap();
            conn.with_names(|names| {
                let value = read(&raw, &ty, true, Some(names), None)?;
                let (mut text, mut back) = (vec![], vec![]);
                write_text(&mut text, &value, &ty, names);
                write_binary(&mut back, &value, &ty, names, None)?;
                assert_eq!(String::from_utf8(text).unwrap(), want);
                assert_eq!(back, raw, "{want}");
                assert_eq!(read(want.as_bytes(), &ty, false, Some(names), None)?, value);
                Ok(())
            })
            .unwrap();
        }
        drop(conn);
        for suffix in ["", ".dtwal", ".lock", ".dtdwb"] {
            let _ = std::fs::remove_file(format!("{}{suffix}", db_path.display()));
        }
    }

    #[test]
    fn pgwire_unix_domain_socket_behavior() {
        let db_path = std::env::temp_dir().join(format!(
            "dovetail_pgwire_uds_{}.dtdb",
            std::process::id()
        ));
        let sock_path = std::env::temp_dir().join(format!(
            "dovetail_pgwire_uds_{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&sock_path);

        let db = Arc::new(Database::open(&db_path, DatabaseOptions::default()).unwrap());
        let cfg = PgServerConfig {
            port: 0,
            unix_socket: Some(sock_path.clone()),
            ..PgServerConfig::default()
        };

        #[cfg(not(unix))]
        {
            let res = PgWireServer::bind(db.clone(), cfg);
            assert!(res.is_err());
            assert_eq!(res.err().unwrap().kind(), io::ErrorKind::Unsupported);
        }

        #[cfg(unix)]
        {
            let server = PgWireServer::bind(db.clone(), cfg).unwrap();
            let mut handle = server.spawn_background().unwrap();
            let mut u = std::os::unix::net::UnixStream::connect(&sock_path).unwrap();
            send_startup(&mut u, "postgres", "dovetail");
            let (_, ready) = read_until_ready(&mut u);
            assert_eq!(ready, b'I');

            send_simple_query(&mut u, "SELECT 1 + 41 AS ans;");
            let (msgs, ready2) = read_until_ready(&mut u);
            assert_eq!(ready2, b'I');
            assert_eq!(decode_text_rows(&msgs), vec![vec![Some("42".into())]]);

            send_msg(&mut u, b'X', &[]);
            drop(u);
            handle.stop();
            assert!(!sock_path.exists());
        }

        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(format!("{}.dtwal", db_path.display()));
        let _ = std::fs::remove_file(format!("{}.lock", db_path.display()));
    }
}
