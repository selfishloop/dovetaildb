#![allow(dead_code)]
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use dovetail_pgwire::wire::{
    read_cstr, read_frontend_message, read_i16, read_i32, PG_CANCEL_REQUEST_CODE, PG_PROTOCOL_V3,
    PG_SSL_REQUEST_CODE,
};

#[derive(Debug, Clone)]
pub struct PgError {
    pub severity: String,
    pub sqlstate: String,
    pub message: String,
}

#[derive(Debug, Clone)]
pub struct PgColMeta {
    pub name: String,
    pub type_oid: i32,
    pub type_size: i16,
    pub format_code: i16,
}

#[derive(Debug, Clone, Default)]
pub struct QueryReply {
    pub columns: Vec<PgColMeta>,
    pub rows: Vec<Vec<Option<Vec<u8>>>>,
    pub command_tags: Vec<String>,
    pub errors: Vec<PgError>,
    pub ready_state: u8,
    pub portal_suspended: bool,
    pub no_data: bool,
    pub empty_query: bool,
    pub param_oids: Option<Vec<i32>>,
    pub bytes_received: usize,
}

impl QueryReply {
    pub fn first_error(&self) -> Option<&PgError> {
        self.errors.first()
    }

    pub fn text_cell(&self, row: usize, col: usize) -> Option<String> {
        self.rows
            .get(row)?
            .get(col)?
            .as_ref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct ConnectTimings {
    pub tcp_us: f64,
    pub startup_auth_us: f64,
    pub first_select_us: f64,
    pub total_us: f64,
}

pub struct PgClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    pub backend_pid: i32,
    pub backend_secret: i32,
    pub ready_state: u8,
    pub total_bytes_sent: u64,
    pub total_bytes_recv: u64,
}

impl PgClient {
    pub fn connect(addr: SocketAddr, user: &str, password: Option<&str>, db: &str) -> io::Result<Self> {
        let (c, _) = Self::connect_timed(addr, user, password, db, false, None)?;
        Ok(c)
    }

    pub fn connect_with_timeout(
        addr: SocketAddr,
        user: &str,
        password: Option<&str>,
        db: &str,
        timeout: Duration,
    ) -> io::Result<Self> {
        let (c, _) = Self::connect_timed(addr, user, password, db, false, Some(timeout))?;
        Ok(c)
    }

    pub fn connect_timed(
        addr: SocketAddr,
        user: &str,
        password: Option<&str>,
        db: &str,
        do_ssl_probe: bool,
        timeout: Option<Duration>,
    ) -> io::Result<(Self, ConnectTimings)> {
        let t0 = Instant::now();
        let stream = if let Some(to) = timeout {
            TcpStream::connect_timeout(&addr, to)?
        } else {
            TcpStream::connect(addr)?
        };
        let _ = stream.set_nodelay(true);
        if let Some(to) = timeout {
            let _ = stream.set_read_timeout(Some(to));
            let _ = stream.set_write_timeout(Some(to));
        }
        let t_tcp = Instant::now();

        let read_stream = stream.try_clone()?;
        let mut client = Self {
            reader: BufReader::with_capacity(16 * 1024, read_stream),
            writer: BufWriter::with_capacity(16 * 1024, stream),
            backend_pid: 0,
            backend_secret: 0,
            ready_state: b'I',
            total_bytes_sent: 0,
            total_bytes_recv: 0,
        };

        if do_ssl_probe {
            let mut buf = [0u8; 8];
            buf[0..4].copy_from_slice(&8u32.to_be_bytes());
            buf[4..8].copy_from_slice(&PG_SSL_REQUEST_CODE.to_be_bytes());
            client.writer.write_all(&buf)?;
            client.writer.flush()?;
            client.total_bytes_sent += 8;
            let mut resp = [0u8; 1];
            client.reader.read_exact(&mut resp)?;
            client.total_bytes_recv += 1;
        }

        let mut body = Vec::with_capacity(64);
        body.extend_from_slice(&PG_PROTOCOL_V3.to_be_bytes());
        body.extend_from_slice(b"user\0");
        body.extend_from_slice(user.as_bytes());
        body.push(0);
        body.extend_from_slice(b"database\0");
        body.extend_from_slice(db.as_bytes());
        body.push(0);
        body.push(0);
        let len = (body.len() + 4) as u32;
        client.writer.write_all(&len.to_be_bytes())?;
        client.writer.write_all(&body)?;
        client.writer.flush()?;
        client.total_bytes_sent += (4 + body.len()) as u64;

        loop {
            let Some((tag, msg)) = client.read_msg()? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "EOF during PG startup handshake",
                ));
            };
            match tag {
                b'R' => {
                    if msg.len() >= 4 {
                        let code = i32::from_be_bytes(msg[0..4].try_into().unwrap());
                        match code {
                            0 => {} // AuthOK
                            3 => {
                                let pw = password.unwrap_or("");
                                let mut p = pw.as_bytes().to_vec();
                                p.push(0);
                                client.send_msg(b'p', &p)?;
                                client.flush()?;
                            }
                            other => {
                                return Err(io::Error::new(
                                    io::ErrorKind::Unsupported,
                                    format!("Unsupported PG auth method {}", other),
                                ));
                            }
                        }
                    }
                }
                b'K' => {
                    if msg.len() >= 8 {
                        client.backend_pid = i32::from_be_bytes(msg[0..4].try_into().unwrap());
                        client.backend_secret = i32::from_be_bytes(msg[4..8].try_into().unwrap());
                    }
                }
                b'S' | b'N' => {}
                b'E' => {
                    let err = parse_error(&msg);
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("PG startup error [{}]: {}", err.sqlstate, err.message),
                    ));
                }
                b'Z' => {
                    client.ready_state = *msg.first().unwrap_or(&b'I');
                    break;
                }
                _ => {}
            }
        }
        let t_auth = Instant::now();
        let timings = ConnectTimings {
            tcp_us: t_tcp.duration_since(t0).as_secs_f64() * 1e6,
            startup_auth_us: t_auth.duration_since(t_tcp).as_secs_f64() * 1e6,
            first_select_us: 0.0,
            total_us: t_auth.duration_since(t0).as_secs_f64() * 1e6,
        };
        Ok((client, timings))
    }

    pub fn set_read_timeout(&self, to: Option<Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(to)
    }

    pub fn send_cancel_request(addr: SocketAddr, pid: i32, secret: i32) -> io::Result<()> {
        let mut s = TcpStream::connect(addr)?;
        let _ = s.set_nodelay(true);
        let mut buf = [0u8; 16];
        buf[0..4].copy_from_slice(&16u32.to_be_bytes());
        buf[4..8].copy_from_slice(&PG_CANCEL_REQUEST_CODE.to_be_bytes());
        buf[8..12].copy_from_slice(&pid.to_be_bytes());
        buf[12..16].copy_from_slice(&secret.to_be_bytes());
        s.write_all(&buf)?;
        s.flush()
    }

    pub fn send_msg(&mut self, tag: u8, payload: &[u8]) -> io::Result<()> {
        let len = (payload.len() + 4) as u32;
        self.writer.write_all(&[tag])?;
        self.writer.write_all(&len.to_be_bytes())?;
        self.writer.write_all(payload)?;
        self.total_bytes_sent += (5 + payload.len()) as u64;
        Ok(())
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }

    pub fn read_msg(&mut self) -> io::Result<Option<(u8, Vec<u8>)>> {
        let res = read_frontend_message(&mut self.reader)?;
        if let Some((_, ref b)) = res {
            self.total_bytes_recv += (5 + b.len()) as u64;
        }
        Ok(res)
    }

    pub fn send_simple_query_noflush(&mut self, sql: &str) -> io::Result<()> {
        let mut p = Vec::with_capacity(sql.len() + 1);
        p.extend_from_slice(sql.as_bytes());
        p.push(0);
        self.send_msg(b'Q', &p)
    }

    pub fn simple_query(&mut self, sql: &str) -> io::Result<QueryReply> {
        self.send_simple_query_noflush(sql)?;
        self.flush()?;
        self.read_until_ready(true)
    }

    pub fn simple_query_discard_rows(&mut self, sql: &str) -> io::Result<(usize, usize, Option<PgError>, u8)> {
        self.send_simple_query_noflush(sql)?;
        self.flush()?;
        let mut row_count = 0usize;
        let mut bytes = 0usize;
        let mut err = None;
        loop {
            let Some((tag, body)) = self.read_msg()? else {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "EOF reading simple query"));
            };
            bytes += 5 + body.len();
            match tag {
                b'D' => row_count += 1,
                b'E' => err = Some(parse_error(&body)),
                b'Z' => {
                    let st = *body.first().unwrap_or(&b'I');
                    self.ready_state = st;
                    return Ok((row_count, bytes, err, st));
                }
                _ => {}
            }
        }
    }

    /// Reads raw response bytes from the socket at a capped `bytes_per_sec` rate until ReadyForQuery
    /// or `stop_flag` is set — used for #42 Slow Client Backpressure!
    pub fn stream_query_throttled(
        &mut self,
        sql: &str,
        bytes_per_sec: usize,
        stop_flag: &std::sync::atomic::AtomicBool,
    ) -> io::Result<(usize, usize)> {
        self.send_simple_query_noflush(sql)?;
        self.flush()?;
        let mut total_bytes = 0usize;
        let mut rows = 0usize;
        let mut chunk_budget = 0usize;
        let mut last_tick = Instant::now();
        let bps = bytes_per_sec.max(1024);
        loop {
            if stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                break;
            }
            let Some((tag, body)) = self.read_msg()? else {
                break;
            };
            let msg_bytes = 5 + body.len();
            total_bytes += msg_bytes;
            chunk_budget += msg_bytes;
            if tag == b'D' {
                rows += 1;
            } else if tag == b'Z' {
                self.ready_state = *body.first().unwrap_or(&b'I');
                break;
            }
            if chunk_budget >= 4096 {
                let target = Duration::from_secs_f64(chunk_budget as f64 / bps as f64);
                let elapsed = last_tick.elapsed();
                if target > elapsed {
                    let mut rem = target - elapsed;
                    while rem > Duration::ZERO && !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        let step = rem.min(Duration::from_millis(25));
                        std::thread::sleep(step);
                        rem = rem.saturating_sub(step);
                    }
                }
                chunk_budget = 0;
                last_tick = Instant::now();
            }
        }
        Ok((rows, total_bytes))
    }

    pub fn send_parse(&mut self, name: &str, sql: &str, param_oids: &[i32]) -> io::Result<()> {
        let mut p = Vec::with_capacity(name.len() + sql.len() + 4 + param_oids.len() * 4);
        p.extend_from_slice(name.as_bytes());
        p.push(0);
        p.extend_from_slice(sql.as_bytes());
        p.push(0);
        p.extend_from_slice(&(param_oids.len() as i16).to_be_bytes());
        for &oid in param_oids {
            p.extend_from_slice(&oid.to_be_bytes());
        }
        self.send_msg(b'P', &p)
    }

    pub fn send_describe(&mut self, target: u8, name: &str) -> io::Result<()> {
        let mut p = Vec::with_capacity(2 + name.len());
        p.push(target);
        p.extend_from_slice(name.as_bytes());
        p.push(0);
        self.send_msg(b'D', &p)
    }

    pub fn send_bind(
        &mut self,
        portal: &str,
        stmt: &str,
        param_formats: &[i16],
        params: &[Option<&[u8]>],
        result_formats: &[i16],
    ) -> io::Result<()> {
        let mut p = Vec::with_capacity(64 + params.len() * 16);
        p.extend_from_slice(portal.as_bytes());
        p.push(0);
        p.extend_from_slice(stmt.as_bytes());
        p.push(0);
        p.extend_from_slice(&(param_formats.len() as i16).to_be_bytes());
        for &f in param_formats {
            p.extend_from_slice(&f.to_be_bytes());
        }
        p.extend_from_slice(&(params.len() as i16).to_be_bytes());
        for opt in params {
            match opt {
                None => p.extend_from_slice(&(-1i32).to_be_bytes()),
                Some(bytes) => {
                    p.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
                    p.extend_from_slice(bytes);
                }
            }
        }
        p.extend_from_slice(&(result_formats.len() as i16).to_be_bytes());
        for &f in result_formats {
            p.extend_from_slice(&f.to_be_bytes());
        }
        self.send_msg(b'B', &p)
    }

    pub fn send_execute(&mut self, portal: &str, max_rows: i32) -> io::Result<()> {
        let mut p = Vec::with_capacity(portal.len() + 5);
        p.extend_from_slice(portal.as_bytes());
        p.push(0);
        p.extend_from_slice(&max_rows.to_be_bytes());
        self.send_msg(b'E', &p)
    }

    pub fn send_close(&mut self, target: u8, name: &str) -> io::Result<()> {
        let mut p = Vec::with_capacity(name.len() + 2);
        p.push(target);
        p.extend_from_slice(name.as_bytes());
        p.push(0);
        self.send_msg(b'C', &p)
    }

    pub fn send_sync(&mut self) -> io::Result<()> {
        self.send_msg(b'S', &[])
    }

    pub fn send_flush_msg(&mut self) -> io::Result<()> {
        self.send_msg(b'H', &[])
    }

    pub fn read_until_ready(&mut self, keep_rows: bool) -> io::Result<QueryReply> {
        let mut reply = QueryReply::default();
        loop {
            let Some((tag, body)) = self.read_msg()? else {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "Unexpected EOF waiting for ReadyForQuery",
                ));
            };
            reply.bytes_received += 5 + body.len();
            match tag {
                b'T' => {
                    let mut pos = 0usize;
                    let ncols = read_i16(&body, &mut pos)? as usize;
                    let mut cols = Vec::with_capacity(ncols);
                    for _ in 0..ncols {
                        let name = read_cstr(&body, &mut pos)?;
                        let _table_oid = read_i32(&body, &mut pos)?;
                        let _attr = read_i16(&body, &mut pos)?;
                        let type_oid = read_i32(&body, &mut pos)?;
                        let type_size = read_i16(&body, &mut pos)?;
                        let _typmod = read_i32(&body, &mut pos)?;
                        let format_code = read_i16(&body, &mut pos)?;
                        cols.push(PgColMeta {
                            name,
                            type_oid,
                            type_size,
                            format_code,
                        });
                    }
                    reply.columns = cols;
                }
                b't' => {
                    let mut pos = 0usize;
                    let n = read_i16(&body, &mut pos)?.max(0) as usize;
                    let mut oids = Vec::with_capacity(n);
                    for _ in 0..n {
                        oids.push(read_i32(&body, &mut pos)?);
                    }
                    reply.param_oids = Some(oids);
                }
                b'D' => {
                    if keep_rows {
                        let mut pos = 0usize;
                        let ncols = read_i16(&body, &mut pos)?.max(0) as usize;
                        let mut row = Vec::with_capacity(ncols);
                        for _ in 0..ncols {
                            let len = read_i32(&body, &mut pos)?;
                            if len < 0 {
                                row.push(None);
                            } else {
                                let ulen = len as usize;
                                if pos + ulen > body.len() {
                                    return Err(io::Error::new(
                                        io::ErrorKind::InvalidData,
                                        "Truncated DataRow column",
                                    ));
                                }
                                row.push(Some(body[pos..pos + ulen].to_vec()));
                                pos += ulen;
                            }
                        }
                        reply.rows.push(row);
                    }
                }
                b'C' => {
                    let mut pos = 0usize;
                    if let Ok(t) = read_cstr(&body, &mut pos) {
                        reply.command_tags.push(t);
                    }
                }
                b's' => reply.portal_suspended = true,
                b'n' => reply.no_data = true,
                b'I' => reply.empty_query = true,
                b'E' => reply.errors.push(parse_error(&body)),
                b'Z' => {
                    reply.ready_state = *body.first().unwrap_or(&b'I');
                    self.ready_state = reply.ready_state;
                    return Ok(reply);
                }
                _ => {}
            }
        }
    }

    pub fn terminate(mut self) {
        let _ = self.send_msg(b'X', &[]);
        let _ = self.flush();
    }

    /// Graceful PG Wire close matching `libpq`: sends `Terminate ('X')` and waits briefly for the
    /// server's FIN (`EOF`) so the server initiates active-close and the client releases its
    /// ephemeral port cleanly without accumulating client-side `TIME_WAIT` sockets.
    pub fn terminate_graceful(mut self) {
        let _ = self.send_msg(b'X', &[]);
        let _ = self.flush();
        let _ = self.reader.get_ref().set_read_timeout(Some(Duration::from_millis(200)));
        let mut drain = [0u8; 64];
        let _ = self.reader.read(&mut drain);
    }
}

fn parse_error(body: &[u8]) -> PgError {
    let mut severity = String::new();
    let mut sqlstate = String::new();
    let mut message = String::new();
    let mut pos = 0usize;
    while pos < body.len() {
        let code = body[pos];
        pos += 1;
        if code == 0 {
            break;
        }
        let Ok(val) = read_cstr(body, &mut pos) else {
            break;
        };
        match code {
            b'S' | b'V' if severity.is_empty() => severity = val,
            b'C' => sqlstate = val,
            b'M' => message = val,
            _ => {}
        }
    }
    PgError {
        severity,
        sqlstate,
        message,
    }
}
