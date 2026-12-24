//! Runs plans. Every step calls the next one for each of its rows, so that a query without sorting
//! or grouping needs memory for one row only and can stop at any time.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::rc::Rc;
use std::sync::Arc;

use dovetail_common::stack;
use dovetail_common::{memory, check_query_canceled, DovetailError, Result, Value};

use crate::eval::{eval_owned, row_key, Emit, Env, ScanRequest, Scope};
use crate::func::aggregate::{Call, State};
use crate::func::{Args, Kind};
use crate::parallel::in_parts;
use crate::plan::*;
use crate::text::push_record_field;
use crate::cast::value_text;
use crate::value::{compare_nullable, push_key, sort_hints, sorted_positions, KeyTable};
use crate::window::run_window;

/// Rows of one side of a join.
#[derive(Default)]
pub struct HashTable {
    /// The values for the slots of this side.
    rows: Vec<Row>,
    keys: KeyTable,
    /// For each key its first and its last row.
    ends: Vec<(u32, u32)>,
    /// For each row the next one with the same key.
    next: Vec<u32>,
}

const NO_ROW: u32 = u32::MAX;

impl HashTable {
    fn add(&mut self, key: Option<&[u8]>, row: Row) -> Result<()> {
        let number = u32::try_from(self.rows.len()).ok().filter(|n| *n != NO_ROW);
        let number = number.ok_or_else(|| DovetailError::sql("53200", "too many rows in a join"))?;
        self.rows.push(row);
        self.next.push(NO_ROW);
        let Some(key) = key else { return Ok(()) };
        let (place, is_new) = self.keys.add(key);
        if is_new {
            self.ends.push((number, number));
        } else {
            let last = std::mem::replace(&mut self.ends[place].1, number);
            self.next[last as usize] = number;
        }
        Ok(())
    }

    /// The numbers of the rows with a key, in the order in which they were added.
    fn with_key(&self, key: &[u8]) -> impl Iterator<Item = usize> + '_ {
        let mut at = self.keys.get(key).map_or(NO_ROW, |place| self.ends[place].0);
        std::iter::from_fn(move || {
            let found = (at != NO_ROW).then_some(at as usize)?;
            at = self.next[found];
            Some(found)
        })
    }
}

/// About the memory that rows take, without texts.
fn size_of_rows(rows: &[Row]) -> usize {
    rows.len() * (std::mem::size_of::<Row>() + rows.first().map_or(0, Row::capacity) * std::mem::size_of::<Value>())
}

/// Gives a row to the next step. Every step of a plan calls the one above it, so many joins or nested
/// queries take as much of the stack on this way as on the way down.
#[inline]
fn hand_on(sink: Emit, row: &mut Row) -> Result<bool> {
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
            let mut rows = vec![];
            run(input, parent, env, true, &mut |row| {
                // With room for the results.
                let mut own = Row::with_capacity(row.len() + calls.len());
                own.append(row);
                rows.push(own);
                Ok(true)
            })?;
            run_window(&mut rows, windows, calls, parent, env)?;
            emit_all(rows, sink)
        }
        Plan::Sort { input, keys, limit } => {
            let mut keep = Some(0usize);
            for part in limit {
                keep = match (keep, count(part, &nothing, env, "LIMIT")?) {
                    (Some(sum), Some(n)) => sum.checked_add(n),
                    _ => None,
                };
            }
            emit_all(sort(input, keys, keep.filter(|_| !limit.is_empty()), parent, env)?, sink)
        }
        Plan::Distinct(input) => {
            let (mut seen, mut key) = (KeyTable::default(), vec![]);
            run(input, parent, env, takes, &mut |row| if seen.insert(key_in(row, &mut key)) { hand_on(sink, row) } else { Ok(true) })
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
        Plan::SetOperation { kind, all, left, right } => run_set_operation(*kind, *all, left, right, parent, env, takes, sink),
        Plan::Cte { id, plan, cached } => {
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
        Plan::Recursive { id, base, step, distinct } => {
            let (mut seen, mut key) = (KeyTable::default(), vec![]);
            let mut part: &Plan = base;
            loop {
                check_query_canceled()?;
                let mut found = vec![];
                let more = run(part, parent, env, true, &mut |row| {
                    if *distinct && !seen.insert(key_in(row, &mut key)) {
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
fn key_in<'k>(row: &[Value], key: &'k mut Vec<u8>) -> &'k [u8] {
    key.clear();
    row.iter().for_each(|v| push_key(v, key));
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
fn join_key<'e>(exprs: impl Iterator<Item = &'e Expr>, scope: &Scope, env: &Env, key: &mut Vec<u8>) -> Result<bool> {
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

fn accepts(filter: &Option<Expr>, row: &Row, parent: Option<&Scope>, env: &Env) -> Result<bool> {
    match filter {
        Some(filter) => Ok(filter.test(&Scope::new(row, parent), env)? == Some(true)),
        None => Ok(true),
    }
}

/// Writes the rows of a source into its slots of `row`.
fn run_source(source: &Source, row: &mut Row, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    if stack::is_low() {
        return stack::grow(|| run_source(source, row, parent, env, sink));
    }
    match source {
        Source::Nothing => sink(row),
        Source::Scan(scan) => {
            let access = scan.access.map(&mut |e| eval_owned(e, &Scope::new(row, parent), env))?;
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
            };
            let frozen = env.frozen.borrow().get(&scan.table.oid).cloned();
            if let Some(rows) = frozen {
                let count = scan.table.columns.len();
                // The filter does not check a single key.
                let key = match &access {
                    Access::Keys(keys) if keys.len() == 1 => keys.first(),
                    _ => None,
                };
                // They are in the order of their keys.
                let is_back = scan.order.is_some_and(|order| order.descending);
                for i in 0..rows.len() {
                    check_query_canceled()?;
                    let found = &rows[if is_back { rows.len() - 1 - i } else { i }];
                    if key.is_some_and(|key| *key != found[count]) {
                        continue;
                    }
                    for c in request.columns {
                        row[request.offset + c] = found[*c].clone();
                    }
                    request.key_slot.into_iter().for_each(|slot| row[slot] = found[count].clone());
                    if accepts(&scan.filter, row, parent, env)? && !sink(row)? {
                        return Ok(false);
                    }
                }
                return Ok(true);
            }
            let mut more = true;
            env.db.scan(&request, row, &mut |row| accepts(&scan.filter, row, parent, env), &mut |row| {
                more = hand_on(sink, row)?;
                Ok(more)
            })?;
            Ok(more)
        }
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
                if accepts(filter, row, parent, env)? { hand_on(sink, row) } else { Ok(true) }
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
            let read = || build(source, keys.iter(), slots, Some(*id), row.len(), parent, env);
            let table = match direct {
                None => read()?,
                // If something in the other rows leads to an error, the index goes on giving the right ones.
                Some((scan, limit)) => match env.is_table_worth_it(*id, *limit).then(read) {
                    Some(Ok(table)) => table,
                    _ => return run_source(scan, row, parent, env, sink),
                },
            };
            for i in table.with_key(&key) {
                for (slot, value) in slots.iter().zip(&table.rows[i]) {
                    row[*slot] = value.clone();
                }
                if accepts(filter, row, parent, env)? && !hand_on(sink, row)? {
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
                        push_record_field(&value_text(value, ty, env), &mut out);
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

/// Reads one side of a join, or takes the rows that are already known by `id`.
pub(crate) fn build<'e>(
    source: &Source,
    keys: impl Iterator<Item = &'e Expr> + Clone,
    slots: &[usize],
    id: Option<usize>,
    width: usize,
    parent: Option<&Scope>,
    env: &Env,
) -> Result<Arc<HashTable>> {
    if let Some(table) = id.and_then(|id| env.tables.borrow().get(&id).cloned()) {
        return Ok(table);
    }
    let mut table = HashTable::default();
    let mut key = vec![];
    run_source(source, &mut vec![Value::Null; width], parent, env, &mut |row| {
        let has_key = keys.clone().next().is_some() && join_key(keys.clone(), &Scope::new(row, parent), env, &mut key)?;
        table.add(has_key.then_some(&key[..]), slots.iter().map(|s| row[*s].clone()).collect())?;
        Ok(true)
    })?;
    memory::taken(size_of_rows(&table.rows));
    let table = Arc::new(table);
    if let Some(id) = id {
        env.tables.borrow_mut().insert(id, table.clone());
    }
    Ok(table)
}

fn run_join(join: &Join, row: &mut Row, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    let keeps_left = matches!(join.kind, JoinKind::Left | JoinKind::Full);
    let keeps_right = matches!(join.kind, JoinKind::Right | JoinKind::Full);
    let clear = |row: &mut Row, slots: &[usize]| slots.iter().for_each(|s| row[*s] = Value::Null);
    if join.dependent {
        return run_source(&join.left, row, parent, env, &mut |row| {
            check_query_canceled()?;
            let mut matched = false;
            let more = run_source(&join.right, row, parent, env, &mut |row| {
                if !accepts(&join.on, row, parent, env)? {
                    return Ok(true);
                }
                matched = true;
                hand_on(sink, row)
            })?;
            if more && keeps_left && !matched {
                clear(row, &join.right_slots);
                return hand_on(sink, row);
            }
            Ok(more)
        });
    }
    let table = build(&join.right, join.keys.iter().map(|k| &k.1), &join.right_slots, join.id, row.len(), parent, env)?;
    if table.rows.is_empty() && !keeps_left {
        return Ok(true);
    }
    let mut used = vec![false; if keeps_right { table.rows.len() } else { 0 }];
    let mut key = vec![];
    let more = run_source(&join.left, row, parent, env, &mut |row| {
        check_query_canceled()?;
        let mut matched = false;
        let mut try_row = |row: &mut Row, i: usize| {
            for (slot, value) in join.right_slots.iter().zip(&table.rows[i]) {
                row[*slot] = value.clone();
            }
            if !accepts(&join.on, row, parent, env)? {
                return Ok(true);
            }
            matched = true;
            if keeps_right {
                used[i] = true;
            }
            hand_on(sink, row)
        };
        if join.keys.is_empty() {
            for i in 0..table.rows.len() {
                if !try_row(row, i)? {
                    return Ok(false);
                }
            }
        } else if join_key(join.keys.iter().map(|k| &k.0), &Scope::new(row, parent), env, &mut key)? {
            for i in table.with_key(&key) {
                if !try_row(row, i)? {
                    return Ok(false);
                }
            }
        }
        if keeps_left && !matched {
            clear(row, &join.right_slots);
            return hand_on(sink, row);
        }
        Ok(true)
    })?;
    if !more || !keeps_right {
        return Ok(more);
    }
    clear(row, &join.left_slots);
    for (values, _) in table.rows.iter().zip(&used).filter(|(_, used)| !**used) {
        for (slot, value) in join.right_slots.iter().zip(values) {
            row[*slot] = value.clone();
        }
        if !hand_on(sink, row)? {
            return Ok(false);
        }
    }
    Ok(true)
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

/// All rows in order, or the first `keep` of them.
fn sort(input: &Plan, keys: &[SortKey], keep: Option<usize>, parent: Option<&Scope>, env: &Env) -> Result<Vec<Row>> {
    if keep == Some(0) {
        return Ok(vec![]);
    }
    let parts = in_parts(input, parent, env, |env| sort_part(input, keys, keep, vec![], parent, env))?;
    let (mut rows, width) = match parts {
        // Equal rows stay in the order of the parts.
        Some(parts) => {
            let width = parts.iter().map(|p| p.1).max().unwrap_or(0);
            let rows = parts.into_iter().flat_map(|p| p.0).collect();
            sort_part(&Plan::Values(vec![]), keys, keep, rows, parent, env).map(|(rows, _)| (rows, width))?
        }
        None => sort_part(input, keys, keep, vec![], parent, env)?,
    };
    if keys.iter().any(|k| !matches!(k.expr, Expr::Column(_))) {
        rows.iter_mut().for_each(|r| r.truncate(width));
    }
    Ok(rows)
}

/// The rows of `input`, sorted together with those that are there. Behind the columns, whose number
/// is the second result, are the keys that are not columns.
fn sort_part(input: &Plan, keys: &[SortKey], keep: Option<usize>, mut rows: Vec<Row>, parent: Option<&Scope>, env: &Env) -> Result<(Vec<Row>, usize)> {
    let computed = keys.iter().filter(|k| !matches!(k.expr, Expr::Column(_))).count();
    let mut width = rows.first().map_or(0, |r| r.len() - computed);
    let positions: Vec<Option<usize>> = keys.iter().map(|k| if let Expr::Column(i) = k.expr { Some(i) } else { None }).collect();
    let order = |a: &Row, b: &Row, width: usize| {
        let mut next = width;
        for (key, position) in keys.iter().zip(&positions) {
            let at = position.unwrap_or_else(|| {
                next += 1;
                next - 1
            });
            let order = compare_by(key, &a[at], &b[at]);
            if order.is_ne() {
                return order;
            }
        }
        Ordering::Equal
    };
    // With a limit, rows are cut off whenever there are twice as many as needed. Once this has
    // happened, the last of the rest tells which new rows cannot be among the first.
    let mut full = false;
    run(input, parent, env, true, &mut |row| {
        width = row.len();
        for (key, _) in keys.iter().zip(&positions).filter(|(_, p)| p.is_none()) {
            let value = eval_owned(&key.expr, &Scope::new(&row[..width], parent), env)?;
            row.push(value);
        }
        if let Some(keep) = keep {
            if full && order(row, &rows[keep - 1], width).is_ge() {
                return Ok(true);
            }
            if rows.len() >= keep.saturating_mul(2).max(64) {
                rows.sort_by(|a, b| order(a, b, width));
                rows.truncate(keep);
                full = rows.len() == keep;
            }
        }
        rows.push(std::mem::take(row));
        Ok(true)
    })?;
    check_query_canceled()?;
    let first = keys.first().map(|key| (key, positions[0].unwrap_or(width)));
    if let (Some((key, at)), true) = (first, rows.len() > 100) {
        let hints = sort_hints(rows.iter().map(|r| &r[at]), key.descending, key.nulls_first);
        let mut sorted = sorted_positions(hints, |a, b| order(&rows[a], &rows[b], width));
        sorted.truncate(keep.unwrap_or(usize::MAX));
        rows = sorted.into_iter().map(|i| std::mem::take(&mut rows[i])).collect();
    } else {
        rows.sort_by(|a, b| order(a, b, width));
        rows.truncate(keep.unwrap_or(usize::MAX));
    }
    Ok((rows, width))
}

/// What one aggregate of one group keeps for DISTINCT and ORDER BY.
#[derive(Default)]
struct Kept {
    /// The arguments that have come, for DISTINCT.
    seen: KeyTable,
    /// Arguments and order keys of one row after the other, which are added at the end.
    values: Vec<Value>,
}

/// The groups in the order of their first rows. What belongs to them lies one after the other.
struct Groups {
    numbers: KeyTable,
    keys: Vec<Value>,
    sets: Vec<usize>,
    calls: Vec<State>,
    /// The same places as in `calls`, but empty if no aggregate of the query needs it.
    kept: Vec<Option<Box<Kept>>>,
}

impl Groups {
    fn add(&mut self, plan: &AggregatePlan, keys: impl Iterator<Item = Value>, set: usize) {
        self.keys.extend(keys);
        self.sets.push(set);
        self.calls.extend(plan.calls.iter().map(|c| State::new(c.kind)));
        let keeps = |c: &AggregateCall| c.distinct || !c.order.is_empty();
        if plan.calls.iter().any(keeps) {
            self.kept.extend(plan.calls.iter().map(|c| keeps(c).then(Box::default)));
        }
    }

    /// Adds the groups of later rows, so that the result is the same as if all had come here.
    fn merge(&mut self, plan: &AggregatePlan, definitions: &[Call], later: Groups) -> Result<()> {
        let mut keys = later.keys.into_iter();
        let mut states = later.calls.into_iter();
        let mut later_kept = later.kept.into_iter();
        let count = plan.calls.len();
        for (i, set) in later.sets.into_iter().enumerate() {
            let (number, is_new) = self.numbers.add(later.numbers.key(i));
            if is_new {
                self.keys.extend(keys.by_ref().take(plan.keys.len()));
                self.sets.push(set);
                self.calls.extend(states.by_ref().take(count));
                self.kept.extend(later_kept.by_ref().take(count));
                continue;
            }
            keys.by_ref().take(plan.keys.len()).for_each(drop);
            for (at, (call, definition)) in (number * count..).zip(plan.calls.iter().zip(definitions)) {
                let (state, more) = (states.next(), later_kept.next().flatten());
                let (Some(Some(kept)), Some(more)) = (self.kept.get_mut(at), more) else {
                    self.calls[at].merge(definition, state.unwrap_or(State::Empty))?;
                    continue;
                };
                if !call.distinct {
                    kept.values.extend(more.values);
                    continue;
                }
                let mut values = more.values.into_iter();
                let width = call.args.len() + call.order.len();
                for i in 0..more.seen.len() {
                    let row = values.by_ref().take(width);
                    if kept.seen.insert(more.seen.key(i)) { kept.values.extend(row) } else { row.for_each(drop) }
                }
            }
        }
        Ok(())
    }
}

fn run_aggregate(plan: &AggregatePlan, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    let definitions: Vec<Call> = plan.calls.iter().map(|c| Call { kind: c.kind, args: &c.types, ret: &c.ret, names: env }).collect();
    let can_merge = plan.calls.iter().all(|c| c.distinct || !c.order.is_empty() || c.kind.can_merge());
    let parts = if can_merge { in_parts(&plan.input, parent, env, |env| find_groups(plan, parent, env, true))? } else { None };
    let groups = match parts {
        Some(parts) => {
            let mut parts = parts.into_iter();
            let mut groups = parts.next().ok_or_else(|| DovetailError::sql("XX000", "internal error: no parts"))?;
            for part in parts {
                check_query_canceled()?;
                groups.merge(plan, &definitions, part)?;
            }
            groups
        }
        None => find_groups(plan, parent, env, false)?,
    };
    drop(groups.numbers);
    memory::taken(std::mem::size_of_val(&groups.keys[..]) + std::mem::size_of_val(&groups.calls[..]));
    let (mut keys, mut states, mut kept) = (groups.keys.into_iter(), groups.calls.into_iter(), groups.kept.into_iter());
    for set in groups.sets {
        let mut row = Row::with_capacity(plan.keys.len() + plan.calls.len() + 1);
        row.extend(keys.by_ref().take(plan.keys.len()));
        for ((call, definition), mut state) in plan.calls.iter().zip(&definitions).zip(states.by_ref().take(plan.calls.len())) {
            let count = call.args.len();
            let values = kept.next().flatten().map_or(vec![], |kept| kept.values);
            if !values.is_empty() {
                let mut rows: Vec<&[Value]> = values.chunks_exact(count + call.order.len()).collect();
                if !call.order.is_empty() {
                    rows.sort_by(|a, b| {
                        let mut orders = call.order.iter().zip(a[count..].iter().zip(&b[count..])).map(|(k, (a, b))| compare_by(k, a, b));
                        orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
                    });
                }
                for args in rows {
                    state.add(definition, &args[..count])?;
                }
            }
            row.push(state.result(definition)?);
        }
        row.push(Value::Int64(set as i64));
        if !hand_on(sink, &mut row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// With `is_part`, the groups can be merged with those of other rows.
fn find_groups(plan: &AggregatePlan, parent: Option<&Scope>, env: &Env, is_part: bool) -> Result<Groups> {
    let definitions: Vec<Call> = plan.calls.iter().map(|c| Call { kind: c.kind, args: &c.types, ret: &c.ret, names: env }).collect();
    let mut groups = Groups { numbers: KeyTable::default(), keys: vec![], sets: vec![], calls: vec![], kept: vec![] };
    // Without keys there is a group even if there are no rows.
    for (set, _) in plan.sets.iter().enumerate().filter(|(_, keys)| !keys.contains(&true)) {
        let keys = vec![Value::Null; plan.keys.len()];
        groups.numbers.add(&group_key(&keys, set));
        groups.add(plan, keys.into_iter(), set);
    }
    let mut args: Vec<Option<Row>> = vec![];
    // Most queries have one grouping set and need no copies of the arguments.
    let is_simple = plan.sets.len() == 1 && !plan.sets[0].contains(&false) && plan.calls.iter().all(|c| c.order.is_empty());
    let mut key = vec![];
    run(&plan.input, parent, env, false, &mut |row| {
        let scope = Scope::new(row, parent);
        if is_simple {
            let number = match &plan.keys[..] {
                [] => 0,
                [e] => {
                    let value = e.eval(&scope, env)?;
                    key.clear();
                    push_key(&value, &mut key);
                    let (number, is_new) = groups.numbers.add(&key);
                    if is_new {
                        groups.add(plan, std::iter::once(value.into_owned()), 0);
                    }
                    number
                }
                keys => {
                    let values = keys.iter().map(|e| e.eval(&scope, env)).collect::<Result<Vec<Cow<Value>>>>()?;
                    key.clear();
                    values.iter().for_each(|v| push_key(v, &mut key));
                    let (number, is_new) = groups.numbers.add(&key);
                    if is_new {
                        groups.add(plan, values.into_iter().map(Cow::into_owned), 0);
                    }
                    number
                }
            };
            let first = number * plan.calls.len();
            for (i, ((call, definition), state)) in plan.calls.iter().zip(&definitions).zip(&mut groups.calls[first..]).enumerate() {
                if let Some(filter) = &call.filter {
                    if filter.test(&scope, env)? != Some(true) {
                        continue;
                    }
                }
                if let Some(Some(kept)) = groups.kept.get_mut(first + i) {
                    let values = call.args.iter().map(|e| e.eval(&scope, env)).collect::<Result<Vec<Cow<Value>>>>()?;
                    key.clear();
                    values.iter().for_each(|v| push_key(v, &mut key));
                    if !kept.seen.insert(&key) {
                        continue;
                    }
                    let values = values.into_iter().map(Cow::into_owned);
                    if is_part {
                        kept.values.extend(values);
                    } else {
                        state.add(definition, &values.collect::<Row>())?;
                    }
                    continue;
                }
                match &call.args[..] {
                    [] => state.add_row(definition)?,
                    [e] => state.add_value(definition, &*e.eval(&scope, env)?)?,
                    all => {
                        let values = all.iter().map(|e| eval_owned(e, &scope, env)).collect::<Result<Row>>()?;
                        state.add(definition, &values)?;
                    }
                }
            }
            return Ok(true);
        }
        args.clear();
        for call in &plan.calls {
            let included = match &call.filter {
                Some(filter) => filter.test(&scope, env)? == Some(true),
                None => true,
            };
            args.push(match included {
                true => {
                    let all = call.args.iter().chain(call.order.iter().map(|k| &k.expr));
                    Some(all.map(|e| eval_owned(e, &scope, env)).collect::<Result<Row>>()?)
                }
                false => None,
            });
        }
        let keys = plan.keys.iter().map(|e| eval_owned(e, &scope, env)).collect::<Result<Row>>()?;
        for (set, included) in plan.sets.iter().enumerate() {
            let part = |(key, included): (&Value, &bool)| if *included { key.clone() } else { Value::Null };
            let keys: Row = keys.iter().zip(included).map(part).collect();
            let (number, is_new) = groups.numbers.add(&group_key(&keys, set));
            if is_new {
                groups.add(plan, keys.into_iter(), set);
            }
            for (at, ((call, definition), args)) in (number * plan.calls.len()..).zip(plan.calls.iter().zip(&definitions).zip(&args)) {
                let Some(args) = args else { continue };
                if let Some(Some(kept)) = groups.kept.get_mut(at) {
                    if call.distinct && !kept.seen.insert(key_in(&args[..call.args.len()], &mut key)) {
                        continue;
                    }
                    if is_part || !call.order.is_empty() {
                        kept.values.extend(args.iter().cloned());
                        continue;
                    }
                }
                groups.calls[at].add(definition, args)?;
            }
        }
        Ok(true)
    })?;
    Ok(groups)
}

fn group_key(keys: &[Value], set: usize) -> Vec<u8> {
    let mut key = row_key(keys);
    key.push(set as u8);
    key.push((set >> 8) as u8);
    key
}

#[allow(clippy::too_many_arguments)]
fn run_set_operation(
    kind: SetKind,
    all: bool,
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
            if !run(part, parent, env, takes, &mut |row| if all || seen.insert(key_in(row, &mut key)) { hand_on(sink, row) } else { Ok(true) })? {
                return Ok(false);
            }
        }
        return Ok(true);
    }
    let (mut keys, mut counts, mut key): (_, Vec<usize>, _) = (KeyTable::default(), vec![], vec![]);
    run(right, parent, env, false, &mut |row| {
        match keys.add(key_in(row, &mut key)) {
            (_, true) => counts.push(1),
            (number, false) => counts[number] += 1,
        }
        Ok(true)
    })?;
    run(left, parent, env, takes, &mut |row| {
        let key = key_in(row, &mut key);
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
