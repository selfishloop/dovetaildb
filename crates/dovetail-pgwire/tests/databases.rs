//! `CREATE DATABASE` and `DROP DATABASE`, which tools use for databases that they need only for a while.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;

use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgServerHandle, PgWireServer};

struct Client(TcpStream);

impl Client {
    fn new(addr: SocketAddr, database: &str) -> Client {
        let mut stream = TcpStream::connect(addr).unwrap();
        let body = [&196608i32.to_be_bytes()[..], format!("user\0postgres\0database\0{database}\0\0").as_bytes()].concat();
        stream.write_all(&[&(body.len() as i32 + 4).to_be_bytes()[..], &body].concat()).unwrap();
        let mut client = Client(stream);
        client.answer();
        client
    }

    /// The first values of the rows and the tags, or the code of the error.
    fn answer(&mut self) -> String {
        let mut found = vec![];
        loop {
            let mut head = [0; 5];
            self.0.read_exact(&mut head).unwrap();
            let mut body = vec![0; i32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4];
            self.0.read_exact(&mut body).unwrap();
            let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
            match head[0] {
                b'Z' => return found.join(" "),
                b'C' => found.push(text(&body[..body.len() - 1])),
                b'D' => found.push(text(&body[6..6 + i32::from_be_bytes(body[2..6].try_into().unwrap()) as usize])),
                b'E' => found.push(body.split(|b| *b == 0).find(|part| part.first() == Some(&b'C')).map(|part| text(&part[1..])).unwrap()),
                _ => {}
            }
        }
    }

    fn query(&mut self, sql: &str) -> String {
        self.0.write_all(&[b"Q", &(sql.len() as i32 + 5).to_be_bytes()[..], sql.as_bytes(), &[0]].concat()).unwrap();
        self.answer()
    }
}

fn serve(path: &Path) -> (PgServerHandle, SocketAddr) {
    let db = Arc::new(Database::open(path, DatabaseOptions::default()).unwrap());
    let config = PgServerConfig { host: "127.0.0.1".into(), port: 0, ..PgServerConfig::default() };
    let server = PgWireServer::bind(db, config).unwrap().spawn_background().unwrap();
    let addr = server.local_addr();
    (server, addr)
}

#[test]
fn databases_are_made_used_and_dropped() {
    let folder = std::env::temp_dir().join(format!("dovetail_databases_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("main.dtdb");
    {
        let (mut server, addr) = serve(&path);
        let mut main = Client::new(addr, "shop");
        assert_eq!(main.query("CREATE TABLE t(n int); INSERT INTO t VALUES (1)"), "CREATE TABLE INSERT 0 1");
        assert_eq!(main.query("CREATE DATABASE \"Shadow-1\" WITH ENCODING 'UTF8' TEMPLATE template0"), "CREATE DATABASE");
        assert_eq!(main.query("CREATE DATABASE kept"), "CREATE DATABASE");
        assert_eq!(main.query("CREATE DATABASE kept"), "42P04");
        assert_eq!(main.query("CREATE DATABASE shop"), "42P04");
        assert_eq!(main.query("CREATE DATABASE x ENCODING 'LATIN5'"), "0A000");
        assert_eq!(main.query("SELECT datname FROM pg_database ORDER BY datname"), "Shadow-1 kept shop SELECT 3");
        assert_eq!(main.query("BEGIN"), "BEGIN");
        assert_eq!(main.query("CREATE DATABASE x"), "25001");
        assert_eq!(main.query("ROLLBACK"), "ROLLBACK");
        assert_eq!(main.query("SELECT 1; CREATE DATABASE x"), "1 SELECT 1 25001");

        // Nothing of one database is in another one.
        let mut shadow = Client::new(addr, "Shadow-1");
        assert_eq!(shadow.query("SELECT current_database()"), "Shadow-1 SELECT 1");
        assert_eq!(shadow.query("SELECT * FROM t"), "42P01");
        assert_eq!(shadow.query("CREATE TABLE t(n int); INSERT INTO t VALUES (2)"), "CREATE TABLE INSERT 0 1");
        assert_eq!(shadow.query("DROP DATABASE \"Shadow-1\""), "55006");
        assert_eq!(shadow.query("DROP DATABASE shop"), "0A000");
        assert_eq!(Client::new(addr, "kept").query("CREATE TABLE k(n int); INSERT INTO k VALUES (3)"), "CREATE TABLE INSERT 0 1");
        // It waits a while for the others, and then gives up.
        assert_eq!(main.query("DROP DATABASE \"Shadow-1\""), "55006");
        drop(shadow);
        assert_eq!(main.query("DROP DATABASE \"Shadow-1\""), "DROP DATABASE");
        assert_eq!(main.query("DROP DATABASE \"Shadow-1\""), "3D000");
        assert_eq!(main.query("DROP DATABASE IF EXISTS \"Shadow-1\""), "DROP DATABASE");
        assert_eq!(main.query("SELECT n FROM t"), "1 SELECT 1");
        drop(main);
        server.stop();
    }
    let left: Vec<_> = std::fs::read_dir(folder.join("main.dtdb.databases")).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
    assert!(left.iter().all(|name| name.starts_with("kept.dtdb")), "{left:?}");
    {
        // The clients of before may take a moment to go.
        let mut tries = 0;
        while Database::open(&path, DatabaseOptions::default()).is_err() && tries < 100 {
            tries += 1;
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let (mut server, addr) = serve(&path);
        assert_eq!(Client::new(addr, "kept").query("SELECT n FROM k"), "3 SELECT 1");
        assert_eq!(Client::new(addr, "shop").query("SELECT n FROM t"), "1 SELECT 1");
        server.stop();
    }
    let _ = std::fs::remove_dir_all(&folder);
}
