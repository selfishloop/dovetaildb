use std::collections::{HashMap, HashSet};

use dovetail_common::{DovetailError, Result, Value};
use dovetail_json::{
    jsonb_array_elements, jsonb_array_elements_text, jsonb_each, jsonb_each_text,
    parse_json_to_djb, DjbRef, JsonKeyDict,
};
use dovetail_sql::{Expr, JoinType, Literal, SelectStmt};
use dovetail_txn::Snapshot;

use crate::exec::expr::{bind_expr, eval_bound, is_truthy, BoundExpr, RowLayout};
use crate::exec::hash_join::HashKey;
use crate::{Database, QueryResult};

/// Evaluates a PostgreSQL set-returning JSONB table function (`jsonb_each`, `jsonb_each_text`,
/// `jsonb_array_elements`, `jsonb_array_elements_text`) given its evaluated argument value.
/// Returns `(column_names, rows)`.
pub fn eval_json_tvf(
    func_name: &str,
    arg_val: &Value,
    dict: &JsonKeyDict,
) -> Result<(Vec<String>, Vec<Vec<Value>>)> {
    let cols: Vec<String> = match func_name {
        "jsonb_each" | "jsonb_each_text" | "json_each" | "json_each_text" => {
            vec!["key".into(), "value".into()]
        }
        "jsonb_array_elements"
        | "jsonb_array_elements_text"
        | "json_array_elements"
        | "json_array_elements_text"
        | "unnest" => vec!["value".into()],
        other => {
            return Err(DovetailError::InvalidArgument(format!(
                "Unknown table-valued function '{}'",
                other
            )));
        }
    };

    if matches!(arg_val, Value::Null) {
        return Ok((cols, Vec::new()));
    }

    let owned_bytes;
    let djb_bytes: &[u8] = match arg_val {
        Value::Jsonb(b) | Value::Array(b) => b.as_slice(),
        Value::Text(s) => {
            owned_bytes = parse_json_to_djb(s, dict)?;
            &owned_bytes
        }
        _ => {
            return Err(DovetailError::TypeMismatch {
                expected: "JSONB or ARRAY".into(),
                actual: format!("{:?}", arg_val.data_type()),
            });
        }
    };
    let doc = DjbRef::new(djb_bytes)?;

    let rows = match func_name {
        "jsonb_each" | "json_each" => jsonb_each(doc, dict)?
            .into_iter()
            .map(|(k, v)| vec![Value::Text(k), Value::Jsonb(v.as_bytes().to_vec())])
            .collect(),
        "jsonb_each_text" | "json_each_text" => jsonb_each_text(doc, dict)?
            .into_iter()
            .map(|(k, v)| {
                vec![
                    Value::Text(k),
                    v.map(Value::Text).unwrap_or(Value::Null),
                ]
            })
            .collect(),
        "jsonb_array_elements" | "json_array_elements" => jsonb_array_elements(doc)?
            .into_iter()
            .map(|v| vec![Value::Jsonb(v.as_bytes().to_vec())])
            .collect(),
        "jsonb_array_elements_text" | "json_array_elements_text" => {
            jsonb_array_elements_text(doc, dict)?
                .into_iter()
                .map(|v| vec![v.map(Value::Text).unwrap_or(Value::Null)])
                .collect()
        }
        "unnest" => jsonb_array_elements(doc)?
            .into_iter()
            .map(|v| vec![crate::exec::expr::djb_ref_to_sql_value(v)])
            .collect(),
        _ => unreachable!(),
    };

    Ok((cols, rows))
}

/// Executes a `LATERAL` (or non-lateral) JOIN between `left_rows` and a JSONB Table-Valued Function!
///
/// Supports:
/// - `FROM orders o CROSS JOIN LATERAL jsonb_array_elements(o.doc -> 'items') AS item`
/// - `FROM orders o, jsonb_each_text(o.doc) AS kv`
/// - `FROM orders o LEFT JOIN LATERAL jsonb_array_elements(o.doc -> 'tags') AS t ON TRUE`
#[allow(clippy::too_many_arguments)]
pub fn execute_lateral_tvf_join(
    join_type: JoinType,
    left_layout: &RowLayout,
    left_rows: Vec<Vec<Value>>,
    func_name: &str,
    func_args: &[Expr],
    alias: &str,
    on_expr: Option<&Expr>,
    params: &[Value],
    dict: &JsonKeyDict,
) -> Result<(RowLayout, Vec<Vec<Value>>)> {
    if func_args.len() != 1 {
        return Err(DovetailError::InvalidArgument(format!(
            "Table-valued function '{}' expects 1 argument",
            func_name
        )));
    }
    let bound_arg = bind_expr(&func_args[0], left_layout, params)?;
    let (tvf_cols, _) = eval_json_tvf(func_name, &Value::Null, dict)?;
    let right_layout = RowLayout {
        columns: tvf_cols
            .iter()
            .map(|c| (alias.to_owned(), c.clone()))
            .collect(),
    };
    let out_layout = left_layout.concat(&right_layout);
    let left_w = left_layout.columns.len();
    let right_w = right_layout.columns.len();

    let bound_on = match on_expr {
        Some(on) => Some(bind_expr(on, &out_layout, params)?),
        None => None,
    };

    let mut out = Vec::with_capacity(left_rows.len());
    for lrow in &left_rows {
        let arg_val = eval_bound(&bound_arg, lrow, dict)?;
        let (_, expanded) = eval_json_tvf(func_name, &arg_val, dict)?;
        let mut matched = false;
        for rrow in expanded {
            let mut combined = Vec::with_capacity(left_w + right_w);
            combined.extend(lrow.iter().cloned());
            combined.extend(rrow);
            let pass = match &bound_on {
                Some(b) => is_truthy(&eval_bound(b, &combined, dict)?),
                None => true,
            };
            if pass {
                matched = true;
                out.push(combined);
            }
        }
        if !matched && join_type == JoinType::Left {
            let mut combined = Vec::with_capacity(left_w + right_w);
            combined.extend(lrow.iter().cloned());
            combined.resize(left_w + right_w, Value::Null);
            out.push(combined);
        }
    }

    Ok((out_layout, out))
}

/// Evaluates uncorrelated subqueries (`IN (SELECT ...)`, `EXISTS (SELECT ...)`, `(SELECT ...)`)
/// ONCE before scanning, compiling `IN (SELECT ...)` directly into an O(1) `BoundExpr::InHashSet`!
pub fn bind_expr_with_subqueries(
    db: &Database,
    expr: &Expr,
    layout: &RowLayout,
    params: &[Value],
    snap: &Snapshot,
    ctes: &HashMap<String, QueryResult>,
) -> Result<BoundExpr> {
    match expr {
        Expr::InSubquery {
            expr: lhs,
            subquery,
            negated,
        } => {
            let res = db.exec_select_with_ctes(subquery, params, snap, ctes)?;
            let mut set = HashSet::with_capacity(res.rows.len());
            let mut has_null = false;
            for r in &res.rows {
                if let Some(v) = r.first() {
                    if matches!(v, Value::Null) {
                        has_null = true;
                    } else {
                        set.insert(HashKey::from_value(v));
                    }
                }
            }
            let bound_lhs = bind_expr_with_subqueries(db, lhs, layout, params, snap, ctes)?;
            Ok(BoundExpr::InHashSet {
                expr: Box::new(bound_lhs),
                set,
                has_null,
                negated: *negated,
            })
        }
        Expr::Exists { subquery, negated } => {
            let res = db.exec_select_with_ctes(subquery, params, snap, ctes)?;
            let exists = !res.rows.is_empty();
            Ok(BoundExpr::Literal(Value::Bool(if *negated {
                !exists
            } else {
                exists
            })))
        }
        Expr::ScalarSubquery(subquery) => {
            let res = db.exec_select_with_ctes(subquery, params, snap, ctes)?;
            let val = res
                .rows
                .first()
                .and_then(|r| r.first())
                .cloned()
                .unwrap_or(Value::Null);
            Ok(BoundExpr::Literal(val))
        }
        Expr::BinaryOp { left, op, right } => Ok(BoundExpr::Binary {
            left: Box::new(bind_expr_with_subqueries(
                db, left, layout, params, snap, ctes,
            )?),
            op: *op,
            right: Box::new(bind_expr_with_subqueries(
                db, right, layout, params, snap, ctes,
            )?),
        }),
        Expr::UnaryOp { op, expr } => Ok(BoundExpr::Unary {
            op: *op,
            expr: Box::new(bind_expr_with_subqueries(
                db, expr, layout, params, snap, ctes,
            )?),
        }),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_expr_with_subqueries(
                db, expr, layout, params, snap, ctes,
            )?),
            negated: *negated,
        }),
        Expr::Cast { expr, data_type } => Ok(BoundExpr::Cast {
            expr: Box::new(bind_expr_with_subqueries(
                db, expr, layout, params, snap, ctes,
            )?),
            data_type: *data_type,
        }),
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let b_op = match operand {
                Some(e) => Some(Box::new(bind_expr_with_subqueries(
                    db, e, layout, params, snap, ctes,
                )?)),
                None => None,
            };
            let mut b_wt = Vec::with_capacity(when_then.len());
            for (w, t) in when_then {
                b_wt.push((
                    bind_expr_with_subqueries(db, w, layout, params, snap, ctes)?,
                    bind_expr_with_subqueries(db, t, layout, params, snap, ctes)?,
                ));
            }
            let b_else = match else_expr {
                Some(e) => Some(Box::new(bind_expr_with_subqueries(
                    db, e, layout, params, snap, ctes,
                )?)),
                None => None,
            };
            Ok(BoundExpr::Case {
                operand: b_op,
                when_then: b_wt,
                else_expr: b_else,
            })
        }
        other => bind_expr(other, layout, params),
    }
}

/// Checks if an `Expr` tree contains any `EXISTS` or `ScalarSubquery` that references outer columns
/// (correlated subquery), enabling per-outer-row evaluation when needed.
pub fn has_correlated_subquery(expr: &Expr, outer_layout: &RowLayout) -> bool {
    match expr {
        Expr::Exists { subquery, .. } | Expr::ScalarSubquery(subquery) => {
            subquery_references_outer(subquery, outer_layout)
        }
        Expr::BinaryOp { left, right, .. } => {
            has_correlated_subquery(left, outer_layout)
                || has_correlated_subquery(right, outer_layout)
        }
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            has_correlated_subquery(expr, outer_layout)
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            operand
                .as_deref()
                .map_or(false, |e| has_correlated_subquery(e, outer_layout))
                || when_then.iter().any(|(w, t)| {
                    has_correlated_subquery(w, outer_layout)
                        || has_correlated_subquery(t, outer_layout)
                })
                || else_expr
                    .as_deref()
                    .map_or(false, |e| has_correlated_subquery(e, outer_layout))
        }
        Expr::Function { args, .. } => args
            .iter()
            .any(|a| has_correlated_subquery(a, outer_layout)),
        _ => false,
    }
}

fn subquery_references_outer(sub: &SelectStmt, outer_layout: &RowLayout) -> bool {
    let mut inner_aliases = Vec::new();
    if let Some(ref f) = sub.from {
        inner_aliases.push(f.effective_name().to_ascii_lowercase());
    }
    for j in &sub.joins {
        inner_aliases.push(j.right.effective_name().to_ascii_lowercase());
    }
    if let Some(ref w) = sub.where_clause {
        return expr_mentions_outer(w, &inner_aliases, outer_layout);
    }
    false
}

fn expr_mentions_outer(e: &Expr, inner_aliases: &[String], outer_layout: &RowLayout) -> bool {
    match e {
        Expr::Column {
            table: Some(t),
            name,
        } => {
            !inner_aliases.iter().any(|a| a.eq_ignore_ascii_case(t))
                && outer_layout.resolve(Some(t), name).is_ok()
        }
        Expr::BinaryOp { left, right, .. } => {
            expr_mentions_outer(left, inner_aliases, outer_layout)
                || expr_mentions_outer(right, inner_aliases, outer_layout)
        }
        Expr::UnaryOp { expr, .. } | Expr::Cast { expr, .. } | Expr::IsNull { expr, .. } => {
            expr_mentions_outer(expr, inner_aliases, outer_layout)
        }
        Expr::Function { args, .. } => args
            .iter()
            .any(|a| expr_mentions_outer(a, inner_aliases, outer_layout)),
        _ => false,
    }
}

/// Evaluates an expression that may contain correlated `EXISTS`/`ScalarSubquery` by substituting
/// outer column references with literals from `outer_row`!
pub fn eval_expr_with_correlated_subqueries(
    db: &Database,
    expr: &Expr,
    outer_layout: &RowLayout,
    outer_row: &[Value],
    params: &[Value],
    snap: &Snapshot,
    ctes: &HashMap<String, QueryResult>,
) -> Result<Value> {
    let substituted = substitute_outer_refs_in_subqueries(expr, outer_layout, outer_row);
    let bound = bind_expr_with_subqueries(db, &substituted, outer_layout, params, snap, ctes)?;
    eval_bound(&bound, outer_row, db.json_dict())
}

fn value_to_literal(v: &Value) -> Expr {
    match v {
        Value::Null => Expr::Literal(Literal::Null),
        Value::Bool(b) => Expr::Literal(Literal::Bool(*b)),
        Value::Int64(n) | Value::Timestamp(n) | Value::TimestampTz(n) => {
            Expr::Literal(Literal::Int(*n))
        }
        Value::Float64(f) => Expr::Literal(Literal::Float(*f)),
        Value::Text(s) => Expr::Literal(Literal::String(s.clone())),
        _ => Expr::Literal(Literal::Null),
    }
}

fn substitute_outer_refs_in_subqueries(
    expr: &Expr,
    outer_layout: &RowLayout,
    outer_row: &[Value],
) -> Expr {
    match expr {
        Expr::Exists { subquery, negated } => {
            let mut sub = (**subquery).clone();
            let mut inner_aliases = Vec::new();
            if let Some(ref f) = sub.from {
                inner_aliases.push(f.effective_name().to_ascii_lowercase());
            }
            for j in &sub.joins {
                inner_aliases.push(j.right.effective_name().to_ascii_lowercase());
            }
            if let Some(w) = sub.where_clause.take() {
                sub.where_clause = Some(sub_outer_in_expr(w, &inner_aliases, outer_layout, outer_row));
            }
            Expr::Exists {
                subquery: Box::new(sub),
                negated: *negated,
            }
        }
        Expr::ScalarSubquery(subquery) => {
            let mut sub = (**subquery).clone();
            let mut inner_aliases = Vec::new();
            if let Some(ref f) = sub.from {
                inner_aliases.push(f.effective_name().to_ascii_lowercase());
            }
            for j in &sub.joins {
                inner_aliases.push(j.right.effective_name().to_ascii_lowercase());
            }
            if let Some(w) = sub.where_clause.take() {
                sub.where_clause = Some(sub_outer_in_expr(w, &inner_aliases, outer_layout, outer_row));
            }
            Expr::ScalarSubquery(Box::new(sub))
        }
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(substitute_outer_refs_in_subqueries(
                left,
                outer_layout,
                outer_row,
            )),
            op: *op,
            right: Box::new(substitute_outer_refs_in_subqueries(
                right,
                outer_layout,
                outer_row,
            )),
        },
        Expr::UnaryOp { op, expr } => Expr::UnaryOp {
            op: *op,
            expr: Box::new(substitute_outer_refs_in_subqueries(
                expr,
                outer_layout,
                outer_row,
            )),
        },
        Expr::Cast { expr, data_type } => Expr::Cast {
            expr: Box::new(substitute_outer_refs_in_subqueries(
                expr,
                outer_layout,
                outer_row,
            )),
            data_type: *data_type,
        },
        Expr::IsNull { expr, negated } => Expr::IsNull {
            expr: Box::new(substitute_outer_refs_in_subqueries(
                expr,
                outer_layout,
                outer_row,
            )),
            negated: *negated,
        },
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => Expr::Case {
            operand: operand.as_ref().map(|e| {
                Box::new(substitute_outer_refs_in_subqueries(
                    e,
                    outer_layout,
                    outer_row,
                ))
            }),
            when_then: when_then
                .iter()
                .map(|(w, t)| {
                    (
                        substitute_outer_refs_in_subqueries(w, outer_layout, outer_row),
                        substitute_outer_refs_in_subqueries(t, outer_layout, outer_row),
                    )
                })
                .collect(),
            else_expr: else_expr.as_ref().map(|e| {
                Box::new(substitute_outer_refs_in_subqueries(
                    e,
                    outer_layout,
                    outer_row,
                ))
            }),
        },
        other => other.clone(),
    }
}

fn sub_outer_in_expr(
    e: Expr,
    inner_aliases: &[String],
    outer_layout: &RowLayout,
    outer_row: &[Value],
) -> Expr {
    match e {
        Expr::Column {
            table: Some(ref t),
            ref name,
        } if !inner_aliases.iter().any(|a| a.eq_ignore_ascii_case(t)) => {
            if let Ok(idx) = outer_layout.resolve(Some(t), name) {
                return value_to_literal(&outer_row[idx]);
            }
            e
        }
        Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
            left: Box::new(sub_outer_in_expr(*left, inner_aliases, outer_layout, outer_row)),
            op,
            right: Box::new(sub_outer_in_expr(
                *right,
                inner_aliases,
                outer_layout,
                outer_row,
            )),
        },
        Expr::UnaryOp { op, expr } => Expr::UnaryOp {
            op,
            expr: Box::new(sub_outer_in_expr(*expr, inner_aliases, outer_layout, outer_row)),
        },
        other => other,
    }
}
