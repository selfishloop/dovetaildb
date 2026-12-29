//! Sorting of more rows than fit in memory.

use std::cell::RefCell;
use std::cmp::Ordering;

use dovetail_common::{check_query_canceled, memory, DovetailError, Result, Value};

use crate::eval::{eval_owned, Emit, Env, Scope};
use crate::exec::compare_by;
use crate::plan::*;
use crate::store::{size_of_values, Place, RowStore};
use crate::value::{sort_hints, sorted_positions};

/// More files than this are merged into one.
const MOST_FILES: usize = 64;

/// Which rows come first.
pub(crate) struct Order<'p> {
    keys: &'p [SortKey],
    /// Where the values of the keys are in a row. Those that are not columns stand behind the columns.
    places: Vec<usize>,
    /// The number of columns.
    width: usize,
}

impl<'p> Order<'p> {
    pub fn new(keys: &'p [SortKey], width: usize) -> Order<'p> {
        let mut next = width;
        let place = |key: &SortKey| match key.expr {
            Expr::Column(i) => i,
            _ => {
                next += 1;
                next - 1
            }
        };
        let places = keys.iter().map(place).collect();
        Order { keys, places, width }
    }

    /// Adds the keys that are not columns.
    fn extend(&self, row: &mut Row, parent: Option<&Scope>, env: &Env) -> Result<()> {
        for key in self.keys.iter().filter(|k| !matches!(k.expr, Expr::Column(_))) {
            let value = eval_owned(&key.expr, &Scope::new(&row[..self.width], parent), env)?;
            row.push(value);
        }
        Ok(())
    }

    /// The values of the keys of a row.
    pub fn values<'r>(&'r self, row: &'r [Value]) -> impl Iterator<Item = &'r Value> + 'r {
        self.places.iter().map(|&at| &row[at])
    }

    /// Compares two rows by some of the keys.
    pub fn compare_part(&self, part: std::ops::Range<usize>, a: &[Value], b: &[Value]) -> Ordering {
        let mut orders = self.keys[part.clone()].iter().zip(&self.places[part]).map(|(key, &at)| compare_by(key, &a[at], &b[at]));
        orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
    }

    fn compare(&self, a: &[Value], b: &[Value]) -> Ordering {
        let mut orders = self.keys.iter().zip(&self.places).map(|(key, &at)| compare_by(key, &a[at], &b[at]));
        orders.find(|o| o.is_ne()).unwrap_or(Ordering::Equal)
    }

    /// The numbers of the rows in order. Equal rows stay in theirs.
    fn sort(&self, rows: &Rows) -> Vec<usize> {
        if rows.count <= 100 || self.keys.is_empty() {
            let mut sorted: Vec<usize> = (0..rows.count).collect();
            sorted.sort_by(|a, b| self.compare(rows.get(*a), rows.get(*b)));
            return sorted;
        }
        let (key, at) = (&self.keys[0], self.places[0]);
        let hints = sort_hints((0..rows.count).map(|i| &rows.get(i)[at]), key.descending, key.nulls_first);
        sorted_positions(hints, |a, b| self.compare(rows.get(a), rows.get(b)))
    }
}

/// Rows with the same number of values, all in one piece of memory.
#[derive(Default)]
struct Rows {
    values: Vec<Value>,
    width: usize,
    count: usize,
}

impl Rows {
    #[inline]
    fn get(&self, number: usize) -> &[Value] {
        &self.values[number * self.width..(number + 1) * self.width]
    }

    /// Moves the values of a row here. Returns about the memory that they take elsewhere.
    fn push(&mut self, row: &mut Row) -> Result<usize> {
        if self.count == 0 {
            self.width = row.len();
        } else if self.width != row.len() {
            return Err(DovetailError::sql("XX000", "internal error: rows of different widths"));
        }
        if self.values.capacity() - self.values.len() < row.len() {
            // Not twice as much each time, as all of it counts.
            self.values.reserve_exact(row.len().max(self.values.len() / 4).max(64));
        }
        self.count += 1;
        let elsewhere = size_of_values(row) - std::mem::size_of_val(&row[..]);
        self.values.append(row);
        Ok(elsewhere)
    }

    /// Moves the values of a row out, over those that `row` has had.
    fn take(&mut self, number: usize, row: &mut Row) {
        row.clear();
        let values = &mut self.values[number * self.width..(number + 1) * self.width];
        row.extend(values.iter_mut().map(|value| std::mem::replace(value, Value::Null)));
    }
}

/// Collects rows and sorts them, all or the first `keep` of them.
pub(crate) struct Sorter {
    rows: Rows,
    /// About the memory that their texts and the like take.
    size: usize,
    /// Rows that came earlier, each file sorted.
    files: Vec<RowStore>,
    keep: usize,
    /// With a limit, rows are cut off whenever there are twice as many as needed. Once this has
    /// happened, the last of the rest tells which new rows cannot be among the first.
    is_cut: bool,
}

impl Sorter {
    pub fn new(keep: Option<usize>) -> Sorter {
        Sorter { rows: Rows::default(), size: 0, files: vec![], keep: keep.unwrap_or(usize::MAX), is_cut: false }
    }

    /// If a row with this value of the first key cannot be among the first rows.
    #[inline]
    fn is_late(&self, order: &Order, first: &Value) -> bool {
        self.is_cut && compare_by(&order.keys[0], first, &self.rows.get(self.keep - 1)[order.places[0]]).is_gt()
    }

    pub fn push(&mut self, order: &Order, row: &mut Row, parent: Option<&Scope>, env: &Env) -> Result<()> {
        order.extend(row, parent, env)?;
        if self.keep != usize::MAX {
            if self.is_cut && order.compare(row, self.rows.get(self.keep - 1)).is_ge() {
                return Ok(());
            }
            if self.rows.count >= self.keep.saturating_mul(2).max(64) {
                let sorted = order.sort(&self.rows);
                let (mut kept, mut row) = (Rows::default(), Row::new());
                self.size = 0;
                for number in sorted.into_iter().take(self.keep) {
                    self.rows.take(number, &mut row);
                    self.size += kept.push(&mut row)?;
                }
                self.is_cut = kept.count == self.keep;
                self.rows = kept;
            }
        }
        self.size += self.rows.push(row)?;
        if self.memory() > env.memory {
            self.write(order)?;
        }
        Ok(())
    }

    fn memory(&self) -> usize {
        self.size + self.rows.values.capacity() * std::mem::size_of::<Value>()
    }

    /// Moves the rows to a file.
    #[cold]
    fn write(&mut self, order: &Order) -> Result<()> {
        check_query_canceled()?;
        let mut file = RowStore::new(0);
        for number in order.sort(&self.rows).into_iter().take(self.keep) {
            file.push(self.rows.get(number).iter())?;
        }
        file.rest()?;
        memory::taken(self.memory());
        self.rows = Rows::default();
        (self.size, self.is_cut) = (0, false);
        self.files.push(file);
        if self.files.len() >= MOST_FILES {
            let mut merged = RowStore::new(0);
            let files = std::mem::take(&mut self.files);
            Sorted { parts: files.into_iter().map(Part::File).collect(), left: self.keep }.each(order, &mut |row| {
                merged.push(row.iter())?;
                Ok(true)
            })?;
            merged.rest()?;
            self.files.push(merged);
        }
        Ok(())
    }

    pub fn finish(mut self, order: &Order) -> Sorted {
        let mut sorted = order.sort(&self.rows);
        sorted.truncate(self.keep);
        memory::taken(self.memory());
        let rows = (!sorted.is_empty()).then(|| Part::Rows(std::mem::take(&mut self.rows), sorted));
        Sorted { parts: self.files.into_iter().map(Part::File).chain(rows).collect(), left: self.keep }
    }
}

enum Part {
    File(RowStore),
    /// With the numbers of the rows in order.
    Rows(Rows, Vec<usize>),
}

/// Parts that are sorted, in the order in which their rows came.
pub(crate) struct Sorted {
    parts: Vec<Part>,
    /// How many rows are wanted.
    left: usize,
}

/// A part and its first row that has not been taken.
enum Reader {
    File(RowStore, Place, Row),
    Rows(Rows, Vec<usize>, usize),
}

impl Reader {
    fn first(&self) -> &[Value] {
        match self {
            Reader::File(_, _, row) => row,
            Reader::Rows(rows, sorted, at) => rows.get(sorted[*at]),
        }
    }

    /// Moves the first row to `out`. The result is false if it was the last one.
    fn take(&mut self, out: &mut Row) -> Result<bool> {
        match self {
            Reader::File(store, place, row) => {
                std::mem::swap(out, row);
                store.next_into(place, row)
            }
            Reader::Rows(rows, sorted, at) => {
                rows.take(sorted[*at], out);
                *at += 1;
                Ok(*at < sorted.len())
            }
        }
    }
}

impl Sorted {
    /// Rows of `later` that are equal to own ones come after them.
    pub fn append(&mut self, later: Sorted) {
        self.parts.extend(later.parts);
    }

    /// Gives all rows with their keys in order. The result is false if `emit` wants no more.
    pub fn each(self, order: &Order, emit: Emit) -> Result<bool> {
        let mut left = self.left;
        if left == 0 {
            return Ok(true);
        }
        let mut readers = vec![];
        for part in self.parts {
            match part {
                Part::File(store) => {
                    let (mut place, mut row) = (Place::default(), Row::new());
                    if store.next_into(&mut place, &mut row)? {
                        readers.push(Reader::File(store, place, row));
                    }
                }
                Part::Rows(rows, sorted) => readers.push(Reader::Rows(rows, sorted, 0)),
            }
        }
        // A heap of the parts by their first rows.
        let mut heap: Vec<usize> = (0..readers.len()).collect();
        let is_before = |readers: &[Reader], a: usize, b: usize| order.compare(readers[a].first(), readers[b].first()).then(a.cmp(&b)).is_lt();
        let sink = |heap: &mut [usize], readers: &[Reader], mut at: usize| loop {
            let mut child = 2 * at + 1;
            if child + 1 < heap.len() && is_before(readers, heap[child + 1], heap[child]) {
                child += 1;
            }
            if child >= heap.len() || !is_before(readers, heap[child], heap[at]) {
                return;
            }
            heap.swap(at, child);
            at = child;
        };
        for at in (0..heap.len() / 2).rev() {
            sink(&mut heap, &readers, at);
        }
        let mut row = Row::new();
        while let Some(&first) = heap.first() {
            if !readers[first].take(&mut row)? {
                heap.swap_remove(0);
            }
            sink(&mut heap, &readers, 0);
            if !emit(&mut row)? {
                return Ok(false);
            }
            left -= 1;
            if left == 0 {
                break;
            }
        }
        Ok(true)
    }
}

/// Runs `input` and gives its rows in order, all or the first `keep` of them.
pub(crate) fn run_sort(input: &Plan, keys: &[SortKey], keep: Option<usize>, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    if keep == Some(0) {
        return Ok(true);
    }
    let (sorted, width) = sorted(input, keys, 0, keep, parent, env)?;
    sorted.each(&Order::new(keys, width), &mut |row| {
        row.truncate(width);
        crate::exec::hand_on(sink, row)
    })
}

/// What a plan reads if it only picks columns, and these columns.
pub(crate) fn chosen_columns(plan: &Plan) -> Option<(&Plan, Vec<usize>)> {
    let Plan::Project { input, exprs } = plan else { return None };
    let column = |e: &Expr| if let Expr::Column(at) = e { Some(*at) } else { None };
    Some((input, exprs.iter().map(column).collect::<Option<Vec<usize>>>()?))
}

/// The table that a plan reads if its filter runs subqueries. They need not run for rows that come too late.
fn costly_scan(plan: &Plan) -> Option<(&Scan, usize)> {
    let Plan::Source { source, width } = plan else { return None };
    let Source::Scan(scan) = &**source else { return None };
    scan.filter.as_ref().is_some_and(|f| f.has_subquery() && !f.is_volatile()).then_some((scan, *width))
}

/// The rows of `input` in order, each with `room` NULLs behind its columns, and the number of columns
/// with these.
pub(crate) fn sorted(input: &Plan, keys: &[SortKey], room: usize, keep: Option<usize>, parent: Option<&Scope>, env: &Env) -> Result<(Sorted, usize)> {
    if let (Some(count), Some(by_index)) = (keep, crate::by_index::index_for(input, keys)) {
        let (mut order, mut sorter) = (Order::new(keys, 0), Sorter::new(keep));
        let is_enough = by_index.feed(&keys[0], count, parent, env, &mut |row| {
            row.resize(row.len() + room, Value::Null);
            if order.width != row.len() {
                order = Order::new(keys, row.len());
            }
            sorter.push(&order, row, parent, env)?;
            Ok(true)
        })?;
        if is_enough {
            check_query_canceled()?;
            return Ok((sorter.finish(&order), order.width));
        }
    }
    // The width of the rows is known with the first of them.
    let sort_part = |env: &Env| -> Result<(Sorted, usize)> {
        let (mut order, mut sorter) = (Order::new(keys, 0), Sorter::new(keep));
        // A row that comes too late in the order need not be copied.
        let chosen = if keep.is_some() && !keys.is_empty() { chosen_columns(input) } else { None };
        if let Some((input, columns)) = &chosen {
            order = Order::new(keys, columns.len() + room);
            let mut out = Row::new();
            let mut first = keys[0].expr.clone();
            if let (Some((scan, width)), true) = (costly_scan(input), first.is_pure()) {
                first.replace(&mut |e, _| if let Expr::Column(i) = e { Some(Expr::Column(columns[*i])) } else { None });
                let sorter = RefCell::new(sorter);
                let is_wanted = |row: &Row| {
                    // An error only counts if the filter accepts the row.
                    let is_late = |value: &Value| sorter.borrow().is_late(&order, value);
                    !sorter.borrow().is_cut || !first.eval(&Scope::new(row, parent), env).is_ok_and(|value| is_late(&value))
                };
                crate::exec::run_scan(scan, &mut vec![Value::Null; width], parent, env, &is_wanted, &mut |row| {
                    out.clear();
                    out.extend(columns.iter().map(|&at| row[at].clone()));
                    out.resize(columns.len() + room, Value::Null);
                    sorter.borrow_mut().push(&order, &mut out, parent, env)?;
                    Ok(true)
                })?;
                check_query_canceled()?;
                return Ok((sorter.into_inner().finish(&order), order.width));
            }
        }
        if let (Some((input, columns)), Some(Expr::Column(first))) = (&chosen, keys.first().map(|k| &k.expr)) {
            let first = columns[*first];
            let mut out = Row::new();
            crate::exec::run(input, parent, env, false, &mut |row| {
                if sorter.is_late(&order, &row[first]) {
                    return Ok(true);
                }
                out.clear();
                out.extend(columns.iter().map(|&at| row[at].clone()));
                out.resize(columns.len() + room, Value::Null);
                sorter.push(&order, &mut out, parent, env)?;
                Ok(true)
            })?;
            check_query_canceled()?;
            return Ok((sorter.finish(&order), order.width));
        }
        crate::exec::run(input, parent, env, true, &mut |row| {
            row.resize(row.len() + room, Value::Null);
            if order.width != row.len() {
                order = Order::new(keys, row.len());
            }
            sorter.push(&order, row, parent, env)?;
            Ok(true)
        })?;
        check_query_canceled()?;
        Ok((sorter.finish(&order), order.width))
    };
    Ok(match crate::parallel::in_parts(input, parent, env, sort_part)? {
        // Equal rows stay in the order of the parts.
        Some(parts) => {
            let mut all = Sorted { parts: vec![], left: keep.unwrap_or(usize::MAX) };
            let mut width = 0;
            for (part, w) in parts {
                all.append(part);
                width = width.max(w);
            }
            (all, width)
        }
        None => sort_part(env)?,
    })
}
