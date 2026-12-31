//! Chooses how to find the rows of a FROM clause: indexes, the order of joins and where conditions
//! are checked. None of this changes the result.

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use dovetail_common::stack;
use dovetail_common::{SqlType, Value};

use crate::analyze::Analyzer;
use crate::plan::*;

type Slots = BTreeSet<usize>;

fn slots_of(e: &Expr) -> Slots {
    let mut slots = Slots::new();
    e.columns(&mut |i| {
        slots.insert(i);
    });
    slots
}

/// The slots that a source fills.
fn filled(source: &Source) -> Slots {
    fn add(source: &Source, slots: &mut Slots) {
        if stack::is_low() {
            return stack::grow(|| add(source, slots));
        }
        match source {
            Source::Nothing => {}
            Source::Scan(scan) => slots.extend((scan.offset..scan.offset + scan.table.columns.len()).chain(scan.key_slot)),
            Source::Query { offset, width, .. } => slots.extend(*offset..offset + width),
            Source::Functions { calls, ordinality, offset, .. } => {
                let width = calls.iter().map(|c| c.columns.len()).sum::<usize>() + *ordinality as usize;
                slots.extend(*offset..offset + width);
            }
            Source::Join(join) => {
                add(&join.left, slots);
                add(&join.right, slots);
            }
            Source::Filter { source, .. } | Source::Lookup { source, .. } => add(source, slots),
        }
    }
    let mut slots = Slots::new();
    add(source, &mut slots);
    slots
}

/// The slots of other sources that a source needs.
fn needed(source: &Source) -> Slots {
    let mut used = Slots::new();
    source.exprs(&mut |e, depth| {
        e.any(&mut |e, more| {
            match e {
                Expr::Column(i) if depth + more == 0 => {
                    used.insert(*i);
                }
                Expr::Outer { level, index } if *level == depth + more => {
                    used.insert(*index);
                }
                _ => {}
            }
            false
        });
    });
    &used - &filled(source)
}

/// About how many rows a source gives.
pub(crate) fn estimate(source: &Source) -> f64 {
    if stack::is_low() {
        return stack::grow(|| estimate(source));
    }
    match source {
        Source::Nothing => 1.0,
        Source::Scan(scan) => {
            let rows = (scan.table.rows as f64).max(1.0);
            let found = match &scan.access {
                Access::All => rows,
                Access::Keys(keys) => keys.len() as f64,
                Access::KeyArray(_) | Access::IndexArray { .. } => rows.min(10.0),
                Access::KeyRange { low: Some((Expr::Const(Value::Int64(low)), _)), high: Some((Expr::Const(Value::Int64(high)), _)) } => {
                    (*high as f64 - *low as f64 + 1.0).clamp(1.0, rows)
                }
                Access::KeyRange { low, high } => rows * if low.is_some() && high.is_some() { 0.05 } else { 0.3 },
                Access::Index { index, equal, low, high } => {
                    let index = &scan.table.indexes[*index];
                    if index.unique && equal.len() == index.columns.len() {
                        1.0
                    } else {
                        let range = if low.is_some() || high.is_some() { 0.1 } else { 1.0 };
                        rows * 0.01f64.powi(equal.len() as i32) * range
                    }
                }
                Access::IndexKeys { values, .. } => rows * 0.01 * values.len() as f64,
                _ => rows * 0.01,
            };
            let mut conditions = 0;
            if let (Some(filter), Access::All) = (&scan.filter, &scan.access) {
                conditions = if let Expr::And(parts) = filter { parts.len() as i32 } else { 1 };
            }
            (found * 0.3f64.powi(conditions)).max(1.0)
        }
        Source::Query { plan, filter, .. } => estimate_plan(plan) * if filter.is_some() { 0.3 } else { 1.0 },
        Source::Functions { .. } => 100.0,
        Source::Join(join) => {
            let (left, right) = (estimate(&join.left), estimate(&join.right));
            if join.dependent || join.keys.is_empty() { left * right } else { left.max(right) }
        }
        Source::Filter { source, .. } => estimate(source) * 0.3,
        Source::Lookup { direct: Some((scan, _)), .. } => estimate(scan),
        Source::Lookup { source, .. } => (estimate(source) * 0.01).max(1.0),
    }
}

pub(crate) fn estimate_plan(plan: &Plan) -> f64 {
    if stack::is_low() {
        return stack::grow(|| estimate_plan(plan));
    }
    match plan {
        Plan::Source { source, .. } => estimate(source),
        Plan::Values(rows) => rows.len() as f64,
        Plan::Filter { input, .. } => estimate_plan(input) * 0.3,
        Plan::Aggregate(a) if a.keys.is_empty() => 1.0,
        Plan::Aggregate(a) => (estimate_plan(&a.input) * 0.1).max(1.0),
        Plan::Limit { limit: Some(Expr::Const(Value::Int64(n))), input, .. } => estimate_plan(input).min(*n as f64),
        Plan::Project { input, .. }
        | Plan::ProjectSet { input, .. }
        | Plan::Window { input, .. }
        | Plan::Sort { input, .. }
        | Plan::Distinct(input, _)
        | Plan::DistinctOn { input, .. }
        | Plan::Limit { input, .. }
        | Plan::Lock { input, .. }
        | Plan::Truncate { input, .. } => estimate_plan(input),
        Plan::SetOperation { left, right, .. } => estimate_plan(left) + estimate_plan(right),
        Plan::Cte { rows, .. } => *rows,
        Plan::Recursive { base, .. } => estimate_plan(base) * 10.0,
        Plan::Working { .. } | Plan::Changed { .. } => 10.0,
    }
}

/// If the condition is not true whenever this source has only NULLs.
fn rejects_nulls(condition: &Expr, slots: &Slots) -> bool {
    if stack::is_low() {
        return stack::grow(|| rejects_nulls(condition, slots));
    }
    let is_null = |e: &Expr| {
        let mut e = e;
        while let Expr::Cast { expr, .. } = e {
            e = expr;
        }
        matches!(e, Expr::Column(i) if slots.contains(i))
    };
    match condition {
        Expr::Compare { left, right, .. } => is_null(left) || is_null(right),
        Expr::InList { expr, .. } | Expr::InArray { expr, .. } => is_null(expr),
        Expr::IsNull { expr, negated: true } => is_null(expr),
        Expr::And(parts) => parts.iter().any(|p| rejects_nulls(p, slots)),
        Expr::Or(parts) => parts.iter().all(|p| rejects_nulls(p, slots)),
        Expr::Column(i) => slots.contains(i),
        _ => false,
    }
}

fn can_move(condition: &Expr) -> bool {
    !condition.is_volatile()
}

/// A value for an index, with the type that the column has in storage.
pub(crate) fn may_be_range(ty: &SqlType) -> bool {
    use SqlType::*;
    matches!(ty, Int2 | Int4 | Int8 | Oid | Date | Time(_) | Timestamp(_) | TimestampTz(_) | Text | Varchar(_) | Char(_) | Name | Float4 | Float8)
}

/// The time for one lookup in an index is enough to read about so many rows one after the other.
const ROWS_PER_LOOKUP: u64 = 64;
/// Larger tables are not put into memory only because an index is used often.
const MAX_KEPT_ROWS: u64 = 5_000_000;
/// For how many rows a join tries an index before it makes a hash table. A small table is read at once.
const MIN_FEW: usize = 100;
const MAX_FEW: usize = 20_000;

impl Analyzer<'_> {
    /// A plan for the rows of `source` that fulfill all conditions.
    pub(crate) fn optimized(&self, source: Source, conditions: Vec<Expr>, width: usize) -> Plan {
        let (movable, fixed): (Vec<_>, Vec<_>) = conditions.into_iter().partition(can_move);
        let source = self.place(source, movable);
        let mut plan = Plan::Source { source: Box::new(source), width };
        if let Some(condition) = Expr::all(fixed) {
            plan = Plan::Filter { input: Box::new(plan), condition };
        }
        plan
    }

    /// Checks the conditions as early as possible.
    fn place(&self, source: Source, mut conditions: Vec<Expr>) -> Source {
        if stack::is_low() {
            return stack::grow(|| self.place(source, conditions));
        }
        let Source::Join(mut join) = source else { return self.leaf(source, conditions) };
        if join.kind == JoinKind::Right {
            std::mem::swap(&mut join.left, &mut join.right);
            join.kind = JoinKind::Left;
        }
        let (left_slots, right_slots) = (filled(&join.left), filled(&join.right));
        // A condition that needs a partner makes an outer join useless.
        if join.kind == JoinKind::Full {
            let needs_left = conditions.iter().any(|c| rejects_nulls(c, &left_slots));
            let needs_right = conditions.iter().any(|c| rejects_nulls(c, &right_slots));
            match (needs_left, needs_right) {
                (true, true) => join.kind = JoinKind::Inner,
                (true, false) => join.kind = JoinKind::Left,
                (false, true) => {
                    std::mem::swap(&mut join.left, &mut join.right);
                    join.kind = JoinKind::Left;
                    return self.place(Source::Join(join), conditions);
                }
                _ => {}
            }
        }
        if join.kind == JoinKind::Left && conditions.iter().any(|c| rejects_nulls(c, &right_slots)) {
            join.kind = JoinKind::Inner;
        }
        let mut on = vec![];
        if let Some(condition) = join.on.take() {
            condition.split(&mut on);
        }
        if join.kind == JoinKind::Inner {
            let mut leaves = vec![];
            conditions.extend(on);
            flatten(Source::Join(join), &mut leaves, &mut conditions);
            return self.ordered(leaves, conditions);
        }
        let of_left = |c: &Expr| {
            let used = slots_of(c);
            join.kind == JoinKind::Left && !used.is_empty() && used.is_subset(&left_slots)
        };
        let (early, late): (Vec<_>, Vec<_>) = conditions.into_iter().partition(of_left);
        let left = self.place(join.left, early);
        let joined = self.outer_join(join.kind, left, join.right, on);
        filtered(joined, late)
    }

    fn outer_join(&self, kind: JoinKind, left: Source, right: Source, on: Vec<Expr>) -> Source {
        let right_slots = filled(&right);
        // Conditions of the right side alone only choose its rows.
        let is_early = |c: &Expr| kind == JoinKind::Left && can_move(c) && !slots_of(c).is_empty() && slots_of(c).is_subset(&right_slots);
        let (early, rest): (Vec<_>, Vec<_>) = on.into_iter().partition(is_early);
        let right = if kind == JoinKind::Left { self.place(right, early) } else { self.place(right, vec![]) };
        self.join(kind, left, right, rest)
    }

    /// Joins two sources in the best way that these conditions allow.
    fn join(&self, kind: JoinKind, left: Source, right: Source, conditions: Vec<Expr>) -> Source {
        let (left_slots, right_slots) = (filled(&left), filled(&right));
        let mut dependent = !needed(&right).is_disjoint(&left_slots);
        let mut right = right;
        let mut few = None;
        // Another way for the case that the estimates are far too high, or that only the first rows are wanted.
        let way = |(scan, most): (Source, f64)| {
            let is_worth_it = most >= MIN_FEW as f64 && !conditions.iter().any(Expr::has_subquery) && !scan_has_subquery(&scan);
            let most = most.min(MAX_FEW as f64) as usize;
            is_worth_it.then(|| Box::new(ByIndex { scan, on: Expr::all(conditions.clone()), most, is_left: false }))
        };
        if !dependent && kind != JoinKind::Full {
            if let Some((scan, most)) = by_index(&right, &conditions, &right_slots) {
                if estimate(&left) < most {
                    right = scan;
                    dependent = true;
                } else {
                    few = way((scan, most));
                }
            }
        }
        // For a whole table on the left side, which has too many rows to look up all their partners.
        let first_rows = match &left {
            Source::Scan(scan) if !dependent && matches!(scan.access, Access::All) && scan.filter.is_none() && scan.table.rows > MAX_FEW as u64 => {
                by_index(&left, &conditions, &left_slots).and_then(&way)
            }
            _ => None,
        };
        let mut keys = vec![];
        let mut on = vec![];
        for condition in conditions {
            match condition {
                Expr::Compare { op: CompareOp::Eq, left: a, right: b } if !dependent && can_move(&a) && can_move(&b) => {
                    let (of_a, of_b) = (slots_of(&a), slots_of(&b));
                    if !of_a.is_empty() && !of_b.is_empty() && of_a.is_subset(&left_slots) && of_b.is_subset(&right_slots) {
                        keys.push((*a, *b));
                    } else if !of_a.is_empty() && !of_b.is_empty() && of_b.is_subset(&left_slots) && of_a.is_subset(&right_slots) {
                        keys.push((*b, *a));
                    } else {
                        on.push(Expr::Compare { op: CompareOp::Eq, left: a, right: b });
                    }
                }
                other => on.push(other),
            }
        }
        // The smaller side is the one to keep in memory.
        let (left, right) = match kind == JoinKind::Inner && !dependent && estimate(&right) > 2.0 * estimate(&left) && needed(&left).is_disjoint(&right_slots) {
            true => {
                keys.iter_mut().for_each(|(l, r)| std::mem::swap(l, r));
                few.iter_mut().for_each(|few| few.is_left = true);
                few = first_rows.or(few);
                (right, left)
            }
            false => (left, right),
        };
        Source::Join(Box::new(Join {
            kind,
            left,
            right,
            keys,
            on: Expr::all(on),
            left_slots: vec![],
            right_slots: vec![],
            dependent,
            id: if dependent { None } else { Some(self.id()) },
            few,
        }))
    }

    /// Orders the sources of inner joins, starting with the smallest.
    fn ordered(&self, leaves: Vec<Source>, mut conditions: Vec<Expr>) -> Source {
        let mut rest: Vec<Source> = vec![];
        // Conditions for a single source are checked there. Those without any columns belong to the
        // first one, so that nothing is read if they are false.
        for leaf in leaves {
            let slots = filled(&leaf);
            let is_own = |c: &Expr| can_move(c) && !slots_of(c).is_empty() && slots_of(c).is_subset(&slots);
            let (own, others): (Vec<_>, Vec<_>) = conditions.into_iter().partition(is_own);
            conditions = others;
            rest.push(self.place(leaf, own));
        }
        // What the choice below asks about every source, found out once. No two sources fill the same slot.
        struct Leaf {
            source: Source,
            slots: Slots,
            /// The slots of the other sources that must be there before it.
            needed: Slots,
            size: f64,
        }
        let all: Slots = rest.iter().flat_map(filled).collect();
        let mut rest: Vec<Leaf> = rest
            .into_iter()
            .map(|source| Leaf { slots: filled(&source), needed: &needed(&source) & &all, size: estimate(&source), source })
            .collect();
        let mut done = Slots::new();
        let mut current: Option<Source> = None;
        while !rest.is_empty() {
            // The slots of sources that an equality joins to those that are done.
            let mut joined = Slots::new();
            for c in conditions.iter().filter(|c| matches!(c, Expr::Compare { op: CompareOp::Eq, .. })) {
                let used = slots_of(c);
                let mut open = used.difference(&done);
                if let (Some(first), false) = (open.next(), used.is_disjoint(&done)) {
                    if rest.iter().find(|leaf| leaf.slots.contains(first)).is_some_and(|leaf| open.all(|s| leaf.slots.contains(s))) {
                        joined.insert(*first);
                    }
                }
            }
            let mut best: Option<(bool, f64, usize)> = None;
            for (i, leaf) in rest.iter().enumerate() {
                if !leaf.needed.is_subset(&done) {
                    continue;
                }
                let connected = current.is_some() && (!leaf.needed.is_empty() || !leaf.slots.is_disjoint(&joined));
                if best.is_none_or(|(c, s, _)| (connected, -leaf.size) > (c, -s)) {
                    best = Some((connected, leaf.size, i));
                }
            }
            let Leaf { source: next, slots, .. } = rest.remove(best.map_or(0, |b| b.2));
            done.extend(slots);
            let (now, later): (Vec<_>, Vec<_>) = conditions.into_iter().partition(|c| slots_of(c).is_subset(&done));
            conditions = later;
            current = Some(match current {
                None => {
                    let (own, before): (Vec<_>, Vec<_>) = now.into_iter().partition(|c| !slots_of(c).is_empty());
                    guarded(filtered(next, own), before)
                }
                Some(left) => self.join(JoinKind::Inner, left, next, now),
            });
        }
        let source = current.unwrap_or(Source::Nothing);
        filtered(source, conditions)
    }

    /// A single source with its conditions.
    fn leaf(&self, source: Source, mut conditions: Vec<Expr>) -> Source {
        // Conditions without columns are checked before anything is read.
        let slots = filled(&source);
        let (own, before): (Vec<_>, Vec<_>) = std::mem::take(&mut conditions).into_iter().partition(|c| !slots_of(c).is_disjoint(&slots));
        // Cheap conditions come first.
        conditions = own;
        conditions.sort_by_key(|c| (c.has_subquery(), !c.is_pure()));
        let source = match source {
            Source::Scan(mut scan) => {
                if let Some(found) = access(&scan, &conditions, &|e| slots_of(e).is_disjoint(&slots)) {
                    scan.access = found;
                }
                let is_probe = |c: &Expr| {
                    let Expr::Compare { op: CompareOp::Eq, left, right } = c else { return None };
                    let is_key = |e: &Expr| !slots_of(e).is_empty() && !has_outer(e) && e.is_pure();
                    let is_value = |e: &Expr| slots_of(e).is_empty() && has_outer(e) && can_move(e) && !e.has_subquery();
                    match () {
                        _ if is_key(left) && is_value(right) => Some(((**left).clone(), (**right).clone())),
                        _ if is_key(right) && is_value(left) => Some(((**right).clone(), (**left).clone())),
                        _ => None,
                    }
                };
                let mut uses_outer = false;
                scan.access.exprs(&mut |e| uses_outer |= has_outer(e));
                let pairs: Vec<_> = conditions.iter().filter_map(is_probe).collect();
                // An index gives few rows at once, but after many times all of them have been read more slowly.
                let may_change = scan.table.rows <= MAX_KEPT_ROWS && !conditions.iter().any(Expr::has_subquery);
                if !pairs.is_empty() && (!uses_outer || may_change) {
                    let direct = uses_outer.then(|| {
                        let mut direct = scan.clone();
                        direct.filter = Expr::all(conditions.clone());
                        scan.access = Access::All;
                        (Box::new(Source::Scan(direct)), (scan.table.rows / ROWS_PER_LOOKUP).max(100))
                    });
                    // This runs once for every row of the query around, so a hash table pays off.
                    let (inner, outer): (Vec<_>, Vec<_>) =
                        conditions.into_iter().filter(|c| is_probe(c).is_none()).partition(|c| !has_outer(c) && !c.has_subquery());
                    scan.filter = Expr::all(inner);
                    let (keys, probes) = pairs.into_iter().unzip();
                    Source::Lookup {
                        source: Box::new(Source::Scan(scan)),
                        direct,
                        keys,
                        probes,
                        slots: slots.into_iter().collect(),
                        filter: Expr::all(outer),
                        id: self.id(),
                    }
                } else {
                    scan.filter = Expr::all(conditions);
                    Source::Scan(scan)
                }
            }
            Source::Query { plan, offset, width, filter, lateral } => {
                conditions.extend(filter);
                Source::Query { plan, offset, width, filter: Expr::all(conditions), lateral }
            }
            Source::Functions { calls, ordinality, offset, filter } => {
                conditions.extend(filter);
                Source::Functions { calls, ordinality, offset, filter: Expr::all(conditions) }
            }
            other => filtered(other, conditions),
        };
        guarded(source, before)
    }
}

/// The right side of a join with an index that finds the partners of one row of the left side, and for
/// how many rows that is less work than reading all of it.
fn by_index(right: &Source, conditions: &[Expr], right_slots: &Slots) -> Option<(Source, f64)> {
    let Source::Scan(scan) = right else { return None };
    // An access path without the join has already been chosen.
    let before = estimate(right);
    let usable = conditions.iter().filter(|c| can_move(c) && !c.has_subquery());
    let mut all: Vec<Expr> = usable.cloned().collect();
    if let Some(filter) = scan.filter.clone() {
        filter.split(&mut all);
    }
    let mut found = scan.clone();
    found.access = access(scan, &all, &|e| slots_of(e).is_disjoint(right_slots))?;
    let mut uses_left = false;
    found.access.exprs(&mut |e| uses_left |= e.uses_row());
    let found = Source::Scan(found);
    // Looking up a row costs more than passing it while reading all.
    let most = before.max(scan.table.rows as f64 * 0.2) / (5.0 + estimate(&found));
    uses_left.then_some((found, most))
}

fn scan_has_subquery(source: &Source) -> bool {
    let mut found = false;
    source.exprs(&mut |e, _| found |= e.has_subquery() || e.is_volatile());
    found
}

/// If the source gives the same rows in the same order when it is read once more.
fn is_repeatable(source: &Source) -> bool {
    if stack::is_low() {
        return stack::grow(|| is_repeatable(source));
    }
    match source {
        Source::Nothing | Source::Scan(_) => true,
        Source::Filter { source, .. } => is_repeatable(source),
        Source::Join(join) if matches!(join.kind, JoinKind::Inner | JoinKind::Left) => {
            // Several partners of a row may have another order in an index than in a hash table.
            let one_partner = |few: &ByIndex| match &few.scan {
                Source::Scan(scan) => match &scan.access {
                    Access::Keys(keys) => keys.len() == 1,
                    Access::Index { index, equal, .. } => {
                        let index = &scan.table.indexes[*index];
                        index.unique && equal.len() == index.columns.len()
                    }
                    _ => false,
                },
                _ => false,
            };
            is_repeatable(&join.left)
                && if join.dependent { is_repeatable(&join.right) } else { join.id.is_some() }
                && join.few.as_ref().is_none_or(|few| few.is_left || one_partner(few))
        }
        _ => false,
    }
}

fn filtered(source: Source, conditions: Vec<Expr>) -> Source {
    match Expr::all(conditions) {
        Some(condition) => Source::Filter { source: Box::new(source), condition },
        None => source,
    }
}

/// Reads the source only if the conditions, which use none of its columns, are true.
fn guarded(source: Source, conditions: Vec<Expr>) -> Source {
    let Some(condition) = Expr::all(conditions) else { return source };
    Source::Join(Box::new(Join {
        kind: JoinKind::Inner,
        // One row without columns, or none.
        left: Source::Filter { source: Box::new(Source::Nothing), condition },
        right: source,
        keys: vec![],
        on: None,
        left_slots: vec![],
        right_slots: vec![],
        dependent: true,
        id: None,
        few: None,
    }))
}

fn has_outer(e: &Expr) -> bool {
    let mut found = false;
    e.outer_columns(&mut |_, _| found = true);
    found
}

/// Takes inner joins apart.
fn flatten(source: Source, leaves: &mut Vec<Source>, conditions: &mut Vec<Expr>) {
    if stack::is_low() {
        return stack::grow(|| flatten(source, leaves, conditions));
    }
    match source {
        Source::Join(join) if join.kind == JoinKind::Inner => {
            if let Some(on) = join.on {
                on.split(conditions);
            }
            flatten(join.left, leaves, conditions);
            flatten(join.right, leaves, conditions);
        }
        other => leaves.push(other),
    }
}

// ---------------------------------------------------------------------------------------------
// Indexes
// ---------------------------------------------------------------------------------------------

/// What the conditions say about one column.
#[derive(Default, Clone)]
struct Known {
    equal: Option<Expr>,
    list: Option<Vec<Expr>>,
    array: Option<Expr>,
    low: Limit<Expr>,
    high: Limit<Expr>,
}

/// The best way to find the rows. `is_known` tells if a value is known before the table is read.
fn access(scan: &Scan, conditions: &[Expr], is_known: &dyn Fn(&Expr) -> bool) -> Option<Access<Expr>> {
    let is_value = |e: &Expr| is_known(e) && can_move(e) && !e.has_subquery();
    let mut known: HashMap<usize, Known> = HashMap::new();
    let expressions: Vec<Expr> = scan.table.expressions.iter().map(|(e, _)| e.clone().moved(scan.offset)).collect();
    let own = |i: &usize| i.checked_sub(scan.offset).filter(|c| *c < scan.table.columns.len());
    let column = |e: &Expr| match e {
        Expr::Column(i) => own(i),
        // A `char(n)` is compared without the blanks at its end. The database adds them to the values that
        // it looks for.
        Expr::Cast { expr, from: SqlType::Char(_), to: SqlType::Text, .. } if matches!(**expr, Expr::Column(_)) => {
            if let Expr::Column(i) = &**expr { own(i) } else { None }
        }
        e => expressions.iter().position(|own| own == e).map(|i| EXPRESSION + i),
    };
    for condition in conditions {
        match condition {
            Expr::Compare { op, left, right } => {
                let (c, op, value) = match (column(left), column(right)) {
                    (Some(c), _) if is_value(right) => (c, *op, right),
                    (_, Some(c)) if is_value(left) => (c, op.flipped(), left),
                    _ => continue,
                };
                let entry = known.entry(c).or_default();
                let value = (**value).clone();
                match op {
                    CompareOp::Eq => entry.equal = Some(value),
                    CompareOp::Gt | CompareOp::Ge if entry.low.is_none() => entry.low = Some((value, op == CompareOp::Ge)),
                    CompareOp::Lt | CompareOp::Le if entry.high.is_none() => entry.high = Some((value, op == CompareOp::Le)),
                    _ => {}
                }
            }
            Expr::InList { expr, items, .. } if items.iter().all(is_value) => {
                if let Some(c) = column(expr) {
                    known.entry(c).or_default().list = Some(items.clone());
                }
            }
            Expr::InArray { expr, array, .. } if is_value(array) => {
                if let Some(c) = column(expr) {
                    known.entry(c).or_default().array = Some((**array).clone());
                }
            }
            _ => {}
        }
    }
    let of_key = scan.table.key.and_then(|k| known.get(&k)).cloned().unwrap_or_default();
    if let Some(value) = of_key.equal {
        return Some(Access::Keys(vec![value]));
    }
    // More equal columns are better, and a unique index is the best.
    let mut best: Option<(u32, Access<Expr>)> = None;
    let mut offer = |score: u32, access: Access<Expr>| {
        if best.as_ref().is_none_or(|b| b.0 < score) {
            best = Some((score, access));
        }
    };
    if let Some(items) = of_key.list {
        offer(90, Access::Keys(items));
    } else if let Some(array) = of_key.array {
        offer(90, Access::KeyArray(array));
    }
    if of_key.low.is_some() || of_key.high.is_some() {
        let both = of_key.low.is_some() && of_key.high.is_some();
        offer(if both { 30 } else { 5 }, Access::KeyRange { low: of_key.low, high: of_key.high });
    }
    for (index, def) in scan.table.indexes.iter().enumerate() {
        // The condition of a partial index is among those of the query.
        if def.predicate.is_some() && !def.condition.iter().all(|p| conditions.contains(&p.clone().moved(scan.offset))) {
            continue;
        }
        match &def.kind {
            IndexKind::BTree => {
                let columns = def.columns.iter().map(|c| known.get(c).cloned().unwrap_or_default());
                let mut equal = vec![];
                let mut next = None;
                for k in columns {
                    match k.equal {
                        Some(value) => equal.push(value),
                        None => {
                            next = Some(k);
                            break;
                        }
                    }
                }
                let next = next.unwrap_or_default();
                let can_range = def.columns.get(equal.len()).is_some_and(|c| may_be_range(scan.table.type_of(*c)));
                let (low, high) = if can_range { (next.low, next.high) } else { (None, None) };
                if def.unique && equal.len() == def.columns.len() {
                    offer(100, Access::Index { index, equal, low: None, high: None });
                } else if !equal.is_empty() {
                    let range = low.is_some() as u32 + high.is_some() as u32;
                    offer(50 + 5 * equal.len() as u32 + range, Access::Index { index, equal, low, high });
                } else if def.columns.len() == 1 && next.list.is_some() {
                    offer(45, Access::IndexKeys { index, values: next.list.unwrap_or_default() });
                } else if def.columns.len() == 1 && next.array.is_some() {
                    if let Some(array) = next.array {
                        offer(45, Access::IndexArray { index, array });
                    }
                } else if low.is_some() || high.is_some() {
                    offer(if low.is_some() && high.is_some() { 25 } else { 4 }, Access::Index { index, equal, low, high });
                }
            }
            IndexKind::JsonPath(path) => {
                for condition in conditions {
                    let Expr::Compare { op: CompareOp::Eq, left, right } = condition else { continue };
                    for (path_side, value) in [(left, right), (right, left)] {
                        if is_value(value) && json_path(path_side, scan.offset + def.columns[0]).as_ref() == Some(path) {
                            offer(50, Access::Index { index, equal: vec![(**value).clone()], low: None, high: None });
                        }
                    }
                }
            }
            IndexKind::Gin => {
                let column = match def.columns[0].checked_sub(EXPRESSION) {
                    Some(i) => expressions[i].clone(),
                    None => Expr::Column(scan.offset + def.columns[0]),
                };
                for condition in conditions {
                    let Expr::Call(call) = condition else { continue };
                    let [document, value] = &call.args[..] else { continue };
                    if *scan.table.type_of(def.columns[0]) == SqlType::TsVector {
                        let query = if *document == column { value } else { document };
                        let is_search = matches!(call.function.0.name, "@@" | "ts_match_vq" | "ts_match_qv");
                        if is_search && (*document == column || *value == column) && is_value(query) {
                            offer(60, Access::Search { index, query: query.clone() });
                        }
                        continue;
                    }
                    if *document != column || !is_value(value) {
                        continue;
                    }
                    let keys = value.clone();
                    match call.function.0.name {
                        "@>" => offer(40, Access::Contains { index, value: keys }),
                        "?" | "?|" => offer(35, Access::HasKeys { index, keys, all: false }),
                        "?&" => offer(38, Access::HasKeys { index, keys, all: true }),
                        _ => {}
                    }
                }
            }
            IndexKind::FullText => {
                for condition in conditions {
                    let Expr::Call(call) = condition else { continue };
                    if let ("fts_match", [text, query]) = (call.function.0.name, &call.args[..]) {
                        if *text == Expr::Column(scan.offset + def.columns[0]) && is_value(query) {
                            offer(60, Access::Search { index, query: query.clone() });
                        }
                    }
                }
            }
        }
    }
    best.map(|b| b.1)
}

/// The path of `column ->> 'a'` or `column -> 'a' ->> 'b'` in the form `$.a.b`. `None` for keys that
/// this form cannot tell from a longer path.
pub fn json_path(e: &Expr, column: usize) -> Option<String> {
    fn steps(e: &Expr, column: usize, operator: &str) -> Option<String> {
        let Expr::Call(call) = e else { return None };
        let [document, Expr::Const(key)] = &call.args[..] else { return None };
        if call.function.0.name != operator {
            return None;
        }
        let path = if *document == Expr::Column(column) { "$".into() } else { steps(document, column, "->")? };
        match key {
            Value::Text(key) if dovetail_sql::is_path_key(key) => Some(format!("{path}.{key}")),
            _ => None,
        }
    }
    steps(e, column, "->>")
}

// ---------------------------------------------------------------------------------------------
// The last pass
// ---------------------------------------------------------------------------------------------

/// Fills in what is known only once a plan is complete: the columns that must be read, which
/// subqueries need the rows around them and what can be kept.
pub fn finish(plan: &mut Plan) {
    // A query of a WITH clause that is used only once need not be kept.
    let mut uses: HashMap<usize, usize> = HashMap::new();
    plan.any(&mut |p| {
        if let Plan::Cte { id, .. } = p {
            *uses.entry(*id).or_default() += 1;
        }
        false
    });
    prune(plan, None, &Uses { count: uses, finished: RefCell::default() }, true);
    read_whole(plan, true);
}

/// The queries of WITH clauses by their numbers.
struct Uses {
    count: HashMap<usize, usize>,
    /// Those that are kept, for the next place that uses them.
    finished: RefCell<HashMap<usize, Arc<Plan>>>,
}

/// Finds tables of which all rows are read, each with a look at another table. If they are many, that
/// one is put into memory at once, not only after many uses of its index.
fn read_whole(plan: &mut Plan, is_whole: bool) {
    if stack::is_low() {
        return stack::grow(|| read_whole(plan, is_whole));
    }
    let is_whole = match plan {
        Plan::Aggregate(_) | Plan::Window { .. } | Plan::Sort { .. } => true,
        Plan::Limit { .. } | Plan::Recursive { .. } => false,
        _ => is_whole,
    };
    if let (Plan::Source { source, .. }, true) = (&mut *plan, is_whole) {
        let scan = if let Source::Scan(scan) = &mut **source { Some(&mut **scan) } else { None };
        if let Some(Scan { table, access: Access::All, filter: Some(filter), offset, .. }) = scan {
            // Other conditions could leave few rows.
            let first = if let Expr::And(parts) = filter { parts.first_mut() } else { Some(filter) };
            let is_unique = |slot: usize| {
                let column = slot.wrapping_sub(*offset);
                table.key == Some(column) || table.indexes.iter().any(|i| i.unique && i.predicate.is_none() && i.columns == [column])
            };
            let subquery = match first {
                Some(Expr::Subquery(q)) => Some(q),
                Some(Expr::Not(e)) => if let Expr::Subquery(q) = &mut **e { Some(q) } else { None },
                _ => None,
            };
            if let Some(q) = subquery.filter(|q| q.kind == SubqueryKind::Exists) {
                // The same value is looked up only once.
                let is_new = matches!(q.outer[..], [(0, slot)] if is_unique(slot));
                if let (Some(Source::Lookup { direct: Some((_, limit)), .. }), true) = (only_source(&mut q.plan), is_new) {
                    if table.rows >= *limit {
                        *limit = 1;
                    }
                }
            }
        }
    }
    plan.children_mut(&mut |child| read_whole(child, is_whole));
}

/// The source of a plan that does nothing else with the rows than to choose columns.
fn only_source(plan: &mut Plan) -> Option<&mut Source> {
    match plan {
        Plan::Source { source, .. } => Some(source),
        Plan::Project { input, .. } | Plan::Limit { input, .. } | Plan::Truncate { input, .. } => only_source(input),
        _ => None,
    }
}

/// `wanted` are the columns of the result that somebody uses, or `None` for all. `once` if the plan
/// runs only once.
fn prune(plan: &mut Plan, wanted: Option<&Slots>, uses: &Uses, once: bool) {
    if stack::is_low() {
        return stack::grow(|| prune(plan, wanted, uses, once));
    }
    let mut own: Option<Slots> = wanted.cloned();
    let mut add = |more: &mut dyn Iterator<Item = &Expr>| {
        if let Some(slots) = &mut own {
            more.for_each(|e| slots.extend(slots_of(e)));
        }
    };
    match plan {
        Plan::Source { source, width } => {
            let mut slots = wanted.cloned().unwrap_or_else(|| (0..*width).collect());
            slots.extend(source_slots(source));
            prune_source(source, &slots, uses, once);
            if let (Source::Scan(scan), Some(wanted)) = (&mut **source, wanted) {
                scan.by_keys = by_keys(scan, wanted).map(Box::new);
            }
        }
        Plan::Values(_) | Plan::Working { .. } | Plan::Changed { .. } => {}
        Plan::Filter { input, condition } => {
            add(&mut std::iter::once(&*condition));
            prune(input, own.as_ref(), uses, once);
        }
        Plan::Project { input, exprs } => {
            if let Some(wanted) = wanted {
                for (i, e) in exprs.iter_mut().enumerate() {
                    if !wanted.contains(&i) && !e.is_volatile() {
                        *e = Expr::Const(Value::Null);
                    }
                }
            }
            let slots = exprs.iter().flat_map(slots_of).collect();
            prune(input, Some(&slots), uses, once);
        }
        Plan::ProjectSet { input, calls } => {
            add(&mut calls.iter().flat_map(|c| &c.args));
            prune(input, own.as_ref(), uses, once);
        }
        Plan::Aggregate(a) => {
            let of_calls = a.calls.iter().flat_map(|c| c.args.iter().chain(c.order.iter().map(|k| &k.expr)).chain(&c.filter));
            let slots = a.keys.iter().chain(of_calls).flat_map(slots_of).collect();
            prune(&mut a.input, Some(&slots), uses, once);
            let is_pure = |c: &AggregateCall| c.kind.is_pure() && c.args.iter().chain(c.order.iter().map(|k| &k.expr)).chain(&c.filter).all(Expr::is_pure);
            if a.keys.iter().all(Expr::is_pure) && a.calls.iter().all(is_pure) {
                read_in_place(&mut a.input);
            }
        }
        Plan::Window { input, windows, calls } => {
            for w in windows.iter() {
                add(&mut w.partition.iter().chain(w.order.iter().map(|k| &k.expr)).chain(w.limits.iter().flatten()));
            }
            add(&mut calls.iter().flat_map(|c| c.args.iter().chain(&c.filter)));
            prune(input, own.as_ref(), uses, once);
            read_in_place(input);
        }
        Plan::Sort { input, keys, .. } => {
            add(&mut keys.iter().map(|k| &k.expr));
            prune(input, own.as_ref(), uses, once);
            if keys.iter().all(|k| k.expr.is_pure()) {
                read_in_place(input);
            }
        }
        Plan::Limit { input, ties: keys, .. } => {
            add(&mut keys.iter().map(|k| &k.expr));
            prune(input, own.as_ref(), uses, once);
        }
        Plan::Lock { input, tables } => {
            if let Some(slots) = &mut own {
                slots.extend(tables.iter().map(|t| t.slot));
            }
            prune(input, own.as_ref(), uses, once);
        }
        Plan::DistinctOn { input, keys } => {
            add(&mut keys.iter());
            prune(input, own.as_ref(), uses, once);
        }
        Plan::Truncate { input, .. } | Plan::Distinct(input, _) => prune(input, None, uses, once),
        Plan::SetOperation { left, right, .. } => {
            prune(left, None, uses, once);
            prune(right, None, uses, once);
        }
        Plan::Recursive { base, step, .. } => {
            prune(base, None, uses, once);
            prune(step, None, uses, false);
        }
        Plan::Cte { id, plan, cached, .. } => {
            if once && uses.count.get(id) == Some(&1) && !plan.is_volatile() {
                *cached = false;
            }
            if !*cached {
                prune(Arc::make_mut(plan), None, uses, once);
            } else {
                let known = uses.finished.borrow().get(id).cloned();
                *plan = known.unwrap_or_else(|| {
                    let mut own = (**plan).clone();
                    prune(&mut own, None, uses, true);
                    read_whole(&mut own, true);
                    let own = Arc::new(own);
                    uses.finished.borrow_mut().insert(*id, own.clone());
                    own
                });
            }
        }
    }
    own_subqueries(plan, uses);
}

/// What is left to read and to check if the keys of an index show that conditions hold. Only for types whose
/// keys hold the whole value.
fn by_keys(scan: &Scan, wanted: &Slots) -> Option<ByKeys> {
    let Access::Index { index, equal, low, high } = &scan.access else { return None };
    let index = &scan.table.indexes[*index];
    let is_exact = |ty: &SqlType| {
        use SqlType::*;
        matches!(ty, Text | Varchar(_) | Int2 | Int4 | Int8 | Date | Time(_) | Timestamp(_) | TimestampTz(_))
    };
    let is_known = |e: &Expr, value: &Expr| {
        equal.iter().zip(&index.columns).any(|(known, column)| {
            known == value
                && match (&index.kind, column.checked_sub(EXPRESSION)) {
                    (IndexKind::JsonPath(path), _) => json_path(e, scan.offset + column).as_ref() == Some(path),
                    (IndexKind::BTree, Some(i)) => {
                        let (own, ty) = &scan.table.expressions[i];
                        is_exact(ty) && own.clone().moved(scan.offset) == *e
                    }
                    _ => false,
                }
        })
    };
    // Numbers and times in columns. All rows between the ends of a range have the values that it asks for.
    let is_number = |ty: &SqlType| {
        use SqlType::*;
        matches!(ty, Int2 | Int4 | Int8 | Date | Time(_) | Timestamp(_) | TimestampTz(_))
    };
    let holds = |c: &Expr| {
        let Expr::Compare { op, left, right } = c else { return false };
        if *op == CompareOp::Eq && (is_known(left, right) || is_known(right, left)) {
            return true;
        }
        [(left, *op, right), (right, op.flipped(), left)].into_iter().any(|(own, op, value)| {
            let at = index.columns.iter().position(|c| **own == Expr::Column(scan.offset + c));
            let Some(at) = at.filter(|at| index.kind == IndexKind::BTree && is_number(scan.table.type_of(index.columns[*at]))) else {
                return false;
            };
            let is_end = |end: &Limit<Expr>, with: CompareOp, without: CompareOp| {
                at == equal.len() && end.as_ref().is_some_and(|(end, inclusive)| *end == **value && op == if *inclusive { with } else { without })
            };
            op == CompareOp::Eq && equal.get(at) == Some(&**value)
                || is_end(low, CompareOp::Ge, CompareOp::Gt)
                || is_end(high, CompareOp::Le, CompareOp::Lt)
        })
    };
    let (mut conditions, count) = (vec![], scan.table.columns.len());
    scan.filter.clone()?.split(&mut conditions);
    let before = conditions.len();
    conditions.retain(|c| !holds(c));
    // The plans of subqueries are only made ready in the filter itself.
    if conditions.len() == before || conditions.iter().any(Expr::has_subquery) {
        return None;
    }
    let filter = Expr::all(conditions);
    let mut slots = wanted.clone();
    slots.extend(filter.iter().flat_map(slots_of));
    let columns = (0..count).filter(|c| slots.contains(&(scan.offset + c))).collect();
    Some(ByKeys { columns, filter })
}

/// The slots that the expressions of a source use.
fn source_slots(source: &Source) -> Slots {
    let mut used = Slots::new();
    source.exprs(&mut |e, depth| {
        e.any(&mut |e, more| {
            match e {
                Expr::Column(i) if depth + more == 0 => {
                    used.insert(*i);
                }
                Expr::Outer { level, index } if *level == depth + more => {
                    used.insert(*index);
                }
                _ => {}
            }
            false
        });
    });
    used
}

fn prune_source(source: &mut Source, slots: &Slots, uses: &Uses, once: bool) {
    if stack::is_low() {
        return stack::grow(|| prune_source(source, slots, uses, once));
    }
    match source {
        Source::Nothing | Source::Functions { .. } => {}
        Source::Filter { source, .. } => prune_source(source, slots, uses, once),
        Source::Scan(scan) => {
            let key = scan.table.key.map(|k| k + scan.offset);
            // The rows with a key or in a range of keys need no check of it. Before this step the access path may still change.
            if let (Access::Keys(_) | Access::KeyRange { .. }, true) = (&scan.access, scan.filter.is_some()) {
                let is_checked = |c: &Expr| {
                    let (Expr::Compare { op, left, right }, Some(key)) = (c, key) else { return false };
                    let is_key = |e: &Expr| matches!(e, Expr::Column(i) if *i == key);
                    let (op, value) = match () {
                        _ if is_key(left) => (*op, &**right),
                        _ if is_key(right) => (op.flipped(), &**left),
                        _ => return false,
                    };
                    let is_limit = |limit: &Limit<Expr>, inclusive| limit.as_ref().is_some_and(|l| l.0 == *value && l.1 == inclusive);
                    match (&scan.access, op) {
                        (Access::Keys(found), CompareOp::Eq) => matches!(&found[..], [one] if one == value),
                        (Access::KeyRange { low, .. }, CompareOp::Gt | CompareOp::Ge) => is_limit(low, op == CompareOp::Ge),
                        (Access::KeyRange { high, .. }, CompareOp::Lt | CompareOp::Le) => is_limit(high, op == CompareOp::Le),
                        _ => false,
                    }
                };
                let mut conditions = vec![];
                scan.filter.take().into_iter().for_each(|filter| filter.split(&mut conditions));
                conditions.retain(|c| !is_checked(c));
                scan.filter = Expr::all(conditions);
            }
            let count = scan.table.columns.len();
            let filter = scan.filter.as_ref().map(slots_of).unwrap_or_default();
            let columns = || (0..count).filter(|c| slots.contains(&(scan.offset + c)));
            let (first, rest): (Vec<_>, Vec<_>) = columns().partition(|c| filter.contains(&(scan.offset + c)));
            scan.filter_columns = first.len();
            scan.columns = first.into_iter().chain(rest).collect();
        }
        Source::Query { plan, offset, width, lateral, .. } => {
            let wanted: Slots = (0..*width).filter(|i| slots.contains(&(*offset + i))).collect();
            *lateral = plan.outer_columns().iter().any(|(level, _)| *level == 0);
            prune(plan, Some(&wanted), uses, once && !*lateral);
        }
        Source::Join(join) => {
            let used = |source: &Source| filled(source).intersection(slots).copied().collect::<Vec<_>>();
            (join.left_slots, join.right_slots) = (used(&join.left), used(&join.right));
            // The rows are only kept if they are the same every time.
            let mut fixed = true;
            join.right.exprs(&mut |e, depth| e.outer_columns(&mut |level, _| fixed &= level <= depth));
            let mut has_working = false;
            walk(&join.right, &mut |plan| has_working |= plan.uses_working_rows());
            if !fixed || has_working {
                join.id = None;
            }
            prune_source(&mut join.left, slots, uses, once);
            prune_source(&mut join.right, slots, uses, once && !join.dependent);
            // The first rows of the left side are read twice if there are more of them.
            let mut is_volatile = false;
            join.left.exprs(&mut |e, _| is_volatile |= e.is_volatile());
            if join.few.as_ref().is_some_and(|few| !few.is_left && (is_volatile || !is_repeatable(&join.left))) {
                join.few = None;
            }
            if let Some(few) = &mut join.few {
                prune_source(&mut few.scan, slots, uses, false);
            }
            // This side is read into memory before the other one.
            if !join.dependent && join.keys.iter().all(|k| k.1.is_pure()) {
                read_source_in_place(&mut join.right);
            }
        }
        Source::Lookup { source, direct, slots: own, keys, .. } => {
            own.retain(|s| slots.contains(s));
            if let Some((scan, _)) = direct {
                prune_source(scan, slots, uses, once);
            }
            prune_source(source, slots, uses, once);
            // It is read into memory before anything else happens.
            if keys.iter().all(Expr::is_pure) {
                read_source_in_place(source);
            }
        }
    }
}

fn walk(source: &Source, f: &mut dyn FnMut(&Plan)) {
    if stack::is_low() {
        return stack::grow(|| walk(source, f));
    }
    match source {
        Source::Query { plan, .. } => f(plan),
        Source::Join(join) => {
            walk(&join.left, f);
            walk(&join.right, f);
        }
        Source::Filter { source, .. } | Source::Lookup { source, .. } => walk(source, f),
        _ => {}
    }
}

/// Finishes the subqueries in the expressions of a plan, but not those of the plans inside it.
fn own_subqueries(plan: &mut Plan, uses: &Uses) {
    plan.own_exprs_mut(&mut |e| {
        e.each_subquery_mut(&mut |q| {
            // EXISTS uses no columns at all.
            let none = Slots::new();
            prune(&mut q.plan, (q.kind == SubqueryKind::Exists).then_some(&none), uses, false);
            q.outer = q.plan.outer_columns();
            q.cached = !q.plan.uses_working_rows() && (q.outer.is_empty() || !q.plan.is_volatile());
        });
    });
}

/// Marks the tables whose rows go through nothing that needs the database, up to a step that keeps
/// them. A scan has pages locked while it gives out such rows, so nothing may read a table meanwhile.
fn read_in_place(plan: &mut Plan) {
    if stack::is_low() {
        return stack::grow(|| read_in_place(plan));
    }
    match plan {
        Plan::Source { source, .. } => read_source_in_place(source),
        Plan::Filter { input, condition } if condition.is_pure() => read_in_place(input),
        Plan::Project { input, exprs } if exprs.iter().all(Expr::is_pure) => read_in_place(input),
        Plan::Distinct(input, _) | Plan::Truncate { input, .. } => read_in_place(input),
        _ => {}
    }
}

fn read_source_in_place(source: &mut Source) {
    if stack::is_low() {
        return stack::grow(|| read_source_in_place(source));
    }
    let is_pure = |e: &Option<Expr>| e.as_ref().is_none_or(Expr::is_pure);
    match source {
        Source::Scan(scan) => scan.in_place = is_pure(&scan.filter),
        Source::Filter { source, condition } if condition.is_pure() => read_source_in_place(source),
        Source::Query { plan, filter, .. } if is_pure(filter) => read_in_place(plan),
        Source::Join(join) if is_pure(&join.on) => {
            if join.takes_apart() {
                read_source_in_place(&mut join.left);
            } else if join.dependent {
                // The right side is read for every row of the left one.
                read_source_in_place(&mut join.right);
            } else if join.keys.iter().all(|k| k.0.is_pure()) {
                read_source_in_place(&mut join.left);
                if let Some(few) = &mut join.few {
                    read_source_in_place(&mut few.scan);
                }
            }
        }
        _ => {}
    }
}
