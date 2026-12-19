use std::cmp::Ordering;

use dovetail_common::{DovetailError, Result, Value};
use dovetail_sql::{Expr, SelectItem, SelectStmt, WindowFrame, WindowFrameBound, WindowSpec};

use crate::exec::expr::{
    bind_expr, compare_order_by_values, compare_values, eval_bound, RowLayout,
};
use crate::exec::hash_join::{FxHashMap, HashKey};
use crate::Database;

/// Returns true if any expression in `projection` contains a Window Function (`OVER (...)`).
pub fn has_window_functions(projection: &[SelectItem]) -> bool {
    projection.iter().any(|item| match item {
        SelectItem::Expr { expr, .. } => expr_has_window(expr),
        _ => false,
    })
}

pub fn expr_has_window(e: &Expr) -> bool {
    match e {
        Expr::Function { over: Some(_), .. } => true,
        Expr::Function { args, .. } => args.iter().any(expr_has_window),
        Expr::BinaryOp { left, right, .. } => expr_has_window(left) || expr_has_window(right),
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            expr_has_window(expr)
        }
        Expr::Between {
            expr, low, high, ..
        } => expr_has_window(expr) || expr_has_window(low) || expr_has_window(high),
        Expr::Like { expr, pattern, .. } => expr_has_window(expr) || expr_has_window(pattern),
        Expr::InList { expr, list, .. } => {
            expr_has_window(expr) || list.iter().any(expr_has_window)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand.as_deref().map_or(false, expr_has_window)
                || when_then
                    .iter()
                    .any(|(w, t)| expr_has_window(w) || expr_has_window(t))
                || else_expr.as_deref().map_or(false, expr_has_window)
        }
        _ => false,
    }
}

struct WindowCall {
    name: String,
    args: Vec<Expr>,
    over: WindowSpec,
}

fn rewrite_window_calls(expr: &Expr, calls: &mut Vec<WindowCall>) -> Expr {
    match expr {
        Expr::Function {
            name,
            args,
            over: Some(spec),
            ..
        } => {
            let idx = calls.len();
            calls.push(WindowCall {
                name: name.to_ascii_lowercase(),
                args: args.clone(),
                over: spec.clone(),
            });
            Expr::Column {
                table: Some("__win".into()),
                name: format!("w{}", idx),
            }
        }
        Expr::Function {
            name,
            args,
            distinct,
            filter,
            over: None,
        } => Expr::Function {
            name: name.clone(),
            args: args
                .iter()
                .map(|a| rewrite_window_calls(a, calls))
                .collect(),
            distinct: *distinct,
            filter: filter.clone(),
            over: None,
        },
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(rewrite_window_calls(left, calls)),
            op: *op,
            right: Box::new(rewrite_window_calls(right, calls)),
        },
        Expr::UnaryOp { op, expr } => Expr::UnaryOp {
            op: *op,
            expr: Box::new(rewrite_window_calls(expr, calls)),
        },
        Expr::Cast { expr, data_type } => Expr::Cast {
            expr: Box::new(rewrite_window_calls(expr, calls)),
            data_type: *data_type,
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(rewrite_window_calls(expr, calls)),
            negated: *negated,
        },
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Expr::Case {
            operand: operand
                .as_ref()
                .map(|o| Box::new(rewrite_window_calls(o, calls))),
            when_then: when_then
                .iter()
                .map(|(w, t)| {
                    (
                        rewrite_window_calls(w, calls),
                        rewrite_window_calls(t, calls),
                    )
                })
                .collect(),
            else_expr: else_expr
                .as_ref()
                .map(|e| Box::new(rewrite_window_calls(e, calls))),
        },
        other => other.clone(),
    }
}

fn resolve_frame_range(
    frame: Option<&WindowFrame>,
    pos: usize,
    plen: usize,
    has_order_by: bool,
) -> Option<(usize, usize)> {
    if plen == 0 {
        return None;
    }
    let Some(fr) = frame else {
        return if has_order_by {
            Some((0, pos))
        } else {
            Some((0, plen - 1))
        };
    };
    let start_i: isize = match fr.start {
        WindowFrameBound::UnboundedPreceding => 0,
        WindowFrameBound::Preceding(k) => pos as isize - k as isize,
        WindowFrameBound::CurrentRow => pos as isize,
        WindowFrameBound::Following(k) => pos as isize + k as isize,
        WindowFrameBound::UnboundedFollowing => (plen - 1) as isize,
    };
    let end_i: isize = match fr.end {
        WindowFrameBound::UnboundedPreceding => 0,
        WindowFrameBound::Preceding(k) => pos as isize - k as isize,
        WindowFrameBound::CurrentRow => pos as isize,
        WindowFrameBound::Following(k) => pos as isize + k as isize,
        WindowFrameBound::UnboundedFollowing => (plen - 1) as isize,
    };
    if end_i < 0 || start_i >= plen as isize || start_i > end_i {
        return None;
    }
    let lo = start_i.max(0) as usize;
    let hi = end_i.min((plen - 1) as isize) as usize;
    Some((lo, hi))
}

fn eval_single_window(
    db: &Database,
    call: &WindowCall,
    layout: &RowLayout,
    rows: &[Vec<Value>],
    params: &[Value],
) -> Result<Vec<Value>> {
    let n = rows.len();
    let mut results = vec![Value::Null; n];
    if n == 0 {
        return Ok(results);
    }

    // 1. Partition row indices by `PARTITION BY` expressions
    let mut partitions: Vec<Vec<usize>> = if call.over.partition_by.is_empty() {
        vec![(0..n).collect()]
    } else {
        let mut bound_parts = Vec::with_capacity(call.over.partition_by.len());
        for pe in &call.over.partition_by {
            bound_parts.push(bind_expr(pe, layout, params)?);
        }
        let mut part_map: FxHashMap<HashKey, usize> =
            FxHashMap::with_capacity_and_hasher(32, Default::default());
        let mut part_lists: Vec<Vec<usize>> = Vec::new();
        for (row_idx, row) in rows.iter().enumerate() {
            let key = if bound_parts.len() == 1 {
                HashKey::from_value(&eval_bound(&bound_parts[0], row, &db.json_dict)?)
            } else {
                let mut tup = Vec::with_capacity(bound_parts.len());
                for bp in &bound_parts {
                    tup.push(HashKey::from_value(&eval_bound(bp, row, &db.json_dict)?));
                }
                HashKey::Tuple(tup)
            };
            if let Some(&pidx) = part_map.get(&key) {
                part_lists[pidx].push(row_idx);
            } else {
                let pidx = part_lists.len();
                part_map.insert(key, pidx);
                part_lists.push(vec![row_idx]);
            }
        }
        part_lists
    };

    // 2. Bind `ORDER BY` expressions once
    let mut bound_ob = Vec::with_capacity(call.over.order_by.len());
    for ob in &call.over.order_by {
        bound_ob.push((bind_expr(&ob.expr, layout, params)?, ob.desc, ob.nulls_first));
    }

    // 3. Bind argument expressions once (handling `*` in `COUNT(*)`)
    let is_star_arg = call.args.first().map_or(
        false,
        |a| matches!(a, Expr::Column { table: None, name } if name == "*"),
    );
    let mut bound_args = Vec::new();
    if !is_star_arg {
        for a in &call.args {
            bound_args.push(bind_expr(a, layout, params)?);
        }
    }

    // 4. Evaluate each partition independently!
    for part in &mut partitions {
        // Compute order keys for every row in this partition
        let mut ord_keys: Vec<Vec<Value>> = Vec::with_capacity(part.len());
        if !bound_ob.is_empty() {
            let mut keyed: Vec<(usize, Vec<Value>)> = Vec::with_capacity(part.len());
            for &ridx in part.iter() {
                let mut ks = Vec::with_capacity(bound_ob.len());
                for (be, _, _) in &bound_ob {
                    ks.push(eval_bound(be, &rows[ridx], &db.json_dict)?);
                }
                keyed.push((ridx, ks));
            }
            keyed.sort_by(|a, b| {
                for (i, (_, desc, nulls_first)) in bound_ob.iter().enumerate() {
                    let ord = compare_order_by_values(&a.1[i], &b.1[i], *desc, *nulls_first);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
                Ordering::Equal
            });
            part.clear();
            for (ridx, ks) in keyed {
                part.push(ridx);
                ord_keys.push(ks);
            }
        }

        let plen = part.len();
        match call.name.as_str() {
            "row_number" => {
                for (pos, &ridx) in part.iter().enumerate() {
                    results[ridx] = Value::Int64((pos + 1) as i64);
                }
            }
            "rank" => {
                let mut cur_rank = 1i64;
                for (pos, &ridx) in part.iter().enumerate() {
                    if pos > 0 && !ord_keys.is_empty() && ord_keys[pos] != ord_keys[pos - 1] {
                        cur_rank = (pos + 1) as i64;
                    }
                    results[ridx] = Value::Int64(cur_rank);
                }
            }
            "dense_rank" => {
                let mut cur_rank = 1i64;
                for (pos, &ridx) in part.iter().enumerate() {
                    if pos > 0 && !ord_keys.is_empty() && ord_keys[pos] != ord_keys[pos - 1] {
                        cur_rank += 1;
                    }
                    results[ridx] = Value::Int64(cur_rank);
                }
            }
            "lag" | "lead" => {
                if bound_args.is_empty() {
                    return Err(DovetailError::InvalidArgument(format!(
                        "{}() requires at least 1 argument",
                        call.name
                    )));
                }
                let is_lag = call.name == "lag";
                let mut arg_vals = Vec::with_capacity(plen);
                for &ridx in part.iter() {
                    arg_vals.push(eval_bound(&bound_args[0], &rows[ridx], &db.json_dict)?);
                }
                for (pos, &ridx) in part.iter().enumerate() {
                    let offset: usize = if bound_args.len() >= 2 {
                        match eval_bound(&bound_args[1], &rows[ridx], &db.json_dict)? {
                            Value::Int64(k) if k >= 0 => k as usize,
                            _ => 1,
                        }
                    } else {
                        1
                    };
                    let target_pos = if is_lag {
                        pos.checked_sub(offset)
                    } else {
                        let tp = pos + offset;
                        if tp < plen { Some(tp) } else { None }
                    };
                    results[ridx] = match target_pos {
                        Some(tp) => arg_vals[tp].clone(),
                        None => {
                            if bound_args.len() >= 3 {
                                eval_bound(&bound_args[2], &rows[ridx], &db.json_dict)?
                            } else {
                                Value::Null
                            }
                        }
                    };
                }
            }
            "ntile" => {
                let buckets: usize = if !bound_args.is_empty() {
                    match eval_bound(&bound_args[0], &rows[part[0]], &db.json_dict)? {
                        Value::Int64(n) if n >= 1 => n as usize,
                        _ => {
                            return Err(DovetailError::InvalidArgument(
                                "NTILE(n) requires a positive integer".into(),
                            ));
                        }
                    }
                } else {
                    return Err(DovetailError::InvalidArgument(
                        "NTILE(n) requires 1 argument".into(),
                    ));
                };
                let base_size = plen / buckets;
                let extra = plen % buckets;
                let mut cur_bucket = 1usize;
                let mut in_bucket = 0usize;
                for &ridx in part.iter() {
                    let cap = if cur_bucket <= extra {
                        base_size + 1
                    } else {
                        base_size
                    };
                    results[ridx] = Value::Int64(cur_bucket as i64);
                    in_bucket += 1;
                    if in_bucket >= cap && cur_bucket < buckets {
                        cur_bucket += 1;
                        in_bucket = 0;
                    }
                }
            }
            "percent_rank" => {
                if plen <= 1 {
                    for &ridx in part.iter() {
                        results[ridx] = Value::Float64(0.0);
                    }
                } else {
                    let mut cur_rank = 1usize;
                    let denom = (plen - 1) as f64;
                    for (pos, &ridx) in part.iter().enumerate() {
                        if pos > 0 && !ord_keys.is_empty() && ord_keys[pos] != ord_keys[pos - 1] {
                            cur_rank = pos + 1;
                        }
                        results[ridx] = Value::Float64((cur_rank - 1) as f64 / denom);
                    }
                }
            }
            "cume_dist" => {
                let denom = plen as f64;
                let mut pos = 0usize;
                while pos < plen {
                    let mut end = pos + 1;
                    if !ord_keys.is_empty() {
                        while end < plen && ord_keys[end] == ord_keys[pos] {
                            end += 1;
                        }
                    } else {
                        end = plen;
                    }
                    let cd = end as f64 / denom;
                    for p in pos..end {
                        results[part[p]] = Value::Float64(cd);
                    }
                    pos = end;
                }
            }
            "first_value" => {
                if bound_args.is_empty() {
                    return Err(DovetailError::InvalidArgument(
                        "FIRST_VALUE() requires 1 argument".into(),
                    ));
                }
                let mut vals = Vec::with_capacity(plen);
                for &ridx in part.iter() {
                    vals.push(eval_bound(&bound_args[0], &rows[ridx], &db.json_dict)?);
                }
                for (pos, &ridx) in part.iter().enumerate() {
                    results[ridx] = match resolve_frame_range(
                        call.over.frame.as_ref(),
                        pos,
                        plen,
                        !bound_ob.is_empty(),
                    ) {
                        Some((lo, _)) => vals[lo].clone(),
                        None => Value::Null,
                    };
                }
            }
            "last_value" => {
                if bound_args.is_empty() {
                    return Err(DovetailError::InvalidArgument(
                        "LAST_VALUE() requires 1 argument".into(),
                    ));
                }
                let mut vals = Vec::with_capacity(plen);
                for &ridx in part.iter() {
                    vals.push(eval_bound(&bound_args[0], &rows[ridx], &db.json_dict)?);
                }
                for (pos, &ridx) in part.iter().enumerate() {
                    results[ridx] = match resolve_frame_range(
                        call.over.frame.as_ref(),
                        pos,
                        plen,
                        !bound_ob.is_empty(),
                    ) {
                        Some((_, hi)) => vals[hi].clone(),
                        None => Value::Null,
                    };
                }
            }
            "nth_value" => {
                if bound_args.len() < 2 {
                    return Err(DovetailError::InvalidArgument(
                        "NTH_VALUE(expr, n) requires 2 arguments".into(),
                    ));
                }
                let mut vals = Vec::with_capacity(plen);
                for &ridx in part.iter() {
                    vals.push(eval_bound(&bound_args[0], &rows[ridx], &db.json_dict)?);
                }
                for (pos, &ridx) in part.iter().enumerate() {
                    let n_1: usize = match eval_bound(&bound_args[1], &rows[ridx], &db.json_dict)? {
                        Value::Int64(k) if k >= 1 => k as usize,
                        _ => {
                            results[ridx] = Value::Null;
                            continue;
                        }
                    };
                    results[ridx] = match resolve_frame_range(
                        call.over.frame.as_ref(),
                        pos,
                        plen,
                        !bound_ob.is_empty(),
                    ) {
                        Some((lo, hi)) if lo + n_1 - 1 <= hi => vals[lo + n_1 - 1].clone(),
                        _ => Value::Null,
                    };
                }
            }
            "sum" | "count" | "avg" | "min" | "max" => {
                let mut vals = Vec::with_capacity(plen);
                for &ridx in part.iter() {
                    let v = if is_star_arg || bound_args.is_empty() {
                        Value::Int64(1)
                    } else {
                        eval_bound(&bound_args[0], &rows[ridx], &db.json_dict)?
                    };
                    vals.push(v);
                }

                let compute_slice = |slice: &[Value]| -> Value {
                    match call.name.as_str() {
                        "count" => {
                            let c = if is_star_arg {
                                slice.len() as i64
                            } else {
                                slice.iter().filter(|v| !matches!(v, Value::Null)).count() as i64
                            };
                            Value::Int64(c)
                        }
                        "sum" => {
                            let mut has_any = false;
                            let mut is_float = false;
                            let mut is_dec = false;
                            let mut si = 0i64;
                            let mut sf = 0.0f64;
                            let mut sd = dovetail_common::Decimal::from_i64(0);
                            for v in slice {
                                match v {
                                    Value::Int64(n) => {
                                        has_any = true;
                                        si += *n;
                                        sf += *n as f64;
                                        if is_dec {
                                            if let Ok(sum_d) =
                                                sd.checked_add(dovetail_common::Decimal::from_i64(*n))
                                            {
                                                sd = sum_d;
                                            }
                                        }
                                    }
                                    Value::Float64(f) => {
                                        has_any = true;
                                        is_float = true;
                                        sf += *f;
                                    }
                                    Value::Decimal(d) => {
                                        if !is_dec {
                                            is_dec = true;
                                            sd = dovetail_common::Decimal::from_i64(si);
                                        }
                                        has_any = true;
                                        if let Ok(sum_d) = sd.checked_add(*d) {
                                            sd = sum_d;
                                        }
                                        sf += d.to_f64();
                                    }
                                    _ => {}
                                }
                            }
                            if !has_any {
                                Value::Null
                            } else if is_dec && !is_float {
                                Value::Decimal(sd)
                            } else if is_float {
                                Value::Float64(sf)
                            } else {
                                Value::Int64(si)
                            }
                        }
                        "avg" => {
                            let mut cnt = 0u64;
                            let mut sf = 0.0f64;
                            for v in slice {
                                match v {
                                    Value::Int64(n) => {
                                        cnt += 1;
                                        sf += *n as f64;
                                    }
                                    Value::Float64(f) => {
                                        cnt += 1;
                                        sf += *f;
                                    }
                                    Value::Decimal(d) => {
                                        cnt += 1;
                                        sf += d.to_f64();
                                    }
                                    _ => {}
                                }
                            }
                            if cnt == 0 {
                                Value::Null
                            } else {
                                Value::Float64(sf / cnt as f64)
                            }
                        }
                        "min" => {
                            let mut best: Option<&Value> = None;
                            for v in slice {
                                if matches!(v, Value::Null) {
                                    continue;
                                }
                                if best.map_or(true, |b| {
                                    compare_values(v, b) == Some(Ordering::Less)
                                }) {
                                    best = Some(v);
                                }
                            }
                            best.cloned().unwrap_or(Value::Null)
                        }
                        "max" => {
                            let mut best: Option<&Value> = None;
                            for v in slice {
                                if matches!(v, Value::Null) {
                                    continue;
                                }
                                if best.map_or(true, |b| {
                                    compare_values(v, b) == Some(Ordering::Greater)
                                }) {
                                    best = Some(v);
                                }
                            }
                            best.cloned().unwrap_or(Value::Null)
                        }
                        _ => Value::Null,
                    }
                };

                if call.over.frame.is_none() && bound_ob.is_empty() {
                    // Whole-partition aggregate frame fast-path
                    let agg_v = compute_slice(&vals);
                    for &ridx in part.iter() {
                        results[ridx] = agg_v.clone();
                    }
                } else {
                    // Explicit ROWS BETWEEN frame OR default running frame (`0..=pos`)
                    for (pos, &ridx) in part.iter().enumerate() {
                        results[ridx] = match resolve_frame_range(
                            call.over.frame.as_ref(),
                            pos,
                            plen,
                            !bound_ob.is_empty(),
                        ) {
                            Some((lo, hi)) => compute_slice(&vals[lo..=hi]),
                            None => {
                                if call.name == "count" {
                                    Value::Int64(0)
                                } else {
                                    Value::Null
                                }
                            }
                        };
                    }
                }
            }
            other => {
                return Err(DovetailError::InvalidArgument(format!(
                    "Unsupported window function '{}'",
                    other
                )));
            }
        }
    }

    Ok(results)
}

/// Evaluates a `SELECT` projection containing one or more Window Functions (`OVER (...)`).
pub fn exec_window_projection(
    db: &Database,
    sel: &SelectStmt,
    layout: &RowLayout,
    rows: &[Vec<Value>],
    params: &[Value],
) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
    let mut win_calls: Vec<WindowCall> = Vec::new();
    let mut rewritten_items: Vec<SelectItem> = Vec::with_capacity(sel.projection.len());
    for item in &sel.projection {
        match item {
            SelectItem::Expr { expr, alias } => {
                let re = rewrite_window_calls(expr, &mut win_calls);
                rewritten_items.push(SelectItem::Expr {
                    expr: re,
                    alias: alias.clone(),
                });
            }
            other => rewritten_items.push(other.clone()),
        }
    }

    // Evaluate every window column across all rows
    let mut win_cols: Vec<Vec<Value>> = Vec::with_capacity(win_calls.len());
    for wc in &win_calls {
        win_cols.push(eval_single_window(db, wc, layout, rows, params)?);
    }

    // Build augmented RowLayout (`original columns + __win.w0, __win.w1, ...`)
    let mut aug_layout = layout.clone();
    for i in 0..win_calls.len() {
        aug_layout
            .columns
            .push(("__win".to_string(), format!("w{}", i)));
    }

    // Bind rewritten projection expressions
    let mut out_cols = Vec::new();
    let mut bound_projs = Vec::new();
    for (item, orig) in rewritten_items.iter().zip(sel.projection.iter()) {
        match item {
            SelectItem::Wildcard => {
                for (idx, (_, cname)) in layout.columns.iter().enumerate() {
                    out_cols.push(cname.clone());
                    bound_projs.push(crate::exec::expr::BoundExpr::Column(idx));
                }
            }
            SelectItem::QualifiedWildcard(tbl) => {
                for (idx, (ta, cname)) in layout.columns.iter().enumerate() {
                    if ta.eq_ignore_ascii_case(tbl) {
                        out_cols.push(cname.clone());
                        bound_projs.push(crate::exec::expr::BoundExpr::Column(idx));
                    }
                }
            }
            SelectItem::Expr { expr, alias } => {
                let default_name = match orig {
                    SelectItem::Expr { expr: oe, .. } => crate::exec::expr_default_name(oe),
                    _ => "expr".into(),
                };
                out_cols.push(alias.clone().unwrap_or(default_name));
                bound_projs.push(bind_expr(expr, &aug_layout, params)?);
            }
        }
    }

    // Project every row with augmented window column values
    let mut out_rows = Vec::with_capacity(rows.len());
    let mut aug_row = Vec::with_capacity(layout.columns.len() + win_cols.len());
    for (ridx, row) in rows.iter().enumerate() {
        aug_row.clear();
        aug_row.extend(row.iter().cloned());
        for wc in &win_cols {
            aug_row.push(wc[ridx].clone());
        }
        let mut projected = Vec::with_capacity(bound_projs.len());
        for bp in &bound_projs {
            projected.push(eval_bound(bp, &aug_row, &db.json_dict)?);
        }
        out_rows.push(projected);
    }

    Ok((out_cols, out_rows))
}
