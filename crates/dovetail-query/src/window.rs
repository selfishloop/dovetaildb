//! Window functions.

use std::cmp::Ordering;
use std::ops::Range;

use dovetail_common::{check_query_canceled, DovetailError, Result, Value};
use dovetail_sql::{FrameExclude, FrameUnits};

use crate::eval::{eval_owned, Env, Scope};
use crate::exec::compare_by;
use crate::func::aggregate::{Call, State, WindowFunction};
use crate::plan::*;
use crate::value::{compare_nullable, sort_hints, sorted_positions};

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

/// The values of the order keys of the sorted rows.
#[derive(Clone, Copy)]
struct Orders<'a> {
    /// Those for the partition and the order of one row after the other, before they were sorted.
    keys: &'a [Value],
    partition: usize,
    width: usize,
    sorted: &'a [usize],
}

impl<'a> Orders<'a> {
    fn get(&self, i: usize) -> &'a [Value] {
        let start = self.sorted[i] * self.width;
        &self.keys[start + self.partition..start + self.width]
    }
}

/// Sorts the rows for each window and adds a column for every call.
pub(crate) fn run_window(rows: &mut Vec<Row>, windows: &[Window], calls: &[WindowCall], parent: Option<&Scope>, env: &Env) -> Result<()> {
    let width = rows.first().map_or(0, Vec::len);
    rows.iter_mut().for_each(|r| r.resize(width + calls.len(), Value::Null));
    for (number, window) in windows.iter().enumerate() {
        let eval_all = |rows: &[Row], exprs: &mut dyn Iterator<Item = &Expr>| -> Result<Vec<Row>> {
            let exprs: Vec<&Expr> = exprs.collect();
            rows.iter().map(|row| exprs.iter().map(|e| eval_owned(e, &Scope::new(row, parent), env)).collect()).collect()
        };
        let partition = window.partition.len();
        let width_of_keys = partition + window.order.len();
        let mut keys = Vec::with_capacity(rows.len() * width_of_keys);
        for row in rows.iter() {
            for e in window.partition.iter().chain(window.order.iter().map(|k| &k.expr)) {
                keys.push(eval_owned(e, &Scope::new(row, parent), env)?);
            }
        }
        let keys_of = |i: usize| keys[i * width_of_keys..(i + 1) * width_of_keys].split_at(partition);
        let compare_partitions = |a: usize, b: usize| compare_rows(keys_of(a).0, keys_of(b).0);
        let compare_orders = |a: &[Value], b: &[Value]| {
            let mut orders = window.order.iter().zip(a.iter().zip(b)).map(|(k, (a, b))| compare_by(k, a, b));
            orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
        };
        let sorted: Vec<usize> = if width_of_keys == 0 {
            (0..rows.len()).collect()
        } else {
            let (descending, nulls_first) = if partition > 0 { (false, false) } else { (window.order[0].descending, window.order[0].nulls_first) };
            let hints = sort_hints((0..rows.len()).map(|i| &keys[i * width_of_keys]), descending, nulls_first);
            sorted_positions(hints, |a, b| compare_partitions(a, b).then_with(|| compare_orders(keys_of(a).1, keys_of(b).1)))
        };
        let starts: Vec<usize> =
            (0..rows.len()).filter(|&i| i == 0 || compare_partitions(sorted[i - 1], sorted[i]).is_ne()).chain([rows.len()]).collect();
        *rows = sorted.iter().map(|i| std::mem::take(&mut rows[*i])).collect();
        let orders = Orders { keys: &keys, partition, width: width_of_keys, sorted: &sorted };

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
        let mine = || calls.iter().enumerate().filter(|(_, c)| c.window == number);
        let mut args = vec![];
        for (_, call) in mine() {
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
            for ((column, call), (args, included)) in mine().zip(&args) {
                let results = match call.kind {
                    WindowKind::Function(function) => partition.function(function, args)?,
                    WindowKind::Aggregate(kind) => {
                        let definition = Call { kind, args: &call.types, ret: &call.ret, names: env };
                        partition.aggregate(&definition, args, included)?
                    }
                };
                for (row, value) in rows[partition.rows.clone()].iter_mut().zip(results) {
                    row[width + column] = value;
                }
            }
        }
    }
    Ok(())
}

fn compare_rows(a: &[Value], b: &[Value]) -> Ordering {
    a.iter().zip(b).map(|(a, b)| compare_nullable(a, b)).find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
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
