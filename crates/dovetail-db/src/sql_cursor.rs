//! Cursors with names: `DECLARE`, `FETCH`, `MOVE` and `CLOSE`. `DECLARE` runs the query at once and keeps
//! all its rows in memory.

use dovetail_common::{DovetailError, Result, SqlType, Value};
use dovetail_sql::{FetchDirection, Statement};

use crate::connection::{none_open, Args, Client, PreparedStatement, QueryResult, Sink};
use crate::Database;

pub(crate) struct NamedCursor {
    pub columns: Vec<(String, SqlType)>,
    rows: Vec<Vec<Value>>,
    /// The number of the current row from 1 on, 0 before the first one.
    at: usize,
    /// `WITH HOLD`: it stays open after the transaction.
    hold: bool,
    only_forward: bool,
    /// How many savepoints there were, or `None` once its transaction is committed.
    level: Option<usize>,
}

impl NamedCursor {
    /// The rows that a direction gives. The last one becomes the current row.
    fn step(&mut self, direction: FetchDirection) -> Result<Vec<usize>> {
        let len = self.rows.len();
        let only = |at: usize| if (1..=len).contains(&at) { vec![at - 1] } else { vec![] };
        let (to, rows) = match direction {
            FetchDirection::Forward(0) => (self.at, only(self.at)),
            FetchDirection::Forward(n) if n > 0 => {
                let to = self.at.saturating_add(n as usize).min(len + 1);
                (to, (self.at..to.min(len)).collect())
            }
            FetchDirection::Forward(n) => {
                let to = self.at.saturating_sub(n.unsigned_abs() as usize);
                (to, (to.max(1)..self.at).rev().map(|at| at - 1).collect())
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
        Ok(rows)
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
        let mut result = QueryResult::default();
        self.statement(db, &PreparedStatement::new((**query).clone(), ""), args, &mut result)?;
        let cursor = NamedCursor {
            columns: result.columns.into_iter().zip(result.types).collect(),
            rows: result.rows,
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
        let result = cursor.step(direction).and_then(|rows| {
            let count = rows.len() as u64;
            if !is_move {
                let rows = rows.into_iter().map(|at| cursor.rows[at].clone()).collect();
                self.give(db, sink, &cursor.columns, rows)?;
            }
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
