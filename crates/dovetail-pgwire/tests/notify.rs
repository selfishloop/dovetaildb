//! `LISTEN` and `NOTIFY` between the clients of a server.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgWireServer};

struct Client {
    stream: TcpStream,
    pid: i32,
}

impl Client {
    fn new(addr: SocketAddr) -> Client {
        let mut stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        let body = [&196608i32.to_be_bytes()[..], b"user\0postgres\0database\0x\0\0"].concat();
        stream.write_all(&[&(body.len() as i32 + 4).to_be_bytes()[..], &body].concat()).unwrap();
        let mut client = Client { stream, pid: 0 };
        while client.message().0 != b'Z' {}
        client
    }

    fn message(&mut self) -> (u8, Vec<u8>) {
        let mut head = [0; 5];
        self.stream.read_exact(&mut head).unwrap();
        let mut body = vec![0; i32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
        self.stream.read_exact(&mut body).unwrap();
        if head[0] == b'K' {
            self.pid = i32::from_be_bytes(body[..4].try_into().unwrap());
        }
        (head[0], body)
    }

    /// Tags, errors and messages in their order, the last ones as `channel=payload`.
    fn query(&mut self, sql: &str) -> String {
        self.send(sql);
        let mut found = vec![];
        loop {
            let (tag, body) = self.message();
            match tag {
                b'Z' => return found.join(" "),
                b'C' => found.push(String::from_utf8_lossy(&body[..body.len() - 1]).into_owned()),
                b'E' => found.push(body.split(|b| *b == 0).find(|p| p.first() == Some(&b'C')).map(|p| String::from_utf8_lossy(&p[1..]).into_owned()).unwrap()),
                b'A' => found.push(shown(&body).1),
                _ => {}
            }
        }
    }

    fn send(&mut self, sql: &str) {
        self.stream.write_all(&[b"Q", &(sql.len() as i32 + 5).to_be_bytes()[..], sql.as_bytes(), &[0]].concat()).unwrap();
    }

    /// Waits for the next message of `NOTIFY` without asking for anything.
    fn notified(&mut self) -> (i32, String) {
        let (tag, body) = self.message();
        assert_eq!(tag, b'A');
        shown(&body)
    }

    fn hears_nothing(&mut self) {
        self.stream.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
        let result = self.stream.read(&mut [0]);
        self.stream.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
        assert!(matches!(&result, Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)), "{result:?}");
    }
}

fn shown(body: &[u8]) -> (i32, String) {
    let mut parts = body[4..].split(|b| *b == 0).map(|part| String::from_utf8(part.to_vec()).unwrap());
    (i32::from_be_bytes(body[..4].try_into().unwrap()), format!("{}={}", parts.next().unwrap(), parts.next().unwrap()))
}

fn with_server(name: &str, f: impl FnOnce(SocketAddr)) {
    let folder = std::env::temp_dir().join(format!("dovetail_notify_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let db = Arc::new(Database::open(folder.join("x.db"), DatabaseOptions::default()).unwrap());
    let config = PgServerConfig { host: "127.0.0.1".into(), port: 0, ..PgServerConfig::default() };
    let mut server = PgWireServer::bind(db, config).unwrap().spawn_background().unwrap();
    f(server.local_addr());
    server.stop();
    let _ = std::fs::remove_dir_all(&folder);
}

#[test]
fn a_client_that_waits_is_told_at_once() {
    with_server("waits", |addr| {
        let (mut a, mut b) = (Client::new(addr), Client::new(addr));
        assert_eq!(a.query("LISTEN news"), "LISTEN");
        assert_eq!(b.query("NOTIFY news, 'one'"), "NOTIFY");
        assert_eq!(a.notified(), (b.pid, "news=one".into()));
        assert_eq!(b.query("SELECT pg_notify('news', i::text) FROM generate_series(1, 3) i"), "SELECT 3");
        for i in 1..=3 {
            assert_eq!(a.notified().1, format!("news={i}"));
        }
        assert_eq!(b.query("NOTIFY other"), "NOTIFY");
        a.hears_nothing();
        // Its own messages come before it has its turn again.
        assert_eq!(a.query("NOTIFY news, 'mine'"), "NOTIFY news=mine");
        assert_eq!(a.query("UNLISTEN news"), "UNLISTEN");
        assert_eq!(b.query("NOTIFY news"), "NOTIFY");
        a.hears_nothing();
        assert_eq!(a.query("SELECT 1"), "SELECT 1");
    });
}

#[test]
fn messages_wait_for_the_end_of_both_transactions() {
    with_server("transactions", |addr| {
        let (mut a, mut b) = (Client::new(addr), Client::new(addr));
        assert_eq!(a.query("LISTEN news"), "LISTEN");
        // That of the sender: rolled back, partly rolled back, and with equal messages.
        assert_eq!(b.query("BEGIN; NOTIFY news, 'never'"), "BEGIN NOTIFY");
        assert_eq!(b.query("ROLLBACK"), "ROLLBACK");
        assert_eq!(b.query("BEGIN; NOTIFY news, '1'; SAVEPOINT s; NOTIFY news, '2'; ROLLBACK TO s; NOTIFY news, '3'; NOTIFY news, '1'"), "BEGIN NOTIFY SAVEPOINT NOTIFY ROLLBACK NOTIFY NOTIFY");
        a.hears_nothing();
        assert_eq!(b.query("COMMIT"), "COMMIT");
        assert_eq!((a.notified().1, a.notified().1), ("news=1".into(), "news=3".into()));
        // That of the listener, also after an error.
        assert_eq!(a.query("BEGIN"), "BEGIN");
        assert_eq!(b.query("NOTIFY news, 'later'"), "NOTIFY");
        a.hears_nothing();
        assert_eq!(a.query("SELECT 1 / 0"), "22012");
        a.hears_nothing();
        assert_eq!(a.query("ROLLBACK"), "ROLLBACK news=later");
        // Listening begins and ends with the commit.
        assert_eq!(b.query("BEGIN; LISTEN news; ROLLBACK; NOTIFY news, 'x'"), "BEGIN LISTEN ROLLBACK NOTIFY");
        assert_eq!(a.notified().1, "news=x");
        assert_eq!(b.query("NOTIFY news, 'a'; SELECT 1 / 0"), "NOTIFY 22012");
        a.hears_nothing();
    });
}

#[test]
fn a_trigger_tells_what_has_changed() {
    with_server("trigger", |addr| {
        let (mut a, mut b) = (Client::new(addr), Client::new(addr));
        assert_eq!(b.query("CREATE TABLE t (id INT PRIMARY KEY); CREATE TRIGGER told AFTER INSERT ON t FOR EACH ROW BEGIN SELECT pg_notify('t', NEW.id::text); END"), "CREATE TABLE CREATE TRIGGER");
        assert_eq!(a.query("LISTEN t"), "LISTEN");
        assert_eq!(b.query("INSERT INTO t VALUES (7), (8)"), "INSERT 0 2");
        assert_eq!((a.notified().1, a.notified().1), ("t=7".into(), "t=8".into()));
        assert_eq!(b.query("INSERT INTO t VALUES (9), (7)"), "23505");
        a.hears_nothing();
    });
}

/// All listeners must get all messages, in the same order, whatever they do meanwhile.
#[test]
fn nothing_is_lost_or_out_of_order() {
    const SENDERS: usize = 4;
    const EACH: usize = 300;
    with_server("many", |addr| {
        let listeners: Vec<Client> = (0..3)
            .map(|_| {
                let mut client = Client::new(addr);
                assert_eq!(client.query("LISTEN many"), "LISTEN");
                client
            })
            .collect();
        let all: Vec<Vec<String>> = std::thread::scope(|scope| {
            for s in 0..SENDERS {
                scope.spawn(move || {
                    let mut client = Client::new(addr);
                    for i in 0..EACH {
                        assert_eq!(client.query(&format!("NOTIFY many, '{s}/{i}'")), "NOTIFY");
                    }
                });
            }
            let threads: Vec<_> = listeners
                .into_iter()
                .enumerate()
                .map(|(l, mut client)| {
                    scope.spawn(move || {
                        let mut got = vec![];
                        while got.len() < SENDERS * EACH {
                            // The first one only waits. The others also ask, some in transactions.
                            if l > 0 && got.len() % 7 == 0 {
                                client.send(if l == 1 { "SELECT 1" } else { "BEGIN; SELECT 1; COMMIT" });
                                loop {
                                    match client.message() {
                                        (b'A', body) => got.push(shown(&body).1),
                                        (b'Z', _) => break,
                                        _ => {}
                                    }
                                }
                                if got.len() >= SENDERS * EACH {
                                    break;
                                }
                            }
                            got.push(client.notified().1);
                        }
                        got
                    })
                })
                .collect();
            threads.into_iter().map(|t| t.join().unwrap()).collect()
        });
        assert_eq!(all[0].len(), SENDERS * EACH);
        assert!(all.iter().all(|got| *got == all[0]));
        for s in 0..SENDERS {
            let own: Vec<String> = all[0].iter().filter(|m| m.starts_with(&format!("many={s}/"))).cloned().collect();
            assert_eq!(own, (0..EACH).map(|i| format!("many={s}/{i}")).collect::<Vec<_>>());
        }
    });
}
