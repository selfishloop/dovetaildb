//! Counts, sums and extremes of integer columns of a whole table, for which the database needs not
//! build rows. Only for queries without groups whose condition compares integer columns with values.

use std::time::Instant;

use dovetail_common::{Result, SqlType, Value};

use crate::eval::{eval_owned, Env, Scope};
use crate::func::aggregate::{Aggregate, State, Wide};
use crate::plan::*;
use crate::profile::key;

/// What is known about the values of one column.
#[derive(Debug, Clone)]
pub struct Totals {
    pub column: usize,
    /// How many values are not NULL. Their sum cannot overflow.
    pub count: i64,
    pub sum: i128,
    pub min: i64,
    pub max: i64,
}

impl Totals {
    fn new(column: usize) -> Totals {
        Totals { column, count: 0, sum: 0, min: i64::MAX, max: i64::MIN }
    }

    #[inline(always)]
    pub fn add(&mut self, n: i64) {
        self.count += 1;
        self.sum += n as i128;
        self.min = self.min.min(n);
        self.max = self.max.max(n);
    }
}

/// `column op value`, which is not true for NULL.
#[derive(Debug, Clone, Copy)]
pub struct Condition {
    pub column: usize,
    pub op: CompareOp,
    pub value: i64,
}

impl Condition {
    #[inline(always)]
    pub fn holds(&self, n: i64) -> bool {
        self.op.holds(n.cmp(&self.value))
    }
}

/// The rows to add up and the columns, which all hold integers.
pub struct TotalsRequest<'a> {
    pub table: &'a Table,
    pub access: &'a Access<Value>,
    pub conditions: &'a [Condition],
}

fn is_int(ty: &SqlType) -> bool {
    matches!(ty, SqlType::Int2 | SqlType::Int4 | SqlType::Int8)
}

/// The number of the integer column of the table that an expression is.
fn int_column(scan: &Scan, expr: &Expr) -> Option<usize> {
    let Expr::Column(slot) = expr else { return None };
    let column = slot.checked_sub(scan.offset).filter(|c| scan.columns.contains(c))?;
    is_int(&scan.table.columns.get(column)?.ty).then_some(column)
}

fn condition(scan: &Scan, expr: &Expr, env: &Env) -> Option<Condition> {
    let Expr::Compare { op, left, right } = expr else { return None };
    let value = |e: &Expr| match e {
        Expr::Const(Value::Int64(n)) => Some(*n),
        Expr::Param(i) => match env.params.get(*i) {
            Some(Value::Int64(n)) => Some(*n),
            _ => None,
        },
        _ => None,
    };
    if let Some(column) = int_column(scan, left) {
        return Some(Condition { column, op: *op, value: value(right)? });
    }
    Some(Condition { column: int_column(scan, right)?, op: op.flipped(), value: value(left)? })
}

/// The states of all calls after the whole input, or nothing if it must be read row by row.
pub(crate) fn add_up(plan: &AggregatePlan, parent: Option<&Scope>, env: &Env) -> Result<Option<Vec<State>>> {
    let Plan::Source { source, .. } = &plan.input else { return Ok(None) };
    let Source::Scan(scan) = &**source else { return Ok(None) };
    if !plan.keys.is_empty() || plan.sets.len() != 1 || !scan.in_place || env.frozen.borrow().contains_key(&scan.table.oid) {
        return Ok(None);
    }
    let mut totals: Vec<Totals> = vec![];
    // Where in `totals` the column of each call is.
    let mut places = Vec::with_capacity(plan.calls.len());
    for call in &plan.calls {
        if call.distinct || !call.order.is_empty() || call.filter.is_some() {
            return Ok(None);
        }
        places.push(match (call.kind, &call.args[..]) {
            (Aggregate::CountAll, []) => None,
            (Aggregate::Count | Aggregate::Sum | Aggregate::Avg | Aggregate::Min | Aggregate::Max, [arg]) => {
                let Some(column) = int_column(scan, arg) else { return Ok(None) };
                let place = totals.iter().position(|t| t.column == column);
                Some(place.unwrap_or_else(|| {
                    totals.push(Totals::new(column));
                    totals.len() - 1
                }))
            }
            _ => return Ok(None),
        });
    }
    let filters = match &scan.filter {
        None => &[][..],
        Some(Expr::And(all)) => all,
        Some(one) => std::slice::from_ref(one),
    };
    let conditions: Option<Vec<Condition>> = filters.iter().map(|e| condition(scan, e, env)).collect();
    let Some(conditions) = conditions else { return Ok(None) };
    let access = scan.access.map(&mut |e| eval_owned(e, &Scope::new(&[], parent), env))?;
    let start = env.profile.as_ref().map(|_| Instant::now());
    let request = TotalsRequest { table: &scan.table, access: &access, conditions: &conditions };
    let Some(rows) = env.db.add_up(&request, &mut totals)? else { return Ok(None) };
    if let (Some(profile), Some(start)) = (&env.profile, start) {
        profile.ran_jointly(key(&**scan), rows as u64, scan.filter.is_none().then_some(0), start);
    }
    let state = |(call, place): (&AggregateCall, Option<usize>)| {
        let Some(place) = place else { return State::Count(rows) };
        let total = &totals[place];
        match call.kind {
            Aggregate::Count => State::Count(total.count),
            _ if total.count == 0 => State::Empty,
            Aggregate::Min => State::One(Value::Int64(total.min)),
            Aggregate::Max => State::One(Value::Int64(total.max)),
            _ => State::Int { sum: Wide(total.sum), count: total.count },
        }
    };
    Ok(Some(plan.calls.iter().zip(places).map(state).collect()))
}
