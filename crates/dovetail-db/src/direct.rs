//! Reads one row by its key without all that a query usually needs.
//!
//! Only for plans that give columns of a table as they are. Whatever is unusual, a row that is not
//! there included, is left to the ordinary way.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use dovetail_common::{Result, SqlType, Value};
use dovetail_query::analyze::write::Work;
use dovetail_query::plan::{Access, Expr, Plan, Source};
use dovetail_storage::encode_i64_key;
use dovetail_txn::Snapshot;

use crate::catalog::TableEntry;
use crate::read::set;
use crate::rules::storage_of;
use crate::write::only_query;
use crate::Database;

/// What a plan reads.
pub(crate) struct Direct {
    entry: Arc<TableEntry>,
    /// The parameter with the key.
    param: usize,
    columns: Vec<usize>,
}

/// Values of these types are given to the caller without anything from the catalog or the session.
fn is_simple(ty: &SqlType) -> bool {
    use SqlType::*;
    matches!(ty, Bool | Int2 | Int4 | Int8 | Float4 | Float8 | Numeric(_) | Text | Varchar(_) | Uuid | Date)
}

impl Direct {
    pub fn new(work: &Work, params: &[SqlType], used: &[(u64, Arc<TableEntry>)]) -> Option<Direct> {
        let query = only_query(work)?;
        let Plan::Project { input, exprs } = &query.plan else { return None };
        let Plan::Source { source, .. } = &**input else { return None };
        let Source::Scan(scan) = &**source else { return None };
        let Access::Keys(keys) = &scan.access else { return None };
        let [Expr::Param(param)] = keys[..] else { return None };
        let count = scan.table.columns.len();
        let column = |e: &Expr| match e {
            Expr::Column(i) => i.checked_sub(scan.offset).filter(|i| *i < count),
            _ => None,
        };
        let columns = exprs.iter().map(column).collect::<Option<Vec<_>>>()?;
        let is_int = matches!(params.get(param), Some(SqlType::Int2 | SqlType::Int4 | SqlType::Int8));
        if !is_int || scan.filter.is_some() || !query.columns.iter().all(|(_, ty)| is_simple(ty)) {
            return None;
        }
        let entry = used.iter().find(|(_, entry)| entry.table_id() == storage_of(&scan.table))?.1.clone();
        Some(Direct { entry, param, columns })
    }

    /// If the rows of the table are still where the plan has found them.
    pub fn is_current(&self) -> bool {
        self.entry.state.current.load(Ordering::SeqCst) == self.entry.definition
    }

    /// Writes the values to `row`. Returns false if there is no such row, or if others may just have
    /// changed it. The snapshot need not be registered.
    pub fn read(&self, db: &Database, snapshot: &Snapshot, params: &[Value], row: &mut Vec<Value>) -> Result<bool> {
        let Some(Value::Int64(key)) = params.get(self.param) else { return Ok(false) };
        row.resize(self.columns.len(), Value::Null);
        let vis = db.txn_mgr.visibility_guard();
        let found = self.entry.tree.get_with(&encode_i64_key(*key), |bytes| {
            let Ok(view) = dovetail_storage::RowView::new(bytes, &self.entry.schema) else { return false };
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
