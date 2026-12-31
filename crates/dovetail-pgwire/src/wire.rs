//! The messages of version 3 of PostgreSQL's protocol.

use std::io::{self, Read};

use dovetail_common::{DovetailError, SqlType};
use dovetail_db::Notification;

pub const PG_PROTOCOL_V3: u32 = 3 << 16;
pub const PG_SSL_REQUEST_CODE: u32 = 80877103;
pub const PG_GSSENC_REQUEST_CODE: u32 = 80877104;
pub const PG_CANCEL_REQUEST_CODE: u32 = 80877102;

pub const OID_INT8: i32 = 20;
pub const OID_INT4: i32 = 23;
pub const OID_TEXT: i32 = 25;

/// Longer messages are taken for garbage.
const MAX_PACKET_LEN: usize = 1 << 30;
/// The same before the login.
const MAX_STARTUP_LEN: usize = 10_000;

fn broken<T>(what: &str) -> io::Result<T> {
    Err(io::Error::new(io::ErrorKind::InvalidData, what))
}

/// What a client sends first.
#[derive(Debug)]
pub enum StartupPacket {
    SslRequest,
    GssEncRequest,
    CancelRequest { pid: i32, secret: i32 },
    /// `minor` is the second part of the version.
    Startup { minor: u32, params: Vec<(String, String)> },
}

/// Fills `buf`. Returns false if the client has gone away before the first byte.
fn read_start<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<bool> {
    loop {
        match reader.read(&mut buf[..1]) {
            Ok(0) => return Ok(false),
            Ok(_) => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    reader.read_exact(&mut buf[1..])?;
    Ok(true)
}

/// Returns `None` at the end of the connection.
pub fn read_startup_packet<R: Read>(reader: &mut R) -> io::Result<Option<StartupPacket>> {
    let mut len = [0; 4];
    if !read_start(reader, &mut len)? {
        return Ok(None);
    }
    let len = u32::from_be_bytes(len) as usize;
    if !(8..=MAX_STARTUP_LEN).contains(&len) {
        return broken("invalid length of startup packet");
    }
    let mut body = vec![0; len - 4];
    reader.read_exact(&mut body)?;
    let mut pos = 0;
    let code = read_i32(&body, &mut pos)? as u32;
    Ok(Some(match code {
        PG_SSL_REQUEST_CODE => StartupPacket::SslRequest,
        PG_GSSENC_REQUEST_CODE => StartupPacket::GssEncRequest,
        PG_CANCEL_REQUEST_CODE => StartupPacket::CancelRequest { pid: read_i32(&body, &mut pos)?, secret: read_i32(&body, &mut pos)? },
        code if code >> 16 == 3 => {
            let mut params = vec![];
            while body.get(pos).is_some_and(|b| *b != 0) {
                params.push((read_cstr(&body, &mut pos)?, read_cstr(&body, &mut pos)?));
            }
            StartupPacket::Startup { minor: code & 0xFFFF, params }
        }
        _ => return broken("unsupported frontend protocol"),
    }))
}

/// Reads a message into `body` and returns its type, or `None` at the end of the connection.
pub fn read_frontend_message_into<R: Read>(reader: &mut R, body: &mut Vec<u8>) -> io::Result<Option<u8>> {
    let mut head = [0; 5];
    if !read_start(reader, &mut head)? {
        return Ok(None);
    }
    let len = u32::from_be_bytes([head[1], head[2], head[3], head[4]]) as usize;
    if !(4..=MAX_PACKET_LEN).contains(&len) {
        return broken("invalid message length");
    }
    // Only as much memory as there is data, whatever the length says.
    body.clear();
    if reader.take(len as u64 - 4).read_to_end(body)? != len - 4 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(Some(head[0]))
}

pub fn read_frontend_message<R: Read>(reader: &mut R) -> io::Result<Option<(u8, Vec<u8>)>> {
    let mut body = vec![];
    Ok(read_frontend_message_into(reader, &mut body)?.map(|tag| (tag, body)))
}

pub fn read_bytes<'b>(buf: &'b [u8], pos: &mut usize, len: usize) -> io::Result<&'b [u8]> {
    match pos.checked_add(len).and_then(|end| buf.get(*pos..end)) {
        Some(bytes) => {
            *pos += len;
            Ok(bytes)
        }
        None => broken("insufficient data left in message"),
    }
}

/// A text that ends with a zero byte.
pub fn read_cstr(buf: &[u8], pos: &mut usize) -> io::Result<String> {
    let rest = buf.get(*pos..).unwrap_or_default();
    let Some(len) = rest.iter().position(|b| *b == 0) else { return broken("invalid string in message") };
    *pos += len + 1;
    match std::str::from_utf8(&rest[..len]) {
        Ok(text) => Ok(text.to_owned()),
        Err(_) => broken("invalid byte sequence for encoding \"UTF8\""),
    }
}

pub fn read_i16(buf: &[u8], pos: &mut usize) -> io::Result<i16> {
    let bytes = read_bytes(buf, pos, 2)?;
    Ok(i16::from_be_bytes([bytes[0], bytes[1]]))
}

pub fn read_i32(buf: &[u8], pos: &mut usize) -> io::Result<i32> {
    let bytes = read_bytes(buf, pos, 4)?;
    Ok(i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Appends a message whose body `write` gives. If that fails, nothing of it stays.
pub fn message<E>(out: &mut Vec<u8>, tag: u8, write: impl FnOnce(&mut Vec<u8>) -> Result<(), E>) -> Result<(), E> {
    let start = out.len();
    out.extend([tag, 0, 0, 0, 0]);
    let result = write(out);
    match &result {
        Ok(()) => {
            let len = (out.len() - start - 1) as u32;
            out[start + 1..start + 5].copy_from_slice(&len.to_be_bytes());
        }
        Err(_) => out.truncate(start),
    }
    result
}

/// A message with a body that is already there.
pub fn put(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    out.extend((body.len() as u32 + 4).to_be_bytes());
    out.extend(body);
}

fn put_texts(out: &mut Vec<u8>, tag: u8, texts: &[&str]) {
    let mut body = vec![];
    for text in texts {
        body.extend(text.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    put(out, tag, &body);
}

pub fn put_parameter_status(out: &mut Vec<u8>, name: &str, value: &str) {
    put_texts(out, b'S', &[name, value]);
}

pub fn put_command_complete(out: &mut Vec<u8>, tag: &str) {
    put_texts(out, b'C', &[tag]);
}

pub fn put_parameter_description(out: &mut Vec<u8>, types: &[SqlType]) {
    let mut body = (types.len() as i16).to_be_bytes().to_vec();
    types.iter().for_each(|ty| body.extend(ty.oid().to_be_bytes()));
    put(out, b't', &body);
}

/// `formats` says for every column if it is binary. It may be empty.
pub fn put_row_description(out: &mut Vec<u8>, columns: &[(String, SqlType)], formats: &[bool]) {
    let mut body = (columns.len() as i16).to_be_bytes().to_vec();
    for (i, (name, ty)) in columns.iter().enumerate() {
        body.extend(name.as_bytes());
        // The table and the column that the values come from are not known.
        body.extend([0; 7]);
        body.extend(ty.oid().to_be_bytes());
        body.extend(ty.size().to_be_bytes());
        body.extend(ty.typmod().to_be_bytes());
        body.extend((formats.get(i) == Some(&true)).then_some(1i16).unwrap_or(0).to_be_bytes());
    }
    put(out, b'T', &body);
}

/// An error, or for the tag `N` a notice.
pub fn put_problem(out: &mut Vec<u8>, tag: u8, severity: &str, error: &DovetailError) {
    let message = error.to_string();
    let mut fields = vec![(b'S', severity), (b'V', severity), (b'C', error.sqlstate()), (b'M', &message)];
    fields.extend(error.hint().map(|hint| (b'H', hint)));
    if let DovetailError::Violation(v) = error {
        let (schema, table) = v.table.split_once('.').unwrap_or(("public", &v.table));
        fields.extend([(b'D', &v.detail[..]), (b's', schema), (b't', table), (b'c', &v.column), (b'n', &v.constraint)]);
    }
    let mut body = vec![];
    for (field, text) in fields.into_iter().filter(|f| !f.1.is_empty()) {
        body.push(field);
        body.extend(text.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    body.push(0);
    put(out, tag, &body);
}

/// A message of `NOTIFY`.
pub fn put_notification(out: &mut Vec<u8>, message: &Notification) {
    let mut body = (message.sender as i32).to_be_bytes().to_vec();
    for text in [&message.channel, &message.payload] {
        body.extend(text.bytes().filter(|b| *b != 0));
        body.push(0);
    }
    put(out, b'A', &body);
}

/// Takes as long for every password of the same length.
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let differs = |i: usize| a.get(i).unwrap_or(&0) ^ b.get(i).unwrap_or(&0);
    (0..a.len().max(b.len())).fold(a.len() ^ b.len(), |all, i| all | differs(i) as usize) == 0
}
