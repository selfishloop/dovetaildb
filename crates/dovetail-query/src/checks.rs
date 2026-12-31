//! Conditions that the database can check with the stored bytes of a row, before anything of it is copied.

use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::sync::Arc;

use dovetail_common::{Result, Value, ValueRef};

use crate::eval::Env;
use crate::func::pattern::Like;
use crate::join::HashTable;
use crate::plan::*;
use crate::profile::key;
use crate::value::{compare_floats, push_key};

/// A condition for one column of a table.
#[derive(Debug)]
pub struct Check {
    pub column: usize,
    test: Test,
}

#[derive(Debug)]
enum Test {
    Compare(CompareOp, Value),
    Like { like: Like, negated: bool },
    Partner(Partners),
}

/// The rows of the other side of a join, for a column that is its key.
pub(crate) struct Partners {
    pub column: usize,
    pub table: Arc<HashTable>,
    key: RefCell<Vec<u8>>,
    /// How many rows were looked up, and how many of them have a partner.
    seen: Cell<(u32, u32)>,
}

impl std::fmt::Debug for Partners {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "a partner for column {}", self.column)
    }
}

impl Partners {
    pub fn new(column: usize, table: Arc<HashTable>) -> Partners {
        Partners { column, table, key: RefCell::default(), seen: Cell::default() }
    }

    /// So many rows are looked up to see if it is worth it.
    const FIRST: u32 = 1024;

    /// If most rows have a partner. Then looking for it twice is not worth it.
    fn is_useless(&self) -> bool {
        let (seen, found) = self.seen.get();
        seen == Self::FIRST && found > Self::FIRST / 2
    }

    /// False if the join would find nothing for this row.
    #[inline]
    fn may_have(&self, value: &ValueRef) -> bool {
        let ((seen, found), ValueRef::Int64(n)) = (self.seen.get(), value) else { return true };
        if self.is_useless() {
            return true;
        }
        let mut key = self.key.borrow_mut();
        key.clear();
        push_key(&Value::Int64(*n), &mut key);
        let has_partner = self.table.has_key(&key);
        if seen < Self::FIRST {
            self.seen.set((seen + 1, found + has_partner as u32));
        }
        has_partner
    }
}

/// The same as [`crate::value::compare`], for the kinds that are worth it.
#[inline(always)]
fn compare(a: &ValueRef, b: &Value) -> Option<Ordering> {
    Some(match (a, b) {
        (ValueRef::Int64(a), Value::Int64(b)) => a.cmp(b),
        (ValueRef::Text(a), Value::Text(b)) => a.as_bytes().cmp(b.as_bytes()),
        (ValueRef::Float64(a), Value::Float64(b)) => compare_floats(*a, *b),
        (ValueRef::Decimal(a), Value::Decimal(b)) => a.cmp(b),
        (ValueRef::Timestamp(a) | ValueRef::TimestampTz(a), Value::Timestamp(b) | Value::TimestampTz(b)) => a.cmp(b),
        (ValueRef::Date(a), Value::Date(b)) => a.cmp(b),
        _ => return None,
    })
}

impl Check {
    /// Whether a row with this value fits, or `None` if only the filter itself can tell.
    #[inline(always)]
    pub fn holds(&self, value: &ValueRef) -> Result<Option<bool>> {
        if matches!(value, ValueRef::Null) {
            return Ok(Some(false));
        }
        match (&self.test, value) {
            (Test::Partner(partners), value) => Ok(Some(partners.may_have(value))),
            (Test::Compare(op, right), left) => Ok(compare(left, right).map(|order| op.holds(order))),
            (Test::Like { like, negated }, ValueRef::Text(text)) => Ok(Some(like.matches(text)? != *negated)),
            _ => Ok(None),
        }
    }

    /// If it turned out to be only a shortcut that does not pay. The rows are right without it.
    pub fn is_useless(&self) -> bool {
        matches!(&self.test, Test::Partner(partners) if partners.is_useless())
    }

    fn new(scan: &Scan, condition: &Expr, env: &Env) -> Option<Check> {
        let column = |e: &Expr| {
            let Expr::Column(slot) = e else { return None };
            slot.checked_sub(scan.offset).filter(|c| *c < scan.table.columns.len())
        };
        let value = |e: &'_ Expr| match e {
            Expr::Const(value) => Some(value.clone()),
            Expr::Param(i) => env.params.get(*i).cloned(),
            _ => None,
        };
        match condition {
            Expr::Compare { op, left, right } => {
                let (column, op, value) = match column(left) {
                    Some(column) => (column, *op, value(right)?),
                    None => (column(right)?, op.flipped(), value(left)?),
                };
                (value != Value::Null).then_some(Check { column, test: Test::Compare(op, value) })
            }
            Expr::Call(call) => {
                let (fold, negated) = match call.function.0.name {
                    "~~" => (false, false),
                    "!~~" => (false, true),
                    "~~*" => (true, false),
                    "!~~*" => (true, true),
                    _ => return None,
                };
                let [text, pattern] = &call.args[..] else { return None };
                let (column, Value::Text(pattern)) = (column(text)?, value(pattern)?) else { return None };
                // A wrong pattern is the filter's business.
                let like = Like::new(&pattern, "\\", fold).ok()?;
                Some(Check { column, test: Test::Like { like, negated } })
            }
            _ => None,
        }
    }
}

/// The checks for the first conditions of a filter, up to one that needs more, and the other conditions.
/// Those that come later stay where they are, as an earlier one may protect from an error or cause it.
pub(crate) fn checks_of<'s>(scan: &'s Scan, env: &Env) -> (Vec<Check>, &'s [Expr]) {
    // Few rows are not worth it.
    if !matches!(scan.access, Access::All | Access::KeyRange { .. }) {
        return (vec![], &[]);
    }
    let parts = match &scan.filter {
        None => &[][..],
        Some(Expr::And(parts)) => parts,
        Some(one) => std::slice::from_ref(one),
    };
    let mut checks: Vec<Check> = parts.iter().map_while(|e| Check::new(scan, e, env)).collect();
    let rest = &parts[checks.len()..];
    // The other conditions come first, as they can lead to an error.
    let mut partners = env.partners.borrow_mut();
    if let Some(partners) = partners.remove(&key(scan)).filter(|_| rest.is_empty() && checks.len() == parts.len()) {
        checks.push(Check { column: partners.column, test: Test::Partner(partners) });
    }
    (checks, rest)
}
