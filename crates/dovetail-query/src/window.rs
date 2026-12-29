//! Window functions. The rows come sorted, from memory or from files.

use std::cmp::Ordering;
use std::ops::Range;

use dovetail_common::{check_query_canceled, memory, DovetailError, Result, Value};
use dovetail_sql::{FrameExclude, FrameUnits};

use crate::eval::{eval_owned, Emit, Env, Scope};
use crate::exec::{compare_by, hand_on};
use crate::func::aggregate::{Call, State, WindowFunction};
use crate::plan::*;
use crate::sort::{sorted, Order, Sorted, Sorter};
use crate::store::size_of_row;

/// The rows of one partition, as positions in the sorted rows.
struct Partition<'a> {
    rows: Range<usize>,
    window: &'a Window,
    /// The values of the order keys for every row of the query.
    orders: Orders<'a>,
    /// For every row of the partition the rows that are equal to it by the order.
    peers: Vec<Range<usize>>,
    /// The number of its group of peers.
    groups: Vec<usize>,
    /// Where each group starts, and the end of the last one.
    group_starts: Vec<usize>,
    /// The distances in the frame.
    offsets: [Option<i64>; 2],
    /// For frames by distance, the values where the frame starts and ends for every row.
    limits: [&'a [Value]; 2],
}

/// The values of the order keys of the rows, one row after the other.
#[derive(Clone, Copy)]
struct Orders<'a> {
    keys: &'a [Value],
    width: usize,
}

impl<'a> Orders<'a> {
    fn get(&self, i: usize) -> &'a [Value] {
        &self.keys[i * self.width..(i + 1) * self.width]
    }
}

/// So many rows are looked at together if their partitions are smaller.
const CHUNK: usize = 1024;

/// Sorts the rows for one window after the other, adds a column for every call, and gives them in the
/// order of the last one.
pub(crate) fn run_window(input: &Plan, windows: &[Window], calls: &[WindowCall], parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    let keys_of = |window: &Window| -> Vec<SortKey> {
        let partition = window.partition.iter().map(|e| SortKey { expr: e.clone(), descending: false, nulls_first: false });
        partition.chain(window.order.iter().cloned()).collect()
    };
    let Some((first, others)) = windows.split_first() else { return Err(DovetailError::sql("XX000", "a window is missing")) };
    let mut keys = keys_of(first);
    let (mut rows, width) = sorted(input, &keys, calls.len(), None, parent, env)?;
    let columns = width.saturating_sub(calls.len());
    for (number, window) in others.iter().enumerate() {
        let next_keys = keys_of(window);
        let (order, mut sorter) = (Order::new(&next_keys, width), Sorter::new(None));
        let part = Part { window: &windows[number], number, calls, order: &Order::new(&keys, width), columns, parent, env };
        part.run(rows, &mut |row| {
            sorter.push(&order, row, parent, env)?;
            Ok(true)
        })?;
        rows = sorter.finish(&order);
        keys = next_keys;
    }
    let number = windows.len() - 1;
    Part { window: &windows[number], number, calls, order: &Order::new(&keys, width), columns, parent, env }.run(rows, sink)
}

/// One window of a query.
struct Part<'a> {
    window: &'a Window,
    number: usize,
    /// The calls for all windows.
    calls: &'a [WindowCall],
    order: &'a Order<'a>,
    /// How many columns stand in front of the results.
    columns: usize,
    parent: Option<&'a Scope<'a>>,
    env: &'a Env<'a>,
}

/// What a call has found so far in a partition whose rows come one by one.
enum Running<'a> {
    Function(WindowFunction),
    Aggregate(State, Call<'a>),
}

impl<'a> Part<'a> {
    /// The calls for this window with the slots of their results.
    fn mine(&self) -> impl Iterator<Item = (usize, &'a WindowCall)> + 'a {
        let (number, columns) = (self.number, self.columns);
        self.calls.iter().enumerate().filter(move |(_, c)| c.window == number).map(move |(i, c)| (columns + i, c))
    }

    fn run(&self, rows: Sorted, sink: Emit) -> Result<bool> {
        let frame = &self.window.frame;
        let is_growing =
            matches!((&frame.start, &frame.end), (Bound::UnboundedPreceding, Bound::CurrentRow)) && frame.exclude == FrameExclude::Nothing;
        let is_running = self.mine().all(|(_, call)| match call.kind {
            WindowKind::Function(function) => matches!(function, WindowFunction::RowNumber | WindowFunction::Rank | WindowFunction::DenseRank),
            WindowKind::Aggregate(_) => is_growing,
        });
        if is_running { self.run_rows(rows, sink) } else { self.run_partitions(rows, sink) }
    }

    fn give(&self, rows: &mut Vec<Row>, sink: Emit) -> Result<bool> {
        for mut row in rows.drain(..) {
            row.truncate(self.columns + self.calls.len());
            if !hand_on(sink, &mut row)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Keeps only the rows that are equal by the order.
    fn run_rows(&self, rows: Sorted, sink: Emit) -> Result<bool> {
        let partition = 0..self.window.partition.len();
        let all = 0..partition.end + self.window.order.len();
        let start = || -> Vec<(usize, &WindowCall, Running)> {
            let running = |call: &'a WindowCall| match call.kind {
                WindowKind::Function(function) => Running::Function(function),
                WindowKind::Aggregate(kind) => Running::Aggregate(State::new(kind), Call { kind, args: &call.types, ret: &call.ret, names: self.env }),
            };
            self.mine().map(|(slot, call)| (slot, call, running(call))).collect()
        };
        let mut calls = start();
        let (mut peers, mut count, mut groups): (Vec<Row>, i64, i64) = (vec![], 0, 0);
        let by_rows = self.window.frame.units == FrameUnits::Rows;
        // Only functions that need all equal rows have to wait for them.
        let waits = !by_rows && calls.iter().any(|(_, _, r)| matches!(r, Running::Aggregate(..)));
        let mut rank = 1;
        // A row of the last group of equal ones, in memory that is used again.
        let (mut last, mut has_last) = (Row::new(), false);
        let finish = |peers: &mut Vec<Row>, calls: &mut Vec<(usize, &WindowCall, Running)>| -> Result<()> {
            for (slot, _, running) in calls.iter() {
                let Running::Aggregate(state, definition) = running else { continue };
                let value = state.result(definition)?;
                peers.iter_mut().for_each(|row| row[*slot] = value.clone());
            }
            Ok(())
        };
        let mut is_open = true;
        rows.each(self.order, &mut |row| {
            check_query_canceled()?;
            let before = if waits { peers.last() } else { has_last.then_some(&last) };
            let (is_new, is_first) = match before {
                None => (true, true),
                Some(before) => {
                    let is_first = self.order.compare_part(partition.clone(), before, row).is_ne();
                    (is_first || self.order.compare_part(all.clone(), before, row).is_ne(), is_first)
                }
            };
            if is_new && waits && !peers.is_empty() {
                finish(&mut peers, &mut calls)?;
                is_open = self.give(&mut peers, sink)?;
                if !is_open {
                    return Ok(false);
                }
            }
            if is_first {
                calls = start();
                (count, groups) = (0, 0);
            }
            count += 1;
            if is_new {
                groups += 1;
                rank = count;
            }
            for (slot, call, running) in &mut calls {
                match running {
                    Running::Function(WindowFunction::RowNumber) => row[*slot] = Value::Int64(count),
                    Running::Function(WindowFunction::Rank) => row[*slot] = Value::Int64(rank),
                    Running::Function(_) => row[*slot] = Value::Int64(groups),
                    Running::Aggregate(state, definition) => {
                        let scope = Scope::new(row, self.parent);
                        let is_included = match &call.filter {
                            Some(filter) => filter.test(&scope, self.env)? == Some(true),
                            None => true,
                        };
                        if is_included {
                            let args = call.args.iter().map(|e| eval_owned(e, &scope, self.env)).collect::<Result<Row>>()?;
                            state.add(definition, &args)?;
                        }
                        if by_rows {
                            row[*slot] = state.result(definition)?;
                        }
                    }
                }
            }
            if waits {
                peers.push(std::mem::take(row));
                return Ok(true);
            }
            if is_new {
                last.clone_from(row);
                has_last = true;
            }
            row.truncate(self.columns + self.calls.len());
            is_open = hand_on(sink, row)?;
            Ok(is_open)
        })?;
        if is_open && !peers.is_empty() {
            finish(&mut peers, &mut calls)?;
            is_open = self.give(&mut peers, sink)?;
        }
        Ok(is_open)
    }

    /// Keeps the rows of a partition, or of several small ones.
    fn run_partitions(&self, rows: Sorted, sink: Emit) -> Result<bool> {
        let partition = 0..self.window.partition.len();
        let mut kept: Vec<Row> = vec![];
        let mut is_open = true;
        rows.each(self.order, &mut |row| {
            let is_full = kept.len() >= CHUNK && self.order.compare_part(partition.clone(), &kept[kept.len() - 1], row).is_ne();
            if is_full {
                self.look_at(&mut kept)?;
                is_open = self.give(&mut kept, sink)?;
            }
            kept.push(std::mem::take(row));
            Ok(is_open)
        })?;
        if !is_open {
            return Ok(false);
        }
        self.look_at(&mut kept)?;
        memory::taken(kept.iter().map(size_of_row).sum());
        self.give(&mut kept, sink)
    }

    /// Finds the results for the rows of whole partitions.
    fn look_at(&self, rows: &mut [Row]) -> Result<()> {
        let Part { window, order, parent, env, .. } = *self;
        let eval_all = |rows: &[Row], exprs: &mut dyn Iterator<Item = &Expr>| -> Result<Vec<Row>> {
            let exprs: Vec<&Expr> = exprs.collect();
            rows.iter().map(|row| exprs.iter().map(|e| eval_owned(e, &Scope::new(row, parent), env)).collect()).collect()
        };
        let partition = window.partition.len();
        let mut keys = Vec::with_capacity(rows.len() * window.order.len());
        for row in rows.iter() {
            keys.extend(order.values(row).skip(partition).cloned());
        }
        let orders = Orders { keys: &keys, width: window.order.len() };
        let compare_orders = |a: &[Value], b: &[Value]| {
            let mut orders = window.order.iter().zip(a.iter().zip(b)).map(|(k, (a, b))| compare_by(k, a, b));
            orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
        };
        let is_start = |i: usize| i == 0 || order.compare_part(0..partition, &rows[i - 1], &rows[i]).is_ne();
        let starts: Vec<usize> = (0..rows.len()).filter(|i| is_start(*i)).chain([rows.len()]).collect();

        let mut offsets = [None, None];
        if let Some(first) = rows.first() {
            for (offset, bound) in offsets.iter_mut().zip([&window.frame.start, &window.frame.end]) {
                let (Bound::Preceding(e) | Bound::Following(e)) = bound else { continue };
                *offset = check_offset(eval_owned(e, &Scope::new(first, parent), env)?, window.frame.units)?;
            }
        }
        let mut limits = [vec![], vec![]];
        for (values, limit) in limits.iter_mut().zip(&window.limits) {
            let Some(limit) = limit else { continue };
            *values = rows.iter().map(|row| eval_owned(limit, &Scope::new(row, parent), env)).collect::<Result<_>>()?;
        }
        let mut args = vec![];
        for (_, call) in self.mine() {
            let mut included = vec![true; if call.filter.is_some() { rows.len() } else { 0 }];
            if let Some(filter) = &call.filter {
                for (included, row) in included.iter_mut().zip(rows.iter()) {
                    *included = filter.test(&Scope::new(row, parent), env)? == Some(true);
                }
            }
            args.push((eval_all(rows, &mut call.args.iter())?, included));
        }
        for bounds in starts.windows(2) {
            check_query_canceled()?;
            let range = bounds[0]..bounds[1];
            let (mut peers, mut groups, mut group_starts) = (vec![], vec![], vec![]);
            let mut at = range.start;
            while at < range.end {
                let mut end = at + 1;
                while end < range.end && compare_orders(orders.get(at), orders.get(end)).is_eq() {
                    end += 1;
                }
                peers.extend(std::iter::repeat_n(at..end, end - at));
                groups.extend(std::iter::repeat_n(group_starts.len(), end - at));
                group_starts.push(at);
                at = end;
            }
            group_starts.push(range.end);
            let partition =
                Partition { rows: range, window, orders, peers, groups, group_starts, offsets, limits: [&limits[0], &limits[1]] };
            for ((slot, call), (args, included)) in self.mine().zip(&args) {
                let results = match call.kind {
                    WindowKind::Function(function) => partition.function(function, args)?,
                    WindowKind::Aggregate(kind) => {
                        let definition = Call { kind, args: &call.types, ret: &call.ret, names: env };
                        partition.aggregate(&definition, args, included)?
                    }
                };
                for (row, value) in rows[partition.rows.clone()].iter_mut().zip(results) {
                    row[slot] = value;
                }
            }
        }
        Ok(())
    }
}

fn check_offset(value: Value, units: FrameUnits) -> Result<Option<i64>> {
    let negative = match &value {
        Value::Null => return Err(DovetailError::sql("22004", "frame starting or ending offset must not be null")),
        Value::Int64(n) => *n < 0,
        Value::Float64(n) => *n < 0.0 || n.is_nan(),
        Value::Decimal(d) => d.is_negative() || d.is_nan(),
        Value::Interval(i) => i.total_micros() < 0,
        _ => false,
    };
    if negative {
        return Err(match units {
            FrameUnits::Range => DovetailError::sql("22013", "invalid preceding or following size in window function"),
            _ => DovetailError::sql("22013", "frame starting or ending offset must not be negative"),
        });
    }
    Ok(if let Value::Int64(n) = value { Some(n) } else { None })
}

impl Partition<'_> {
    /// The rows of the frame for one row, before anything is excluded.
    fn frame(&self, i: usize) -> Range<usize> {
        let start = self.edge(&self.window.frame.start, i, 0);
        let end = self.edge(&self.window.frame.end, i, 1);
        start..end.max(start)
    }

    /// Where the frame starts (`side` 0) or ends (1).
    fn edge(&self, bound: &Bound, i: usize, side: usize) -> usize {
        let at = i - self.rows.start;
        let forward = match bound {
            Bound::UnboundedPreceding => return self.rows.start,
            Bound::UnboundedFollowing => return self.rows.end,
            Bound::CurrentRow if self.window.frame.units == FrameUnits::Rows => return i + side,
            Bound::CurrentRow => return if side == 0 { self.peers[at].start } else { self.peers[at].end },
            Bound::Preceding(_) => false,
            Bound::Following(_) => true,
        };
        let offset = self.offsets[side].unwrap_or(0);
        let move_by = |from: usize| if forward { from as i64 as i128 + offset as i128 } else { from as i128 - offset as i128 };
        match self.window.frame.units {
            FrameUnits::Rows => (move_by(i) + side as i128).clamp(self.rows.start as i128, self.rows.end as i128) as usize,
            FrameUnits::Groups => {
                let last = self.group_starts.len() as i128 - 1;
                let group = (move_by(self.groups[at]) + side as i128).clamp(0, last);
                self.group_starts[group as usize]
            }
            FrameUnits::Range => {
                let (key, limit) = (&self.window.order[0], &self.limits[side][i]);
                let is_before = |j: usize| {
                    let order = compare_by(key, &self.orders.get(j)[0], limit);
                    if side == 0 { order.is_lt() } else { order.is_le() }
                };
                let (mut low, mut high) = (self.rows.start, self.rows.end);
                while low < high {
                    let middle = low + (high - low) / 2;
                    if is_before(middle) { low = middle + 1 } else { high = middle }
                }
                low
            }
        }
    }

    fn excludes(&self, i: usize, j: usize) -> bool {
        let is_peer = || self.peers[i - self.rows.start].contains(&j);
        match self.window.frame.exclude {
            FrameExclude::Nothing => false,
            FrameExclude::CurrentRow => i == j,
            FrameExclude::Group => is_peer(),
            FrameExclude::Ties => i != j && is_peer(),
        }
    }

    fn function(&self, function: WindowFunction, args: &[Row]) -> Result<Vec<Value>> {
        use WindowFunction::*;
        let count = self.rows.len();
        let int = |row: &Row, i: usize, default: i64| match row.get(i) {
            None => Some(default),
            Some(Value::Int64(n)) => Some(*n),
            Some(_) => None,
        };
        let mut results = Vec::with_capacity(count);
        for (at, i) in self.rows.clone().enumerate() {
            let rank = self.peers[at].start - self.rows.start;
            results.push(match function {
                RowNumber => Value::Int64(at as i64 + 1),
                Rank => Value::Int64(rank as i64 + 1),
                DenseRank => Value::Int64(self.groups[at] as i64 + 1),
                PercentRank => Value::Float64(if count > 1 { rank as f64 / (count - 1) as f64 } else { 0.0 }),
                CumeDist => Value::Float64((self.peers[at].end - self.rows.start) as f64 / count as f64),
                Ntile => {
                    // The number of buckets is that of the first row.
                    match int(&args[self.rows.start], 0, 1) {
                        None => Value::Null,
                        Some(n) if n <= 0 => return Err(DovetailError::sql("22014", "argument of ntile must be greater than zero")),
                        Some(n) => {
                            let (size, larger) = (count / n as usize, count % n as usize);
                            let bucket = if at < larger * (size + 1) { at / (size + 1) } else { larger + (at - larger * (size + 1)) / size };
                            Value::Int64(bucket as i64 + 1)
                        }
                    }
                }
                Lag | Lead => match int(&args[i], 1, 1) {
                    None => Value::Null,
                    Some(n) => {
                        let target = if function == Lag { i as i128 - n as i128 } else { i as i128 + n as i128 };
                        match (self.rows.start as i128..self.rows.end as i128).contains(&target) {
                            true => args[target as usize][0].clone(),
                            false => args[i].get(2).cloned().unwrap_or(Value::Null),
                        }
                    }
                },
                FirstValue | LastValue | NthValue => {
                    let mut frame = self.frame(i).filter(|j| !self.excludes(i, *j));
                    let found = match function {
                        FirstValue => frame.next(),
                        LastValue => frame.last(),
                        _ => match int(&args[i], 1, 1) {
                            None => None,
                            Some(n) if n <= 0 => return Err(DovetailError::sql("22016", "argument of nth_value must be greater than zero")),
                            Some(n) => frame.nth(n as usize - 1),
                        },
                    };
                    found.map_or(Value::Null, |j| args[j][0].clone())
                }
            });
        }
        Ok(results)
    }

    /// The rows are added one by one as long as the frame only grows at its end.
    fn aggregate(&self, call: &Call, args: &[Row], included: &[bool]) -> Result<Vec<Value>> {
        let mut results: Vec<Value> = Vec::with_capacity(self.rows.len());
        let excluding = self.window.frame.exclude != FrameExclude::Nothing;
        let mut state = State::new(call.kind);
        let mut covered: Option<Range<usize>> = None;
        for i in self.rows.clone() {
            let frame = self.frame(i);
            if !excluding && covered.as_ref() == Some(&frame) {
                results.push(results[results.len() - 1].clone());
                continue;
            }
            let next = match &covered {
                Some(done) if !excluding && done.start == frame.start && done.end <= frame.end => done.end,
                _ => {
                    check_query_canceled()?;
                    state = State::new(call.kind);
                    frame.start
                }
            };
            for j in next..frame.end {
                if (included.is_empty() || included[j]) && !self.excludes(i, j) {
                    state.add(call, &args[j])?;
                }
            }
            results.push(state.result(call)?);
            covered = Some(frame);
        }
        Ok(results)
    }
}
