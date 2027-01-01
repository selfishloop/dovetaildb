//! Sends the messages in `tests/protocol/*.txt` and compares every byte that matters in the answers
//! with what PostgreSQL 18 sent for the same messages.
//!
//! A case begins with `# name`. Then follows one message per line, with its parts separated by ` | `:
//!
//! ```text
//! Q select 1
//! P statement | sql | parameter OIDs
//! B portal | statement | parameter formats | parameters | result formats
//! D S statement        or  D P portal
//! E portal | rows
//! C S statement        or  C P portal
//! S, H (Flush), d data, c, f reason
//! ```
//!
//! The text of a `Q` and `d` may be given as bytes too.
//!
//! A parameter is `NULL`, bytes in hexadecimal digits after `0x`, or text. `wait` sends the messages and
//! reads until ReadyForQuery, `copy` until the server waits for data. Every line of an answer begins with
//! `= `. Each case has a connection of its own; `start name=value` lines give settings for its login.
//!
//! A case whose name begins with `known: ` must give another answer than PostgreSQL.
//!
//! `DOVETAIL_PG_RECORD=1` records the answers of the server at `DOVETAIL_PG_REF_ADDR`, where there must be
//! new databases `dovetail_protocol_cases` and `dovetail_protocol_clients`.

use std::io::{BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use dovetail_db::{Database, DatabaseOptions};
use dovetail_pgwire::{PgServerConfig, PgWireServer};

struct Client {
    stream: BufReader<TcpStream>,
    waiting: Vec<u8>,
    /// Formats of the last RowDescription, so that values are shown in the right way.
    formats: Vec<bool>,
}

/// Types that somebody has made have other numbers in every database.
fn number(oid: i32) -> String {
    if oid < 16384 { oid.to_string() } else { "own".to_owned() }
}

fn message(tag: Option<u8>, body: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = tag.into_iter().collect();
    out.extend((body.len() as i32 + 4).to_be_bytes());
    out.extend(body);
    out
}

fn texts(body: &[u8]) -> Vec<String> {
    body.split(|b| *b == 0).map(|t| String::from_utf8_lossy(t).into_owned()).collect()
}

/// Reads the parts of a message.
struct Parts<'a>(&'a [u8]);

impl<'a> Parts<'a> {
    fn take(&mut self, len: usize) -> &'a [u8] {
        let (taken, rest) = self.0.split_at(len);
        self.0 = rest;
        taken
    }
    fn i16(&mut self) -> i16 {
        i16::from_be_bytes(self.take(2).try_into().unwrap())
    }
    fn i32(&mut self) -> i32 {
        i32::from_be_bytes(self.take(4).try_into().unwrap())
    }
    fn text(&mut self) -> String {
        let len = self.0.iter().position(|b| *b == 0).unwrap();
        let text = String::from_utf8_lossy(self.take(len)).into_owned();
        self.take(1);
        text
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn bytes_of(text: &str) -> Vec<u8> {
    match text.strip_prefix("0x") {
        Some(digits) => (0..digits.len() / 2).map(|i| u8::from_str_radix(&digits[2 * i..2 * i + 2], 16).unwrap()).collect(),
        None => text.replace("\\n", "\n").replace("\\t", "\t").into_bytes(),
    }
}

fn numbers(text: &str) -> Vec<i32> {
    text.split_whitespace().map(|n| n.parse().unwrap()).collect()
}

impl Client {
    fn connect(addr: SocketAddr, database: &str, password: &str, start: &[(&str, &str)]) -> Client {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_nodelay(true).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut client = Client { stream: BufReader::new(stream), waiting: vec![], formats: vec![] };
        let mut body = (3i32 << 16).to_be_bytes().to_vec();
        for (name, value) in [("user", "postgres"), ("database", database)].iter().chain(start) {
            body.extend(format!("{name}\0{value}\0").bytes());
        }
        body.push(0);
        client.waiting = message(None, &body);
        client.flush();
        loop {
            match client.read() {
                Some((b'R', body)) if body[..4] == 3i32.to_be_bytes() => {
                    client.waiting = message(Some(b'p'), format!("{password}\0").as_bytes());
                    client.flush();
                }
                Some((b'Z', _)) | None => return client,
                Some((b'E', body)) => {
                    client.waiting = body;
                    return client;
                }
                Some(_) => {}
            }
        }
    }

    fn flush(&mut self) {
        let waiting = std::mem::take(&mut self.waiting);
        let _ = self.stream.get_mut().write_all(&waiting);
    }

    fn read(&mut self) -> Option<(u8, Vec<u8>)> {
        let mut head = [0; 5];
        self.stream.read_exact(&mut head).ok()?;
        let len = i32::from_be_bytes(head[1..].try_into().unwrap()) as usize - 4;
        let mut body = vec![0; len];
        self.stream.read_exact(&mut body).ok()?;
        Some((head[0], body))
    }

    /// Reads messages until one with the tag `end` and shows them.
    fn answers(&mut self, end: u8, shown: &mut Vec<String>) {
        self.flush();
        loop {
            let Some((tag, body)) = self.read() else {
                shown.push("connection closed".into());
                return;
            };
            shown.push(self.show(tag, &body));
            if tag == end || tag == b'Z' {
                return;
            }
        }
    }

    fn show(&mut self, tag: u8, body: &[u8]) -> String {
        let mut parts = Parts(body);
        let letter = tag as char;
        let text = match tag {
            b'Z' => (body[0] as char).to_string(),
            b'C' => parts.text(),
            // The servers have different defaults.
            b'S' => texts(body)[..2].join("=").replace("Etc/UTC", "UTC"),
            b't' => (0..parts.i16()).map(|_| number(parts.i32())).collect::<Vec<_>>().join(" "),
            b'T' => {
                self.formats.clear();
                let mut all = vec![];
                for _ in 0..parts.i16() {
                    let name = parts.text();
                    parts.take(6);
                    let (oid, size, typmod, is_binary) = (parts.i32(), parts.i16(), parts.i32(), parts.i16() == 1);
                    self.formats.push(is_binary);
                    all.push(format!("{name}:{}:{size}:{typmod}{}", number(oid), if is_binary { ":binary" } else { "" }));
                }
                all.join(" ")
            }
            b'D' => {
                let count = parts.i16() as usize;
                let mut value = |i: usize| match parts.i32() {
                    -1 => "NULL".to_owned(),
                    len => {
                        let bytes = parts.take(len as usize);
                        let is_binary = self.formats.get(i) == Some(&true) || std::str::from_utf8(bytes).is_err();
                        if is_binary { format!("0x{}", hex(bytes)) } else { without_oids(&String::from_utf8_lossy(bytes)).replace('\n', "\\n") }
                    }
                };
                (0..count).map(&mut value).collect::<Vec<_>>().join(" | ")
            }
            b'E' | b'N' => {
                // Not the text and not the place in the source.
                let fields = texts(body).into_iter().filter(|f| f.starts_with(['V', 'C', 's', 't', 'c', 'n']));
                let fields = fields.map(|f| if f.starts_with("spg_temp_") { "spg_temp".into() } else { f });
                fields.collect::<Vec<_>>().join(" ")
            }
            b'd' => std::str::from_utf8(body).map_or_else(|_| format!("0x{}", hex(body)), |text| text.replace('\n', "\\n")),
            _ => hex(body),
        };
        format!("{letter} {text}").trim_end().to_owned()
    }

    fn put(&mut self, line: &str) {
        let (tag, rest) = (line.as_bytes()[0], line.get(2..).unwrap_or(""));
        let parts: Vec<&str> = rest.split('|').map(str::trim).collect();
        let part = |i: usize| parts.get(i).copied().unwrap_or("");
        let mut body = vec![];
        let name = |body: &mut Vec<u8>, text: &str| {
            body.extend(text.bytes());
            body.push(0);
        };
        let formats = |body: &mut Vec<u8>, text: &str| {
            let formats = numbers(text);
            body.extend((formats.len() as i16).to_be_bytes());
            formats.iter().for_each(|f| body.extend((*f as i16).to_be_bytes()));
        };
        match tag {
            b'Q' if rest.starts_with("0x") => body = [bytes_of(rest), vec![0]].concat(),
            b'Q' | b'f' => name(&mut body, rest),
            b'P' => {
                // The text may have a `|`.
                let (sql, oids) = rest.split_once('|').and_then(|r| r.1.rsplit_once('|')).unwrap();
                name(&mut body, part(0));
                name(&mut body, sql.trim());
                let oids = numbers(oids);
                body.extend((oids.len() as i16).to_be_bytes());
                oids.iter().for_each(|oid| body.extend(oid.to_be_bytes()));
            }
            b'B' => {
                name(&mut body, part(0));
                name(&mut body, part(1));
                formats(&mut body, part(2));
                let params: Vec<&str> = part(3).split(',').map(str::trim).filter(|p| !p.is_empty()).collect();
                body.extend((params.len() as i16).to_be_bytes());
                for param in params {
                    if param == "NULL" {
                        body.extend((-1i32).to_be_bytes());
                    } else {
                        let bytes = bytes_of(param);
                        body.extend((bytes.len() as i32).to_be_bytes());
                        body.extend(bytes);
                    }
                }
                formats(&mut body, part(4));
            }
            b'D' | b'C' => {
                body.push(rest.as_bytes()[0]);
                name(&mut body, rest[1..].trim());
            }
            b'E' => {
                name(&mut body, part(0));
                body.extend(part(1).parse::<i32>().unwrap_or(0).to_be_bytes());
            }
            b'd' => body = bytes_of(rest),
            _ => {}
        }
        self.waiting.extend(message(Some(tag), &body));
    }
}

/// Numbers that only this server has given to its tables are shown as `#`.
fn without_oids(text: &str) -> String {
    let mut out = String::new();
    for part in text.split_inclusive(|c: char| !c.is_ascii_digit()) {
        let digits = part.trim_end_matches(|c: char| !c.is_ascii_digit());
        match digits.parse::<u32>() {
            Ok(16_384..=999_999) => out += &format!("#{}", &part[digits.len()..]),
            _ => out += part,
        }
    }
    out
}

/// Replaces `{oid:table}` and `{type:name}`.
fn with_oids(line: &str, addr: SocketAddr, database: &str, password: &str) -> String {
    let mut line = line.to_owned();
    let find = |line: &str| {
        let of = |mark: &'static str, table| line.split_once(mark).map(|(before, rest)| (before.to_owned(), rest.to_owned(), table));
        of("{oid:", "pg_class where relname").or_else(|| of("{type:", "pg_type where typname"))
    };
    while let Some((before, rest, place)) = find(&line) {
        let (table, after) = rest.split_once('}').unwrap();
        let mut client = Client::connect(addr, database, password, &[]);
        client.put(&format!("Q select 'oid=' || oid from {place} = '{table}'"));
        client.flush();
        let oid = loop {
            let (tag, body) = client.read().unwrap();
            if tag == b'D' {
                break String::from_utf8(body[10..].to_vec()).unwrap();
            }
            assert_ne!(tag, b'Z', "no table {table}");
        };
        line = format!("{before}{oid}{after}");
    }
    line
}

/// Runs a case and returns its lines with the answers after them.
fn run(addr: SocketAddr, database: &str, password: &str, lines: &[&str]) -> Vec<String> {
    // An order inside of parentheses is not that of the result.
    let has_order = lines.iter().any(|line| {
        let mut depth = 0;
        let outer = |c: &char| {
            depth += (*c == '(') as i32 - (*c == ')') as i32;
            depth == 0
        };
        line.to_ascii_lowercase().chars().filter(outer).collect::<String>().contains("order by")
    });
    let start: Vec<(&str, &str)> = lines.iter().filter_map(|l| l.strip_prefix("start ")?.split_once('=')).collect();
    let mut client = Client::connect(addr, database, password, &start);
    let mut out = vec![];
    if !client.waiting.is_empty() {
        let body = std::mem::take(&mut client.waiting);
        out.push(format!("= {}", client.show(b'E', &body)));
        return lines.iter().map(|l| l.to_string()).chain(out).collect();
    }
    for line in lines {
        out.push(line.to_string());
        let mut shown = vec![];
        match *line {
            "wait" => client.answers(b'Z', &mut shown),
            "copy" => client.answers(b'G', &mut shown),
            line if line.starts_with("start ") => {}
            line => client.put(&with_oids(line, addr, database, password)),
        }
        // Settings may be reported in any order.
        shown.chunk_by_mut(|a: &String, b| a.starts_with("S ") && b.starts_with("S ")).for_each(<[String]>::sort);
        if !has_order {
            shown.chunk_by_mut(|a, b| a.starts_with("D ") && b.starts_with("D ")).for_each(<[String]>::sort);
        }
        out.extend(shown.into_iter().map(|s| format!("= {s}")));
    }
    out
}

#[test]
fn messages_are_answered_as_by_postgresql() {
    check("cases");
}

/// What drivers, ORMs and tools send, with the tables of the first case.
#[test]
fn clients_get_the_answers_of_postgresql() {
    check("clients");
}

fn check(file: &str) {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/protocol/{file}.txt"));
    let database = format!("dovetail_protocol_{file}");
    let text = std::fs::read_to_string(&path).unwrap().replace('\r', "");
    let cases = text.split("\n# ").map(|case| {
        let mut lines = case.lines().map(str::trim_end).filter(|l| !l.is_empty());
        (lines.next().unwrap().trim_start_matches("# "), lines.collect::<Vec<_>>())
    });
    if std::env::var_os("DOVETAIL_PG_RECORD").is_some() {
        let addr = std::env::var("DOVETAIL_PG_REF_ADDR").unwrap().parse().unwrap();
        let password = std::env::var("DOVETAIL_PG_REF_PASS").unwrap_or_default();
        let mut recorded = String::new();
        for (name, lines) in cases {
            let messages: Vec<&str> = lines.into_iter().filter(|l| !l.starts_with('=')).collect();
            recorded += &format!("# {name}\n{}\n\n", run(addr, &database, &password, &messages).join("\n"));
        }
        return std::fs::write(path, recorded).unwrap();
    }

    let dir = std::env::temp_dir().join(format!("{database}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let db = Arc::new(Database::open(dir.join("t.dtdb"), DatabaseOptions::default()).unwrap());
    let config = PgServerConfig { host: "127.0.0.1".into(), port: 0, ..PgServerConfig::default() };
    let mut server = PgWireServer::bind(db.clone(), config).unwrap().spawn_background().unwrap();
    let (mut wrong, mut total) = (vec![], 0);
    for (name, lines) in cases {
        let messages: Vec<&str> = lines.iter().copied().filter(|l| !l.starts_with('=')).collect();
        let got = run(server.local_addr(), &database, "", &messages);
        total += 1;
        // What is known to be different must not become right without anybody noticing.
        let is_known = name.starts_with("known: ");
        if (got != lines) != is_known {
            let want = lines.join("\n    ");
            wrong.push(format!("# {name}\n  want\n    {want}\n  got\n    {}", got.join("\n    ")));
        }
    }
    server.stop();
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(wrong.is_empty(), "{} of {total} differ:\n{}", wrong.len(), wrong.join("\n"));
}
