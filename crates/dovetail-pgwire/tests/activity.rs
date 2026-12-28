//! Clients see in `pg_stat_activity` what others do, and can end their statements.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgWireServer};

struct Client {
    stream: TcpStream,
    pid: i32,
}

impl Client {
    fn new(addr: SocketAddr, application: &str) -> Client {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(60))).unwrap();
        let names = format!("user\0postgres\0database\0x\0application_name\0{application}\0\0");
        let body = [&196608i32.to_be_bytes()[..], names.as_bytes()].concat();
        stream.write_all(&[&(body.len() as i32 + 4).to_be_bytes()[..], &body].concat()).unwrap();
        let mut client = Client { stream, pid: 0 };
        client.answer();
        client
    }

    fn send(&mut self, sql: &str) {
        self.stream.write_all(&[b"Q", &(sql.len() as i32 + 5).to_be_bytes()[..], sql.as_bytes(), &[0]].concat()).unwrap();
    }

    /// The first values of the rows, and the codes of errors.
    fn answer(&mut self) -> Vec<String> {
        let mut found = vec![];
        loop {
            let mut head = [0; 5];
            self.stream.read_exact(&mut head).unwrap();
            let mut body = vec![0; i32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
            self.stream.read_exact(&mut body).unwrap();
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            match head[0] {
                b'Z' => return found,
                b'K' => self.pid = i32::from_be_bytes(body[..4].try_into().unwrap()),
                b'D' => found.push(text(&body[6..6 + i32::from_be_bytes(body[2..6].try_into().unwrap()) as usize])),
                b'E' => found.push(body.split(|b| *b == 0).find(|p| p.first() == Some(&b'C')).map(|p| text(&p[1..])).unwrap()),
                _ => {}
            }
        }
    }

    fn query(&mut self, sql: &str) -> String {
        self.send(sql);
        self.answer().join(" ")
    }
}

#[test]
fn a_statement_of_another_client_is_seen_and_canceled() {
    let folder = std::env::temp_dir().join(format!("dovetail_activity_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let db = Arc::new(Database::open(folder.join("x.db"), DatabaseOptions::default()).unwrap());
    let config = PgServerConfig { host: "127.0.0.1".into(), port: 0, ..PgServerConfig::default() };
    let mut server = PgWireServer::bind(db, config).unwrap().spawn_background().unwrap();
    let addr = server.local_addr();
    let (mut a, mut b) = (Client::new(addr, "slow one"), Client::new(addr, "watcher"));
    let look = |b: &mut Client, column: &str, pid: i32| b.query(&format!("SELECT {column} FROM pg_stat_activity WHERE pid = {pid}"));
    let pid = a.pid;

    assert_eq!(look(&mut b, "state", pid), "idle");
    assert_eq!(look(&mut b, "application_name", pid), "slow one");
    assert_eq!(b.query("SELECT count(*) FROM pg_stat_activity"), "2");

    // It would run for minutes.
    let slow = "SELECT count(*) FROM generate_series(1, 100000) x, generate_series(1, 1000000) y WHERE (x + y) % 7 = 3";
    a.send(slow);
    let start = Instant::now();
    while look(&mut b, "state", pid) != "active" {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(look(&mut b, "query", pid), slow);
    assert_eq!(b.query(&format!("SELECT pg_terminate_backend({pid})")), "0A000");
    assert_eq!(b.query(&format!("SELECT pg_cancel_backend({pid})")), "t");
    assert_eq!(a.answer(), ["57014"]);
    // Nothing of it is left for the next statement, also if there was none to cancel.
    assert_eq!(a.query("SELECT 5"), "5");
    assert_eq!(b.query(&format!("SELECT pg_cancel_backend({pid})")), "t");
    assert_eq!(a.query("SELECT 6"), "6");

    assert_eq!(a.query("BEGIN"), "");
    assert_eq!(look(&mut b, "state", pid), "idle in transaction");
    assert_eq!(a.query("SELECT 1 / 0"), "22012");
    assert_eq!(look(&mut b, "state", pid), "idle in transaction (aborted)");
    drop(a);
    let start = Instant::now();
    while !look(&mut b, "state", pid).is_empty() {
        assert!(start.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(b.query(&format!("SELECT pg_cancel_backend({pid})")), "f");
    drop(b);
    server.stop();
    let _ = std::fs::remove_dir_all(&folder);
}
