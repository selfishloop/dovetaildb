//! Cursors with names: `DECLARE`, `FETCH`, `MOVE` and `CLOSE`. `DECLARE` runs the query at once and keeps
//! all its rows, many of them in a temporary file.

use std::ops::Range;

use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_query::cast::Names;
use dovetail_query::store::{Place, RowStore};
use dovetail_sql::{FetchDirection, Statement};

use crate::connection::{none_open, Args, Client, PreparedStatement, Sink};
use crate::Database;

/// How many bytes of the rows of a cursor stay in memory.
const CURSOR_MEMORY: usize = 1 << 20;

/// Keeps the rows of a statement for a cursor.
pub(crate) struct Kept {
    pub columns: Vec<(String, SqlType)>,
    pub rows: RowStore,
}

impl Kept {
    pub fn new() -> Kept {
        Kept { columns: vec![], rows: RowStore::new(CURSOR_MEMORY) }
    }
}

impl Sink for Kept {
    fn start(&mut self, columns: &[(String, SqlType)]) -> Result<()> {
        self.columns = columns.to_vec();
        Ok(())
    }

    fn row(&mut self, row: &mut Vec<Value>, _: &dyn Names) -> Result<bool> {
        self.rows.push(row.iter())?;
        Ok(true)
    }
}

pub(crate) struct NamedCursor {
    pub columns: Vec<(String, SqlType)>,
    rows: RowStore,
    /// Where the last row was read.
    place: Place,
    /// The number of the current row from 1 on, 0 before the first one.
    at: usize,
    /// `WITH HOLD`: it stays open after the transaction.
    hold: bool,
    only_forward: bool,
    /// How many savepoints there were, or `None` once its transaction is committed.
    level: Option<usize>,
}

impl NamedCursor {
    /// The rows that a direction gives, and whether from the last to the first. The one that comes at
    /// the end becomes the current row.
    fn step(&mut self, direction: FetchDirection) -> Result<(Range<usize>, bool)> {
        let len = self.rows.len();
        let only = |at: usize| if (1..=len).contains(&at) { at - 1..at } else { 0..0 };
        let (to, rows) = match direction {
            FetchDirection::Forward(0) => (self.at, only(self.at)),
            FetchDirection::Forward(n) if n > 0 => {
                let to = self.at.saturating_add(n as usize).min(len + 1);
                (to, self.at..to.min(len))
            }
            FetchDirection::Forward(n) => {
                let to = self.at.saturating_sub(n.unsigned_abs() as usize);
                (to, to.max(1) - 1..self.at.max(1) - 1)
            }
            FetchDirection::Absolute(n) if n < 0 => {
                let to = (len + 1).saturating_sub(n.unsigned_abs() as usize);
                (to, only(to))
            }
            FetchDirection::Absolute(n) => ((n as usize).min(len + 1), only(n as usize)),
            FetchDirection::Relative(n) => {
                let to = (self.at as i64).saturating_add(n).clamp(0, len as i64 + 1) as usize;
                (to, only(to))
            }
        };
        if self.only_forward && (to < self.at || matches!(direction, FetchDirection::Forward(0)) && self.at > 0) {
            return Err(DovetailError::sql("55000", "cursor can only scan forward"));
        }
        self.at = to;
        Ok((rows, matches!(direction, FetchDirection::Forward(n) if n < 0)))
    }
}

fn missing(name: &str) -> DovetailError {
    DovetailError::sql("34000", format!("cursor \"{name}\" does not exist"))
}

impl Client {
    pub(crate) fn declare_cursor(&mut self, db: &Database, stmt: &Statement, args: Args) -> Result<u64> {
        let Statement::DeclareCursor { name, hold, scroll, query } = stmt else { return Ok(0) };
        if self.tx.is_none() && !hold {
            return none_open("DECLARE CURSOR");
        }
        if self.cursors.contains_key(name) {
            return Err(DovetailError::sql("42P03", format!("cursor \"{name}\" already exists")));
        }
        let mut kept = Kept::new();
        self.statement(db, &PreparedStatement::new((**query).clone(), ""), args, &mut kept)?;
        let cursor = NamedCursor {
            columns: kept.columns,
            rows: kept.rows,
            place: Place::default(),
            at: 0,
            hold: *hold,
            only_forward: *scroll == Some(false),
            level: self.tx.is_some().then(|| self.savepoint_count()),
        };
        self.cursors.insert(name.clone(), cursor);
        Ok(0)
    }

    pub(crate) fn fetch_cursor(&mut self, db: &Database, name: &str, direction: FetchDirection, is_move: bool, sink: &mut dyn Sink) -> Result<u64> {
        let mut cursor = self.cursors.remove(name).ok_or_else(|| missing(name))?;
        let result = cursor.step(direction).and_then(|(mut rows, is_backward)| {
            let count = rows.len() as u64;
            if is_move {
                return Ok(count);
            }
            let NamedCursor { rows: store, place, columns, .. } = &mut cursor;
            if !is_backward {
                store.seek(place, rows.start)?;
            }
            self.give_each(db, sink, columns, &mut || {
                let next = if is_backward { rows.next_back() } else { rows.next() };
                let Some(number) = next else { return Ok(None) };
                if is_backward {
                    store.seek(place, number)?;
                }
                store.next(place)
            })?;
            Ok(count)
        });
        self.cursors.insert(name.to_owned(), cursor);
        result
    }

    pub(crate) fn close_cursor(&mut self, name: &str) -> Result<()> {
        self.cursors.remove(name).map(drop).ok_or_else(|| missing(name))
    }

    /// The end of a transaction is also that of its cursors.
    pub(crate) fn end_cursors(&mut self, committed: bool) {
        self.cursors.retain(|_, c| c.level.is_none() || committed && c.hold);
        self.cursors.values_mut().for_each(|c| c.level = None);
    }

    /// After a savepoint is released, or undone, so that only `count` of them are left.
    pub(crate) fn end_cursor_level(&mut self, count: usize, undone: bool) {
        self.cursors.retain(|_, c| !undone || c.level.is_none_or(|level| level < count));
        self.cursors.values_mut().for_each(|c| c.level = c.level.map(|level| level.min(count)));
    }
}
