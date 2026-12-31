//! Runs plans. Every step calls the next one for each of its rows, so that a query without sorting
//! or grouping needs memory for one row only and can stop at any time.

use std::cell::Cell;
use std::cmp::Ordering;
use std::rc::Rc;

use dovetail_common::stack;
use dovetail_common::{memory, check_query_canceled, DovetailError, Result, Value};

use crate::checks::checks_of;
use crate::eval::{eval_owned, ByKeysRequest, Emit, Env, ScanRequest, Scope};
use crate::func::{Args, Kind};
use crate::group::run_aggregate;
use crate::join::{build, run_join, Side};
use crate::plan::*;
use crate::profile::key;
use crate::sort::run_sort;
use crate::text::push_record_field;
use crate::cast::value_text;
use crate::value::{compare_nullable, push_key, KeyTable};
use crate::window::run_window;

/// About the memory that rows take, without texts.
fn size_of_rows(rows: &[Row]) -> usize {
    rows.len() * (std::mem::size_of::<Row>() + rows.first().map_or(0, Row::capacity) * std::mem::size_of::<Value>())
}

/// Gives a row to the next step. Every step of a plan calls the one above it, so many joins or nested
/// queries take as much of the stack on this way as on the way down.
#[inline]
pub(crate) fn hand_on(sink: Emit, row: &mut Row) -> Result<bool> {
    if stack::is_low() {
        return stack::grow(|| sink(row));
    }
    sink(row)
}

/// Runs a plan that stands in the row of `parent`. If `takes`, the sink may take the rows that it
/// gets, else it leaves them as they are. The result is false if the sink wants no more rows.
pub fn run(plan: &Plan, parent: Option<&Scope>, env: &Env, takes: bool, sink: Emit) -> Result<bool> {
    if stack::is_low() {
        return stack::grow(|| run(plan, parent, env, takes, sink));
    }
    match &env.profile {
        // Those are the same as their input.
        Some(profile) if !matches!(plan, Plan::Source { .. } | Plan::Truncate { .. }) => {
            profile.measured(key(plan), sink, |sink| run_step(plan, parent, env, takes, sink))
        }
        _ => run_step(plan, parent, env, takes, sink),
    }
}

fn run_step(plan: &Plan, parent: Option<&Scope>, env: &Env, takes: bool, sink: Emit) -> Result<bool> {
    let nothing = Scope::new(&[], parent);
    match plan {
        Plan::Source { source, width } => {
            let mut row = vec![Value::Null; *width];
            match (&**source, takes) {
                (Source::Scan(_), true) => run_source(source, &mut row, parent, env, &mut |row| {
                    let more = hand_on(sink, row)?;
                    row.resize(*width, Value::Null);
                    Ok(more)
                }),
                (_, true) => run_source(source, &mut row, parent, env, &mut |row| hand_on(sink, &mut row.clone())),
                (_, false) => run_source(source, &mut row, parent, env, sink),
            }
        }
        Plan::Values(rows) => {
            for exprs in rows {
                let mut row = exprs.iter().map(|e| eval_owned(e, &nothing, env)).collect::<Result<Row>>()?;
                if !hand_on(sink, &mut row)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Plan::Filter { input, condition } => run(input, parent, env, takes, &mut |row| {
            match condition.test(&Scope::new(row, parent), env)? {
                Some(true) => hand_on(sink, row),
                _ => Ok(true),
            }
        }),
        Plan::Project { input, exprs } if gives_columns_of_a_scan(input, exprs) => {
            // Every row that a scan gives has all columns again, so these can be taken. The memory of the
            // values goes back and forth.
            let mut out = vec![Value::Null; exprs.len()];
            run(input, parent, env, false, &mut |row| {
                out.resize(exprs.len(), Value::Null);
                for (value, e) in out.iter_mut().zip(exprs) {
                    if let Expr::Column(c) = e {
                        std::mem::swap(value, &mut row[*c]);
                    }
                }
                hand_on(sink, &mut out)
            })
        }
        Plan::Project { input, exprs } => {
            let mut out = Vec::with_capacity(exprs.len());
            run(input, parent, env, false, &mut |row| {
                out.clear();
                let scope = Scope::new(row, parent);
                for e in exprs {
                    out.push(eval_owned(e, &scope, env)?);
                }
                hand_on(sink, &mut out)
            })
        }
        Plan::ProjectSet { input, calls } => run(input, parent, env, true, &mut |row| {
            let columns = side_by_side(calls, &Scope::new(row, parent), env, true)?;
            let count = columns.iter().map(Vec::len).max().unwrap_or(0);
            let mut columns: Vec<_> = columns.into_iter().map(Vec::into_iter).collect();
            for _ in 0..count {
                let mut out = row.clone();
                out.extend(columns.iter_mut().flat_map(|c| c.next().unwrap_or_else(|| vec![Value::Null])));
                if !hand_on(sink, &mut out)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }),
        Plan::Aggregate(plan) => run_aggregate(plan, parent, env, sink),
        Plan::Window { input, windows, calls } => {
            run_window(input, windows, calls, parent, env, sink)
        }
        Plan::Sort { input, keys, limit } => {
            let mut keep = Some(0usize);
            for part in limit {
                keep = match (keep, count(part, &nothing, env, "LIMIT")?) {
                    (Some(sum), Some(n)) => sum.checked_add(n),
                    _ => None,
                };
            }
            run_sort(input, keys, keep.filter(|_| !limit.is_empty()), parent, env, sink)
        }
        Plan::Distinct(input, blanks) => {
            let (mut seen, mut key) = (KeyTable::default(), vec![]);
            run(input, parent, env, takes, &mut |row| if seen.insert(key_without(row, blanks, &mut key)) { hand_on(sink, row) } else { Ok(true) })
        }
        Plan::DistinctOn { input, keys } => {
            let mut last: Option<Vec<u8>> = None;
            run(input, parent, env, takes, &mut |row| {
                let key = key_of(keys, &Scope::new(row, parent), env)?;
                if last.as_ref() == Some(&key) {
                    return Ok(true);
                }
                last = Some(key);
                hand_on(sink, row)
            })
        }
        Plan::Limit { input, limit, offset, ties } => {
            let mut skip = match offset {
                Some(e) => count(e, &nothing, env, "OFFSET")?.unwrap_or(0),
                None => 0,
            };
            let mut left = match limit {
                Some(e) => count(e, &nothing, env, "LIMIT")?,
                None => None,
            };
            if left == Some(0) {
                return Ok(true);
            }
            if let (Some(left), true) = (left, uses_wanted(input)) {
                env.wanted.set(Some(left.saturating_add(skip)));
            }
            let mut last_key = vec![];
            let mut more = true;
            run(input, parent, env, takes, &mut |row| {
                if skip > 0 {
                    skip -= 1;
                    return Ok(true);
                }
                let Some(left) = &mut left else {
                    more = hand_on(sink, row)?;
                    return Ok(more);
                };
                if !ties.is_empty() && *left <= 1 {
                    let mut key = vec![];
                    for k in ties {
                        push_key(&*k.expr.eval(&Scope::new(row, parent), env)?, &mut key);
                    }
                    if *left == 0 && key != last_key {
                        return Ok(false);
                    }
                    last_key = key;
                }
                *left = left.saturating_sub(1);
                more = hand_on(sink, row)?;
                Ok(more && (*left > 0 || !ties.is_empty()))
            })?;
            Ok(more)
        }
        Plan::Lock { input, tables } => run(input, parent, env, takes, &mut |row| {
            for locked in tables {
                if let Value::Int64(key) = row[locked.slot] {
                    if !env.db.lock_row(locked, key)? {
                        return Ok(true);
                    }
                }
            }
            hand_on(sink, row)
        }),
        Plan::Truncate { input, width } => {
            let mut out = vec![];
            run(input, parent, env, takes, &mut |row| {
                if takes {
                    row.truncate(*width);
                    return hand_on(sink, row);
                }
                out.clear();
                out.extend_from_slice(&row[..*width]);
                hand_on(sink, &mut out)
            })
        }
        Plan::SetOperation { kind, all, blanks, left, right } => run_set_operation(*kind, *all, blanks, left, right, parent, env, takes, sink),
        Plan::Cte { id, plan, cached, .. } => {
            if !cached {
                return run(plan, parent, env, takes, sink);
            }
            let known = env.rows.borrow().get(id).cloned();
            let rows = match known {
                Some(rows) => rows,
                None => {
                    let rows = Rc::new(collect(plan, parent, env)?);
                    env.rows.borrow_mut().insert(*id, rows.clone());
                    rows
                }
            };
            emit_copies(&rows, sink)
        }
        Plan::Recursive { id, base, step, distinct, blanks } => {
            let (mut seen, mut key) = (KeyTable::default(), vec![]);
            let mut part: &Plan = base;
            loop {
                check_query_canceled()?;
                let mut found = vec![];
                let more = run(part, parent, env, true, &mut |row| {
                    if *distinct && !seen.insert(key_without(row, blanks, &mut key)) {
                        return Ok(true);
                    }
                    found.push(row.clone());
                    hand_on(sink, row)
                })?;
                if !more || found.is_empty() {
                    env.rows.borrow_mut().remove(id);
                    return Ok(more);
                }
                env.rows.borrow_mut().insert(*id, Rc::new(found));
                part = step;
            }
        }
        Plan::Working { id } => {
            let rows = env.rows.borrow().get(id).cloned().unwrap_or_default();
            emit_copies(&rows, sink)
        }
        Plan::Changed { id } => {
            let rows = env.rows.borrow().get(id).cloned();
            let Some(rows) = rows else { return Err(DovetailError::sql("XX000", "a statement of the WITH clause has not run")) };
            emit_copies(&rows, sink)
        }
    }
}

fn emit_all(rows: Vec<Row>, sink: Emit) -> Result<bool> {
    memory::taken(size_of_rows(&rows));
    for mut row in rows {
        if !hand_on(sink, &mut row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn emit_copies(rows: &[Row], sink: Emit) -> Result<bool> {
    for row in rows {
        if !hand_on(sink, &mut row.clone())? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn collect(plan: &Plan, parent: Option<&Scope>, env: &Env) -> Result<Vec<Row>> {
    let mut rows = vec![];
    run(plan, parent, env, true, &mut |row| {
        rows.push(std::mem::take(row));
        Ok(true)
    })?;
    Ok(rows)
}

/// The number in LIMIT or OFFSET, `None` for NULL.
fn count(e: &Expr, scope: &Scope, env: &Env, what: &str) -> Result<Option<usize>> {
    match &*e.eval(scope, env)? {
        Value::Null => Ok(None),
        Value::Int64(n) if *n >= 0 => Ok(Some(*n as usize)),
        _ => {
            let code = if what == "LIMIT" { "2201W" } else { "2201X" };
            Err(DovetailError::sql(code, format!("{what} must not be negative")))
        }
    }
}

/// The key of a whole row, in memory that is used again.
pub(crate) fn key_in<'k>(row: &[Value], key: &'k mut Vec<u8>) -> &'k [u8] {
    key.clear();
    row.iter().for_each(|v| push_key(v, key));
    key
}

/// Like `key_in`, but blanks at the end do not count in some of the columns.
pub(crate) fn key_without<'k>(row: &[Value], blanks: &[usize], key: &'k mut Vec<u8>) -> &'k [u8] {
    if blanks.is_empty() {
        return key_in(row, key);
    }
    key.clear();
    for (i, value) in row.iter().enumerate() {
        match value {
            Value::Text(s) if s.ends_with(' ') && blanks.contains(&i) => push_key(&Value::Text(s.trim_end_matches(' ').to_owned()), key),
            value => push_key(value, key),
        }
    }
    key
}

fn key_of(exprs: &[Expr], scope: &Scope, env: &Env) -> Result<Vec<u8>> {
    let mut key = Vec::with_capacity(exprs.len() * 9);
    for e in exprs {
        push_key(&*e.eval(scope, env)?, &mut key);
    }
    Ok(key)
}

/// Like `key_of`, into memory that is used again. False if a value is NULL, which is equal to nothing.
pub(crate) fn join_key<'e>(exprs: impl Iterator<Item = &'e Expr>, scope: &Scope, env: &Env, key: &mut Vec<u8>) -> Result<bool> {
    key.clear();
    for e in exprs {
        let value = e.eval(scope, env)?;
        if matches!(*value, Value::Null) {
            return Ok(false);
        }
        push_key(&value, key);
    }
    Ok(true)
}

// ---------------------------------------------------------------------------------------------
// Sources
// ---------------------------------------------------------------------------------------------

pub(crate) fn accepts(filter: &Option<Expr>, row: &Row, parent: Option<&Scope>, env: &Env) -> Result<bool> {
    match filter {
        Some(filter) => Ok(filter.test(&Scope::new(row, parent), env)? == Some(true)),
        None => Ok(true),
    }
}

/// Writes the rows of a table into their slots of `row`. The filter only runs for those that `is_wanted`
/// accepts, which may look at all columns if the filter is not pure, else only at those of the filter.
pub(crate) fn run_scan(scan: &Scan, row: &mut Row, parent: Option<&Scope>, env: &Env, is_wanted: &dyn Fn(&Row) -> bool, sink: Emit) -> Result<bool> {
    measured_scan(scan, None, row, parent, env, is_wanted, sink)
}

/// Reads the rows of a scan in another way, which must find all that are wanted. The filter checks them.
pub(crate) fn run_scan_with(scan: &Scan, access: Access<Value>, row: &mut Row, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    measured_scan(scan, Some(access), row, parent, env, &|_| true, sink)
}

fn measured_scan(
    scan: &Scan,
    access: Option<Access<Value>>,
    row: &mut Row,
    parent: Option<&Scope>,
    env: &Env,
    is_wanted: &dyn Fn(&Row) -> bool,
    sink: Emit,
) -> Result<bool> {
    let Some(profile) = &env.profile else { return read_scan(scan, access, row, parent, env, is_wanted, &mut 0, sink) };
    let mut removed = 0;
    let result = profile.measured(key(scan), sink, |sink| read_scan(scan, access, row, parent, env, is_wanted, &mut removed, sink));
    profile.removed(key(scan), removed);
    result
}

#[allow(clippy::too_many_arguments)]
fn read_scan(
    scan: &Scan,
    access: Option<Access<Value>>,
    row: &mut Row,
    parent: Option<&Scope>,
    env: &Env,
    is_wanted: &dyn Fn(&Row) -> bool,
    removed: &mut u64,
    sink: Emit,
) -> Result<bool> {
    let wanted = env.wanted.take().filter(|_| scan.filter.is_none());
    let access = match access {
        Some(access) => access,
        None => scan.access.map(&mut |e| eval_owned(e, &Scope::new(row, parent), env))?,
    };
    let (is_sure, by_keys, removed_early) = (Cell::new(false), Cell::new(false), Cell::new(0));
    let (checks, unchecked) = checks_of(scan, env);
    let request = ScanRequest {
        table: &scan.table,
        access: &access,
        order: scan.order,
        columns: &scan.columns,
        filter_columns: scan.filter_columns,
        offset: scan.offset,
        key_slot: scan.key_slot,
        has_filter: scan.filter.is_some(),
        filter_is_pure: scan.filter.as_ref().is_none_or(Expr::is_pure),
        in_place: scan.in_place,
        checks: &checks,
        removed: &removed_early,
        is_sure: &is_sure,
        by_keys: scan.by_keys.as_ref().map(|k| ByKeysRequest { columns: &k.columns, has_filter: k.filter.is_some(), is_used: &by_keys }),
        wanted,
    };
    let frozen = env.frozen.borrow().get(&scan.table.oid).cloned();
    if let Some(rows) = frozen {
        let count = scan.table.columns.len();
        // The filter does not check a single key or a range of them.
        let is_found = |key: &Value| match &access {
            Access::Keys(keys) if keys.len() == 1 => keys[0] == *key,
            Access::KeyRange { low, high } => {
                let holds = |limit: &Limit<Value>, order: Ordering| match limit {
                    Some((value, inclusive)) => {
                        compare_nullable(key, value) == order && !matches!(value, Value::Null) || *inclusive && key == value
                    }
                    None => true,
                };
                holds(low, Ordering::Greater) && holds(high, Ordering::Less)
            }
            _ => true,
        };
        // They are in the order of their keys.
        let is_back = scan.order.is_some_and(|order| order.descending);
        for i in 0..rows.len() {
            check_query_canceled()?;
            let found = &rows[if is_back { rows.len() - 1 - i } else { i }];
            if !is_found(&found[count]) {
                continue;
            }
            for c in request.columns {
                row[request.offset + c] = found[*c].clone();
            }
            request.key_slot.into_iter().for_each(|slot| row[slot] = found[count].clone());
            if !is_wanted(row) {
                continue;
            }
            if !accepts(&scan.filter, row, parent, env)? {
                *removed += 1;
            } else if !sink(row)? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let mut more = true;
    let others = if checks.is_empty() { scan.besides_search() } else { Some(unchecked.iter().collect()) };
    let mut filter = |row: &Row| match &others {
        Some(others) if is_sure.get() => {
            if !is_wanted(row) {
                return Ok(false);
            }
            for e in others {
                if e.test(&Scope::new(row, parent), env)? != Some(true) {
                    *removed += 1;
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ if !is_wanted(row) => Ok(false),
        _ => {
            let filter = match &scan.by_keys {
                Some(left) if by_keys.get() => &left.filter,
                _ => &scan.filter,
            };
            let is_accepted = accepts(filter, row, parent, env)?;
            *removed += !is_accepted as u64;
            Ok(is_accepted)
        }
    };
    env.db.scan(&request, row, &mut filter, &mut |row| {
        more = hand_on(sink, row)?;
        Ok(more)
    })?;
    *removed += removed_early.get();
    Ok(more)
}

/// Writes the rows of a source into its slots of `row`.
pub(crate) fn run_source(source: &Source, row: &mut Row, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    if stack::is_low() {
        return stack::grow(|| run_source(source, row, parent, env, sink));
    }
    match &env.profile {
        // A scan does it itself.
        Some(profile) if !matches!(source, Source::Scan(_)) => {
            profile.measured(key(source), sink, |sink| read_source(source, row, parent, env, sink))
        }
        _ => read_source(source, row, parent, env, sink),
    }
}

fn read_source(source: &Source, row: &mut Row, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    let refused = || {
        env.profile.iter().for_each(|profile| profile.removed(key(source), 1));
        Ok(true)
    };
    match source {
        Source::Nothing => sink(row),
        Source::Scan(scan) => run_scan(scan, row, parent, env, &|_| true, sink),
        Source::Query { plan, offset, width, filter, lateral } => {
            let around = if *lateral { row.clone() } else { vec![] };
            run(plan, Some(&Scope::new(&around, parent)), env, true, &mut |found| {
                row[*offset..offset + width].swap_with_slice(&mut found[..*width]);
                if accepts(filter, row, parent, env)? { hand_on(sink, row) } else { Ok(true) }
            })
        }
        Source::Functions { calls, ordinality, offset, filter } => {
            let mut number = 0;
            let mut emit = |row: &mut Row, found: &mut dyn Iterator<Item = Value>| {
                number += 1;
                let mut at = *offset;
                for value in found {
                    row[at] = value;
                    at += 1;
                }
                if *ordinality {
                    row[at] = Value::Int64(number);
                }
                if accepts(filter, row, parent, env)? { hand_on(sink, row) } else { refused() }
            };
            if let [call] = &calls[..] {
                let args = call.args(&Scope::new(row, parent), env)?;
                let mut more = true;
                call.run(&args, env, &mut |found| {
                    more = emit(row, &mut found.into_iter())?;
                    Ok(more)
                })?;
                return Ok(more);
            }
            let columns = side_by_side(calls, &Scope::new(row, parent), env, false)?;
            for i in 0..columns.iter().map(Vec::len).max().unwrap_or(0) {
                let part = |(c, call): (&Vec<Row>, &SetCall)| c.get(i).cloned().unwrap_or_else(|| vec![Value::Null; call.columns.len()]);
                if !emit(row, &mut columns.iter().zip(calls).flat_map(part))? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        Source::Filter { source, condition } => run_source(source, row, parent, env, &mut |row| {
            match condition.test(&Scope::new(row, parent), env)? {
                Some(true) => hand_on(sink, row),
                _ => Ok(true),
            }
        }),
        Source::Join(join) => run_join(join, row, parent, env, sink),
        Source::Lookup { source, direct, keys, probes, slots, filter, id } => {
            let mut key = vec![];
            if !join_key(probes.iter(), &Scope::new(row, parent), env, &mut key)? {
                return Ok(true);
            }
            // Its rows are asked for in any order.
            let side = Side { source, keys: keys.iter().collect(), slots, id: Some(*id), keeps_all: false, may_divide: false };
            let width = row.len();
            let read = || build(&side, width, parent, env);
            let table = match direct {
                None => read()?,
                // If something in the other rows leads to an error, the index goes on giving the right ones.
                Some((scan, limit)) => match env.is_table_worth_it(*id, *limit).then(read) {
                    Some(Ok(table)) => table,
                    _ => return run_source(scan, row, parent, env, sink),
                },
            };
            for i in table.with_key(&key) {
                table.read(i, slots, row)?;
                if !accepts(filter, row, parent, env)? {
                    refused()?;
                } else if !hand_on(sink, row)? {
                    return Ok(false);
                }
            }
            Ok(true)
        }
    }
}

impl SetCall {
    fn args(&self, scope: &Scope, env: &Env) -> Result<Row> {
        self.args.iter().map(|e| eval_owned(e, scope, env)).collect()
    }

    fn run(&self, args: &Row, env: &Env, emit: &mut dyn FnMut(Row) -> Result<bool>) -> Result<()> {
        let nulls = args.contains(&Value::Null);
        let values: Vec<_> = args.iter().map(std::borrow::Cow::Borrowed).collect();
        let args = Args { values: &values, types: &self.types, ret: &self.ret, columns: &self.columns, env };
        let emit = &mut |row| {
            check_query_canceled()?;
            emit(row)
        };
        match &self.function.0.kind {
            Kind::Set { strict: true, .. } if nulls => Ok(()),
            Kind::Set { call, .. } => call(&args, emit),
            Kind::Scalar { strict: true, .. } if nulls => emit(vec![Value::Null]).map(drop),
            Kind::Scalar { call, .. } => emit(vec![call(&args)?]).map(drop),
            _ => Err(DovetailError::sql("XX000", format!("{} gives no rows", self.function.0.name))),
        }
    }
}

/// The rows of every call. If `single`, several columns become one record.
fn side_by_side(calls: &[SetCall], scope: &Scope, env: &Env, single: bool) -> Result<Vec<Vec<Row>>> {
    let mut results = vec![];
    for call in calls {
        let mut rows = vec![];
        call.run(&call.args(scope, env)?, env, &mut |mut row| {
            if single && call.columns.len() != 1 {
                let mut out = String::from("(");
                for (i, (value, (_, ty))) in row.iter().zip(&call.columns).enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if *value != Value::Null {
                        push_record_field(&value_text(value, ty, env), &mut out)?;
                    }
                }
                row = vec![Value::Text(out + ")")];
            }
            rows.push(row);
            Ok(true)
        })?;
        results.push(rows);
    }
    Ok(results)
}

// ---------------------------------------------------------------------------------------------
// Sorting, grouping, set operations
// ---------------------------------------------------------------------------------------------

pub(crate) fn compare_by(key: &SortKey, a: &Value, b: &Value) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => if key.nulls_first { Ordering::Less } else { Ordering::Greater },
        (_, Value::Null) => if key.nulls_first { Ordering::Greater } else { Ordering::Less },
        _ if key.descending => compare_nullable(b, a),
        _ => compare_nullable(a, b),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_set_operation(
    kind: SetKind,
    all: bool,
    blanks: &[usize],
    left: &Plan,
    right: &Plan,
    parent: Option<&Scope>,
    env: &Env,
    takes: bool,
    sink: Emit,
) -> Result<bool> {
    if kind == SetKind::Union {
        let (mut seen, mut key) = (KeyTable::default(), vec![]);
        for part in [left, right] {
            if !run(part, parent, env, takes, &mut |row| if all || seen.insert(key_without(row, blanks, &mut key)) { hand_on(sink, row) } else { Ok(true) })? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let (mut keys, mut counts, mut key): (_, Vec<usize>, _) = (KeyTable::default(), vec![], vec![]);
    run(right, parent, env, false, &mut |row| {
        match keys.add(key_without(row, blanks, &mut key)) {
            (_, true) => counts.push(1),
            (number, false) => counts[number] += 1,
        }
        Ok(true)
    })?;
    run(left, parent, env, takes, &mut |row| {
        let key = key_without(row, blanks, &mut key);
        let wanted = match (kind, all, keys.get(key).map(|number| &mut counts[number])) {
            (SetKind::Intersect, _, None | Some(0)) => false,
            (SetKind::Intersect, all, Some(n)) => {
                *n = if all { *n - 1 } else { 0 };
                true
            }
            (_, true, Some(n)) if *n > 0 => {
                *n -= 1;
                false
            }
            (_, true, _) => true,
            (_, false, Some(_)) => false,
            (_, false, None) => {
                keys.add(key);
                counts.push(1);
                true
            }
        };
        if wanted { hand_on(sink, row) } else { Ok(true) }
    })
}

/// If the first thing that the plan does is to run a join, whose rows it gives one by one.
/// If the plan begins with a join or a scan that can make use of the number of rows that are wanted.
fn uses_wanted(plan: &Plan) -> bool {
    let mut plan = plan;
    loop {
        plan = match plan {
            Plan::Project { input, .. } | Plan::Filter { input, .. } | Plan::Truncate { input, .. } => input,
            Plan::Source { source, .. } => return is_join(source) || matches!(**source, Source::Scan(_)),
            _ => return false,
        }
    }
}

/// If `exprs` are columns of the rows that a scan gives, each of them once.
fn gives_columns_of_a_scan(input: &Plan, exprs: &[Expr]) -> bool {
    let is_scan = matches!(input, Plan::Source { source, .. } if matches!(**source, Source::Scan(_)));
    let is_new = |(i, e): (usize, &Expr)| match e {
        Expr::Column(c) => !exprs[..i].iter().any(|e| matches!(e, Expr::Column(other) if other == c)),
        _ => false,
    };
    // With very many columns looking for the same ones takes longer than it saves.
    is_scan && exprs.len() <= 64 && exprs.iter().enumerate().all(is_new)
}

pub(crate) fn is_join(source: &Source) -> bool {
    let mut source = source;
    while let Source::Filter { source: inner, .. } = source {
        source = inner;
    }
    matches!(source, Source::Join(_))
}
