//! Grouping. When the groups fill the memory, the rows of all others go to files, divided by the
//! values of their keys, and are grouped after the first ones.

use std::borrow::Cow;
use std::cmp::Ordering;
use std::sync::{Mutex, MutexGuard};
use std::time::Instant;

use dovetail_common::{check_query_canceled, memory, DovetailError, Result, SqlType, Value};

use crate::eval::{eval_owned, row_key, Emit, Env, Scope};
use crate::exec::{compare_by, hand_on, key_without, run};
use crate::func::aggregate::{Aggregate, Call, State};
use crate::parallel::{in_parts, in_threads};
use crate::plan::*;
use crate::profile::key;
use crate::store::{size_of_values, Place, RowStore};
use crate::totals::add_up;
use crate::value::{hash_key, is_in_key, push_key, read_key, KeyTable};

/// What one aggregate of one group keeps for DISTINCT and ORDER BY.
#[derive(Default)]
struct Kept {
    /// The arguments that have come, for DISTINCT.
    seen: KeyTable,
    /// Arguments and order keys of one row after the other, which are added at the end.
    values: Vec<Value>,
}

/// If all that is needed in the end is how many different values there were.
fn only_counts(call: &AggregateCall) -> bool {
    call.distinct && call.kind == Aggregate::Count && call.args.len() == 1 && call.order.is_empty()
}

/// The groups in the order of their first rows. What belongs to them lies one after the other.
#[derive(Default)]
struct Groups {
    numbers: KeyTable,
    /// Empty as long as the values can be read from `numbers`, see [`is_in_key`].
    keys: Vec<Value>,
    has_keys: bool,
    /// Empty if the query has only one.
    sets: Vec<u16>,
    calls: Vec<State>,
    /// The same places as in `calls`, but empty if no aggregate of the query needs it.
    kept: Vec<Option<Box<Kept>>>,
}

impl Groups {
    /// The key of the group has been added to `numbers` already.
    fn add(&mut self, plan: &AggregatePlan, keys: Row, set: usize) -> Result<()> {
        if !self.has_keys && !keys.iter().all(is_in_key) {
            self.write_keys(plan, self.numbers.len() - 1)?;
        }
        if self.has_keys {
            self.keys.extend(keys);
        }
        if plan.sets.len() > 1 {
            self.sets.push(set as u16);
        }
        self.calls.extend(plan.calls.iter().map(|c| State::new(c.kind)));
        let keeps = |c: &AggregateCall| c.distinct || !c.order.is_empty();
        if plan.calls.iter().any(keeps) {
            self.kept.extend(plan.calls.iter().map(|c| keeps(c).then(Box::default)));
        }
        Ok(())
    }

    /// The values of the key of a group.
    fn read(&self, plan: &AggregatePlan, number: usize, out: &mut Vec<Value>) -> Result<()> {
        let mut key = self.numbers.key(number);
        for _ in &plan.keys {
            out.push(read_key(&mut key).ok_or_else(|| DovetailError::sql("XX000", "internal error: the key of a group is damaged"))?);
        }
        Ok(())
    }

    /// Writes the values of the first `count` groups to `keys`.
    fn write_keys(&mut self, plan: &AggregatePlan, count: usize) -> Result<()> {
        if !self.has_keys {
            let mut keys = Vec::with_capacity(count * plan.keys.len());
            (0..count).try_for_each(|number| self.read(plan, number, &mut keys))?;
            (self.keys, self.has_keys) = (keys, true);
        }
        Ok(())
    }

    /// The groups by the places of their keys in files.
    fn divide(self, plan: &AggregatePlan) -> Vec<Groups> {
        let mut parts: Vec<Groups> = (0..PARTS).map(|_| Groups { has_keys: self.has_keys, ..Groups::default() }).collect();
        let (mut keys, mut calls, mut kept) = (self.keys.into_iter(), self.calls.into_iter(), self.kept.into_iter());
        for i in 0..self.numbers.len() {
            let key = self.numbers.key(i);
            let part = &mut parts[part_of(hash_key(key), 0)];
            part.numbers.add(key);
            part.keys.extend(keys.by_ref().take(plan.keys.len()));
            part.sets.extend(self.sets.get(i));
            part.calls.extend(calls.by_ref().take(plan.calls.len()));
            part.kept.extend(kept.by_ref().take(plan.calls.len()));
        }
        parts
    }

    /// Adds the groups of later rows, so that the result is the same as if all had come here.
    fn merge(&mut self, plan: &AggregatePlan, definitions: &[Call], mut later: Groups) -> Result<()> {
        if self.has_keys != later.has_keys {
            self.write_keys(plan, self.numbers.len())?;
            later.write_keys(plan, later.numbers.len())?;
        }
        let mut keys = later.keys.into_iter();
        let mut states = later.calls.into_iter();
        let mut later_kept = later.kept.into_iter();
        let count = plan.calls.len();
        for i in 0..later.numbers.len() {
            let (number, is_new) = self.numbers.add(later.numbers.key(i));
            if is_new {
                self.keys.extend(keys.by_ref().take(plan.keys.len()));
                self.sets.extend(later.sets.get(i));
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
                if only_counts(call) {
                    (0..more.seen.len()).for_each(|i| _ = kept.seen.insert(more.seen.key(i)));
                    continue;
                }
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

pub(crate) fn run_aggregate(plan: &AggregatePlan, parent: Option<&Scope>, env: &Env, sink: Emit) -> Result<bool> {
    if let Some(groups) = count_in_index(plan, parent, env)? {
        return emit_groups(plan, groups, env, sink);
    }
    let can_merge = plan.calls.iter().all(|c| c.distinct || !c.order.is_empty() || c.kind.can_merge());
    let read = |env: &Env, is_part: bool| {
        let mut grouper = Grouper::new(plan, parent, env, is_part, 0);
        if let Some(states) = add_up(plan, parent, env)? {
            grouper.groups.calls = states;
            return grouper.finish();
        }
        run(&plan.input, parent, env, false, &mut |row| {
            grouper.add(row, None)?;
            Ok(true)
        })?;
        grouper.finish()
    };
    // Every thread divides its groups, as that takes long for many of them. Few groups stay together.
    let read_part = |env: &Env| {
        let (groups, files) = read(env, true)?;
        Ok(if files.is_empty() { (vec![groups], files) } else { (groups.divide(plan), files) })
    };
    let parts = if can_merge { in_parts(&plan.input, parent, env, read_part)? } else { None };
    let Some(parts) = parts else {
        let (groups, files) = read(env, false)?;
        return Ok(emit_groups(plan, groups, env, sink)? && run_files(plan, files, 1, parent, env, &mut |groups| emit_groups(plan, groups, env, sink))?);
    };
    if parts.iter().all(|(_, files)| files.is_empty()) {
        let mut parts = parts.into_iter().flat_map(|p| p.0);
        let mut groups = parts.next().ok_or_else(|| DovetailError::sql("XX000", "internal error: no parts"))?;
        let definitions = definitions(plan, env);
        for part in parts {
            check_query_canceled()?;
            groups.merge(plan, &definitions, part)?;
        }
        return emit_groups(plan, groups, env, sink);
    }
    // What belongs together lies in the same place of every part.
    type Piece = (Vec<Groups>, Vec<RowStore>);
    let mut pieces: Vec<Piece> = (0..PARTS).map(|_| Piece::default()).collect();
    for (mut groups, files) in parts {
        if files.is_empty() {
            groups = groups.into_iter().flat_map(|all| all.divide(plan)).collect();
        }
        groups.into_iter().zip(&mut pieces).for_each(|(own, piece)| piece.0.push(own));
        files.into_iter().zip(&mut pieces).for_each(|(file, piece)| piece.1.push(file));
    }
    let pieces: Vec<Mutex<Piece>> = pieces.into_iter().map(Mutex::new).collect();
    let work = |env: &Env, number: usize, give: &mut dyn FnMut(Groups) -> Result<bool>| {
        let (groups, files) = std::mem::take(&mut *lock(&pieces[number]));
        let mut grouper = Grouper::new(plan, parent, env, true, 1);
        for part in groups {
            grouper.groups.merge(plan, &grouper.definitions, part)?;
        }
        grouper.count_memory();
        files.iter().try_for_each(|file| grouper.add_file(file))?;
        drop(files);
        let (groups, more) = grouper.finish()?;
        Ok(give(groups)? && run_files(plan, more, 2, parent, env, give)?)
    };
    in_threads(&plan.input, parent, env, pieces.len(), &work, &mut |groups| emit_groups(plan, groups, env, sink))
}

/// The groups of a whole table whose keys are the first columns of an index, and nothing else is needed but
/// how many rows each has. An index has equal keys next to each other, so no row must look for its group.
fn count_in_index(plan: &AggregatePlan, parent: Option<&Scope>, env: &Env) -> Result<Option<Groups>> {
    let Plan::Source { source, .. } = &plan.input else { return Ok(None) };
    let Source::Scan(scan) = &**source else { return Ok(None) };
    let is_whole = matches!(scan.access, Access::All) && scan.filter.is_none() && scan.order.is_none() && scan.key_slot.is_none();
    if !is_whole || plan.keys.is_empty() || env.frozen.borrow().contains_key(&scan.table.oid) {
        return Ok(None);
    }
    let column = |e: &Expr| match e {
        Expr::Column(slot) => slot.checked_sub(scan.offset).filter(|c| scan.columns.contains(c)),
        _ => None,
    };
    let Some(keys) = plan.keys.iter().map(column).collect::<Option<Vec<usize>>>() else { return Ok(None) };
    // The blanks at the end of `char(n)` are not always there in the table.
    let is_known = |c: &usize| scan.table.columns.get(*c).is_some_and(|c| !matches!(c.ty, SqlType::Char(_)));
    let is_same = |e: &Expr| column(e).is_some_and(|c| keys.contains(&c));
    let is_counted = |c: &AggregateCall| {
        // These have the same result for one row as for many equal ones, or count them.
        let kinds = [Aggregate::CountAll, Aggregate::Count, Aggregate::Min, Aggregate::Max, Aggregate::AnyValue];
        kinds.contains(&c.kind) && !c.distinct && c.order.is_empty() && c.filter.is_none() && c.args.len() <= 1 && c.args.iter().all(is_same)
    };
    let mut grouper = Grouper::new(plan, parent, env, false, 0);
    if !grouper.is_simple || !keys.iter().all(is_known) || !plan.calls.iter().all(is_counted) {
        return Ok(None);
    }
    let has_keys = |index: &&(usize, &Index)| {
        let index = index.1;
        matches!(index.kind, IndexKind::BTree) && index.predicate.is_none() && index.columns.len() >= keys.len() && {
            let first = &index.columns[..keys.len()];
            first.iter().all(|c| keys.contains(c)) && keys.iter().all(|c| first.contains(c))
        }
    };
    let indexes: Vec<(usize, &Index)> = scan.table.indexes.iter().enumerate().collect();
    // The smallest one has the fewest pages.
    let Some((number, index)) = indexes.iter().filter(has_keys).min_by_key(|(_, index)| index.columns.len()) else { return Ok(None) };
    // Their number is limited, so they need no files.
    grouper.most = usize::MAX;
    let start = env.profile.as_ref().map(|_| Instant::now());
    let mut row = vec![Value::Null; scan.offset + scan.table.columns.len()];
    let mut all = 0;
    let is_done = env.db.groups_in_index(&scan.table, *number, keys.len(), &mut |values, rows| {
        for (c, value) in index.columns.iter().zip(values) {
            row[scan.offset + c].clone_from(value);
        }
        all += rows;
        grouper.add(&row, None)?;
        let first = (grouper.groups.numbers.len() - 1) * plan.calls.len();
        for state in &mut grouper.groups.calls[first..] {
            if let State::Count(n) = state {
                *n *= rows;
            }
        }
        Ok(())
    })?;
    if !is_done {
        return Ok(None);
    }
    if let (Some(profile), Some(start)) = (&env.profile, start) {
        profile.ran_jointly(key(&**scan), all as u64, Some(0), start);
    }
    Ok(Some(grouper.groups))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Finds the groups of the rows in files, of one file after the other.
fn run_files(
    plan: &AggregatePlan,
    files: Vec<RowStore>,
    level: u32,
    parent: Option<&Scope>,
    env: &Env,
    give: &mut dyn FnMut(Groups) -> Result<bool>,
) -> Result<bool> {
    for file in files {
        let mut grouper = Grouper::new(plan, parent, env, false, level);
        grouper.add_file(&file)?;
        drop(file);
        let (groups, more) = grouper.finish()?;
        if !give(groups)? || !run_files(plan, more, level + 1, parent, env, give)? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn definitions<'a>(plan: &'a AggregatePlan, env: &'a Env) -> Vec<Call<'a>> {
    plan.calls.iter().map(|c| Call { kind: c.kind, args: &c.types, ret: &c.ret, names: env }).collect()
}

fn emit_groups(plan: &AggregatePlan, mut groups: Groups, env: &Env, sink: Emit) -> Result<bool> {
    let count = groups.numbers.len();
    if groups.has_keys {
        groups.numbers = KeyTable::default();
    }
    let definitions = definitions(plan, env);
    memory::taken(std::mem::size_of_val(&groups.keys[..]) + std::mem::size_of_val(&groups.calls[..]));
    let mut keys = std::mem::take(&mut groups.keys).into_iter();
    let (mut states, mut kept) = (std::mem::take(&mut groups.calls).into_iter(), std::mem::take(&mut groups.kept).into_iter());
    for number in 0..count {
        let mut row = Row::with_capacity(plan.keys.len() + plan.calls.len() + 1);
        if groups.has_keys {
            row.extend(keys.by_ref().take(plan.keys.len()));
        } else {
            groups.read(plan, number, &mut row)?;
        }
        for ((call, definition), mut state) in plan.calls.iter().zip(&definitions).zip(states.by_ref().take(plan.calls.len())) {
            let count = call.args.len();
            let kept = kept.next().flatten();
            if let Some(kept) = kept.as_ref().filter(|_| only_counts(call)) {
                state = State::Count(kept.seen.len() as i64);
            }
            let values = kept.map_or(vec![], |kept| kept.values);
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
        row.push(Value::Int64(groups.sets.get(number).map_or(0, |set| *set as i64)));
        if !hand_on(sink, &mut row)? {
            return Ok(false);
        }
    }
    Ok(true)
}

/// How many files the rows are divided into, by the hash of the group.
const PARTS: usize = 32;
/// Bits of the hash for one division, and how many there can be.
const BITS: u32 = 5;
const MOST_LEVELS: u32 = 5;

fn part_of(hash: u32, level: u32) -> usize {
    (hash >> (32 - BITS * (level + 1))) as usize % PARTS
}

/// Finds the groups of rows.
struct Grouper<'a> {
    plan: &'a AggregatePlan,
    parent: Option<&'a Scope<'a>>,
    env: &'a Env<'a>,
    definitions: Vec<Call<'a>>,
    groups: Groups,
    /// Most queries have one grouping set and need no copies of the arguments.
    is_simple: bool,
    /// The groups can be merged with those of other rows.
    is_part: bool,
    /// About the memory of the groups, and how much they may take.
    size: usize,
    most: usize,
    /// How often the rows have been divided before.
    level: u32,
    /// The rows of all groups that came when the memory was full.
    files: Vec<RowStore>,
    key: Vec<u8>,
    args: Vec<Option<Row>>,
}

impl<'a> Grouper<'a> {
    fn new(plan: &'a AggregatePlan, parent: Option<&'a Scope<'a>>, env: &'a Env<'a>, is_part: bool, level: u32) -> Grouper<'a> {
        let mut groups = Groups::default();
        // Without keys there is a group even if there are no rows.
        for (set, _) in plan.sets.iter().enumerate().filter(|(_, keys)| level == 0 && !keys.contains(&true)) {
            let keys = vec![Value::Null; plan.keys.len()];
            groups.numbers.add(&group_key(&keys, set));
            // NULL is always in the key.
            let _ = groups.add(plan, keys, set);
        }
        // The keys of rows in files are found once more.
        let may_divide = level < MOST_LEVELS && !plan.keys.iter().any(Expr::is_volatile);
        Grouper {
            plan,
            parent,
            env,
            definitions: definitions(plan, env),
            groups,
            is_simple: plan.sets.len() == 1 && !plan.sets[0].contains(&false) && plan.calls.iter().all(|c| c.order.is_empty()),
            is_part,
            size: 0,
            most: if may_divide { env.memory } else { usize::MAX },
            level,
            files: vec![],
            key: vec![],
            args: vec![],
        }
    }

    fn finish(mut self) -> Result<(Groups, Vec<RowStore>)> {
        self.files.iter_mut().try_for_each(RowStore::rest)?;
        Ok((self.groups, self.files))
    }

    /// The number of the group with the key in `self.key`. If it is new, `keys` gives its values.
    /// `None` if the row has gone to a file.
    #[inline]
    fn group(&mut self, row: &Row, set: usize, keys: impl FnOnce() -> Row) -> Result<Option<usize>> {
        if self.size > self.most {
            let hash = hash_key(&self.key);
            return match self.groups.numbers.get_hashed(hash, &self.key) {
                Some(number) => Ok(Some(number)),
                None => self.write(row, set, hash).map(|()| None),
            };
        }
        let (number, is_new) = self.groups.numbers.add(&self.key);
        if is_new {
            let keys = keys();
            let values = size_of_values(&keys);
            self.groups.add(self.plan, keys, set)?;
            self.size += self.size_of_group(if self.groups.has_keys { values } else { 0 } + self.key.len());
        }
        Ok(Some(number))
    }

    fn write(&mut self, row: &Row, set: usize, hash: u32) -> Result<()> {
        if self.files.is_empty() {
            self.files = (0..PARTS).map(|_| RowStore::new(0)).collect();
        }
        let part = part_of(hash, self.level);
        self.files[part].push(row.iter().chain([&Value::Int64(set as i64)]))
    }

    /// The memory of a group whose keys take `keys` bytes.
    fn size_of_group(&self, keys: usize) -> usize {
        keys + 24 + self.plan.calls.len() * std::mem::size_of::<State>()
    }

    /// Finds the memory of groups that did not come from rows.
    fn count_memory(&mut self) {
        let numbers = &self.groups.numbers;
        self.size = size_of_values(&self.groups.keys) + numbers.size() + numbers.len() * self.size_of_group(0);
    }

    /// Adds the rows of a file, each to the grouping set for which it was written.
    fn add_file(&mut self, file: &RowStore) -> Result<()> {
        let (mut place, mut row) = (Place::default(), Row::new());
        while file.next_into(&mut place, &mut row)? {
            check_query_canceled()?;
            if let Some(Value::Int64(set)) = row.pop() {
                self.add(&row, Some(set as usize))?;
            }
        }
        Ok(())
    }

    /// Adds a row to its groups, or only to that of one grouping set.
    fn add(&mut self, row: &Row, only: Option<usize>) -> Result<()> {
        let (plan, env) = (self.plan, self.env);
        let scope = Scope::new(row, self.parent);
        if self.is_simple {
            let number = match &plan.keys[..] {
                [] => 0,
                [e] => {
                    let value = e.eval(&scope, env)?;
                    self.key.clear();
                    push_key(&value, &mut self.key);
                    let Some(number) = self.group(row, 0, || vec![value.into_owned()])? else { return Ok(()) };
                    number
                }
                keys => {
                    let values = keys.iter().map(|e| e.eval(&scope, env)).collect::<Result<Vec<Cow<Value>>>>()?;
                    self.key.clear();
                    values.iter().for_each(|v| push_key(v, &mut self.key));
                    let new = || values.into_iter().map(Cow::into_owned).collect();
                    let Some(number) = self.group(row, 0, new)? else { return Ok(()) };
                    number
                }
            };
            let first = number * plan.calls.len();
            let (groups, key, is_part) = (&mut self.groups, &mut self.key, self.is_part);
            for (i, ((call, definition), state)) in plan.calls.iter().zip(&self.definitions).zip(&mut groups.calls[first..]).enumerate() {
                if let Some(filter) = &call.filter {
                    if filter.test(&scope, env)? != Some(true) {
                        continue;
                    }
                }
                if let Some(Some(kept)) = groups.kept.get_mut(first + i) {
                    if only_counts(call) {
                        let value = call.args[0].eval(&scope, env)?;
                        if *value != Value::Null {
                            key.clear();
                            push_key(&value, key);
                            kept.seen.insert(key);
                        }
                        continue;
                    }
                    let values = call.args.iter().map(|e| e.eval(&scope, env)).collect::<Result<Vec<Cow<Value>>>>()?;
                    key.clear();
                    values.iter().for_each(|v| push_key(v, key));
                    if !kept.seen.insert(key) {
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
            return Ok(());
        }
        let mut args = std::mem::take(&mut self.args);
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
        for (set, included) in plan.sets.iter().enumerate().filter(|(set, _)| only.is_none_or(|only| only == *set)) {
            let part = |(key, included): (&Value, &bool)| if *included { key.clone() } else { Value::Null };
            let keys: Row = keys.iter().zip(included).map(part).collect();
            self.key = group_key(&keys, set);
            let Some(number) = self.group(row, set, || keys)? else { continue };
            let (groups, key, is_part) = (&mut self.groups, &mut self.key, self.is_part);
            for (at, ((call, definition), args)) in (number * plan.calls.len()..).zip(plan.calls.iter().zip(&self.definitions).zip(&args)) {
                let Some(args) = args else { continue };
                if let Some(Some(kept)) = groups.kept.get_mut(at) {
                    let only_counts = only_counts(call);
                    if only_counts && args[0] == Value::Null {
                        continue;
                    }
                    if call.distinct {
                        let is_char = |i: &usize| matches!(call.types.get(*i), Some(SqlType::Char(_)));
                        let blanks: Vec<usize> = (0..call.args.len()).filter(is_char).collect();
                        if !kept.seen.insert(key_without(&args[..call.args.len()], &blanks, key)) {
                            continue;
                        }
                    }
                    if only_counts {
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
        self.args = args;
        Ok(())
    }
}

fn group_key(keys: &[Value], set: usize) -> Vec<u8> {
    let mut key = row_key(keys);
    key.push(set as u8);
    key.push((set >> 8) as u8);
    key
}
