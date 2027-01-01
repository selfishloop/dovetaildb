//! COPY: the text and CSV formats of PostgreSQL.

use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Write};

use dovetail_common::unicode::{Charset, Encoding};
use dovetail_common::{check_query_canceled, DovetailError, Result, SqlType, Value};
use dovetail_query::cast::{value_text, Names};
use dovetail_sql::{parse_sql, CopyDirection, CopySource, CopyStmt, Statement};

use crate::catalog::{quote_name, written};
use crate::connection::{make_plan, Args, Client, Connection, PreparedStatement, Sink};
use crate::session::{split_name, Context, Session};
use crate::write::Writer;
use crate::Database;

/// After so many bytes the rows of COPY TO are flushed.
const FULL: usize = 60 << 10;

fn bad<T>(message: impl Into<String>) -> Result<T> {
    Err(DovetailError::sql("22P04", message))
}

struct Output<'w> {
    copy: &'w CopyStmt,
    charset: Option<Charset>,
    to: &'w mut dyn Write,
    types: Vec<SqlType>,
    line: String,
    count: u64,
    /// Bytes since the last flush
    written: usize,
}

impl Output<'_> {
    /// `None` is NULL.
    fn field(&mut self, i: usize, text: Option<&str>, is_only: bool) {
        let copy = self.copy;
        if i > 0 {
            self.line.push(copy.delimiter);
        }
        let Some(text) = text else { return self.line.push_str(&copy.null) };
        if copy.csv {
            let special = |c: char| c == copy.delimiter || matches!(c, '"' | '\n' | '\r');
            if text == copy.null || text.contains(special) || (is_only && text == "\\.") {
                self.line.push('"');
                self.line.push_str(&text.replace('"', "\"\""));
                self.line.push('"');
            } else {
                self.line.push_str(text);
            }
            return;
        }
        for c in text.chars() {
            let escaped = match c {
                '\\' => '\\',
                '\n' => 'n',
                '\r' => 'r',
                '\t' => 't',
                '\u{8}' => 'b',
                '\u{b}' => 'v',
                '\u{c}' => 'f',
                c if c == copy.delimiter => c,
                c => {
                    self.line.push(c);
                    continue;
                }
            };
            self.line.push('\\');
            self.line.push(escaped);
        }
    }

    fn end_line(&mut self) -> Result<()> {
        self.line.push('\n');
        match self.charset {
            Some(charset) if !self.line.is_ascii() => self.to.write_all(&charset.encode(&self.line)?)?,
            _ => self.to.write_all(self.line.as_bytes())?,
        }
        self.written += self.line.len();
        self.line.clear();
        Ok(())
    }
}

impl Sink for Output<'_> {
    fn start(&mut self, columns: &[(String, SqlType)]) -> Result<()> {
        self.types = columns.iter().map(|c| c.1.clone()).collect();
        if self.copy.header {
            for (i, (name, _)) in columns.iter().enumerate() {
                self.field(i, Some(name), columns.len() == 1);
            }
            self.end_line()?;
        }
        Ok(())
    }

    fn row(&mut self, row: &mut Vec<Value>, names: &dyn Names) -> Result<bool> {
        for (i, value) in row.iter().enumerate() {
            let text = (*value != Value::Null).then(|| value_text(value, &self.types[i], names));
            self.field(i, text.as_deref(), row.len() == 1);
        }
        self.end_line()?;
        self.count += 1;
        Ok(true)
    }

    fn is_full(&self) -> bool {
        self.written >= FULL
    }

    fn flush(&mut self) -> Result<()> {
        self.written = 0;
        Ok(self.to.flush()?)
    }
}

/// Reads records. A field is `None` for NULL.
struct Input<'r> {
    db: &'r Database,
    copy: &'r CopyStmt,
    charset: Option<Charset>,
    from: &'r mut dyn BufRead,
    line: Vec<u8>,
    number: u64,
}

impl Input<'_> {
    /// The next line without its end.
    fn read_line(&mut self) -> Result<bool> {
        self.line.clear();
        self.number += 1;
        // Whoever sends the lines may be slow.
        let (from, line) = (&mut self.from, &mut self.line);
        if self.db.ops.pause(|| from.read_until(b'\n', line))? == 0 {
            return Ok(false);
        }
        if self.line.last() == Some(&b'\n') {
            self.line.pop();
            if self.line.last() == Some(&b'\r') {
                self.line.pop();
            }
        }
        Ok(true)
    }

    /// The text that bytes of the input are.
    fn text(&self, bytes: Vec<u8>) -> Result<String> {
        match self.charset {
            Some(charset) if !bytes.is_ascii() => charset.decode(&bytes),
            _ => utf8(bytes),
        }
    }

    fn next(&mut self) -> Result<Option<Vec<Option<String>>>> {
        if !self.read_line()? || self.line == b"\\." {
            return Ok(None);
        }
        if self.copy.csv { self.csv().map(Some) } else { self.plain().map(Some) }
    }

    fn csv(&mut self) -> Result<Vec<Option<String>>> {
        let mut encoded = [0; 4];
        let delimiter = self.copy.delimiter.encode_utf8(&mut encoded).as_bytes().to_vec();
        let (mut fields, mut field, mut was_quoted, mut in_quotes) = (vec![], vec![], false, false);
        let mut i = 0;
        loop {
            if i >= self.line.len() {
                if !in_quotes {
                    break;
                }
                // The value goes on in the next line.
                field.push(b'\n');
                if !self.read_line()? {
                    return bad("unterminated CSV quoted field");
                }
                i = 0;
                continue;
            }
            let b = self.line[i];
            if in_quotes {
                if b == b'"' && self.line.get(i + 1) == Some(&b'"') {
                    field.push(b'"');
                    i += 1;
                } else if b == b'"' {
                    in_quotes = false;
                } else {
                    field.push(b);
                }
                i += 1;
            } else if b == b'"' {
                (in_quotes, was_quoted) = (true, true);
                i += 1;
            } else if self.line[i..].starts_with(&delimiter) {
                fields.push(self.value(std::mem::take(&mut field), was_quoted)?);
                was_quoted = false;
                i += delimiter.len();
            } else {
                field.push(b);
                i += 1;
            }
        }
        fields.push(self.value(field, was_quoted)?);
        Ok(fields)
    }

    fn value(&self, field: Vec<u8>, was_quoted: bool) -> Result<Option<String>> {
        let text = self.text(field)?;
        Ok(if !was_quoted && text == self.copy.null { None } else { Some(text) })
    }

    fn plain(&mut self) -> Result<Vec<Option<String>>> {
        let line = std::mem::take(&mut self.line);
        let line = self.text(line)?;
        let mut fields = vec![];
        let mut start = 0;
        let mut chars = line.char_indices();
        loop {
            let next = chars.next();
            let end = match next {
                Some((_, '\\')) => {
                    chars.next();
                    continue;
                }
                Some((at, c)) if c == self.copy.delimiter => at,
                Some(_) => continue,
                None => line.len(),
            };
            let raw = &line[start..end];
            // NULL is what stands there before backslashes are looked at.
            fields.push(if raw == self.copy.null { None } else { Some(unescaped(raw)?) });
            if next.is_none() {
                return Ok(fields);
            }
            start = end + self.copy.delimiter.len_utf8();
        }
    }
}

fn utf8(bytes: Vec<u8>) -> Result<String> {
    String::from_utf8(bytes).map_err(|_| DovetailError::sql("22021", "invalid byte sequence for encoding \"UTF8\""))
}

fn unescaped(raw: &str) -> Result<String> {
    if !raw.contains('\\') {
        return Ok(raw.to_owned());
    }
    let bytes = raw.as_bytes();
    let (mut out, mut i) = (Vec::with_capacity(raw.len()), 0);
    while i < bytes.len() {
        if bytes[i] != b'\\' || i + 1 == bytes.len() {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        let digits = |from: usize, max: usize, radix: u32| bytes[from..].iter().take(max).take_while(|b| (**b as char).is_digit(radix)).count();
        let number = |from: usize, len: usize, radix: u32| u32::from_str_radix(&raw[from..from + len], radix).unwrap_or(0) as u8;
        i += 1;
        match bytes[i] {
            b'b' => out.push(8),
            b'f' => out.push(12),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(11),
            b'0'..=b'7' => {
                let len = digits(i, 3, 8);
                out.push(number(i, len, 8));
                i += len - 1;
            }
            b'x' if digits(i + 1, 2, 16) > 0 => {
                let len = digits(i + 1, 2, 16);
                out.push(number(i + 1, len, 16));
                i += len;
            }
            other => out.push(other),
        }
        i += 1;
    }
    // As in PostgreSQL, a byte that is written as a number is one of UTF8.
    utf8(out)
}

/// What the texts outside are in, or `None` for UTF8.
fn charset(session: &Session, copy: &CopyStmt) -> Option<Charset> {
    copy.encoding.map_or_else(|| session.charset(), Encoding::charset)
}

impl Client {
    pub(crate) fn copy(&mut self, db: &Database, copy: &CopyStmt) -> Result<u64> {
        let Some(path) = &copy.path else { return Err(DovetailError::unsupported("COPY with STDIN or STDOUT here")) };
        if !self.may_use_files {
            return Err(DovetailError::sql("42501", "permission denied to COPY to or from a file; use STDIN or STDOUT"));
        }
        match copy.direction {
            CopyDirection::To => {
                // An error in the query must not leave an empty file behind or destroy an old one.
                self.copy_columns(db, copy)?;
                let mut file = BufWriter::new(File::create(path)?);
                let count = self.copy_to(db, copy, &mut file)?;
                file.flush()?;
                Ok(count)
            }
            CopyDirection::From => self.copy_from(db, copy, &mut BufReader::new(File::open(path)?)),
        }
    }

    /// The query for the rows of COPY TO.
    fn copy_query(&mut self, db: &Database, copy: &CopyStmt) -> Result<PreparedStatement> {
        let (name, columns) = match &copy.source {
            CopySource::Query(query) => return Ok(PreparedStatement::new(Statement::Select((**query).clone()), "")),
            CopySource::Table { name, columns } => (name, columns),
        };
        let sql = self.reading(db, |cx| {
            if cx.resolve(name, &|n| cx.catalog.views.contains_key(n)).is_some() {
                return Err(DovetailError::sql("42809", format!("cannot copy from view \"{}\"", split_name(name).1)));
            }
            let entry = cx.stored(name)?;
            let columns = copied(cx, name, columns)?;
            let list: Vec<_> = columns.iter().map(|c| quote_name(&entry.schema.columns[*c].name)).collect();
            Ok(format!("SELECT {} FROM {}", list.join(", "), written(entry.name())))
        })?;
        Ok(PreparedStatement::new(parse_sql(&sql)?, sql))
    }

    /// Names and types of the columns that COPY reads or writes.
    pub(crate) fn copy_columns(&mut self, db: &Database, copy: &CopyStmt) -> Result<Vec<(String, SqlType)>> {
        let query = self.copy_query(db, copy)?;
        Ok(self.describe(db, &query, &[])?.columns)
    }

    pub(crate) fn copy_to(&mut self, db: &Database, copy: &CopyStmt, to: &mut dyn Write) -> Result<u64> {
        let query = self.copy_query(db, copy)?;
        let mut output = Output { copy, charset: charset(&self.session, copy), to, types: vec![], line: String::new(), count: 0, written: 0 };
        self.statement(db, &query, Args::Values(&[]), &mut output)?;
        Ok(output.count)
    }

    pub(crate) fn copy_from(&mut self, db: &Database, copy: &CopyStmt, from: &mut dyn BufRead) -> Result<u64> {
        self.check_writable("COPY FROM")?;
        let CopySource::Table { name, columns } = &copy.source else {
            return Err(DovetailError::syntax("COPY FROM needs a table"));
        };
        let _op = db.ops.enter();
        // The input can be read only once.
        let mut input = Some(from);
        self.writing(db, |session, tx, now| {
            let catalog = tx.catalog.clone().unwrap_or_else(|| db.catalog_since(&tx.begun_with));
            let cx = Context::new(db, session, catalog, tx.snapshot, now);
            let entry = cx.table(name)?.clone();
            let columns = copied(&cx, name, columns)?;
            let list: Vec<_> = columns.iter().map(|c| quote_name(&entry.schema.columns[*c].name)).collect();
            let params: Vec<_> = (1..=columns.len()).map(|i| format!("${i}")).collect();
            let sql = format!(
                "INSERT INTO {} ({}) OVERRIDING SYSTEM VALUE VALUES ({})",
                written(entry.name()),
                list.join(", "),
                params.join(", ")
            );
            let ready = make_plan(&cx, &parse_sql(&sql)?, vec![SqlType::Unknown; columns.len()])?;
            // From here on nobody changes the table, so that the statement does not have to start again.
            tx.write_to(db, &entry)?;
            let Some(from) = input.take() else { return Err(crate::tx::conflict()) };
            let mut input = Input { db, copy, charset: charset(session, copy), from, line: vec![], number: 0 };
            if copy.header {
                input.next()?;
            }
            let written = Writer::run_many(&cx, tx, &ready.work, &mut || {
                check_query_canceled()?;
                let Some(fields) = input.next()? else { return Ok(None) };
                if fields.len() > columns.len() {
                    return bad("extra data after last expected column");
                }
                let missing = columns.get(fields.len());
                let mut values: Vec<Value> = fields.into_iter().map(|f| f.map_or(Value::Null, Value::Text)).collect();
                values.resize(columns.len(), Value::Null);
                let row = Args::Values(&values).bind(&ready, &cx)?.into_owned();
                // After what is wrong with the columns before it
                if let Some(missing) = missing {
                    return bad(format!("missing data for column \"{}\"", entry.schema.columns[*missing].name));
                }
                Ok(Some(row))
            });
            written.map_err(|e| match e {
                // Not again, the input is gone.
                DovetailError::StalePlan => crate::tx::conflict(),
                e => e,
            })
        })
    }
}

/// The numbers of the columns that COPY uses.
fn copied(cx: &Context, name: &str, columns: &Option<Vec<String>>) -> Result<Vec<usize>> {
    let entry = cx.stored(name)?;
    let Some(names) = columns else {
        return Ok((0..entry.columns.len()).filter(|c| entry.columns[*c].generated.is_none()).collect());
    };
    let table = split_name(entry.name()).1;
    let mut found = vec![];
    for name in names {
        let Some(at) = entry.schema.column_index(name) else {
            return Err(DovetailError::sql("42703", format!("column \"{name}\" of relation \"{table}\" does not exist")));
        };
        if entry.columns[at].generated.is_some() {
            return Err(DovetailError::sql("42P10", format!("column \"{name}\" is a generated column")));
        }
        if found.contains(&at) {
            return Err(DovetailError::sql("42701", format!("column \"{name}\" specified more than once")));
        }
        found.push(at);
    }
    Ok(found)
}

impl Connection {
    /// Names and types of the columns of `COPY .. FROM STDIN` or `COPY .. TO STDOUT`.
    pub fn copy_columns(&mut self, copy: &CopyStmt) -> Result<Vec<(String, SqlType)>> {
        let (db, client) = self.parts();
        client.copy_columns(db, copy)
    }

    /// Writes the rows of `COPY .. TO STDOUT`, one line with every call of `write_all`.
    pub fn copy_to(&mut self, copy: &CopyStmt, to: &mut dyn Write) -> Result<u64> {
        let (db, client) = self.parts();
        client.copy_to(db, copy, to)
    }

    /// Reads the rows of `COPY .. FROM STDIN`. An error of the reader undoes everything.
    pub fn copy_from(&mut self, copy: &CopyStmt, from: &mut dyn BufRead) -> Result<u64> {
        let (db, client) = self.parts();
        client.copy_from(db, copy, from)
    }
}
