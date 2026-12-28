//! GROUP BY and what a query can use after it.

use std::collections::HashMap;

use dovetail_common::stack;
use dovetail_common::{Result, SqlType, Value};
use dovetail_sql::{Expr as Ast, Literal, SelectStmt};

use super::{check_groupable, error, Analyzer, Ctes, Ctx, Found, Frame, Place, Typed};
use crate::func::aggregate::Aggregate;
use crate::plan::*;

pub(super) struct Grouping {
    keys: Vec<Expr>,
    /// Those that are values of type `char` without a length.
    blanks: Vec<Expr>,
    sets: Vec<Vec<bool>>,
}

impl Analyzer<'_> {
    /// Finds the keys of GROUP BY. `outputs` are the columns of the select list.
    pub(super) fn grouping(&self, stmt: &SelectStmt, outputs: &[(&str, &Expr, &SqlType)], frame: &Frame, ctes: &Ctes) -> Result<Grouping> {
        let mut keys: Vec<Expr> = vec![];
        let mut blanks: Vec<Expr> = vec![];
        let mut add = |e: &Ast| -> Result<usize> {
            let mut ctx = Ctx::new(frame, ctes, Place::Clause("GROUP BY"));
            let is_column = |name: &str| frame.visible.iter().any(|c| c.name == name);
            let (key, ty) = match e {
                Ast::Literal(Literal::Int(n)) => {
                    let (_, key, ty) = outputs[self.position(*n, outputs.len(), "GROUP BY")?];
                    (key.clone(), ty.clone())
                }
                Ast::Literal(Literal::String(_) | Literal::Number(_)) => return error("42601", "non-integer constant in GROUP BY"),
                // A column of a table comes before one of the result.
                Ast::Column { table: None, name, .. } if !is_column(name) && outputs.iter().any(|o| o.0 == name) => {
                    let mut same = outputs.iter().filter(|o| o.0 == name);
                    let (_, first, ty) = *same.next().unwrap();
                    if same.any(|o| o.1 != first) {
                        return error("42702", format!("GROUP BY \"{name}\" is ambiguous"));
                    }
                    (first.clone(), ty.clone())
                }
                _ => {
                    let Typed { expr, ty } = self.expr(e, &mut ctx)?;
                    check_groupable(&ty)?;
                    let settled = if ty == SqlType::Unknown { SqlType::Text } else { ty.clone() };
                    (if ty == SqlType::Unknown { self.convert(Typed::new(expr, ty), &SqlType::Text, false)? } else { expr }, settled)
                }
            };
            let mut wrong = None;
            key.any(&mut |e, _| {
                match e {
                    Expr::AggregateRef(_) | Expr::Grouping { .. } => wrong = Some(("42803", "aggregate functions are not allowed in GROUP BY")),
                    Expr::WindowRef(_) => wrong = Some(("42P20", "window functions are not allowed in GROUP BY")),
                    Expr::SetRef(_) => wrong = Some(("0A000", "set-returning functions are not supported in GROUP BY")),
                    _ => {}
                }
                wrong.is_some()
            });
            if let Some((code, message)) = wrong {
                return error(code, message);
            }
            if ty == SqlType::Char(None) {
                blanks.push(key.clone());
            }
            Ok(keys.iter().position(|k| *k == key).unwrap_or_else(|| {
                keys.push(key);
                keys.len() - 1
            }))
        };
        let mut sets: Vec<Vec<usize>> = vec![];
        match &stmt.grouping_sets {
            Some(all) => {
                for set in all {
                    sets.push(set.iter().map(&mut add).collect::<Result<_>>()?);
                }
            }
            None => sets.push(stmt.group_by.iter().map(&mut add).collect::<Result<_>>()?),
        }
        let sets = sets.iter().map(|set| (0..keys.len()).map(|k| set.contains(&k)).collect()).collect();
        Ok(Grouping { keys, blanks, sets })
    }

    /// Adds the step that groups, and makes all expressions of the steps after it use its results.
    pub(super) fn grouped(
        &self,
        input: Plan,
        mut grouping: Grouping,
        exprs: &mut [Expr],
        mut having: Option<Expr>,
        found: &mut Found,
        frame: &Frame,
    ) -> Result<(Plan, usize)> {
        let mut later: Vec<&mut Expr> = exprs.iter_mut().chain(&mut having).collect();
        for window in &mut found.windows {
            later.extend(&mut window.partition);
            later.extend(window.order.iter_mut().map(|k| &mut k.expr));
            later.extend(window.limits.iter_mut().flatten());
        }
        later.extend(found.window_calls.iter_mut().flat_map(|c| c.args.iter_mut().chain(&mut c.filter)));
        later.extend(found.sets.iter_mut().flat_map(|s| &mut s.args));

        // Columns of a table whose primary key is among the keys have one value for every group.
        let mut free = vec![];
        for e in &later {
            ungrouped(e, 0, &grouping.keys, &mut free);
        }
        for slot in free {
            let table = frame.rels.iter().find_map(|r| {
                let (table, offset) = r.table.as_ref()?;
                (*offset..offset + table.columns.len()).contains(&slot).then_some((table, *offset))
            });
            let keys: Option<Vec<usize>> = table.filter(|(t, _)| !t.primary_key.is_empty()).and_then(|(table, offset)| {
                let position = |c: &usize| grouping.keys.iter().position(|k| *k == Expr::Column(offset + c));
                table.primary_key.iter().map(position).collect()
            });
            let Some(keys) = keys else {
                let of_rel = |r: &super::Rel| {
                    let column = r.columns.iter().find(|c| c.value.expr == Expr::Column(slot))?;
                    Some(if r.name.is_empty() { column.name.clone() } else { format!("{}.{}", r.name, column.name) })
                };
                let name = frame.rels.iter().find_map(of_rel).unwrap_or_default();
                return error("42803", format!("column \"{name}\" must appear in the GROUP BY clause or be used in an aggregate function"));
            };
            if !grouping.keys.contains(&Expr::Column(slot)) {
                grouping.keys.push(Expr::Column(slot));
                grouping.sets.iter_mut().for_each(|set| set.push(keys.iter().all(|k| set[*k])));
            }
        }

        let Grouping { keys, blanks, sets } = grouping;
        // A group shows the first of its values that are equal but for the blanks at the end. With several
        // sets, a key is not part of all of them, and then the value without blanks must do.
        let mut shown = HashMap::new();
        for key in blanks.iter().filter(|k| sets.len() == 1 && !k.is_volatile()) {
            if let Some(at) = keys.iter().position(|k| k == key) {
                shown.insert(at, keys.len() + found.aggregates.len());
                let (args, ty) = (vec![key.clone()], SqlType::Char(None));
                let kind = Aggregate::AnyValue;
                found.aggregates.push(AggregateCall { kind, args, types: vec![ty.clone()], ret: ty, distinct: false, order: vec![], filter: None });
            }
        }
        let (key_count, call_count) = (keys.len(), found.aggregates.len());
        let mut masks = vec![];
        for args in &found.groupings {
            let positions: Option<Vec<usize>> = args.iter().map(|a| keys.iter().position(|k| k == a)).collect();
            let Some(positions) = positions else {
                return error("42803", "arguments to GROUPING must be grouping expressions of the associated query level");
            };
            let mask = |set: &Vec<bool>| positions.iter().fold(0i64, |mask, p| mask << 1 | !set[*p] as i64);
            masks.push(sets.iter().map(mask).collect::<Vec<_>>());
        }
        for e in later {
            let mut misplaced = false;
            e.replace(&mut |e, depth| {
                if let Some(at) = position(&keys, e, depth) {
                    return Some(Expr::at(depth, shown.get(&at).copied().unwrap_or(at)));
                }
                match e {
                    Expr::AggregateRef(i) => Some(Expr::at(depth, key_count + i)),
                    Expr::Grouping { column, values } if values.is_empty() => {
                        misplaced |= depth > 0;
                        Some(Expr::Grouping { column: key_count + call_count, values: masks[*column].clone() })
                    }
                    _ => None,
                }
            });
            if misplaced {
                return error("0A000", "GROUPING inside of a subquery is not supported");
            }
        }
        let calls = std::mem::take(&mut found.aggregates);
        let same = |k: Expr| if blanks.contains(&k) { self.groupable(k, &SqlType::Char(None)) } else { Ok(k) };
        let keys = keys.into_iter().map(same).collect::<Result<_>>()?;
        let mut plan = Plan::Aggregate(Box::new(AggregatePlan { input, keys, sets, calls }));
        if let Some(condition) = having {
            plan = Plan::Filter { input: Box::new(plan), condition };
        }
        Ok((plan, key_count + call_count + 1))
    }
}

/// The key that an expression is, seen from `depth` rows further in.
fn position(keys: &[Expr], e: &Expr, depth: usize) -> Option<usize> {
    if stack::is_low() {
        return stack::grow(|| position(keys, e, depth));
    }
    // Constants stay as they are.
    if matches!(e, Expr::Const(_) | Expr::Param(_)) {
        return None;
    }
    keys.iter().position(|k| if depth == 0 { k == e } else { k.clone().shifted(depth) == *e })
}

/// Collects the slots that are used outside of keys and aggregates.
fn ungrouped(e: &Expr, depth: usize, keys: &[Expr], out: &mut Vec<usize>) {
    if stack::is_low() {
        return stack::grow(|| ungrouped(e, depth, keys, out));
    }
    if position(keys, e, depth).is_some() {
        return;
    }
    match e {
        Expr::Const(Value::Null) => {}
        Expr::Column(i) if depth == 0 => out.push(*i),
        Expr::Outer { level, index } if *level == depth => out.push(*index),
        _ => e.children(&mut |child, more| ungrouped(child, depth + more, keys, out)),
    }
}
