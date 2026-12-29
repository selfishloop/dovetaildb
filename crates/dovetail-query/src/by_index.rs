//! The first rows of a table in the order of an index, for `ORDER BY … LIMIT`.
//!
//! The rows go to the same sorter as those of a whole table, but in groups: all rows between two values of
//! the first sort key, then those between the next two. Once a group is complete and there are enough rows,
//! no later one can come before them. What the other keys are, and whether transactions change the index
//! meanwhile, makes no difference, because every group is found as any other range in an index.

use std::cmp::Ordering;

use dovetail_common::{Result, SqlType, Value};

use crate::eval::{eval_owned, Emit, Env, Scope};
use crate::exec::run_scan_with;
use crate::optimize::may_be_range;
use crate::plan::*;
use crate::value::compare_nullable;

/// Reading a row by an index takes as long as reading about so many of them one after the other.
const ROWS_PER_LOOKUP: u64 = 32;

/// What the next group of rows of an index is.
pub enum IndexStep {
    /// The rows up to this value, which is included, and their number.
    UpTo(Value, usize),
    /// All that are left, fewer than asked for.
    Rest(usize),
    TooMany,
}

/// Which rows of an index the next group is taken from: those whose first columns are `equal` to values
/// and whose next one is in a range. It begins at the end of the range if `descending`.
pub struct IndexGroup<'a> {
    pub index: usize,
    pub column: usize,
    pub equal: &'a [Value],
    pub low: Limit<Value>,
    pub high: Limit<Value>,
    pub descending: bool,
}

pub(crate) struct ByIndex<'p> {
    pub scan: &'p Scan,
    pub index: usize,
    width: usize,
    /// The columns that a projection above the table takes.
    chosen: Option<Vec<usize>>,
    /// The first sort key, as a column of the table.
    column: usize,
}

/// The table that `input` reads, if an index has its rows in the order of the first key.
pub(crate) fn index_for<'p>(input: &'p Plan, keys: &[SortKey]) -> Option<ByIndex<'p>> {
    let Expr::Column(mut slot) = keys.first()?.expr else { return None };
    let chosen = crate::sort::chosen_columns(input);
    let (input, chosen) = match chosen {
        Some((input, columns)) => {
            slot = columns[slot];
            (input, Some(columns))
        }
        None => (input, None),
    };
    let Plan::Source { source, width } = input else { return None };
    let Source::Scan(scan) = &**source else { return None };
    let column = slot.checked_sub(scan.offset).filter(|c| *c < scan.table.columns.len())?;
    // Blanks at the end of `char(n)` are not the same everywhere.
    let ty = scan.table.type_of(column);
    if !may_be_range(ty) || matches!(ty, SqlType::Char(_)) || scan.filter.as_ref().is_some_and(Expr::is_volatile) {
        return None;
    }
    let is_ordered = |index: usize, equal: usize| {
        let def = &scan.table.indexes[index];
        matches!(def.kind, IndexKind::BTree) && def.columns.get(equal) == Some(&column)
    };
    let index = match &scan.access {
        Access::All => (0..scan.table.indexes.len()).find(|i| is_ordered(*i, 0) && scan.table.indexes[*i].predicate.is_none())?,
        Access::Index { index, equal, .. } if is_ordered(*index, equal.len()) => *index,
        _ => return None,
    };
    Some(ByIndex { scan, index, width: *width, chosen, column })
}

/// If a value is in a range. NULL is in none.
pub fn is_in(value: &Value, low: &Limit<Value>, high: &Limit<Value>) -> bool {
    let holds = |limit: &Limit<Value>, side: Ordering| match limit {
        Some((end, inclusive)) => {
            let order = compare_nullable(value, end);
            order == side || *inclusive && order == Ordering::Equal
        }
        None => true,
    };
    *value != Value::Null && holds(low, Ordering::Greater) && holds(high, Ordering::Less)
}

impl ByIndex<'_> {
    /// Calls `sink` for the rows until `count` are there and no other can come before them. The result is
    /// false if reading the whole table is better; then `sink` may have got some rows already.
    pub fn feed(&self, key: &SortKey, count: usize, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
        let scan = self.scan;
        let mut left = (scan.table.rows / ROWS_PER_LOOKUP) as usize;
        if count.saturating_mul(2) > left || env.frozen.borrow().contains_key(&scan.table.oid) {
            return Ok(false);
        }
        let mut row = vec![Value::Null; self.width];
        let access = scan.access.map(&mut |e| eval_owned(e, &Scope::new(&row, parent), env))?;
        let (equal, low, high) = match access {
            Access::Index { equal, low, high, .. } => (equal, low, high),
            _ => (vec![], None, None),
        };
        // Comparisons with NULL are never true.
        if equal.iter().chain([&low, &high].into_iter().flatten().map(|l| &l.0)).any(|v| *v == Value::Null) {
            return Ok(false);
        }
        let has_nulls = low.is_none() && high.is_none();
        let mut given = 0;
        let mut out = Row::new();
        let mut read = |access: Access<Value>, is_wanted: &dyn Fn(&Value) -> bool, given: &mut usize| -> Result<bool> {
            run_scan_with(scan, access, &mut row, parent, env, &mut |row| {
                if !is_wanted(&row[scan.offset + self.column]) {
                    return Ok(true);
                }
                *given += 1;
                match &self.chosen {
                    Some(columns) => {
                        out.clear();
                        out.extend(columns.iter().map(|&at| row[at].clone()));
                        sink(&mut out)
                    }
                    None => sink(&mut row.clone()),
                }
            })
        };
        type Read<'r> = &'r mut dyn FnMut(Access<Value>, &dyn Fn(&Value) -> bool, &mut usize) -> Result<bool>;
        let nulls = |left: usize, given: &mut usize, read: Read| -> Result<bool> {
            let Some(rows) = env.db.nulls_in_index(&scan.table, self.index, &equal, left)? else { return Ok(false) };
            if !rows.is_empty() {
                read(Access::Keys(rows.into_iter().map(Value::Int64).collect()), &|value| *value == Value::Null, given)?;
            }
            Ok(true)
        };
        if has_nulls && key.nulls_first {
            if !nulls(left, &mut given, &mut read)? {
                return Ok(false);
            }
            if given >= count {
                return Ok(true);
            }
        }
        let mut group = IndexGroup { index: self.index, column: self.column, equal: &equal, low, high, descending: key.descending };
        // A filter leaves out some.
        let mut size = if scan.filter.is_some() { count.saturating_mul(2).max(32) } else { count.max(16) };
        loop {
            let (low, high, is_last) = match env.db.next_in_index(&scan.table, &group, size.min(left), left)? {
                IndexStep::TooMany => return Ok(false),
                IndexStep::Rest(_) => {
                    // A range without ends finds the NULLs too.
                    if group.low.is_none() && group.high.is_none() && env.db.nulls_in_index(&scan.table, self.index, &equal, left)?.is_none() {
                        return Ok(false);
                    }
                    (group.low.clone(), group.high.clone(), true)
                }
                IndexStep::UpTo(value, rows) => {
                    left -= rows.min(left);
                    let end = Some((value.clone(), true));
                    let range = if key.descending { (end, group.high.clone()) } else { (group.low.clone(), end) };
                    let next = Some((value, false));
                    if key.descending { group.high = next } else { group.low = next }
                    (range.0, range.1, false)
                }
            };
            let access = Access::Index { index: self.index, equal: equal.clone(), low: low.clone(), high: high.clone() };
            read(access, &|value| is_in(value, &low, &high), &mut given)?;
            if given >= count {
                return Ok(true);
            }
            if is_last {
                break;
            }
            if left == 0 {
                return Ok(false);
            }
            size = size.saturating_mul(2);
        }
        Ok(!has_nulls || key.nulls_first || nulls(left, &mut given, &mut read)?)
    }
}
