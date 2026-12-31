//! Reads one row by its key, or the first rows of a table, without all that a query usually needs.
//!
//! Only for plans that give columns of a table as they are. Whatever is unusual, a row that is not
//! there included, is left to the ordinary way.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dovetail_common::{Result, SqlType, Value};
use dovetail_query::analyze::write::Work;
use dovetail_query::plan::{Access, Expr, Plan, Source};
use dovetail_storage::{encode_i64_key, BTreeScanCursor, RowView};
use dovetail_txn::Snapshot;

use crate::catalog::TableEntry;
use crate::read::set;
use crate::rules::storage_of;
use crate::write::only_query;
use crate::Database;

/// What a plan reads.
pub(crate) struct Direct {
    entry: Arc<TableEntry>,
    rows: Rows,
    columns: Vec<usize>,
}

enum Rows {
    /// That with the key in this parameter.
    Key(usize),
    /// As many from the beginning as this says, a number or a parameter.
    First(Expr),
}

/// More rows are left to the ordinary way, which lets go of the pages in between.
const MOST_ROWS: usize = 100;

/// Values of these types are given to the caller without anything from the catalog or the session.
fn is_simple(ty: &SqlType) -> bool {
    use SqlType::*;
    matches!(ty, Bool | Int2 | Int4 | Int8 | Float4 | Float8 | Numeric(_) | Text | Varchar(_) | Uuid | Date)
}

impl Direct {
    pub fn new(work: &Work, params: &[SqlType], used: &[(u64, Arc<TableEntry>)]) -> Option<Direct> {
        let query = only_query(work)?;
        let (plan, first) = match &query.plan {
            Plan::Limit { input, limit: Some(first), offset: None, ties } if ties.is_empty() => (&**input, Some(first)),
            plan => (plan, None),
        };
        let Plan::Project { input, exprs } = plan else { return None };
        let Plan::Source { source, .. } = &**input else { return None };
        let Source::Scan(scan) = &**source else { return None };
        let is_int = |param: usize| matches!(params.get(param), Some(SqlType::Int2 | SqlType::Int4 | SqlType::Int8));
        let rows = match (&scan.access, first) {
            (Access::Keys(keys), None) => match keys[..] {
                [Expr::Param(param)] if is_int(param) => Rows::Key(param),
                _ => return None,
            },
            (Access::All, Some(first)) if scan.order.is_none() => match first {
                Expr::Const(Value::Int64(1..)) => Rows::First(first.clone()),
                Expr::Param(param) if is_int(*param) => Rows::First(first.clone()),
                _ => return None,
            },
            _ => return None,
        };
        let count = scan.table.columns.len();
        let column = |e: &Expr| match e {
            Expr::Column(i) => i.checked_sub(scan.offset).filter(|i| *i < count),
            _ => None,
        };
        let columns = exprs.iter().map(column).collect::<Option<Vec<_>>>()?;
        if scan.filter.is_some() || !query.columns.iter().all(|(_, ty)| is_simple(ty)) {
            return None;
        }
        let entry = used.iter().find(|(_, entry)| entry.table_id() == storage_of(&scan.table))?.1.clone();
        Some(Direct { entry, rows, columns })
    }

    /// If the rows of the table are still where the plan has found them.
    pub fn is_current(&self) -> bool {
        self.entry.state.current.load(Ordering::SeqCst) == self.entry.definition
    }

    /// If several rows are read, and others must not remove what the snapshot sees until the last one.
    pub fn needs_registered_snapshot(&self) -> bool {
        matches!(self.rows, Rows::First(_))
    }

    /// Writes the rows to the first ones of `rows`, whose memory is used again. Returns how many there are, or
    /// nothing if the ordinary way is needed.
    pub fn read(&self, db: &Database, snapshot: &Snapshot, params: &[Value], rows: &mut Vec<Vec<Value>>) -> Result<Option<usize>> {
        let first = match &self.rows {
            Rows::Key(param) => {
                if rows.is_empty() {
                    rows.push(vec![]);
                }
                return Ok(self.read_key(db, snapshot, params.get(*param), &mut rows[0])?.then_some(1));
            }
            Rows::First(Expr::Param(param)) => params.get(*param),
            Rows::First(Expr::Const(value)) => Some(value),
            Rows::First(_) => None,
        };
        match first {
            Some(Value::Int64(first)) if (1..=MOST_ROWS as i64).contains(first) => self.read_first(db, snapshot, *first as usize, rows),
            _ => Ok(None),
        }
    }

    fn read_first(&self, db: &Database, snapshot: &Snapshot, first: usize, rows: &mut Vec<Vec<Value>>) -> Result<Option<usize>> {
        /// If there are so many deleted rows, the ordinary way can be stopped.
        const MOST_CHUNKS: usize = 8;
        let mut cursor = BTreeScanCursor::with_range(None, None);
        let (mut count, mut chunks, mut is_usual) = (0, 0, true);
        while is_usual && count < first && !cursor.done {
            let vis = db.txn_mgr.visibility_guard();
            let result = self.entry.tree.scan_next_chunk(&mut cursor, 1, |_, bytes| {
                let Ok(view) = RowView::new(bytes, &self.entry.schema) else {
                    is_usual = false;
                    return false;
                };
                if !vis.is_visible(view.xmin(), view.xmax(), snapshot) {
                    is_usual = !vis.may_have_older_version(view.xmin(), snapshot);
                    return is_usual;
                }
                if rows.len() == count {
                    rows.push(vec![]);
                }
                let row = &mut rows[count];
                if row.len() == self.columns.len() {
                    self.columns.iter().zip(row).for_each(|(c, value)| set(value, view.get_value(*c)));
                } else {
                    row.clear();
                    row.reserve_exact(self.columns.len());
                    row.extend(self.columns.iter().map(|c| view.get_value(*c).to_owned()));
                }
                count += 1;
                count < first
            });
            // Looked at afterwards, as below.
            if !self.is_current() {
                return Ok(None);
            }
            result?;
            chunks += 1;
            is_usual &= chunks < MOST_CHUNKS || count == first || cursor.done;
        }
        Ok(is_usual.then_some(count))
    }

    /// Returns false if there is no such row, or if others may just have changed it. The snapshot need not be
    /// registered.
    fn read_key(&self, db: &Database, snapshot: &Snapshot, key: Option<&Value>, row: &mut Vec<Value>) -> Result<bool> {
        let Some(Value::Int64(key)) = key else { return Ok(false) };
        row.resize(self.columns.len(), Value::Null);
        let vis = db.txn_mgr.visibility_guard();
        let found = self.entry.tree.get_with(&encode_i64_key(*key), |bytes| {
            let Ok(view) = RowView::new(bytes, &self.entry.schema) else { return false };
            let is_visible = vis.is_visible(view.xmin(), view.xmax(), snapshot);
            if is_visible {
                self.columns.iter().zip(row).for_each(|(c, value)| set(value, view.get_value(*c)));
            }
            is_visible
        });
        // Looked at afterwards: pages of a table that is gone may be used for something else.
        if !self.is_current() {
            return Ok(false);
        }
        Ok(found? == Some(true))
    }
}

/// Does not keep large values for the next row.
pub(crate) fn forget_large(row: &mut Vec<Value>) {
    const LARGE: usize = 1024;
    if row.iter().any(|value| matches!(value, Value::Text(text) if text.capacity() > LARGE)) {
        *row = vec![];
    }
}
