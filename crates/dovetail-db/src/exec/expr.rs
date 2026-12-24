use std::cmp::Ordering;
use std::collections::HashSet;

use dovetail_common::{
    format_date_days, format_time_micros, format_uuid, parse_date_str, parse_time_str,
    parse_uuid_str, DataType, Decimal, DovetailError, Result, TableSchema, Value,
};
use dovetail_json::{
    jsonb_array_length, jsonb_insert, jsonb_pretty, jsonb_set, jsonb_strip_nulls, jsonb_typeof,
    op_all_keys_exist, op_any_key_exists, op_arrow_idx, op_arrow_key, op_arrow_text_idx,
    op_arrow_text_key, op_concat, op_contained_by, op_contains, op_delete_index, op_delete_key,
    op_delete_path, op_hash_arrow, op_hash_arrow_text, op_key_exists, op_path_exists,
    op_path_match, parse_json_to_djb, DjbRef, JsonKeyDict,
};
use dovetail_sql::{BinaryOp, Expr, Literal, UnaryOp};

use crate::exec::hash_join::HashKey;

/// Maps `(table_alias, col_name)` -> flat column index in a materialized row tuple.
#[derive(Debug, Clone)]
pub struct RowLayout {
    pub columns: Vec<(String, String)>, // (table_alias, col_name)
}

impl RowLayout {
    pub fn from_schema(alias: &str, schema: &TableSchema) -> Self {
        let columns = schema
            .columns
            .iter()
            .map(|c| (alias.to_owned(), c.name.clone()))
            .collect();
        Self { columns }
    }

    pub fn concat(&self, other: &RowLayout) -> Self {
        let mut columns = Vec::with_capacity(self.columns.len() + other.columns.len());
        columns.extend(self.columns.iter().cloned());
        columns.extend(other.columns.iter().cloned());
        Self { columns }
    }

    pub fn resolve(&self, table: Option<&str>, name: &str) -> Result<usize> {
        if let Some(t) = table {
            self.columns
                .iter()
                .position(|(ta, cn)| {
                    let ta_clean = ta.strip_prefix('\0').unwrap_or(ta.as_str());
                    ta_clean.eq_ignore_ascii_case(t) && cn.eq_ignore_ascii_case(name)
                })
                .ok_or_else(|| {
                    DovetailError::InvalidArgument(format!("Column '{}.{}' not found", t, name))
                })
        } else {
            let mut found = None;
            for (idx, (ta, cn)) in self.columns.iter().enumerate() {
                if ta.starts_with('\0') {
                    continue;
                }
                if cn.eq_ignore_ascii_case(name) {
                    if found.is_some() {
                        return Err(DovetailError::InvalidArgument(format!(
                            "Ambiguous column '{}'",
                            name
                        )));
                    }
                    found = Some(idx);
                }
            }
            found.ok_or_else(|| {
                DovetailError::InvalidArgument(format!("Column '{}' not found", name))
            })
        }
    }
}

/// Pre-bound expression tree where every column reference is resolved ONCE to a flat `usize` index.
#[derive(Debug, Clone)]
pub enum BoundExpr {
    Literal(Value),
    Column(usize),
    Binary {
        left: Box<BoundExpr>,
        op: BinaryOp,
        right: Box<BoundExpr>,
    },
    Unary {
        op: UnaryOp,
        expr: Box<BoundExpr>,
    },
    IsNull {
        expr: Box<BoundExpr>,
        negated: bool,
    },
    InList {
        expr: Box<BoundExpr>,
        list: Vec<BoundExpr>,
        negated: bool,
    },
    /// Pre-materialized O(1) HashSet for `expr [NOT] IN (SELECT ...)` subqueries.
    InHashSet {
        expr: Box<BoundExpr>,
        set: HashSet<HashKey>,
        has_null: bool,
        negated: bool,
    },
    Between {
        expr: Box<BoundExpr>,
        low: Box<BoundExpr>,
        high: Box<BoundExpr>,
        negated: bool,
    },
    Like {
        expr: Box<BoundExpr>,
        pattern: Box<BoundExpr>,
        negated: bool,
        case_insensitive: bool,
    },
    Cast {
        expr: Box<BoundExpr>,
        data_type: DataType,
    },
    Function {
        name: String,
        args: Vec<BoundExpr>,
    },
    Case {
        operand: Option<Box<BoundExpr>>,
        when_then: Vec<(BoundExpr, BoundExpr)>,
        else_expr: Option<Box<BoundExpr>>,
    },
}

impl BoundExpr {
    /// Whether the value depends on column `col`.
    pub(crate) fn reads(&self, col: usize) -> bool {
        let any = |exprs: &[BoundExpr]| exprs.iter().any(|e| e.reads(col));
        match self {
            BoundExpr::Literal(_) => false,
            BoundExpr::Column(i) => *i == col,
            BoundExpr::Binary { left, right, .. } => left.reads(col) || right.reads(col),
            BoundExpr::Unary { expr, .. }
            | BoundExpr::IsNull { expr, .. }
            | BoundExpr::InHashSet { expr, .. }
            | BoundExpr::Cast { expr, .. } => expr.reads(col),
            BoundExpr::InList { expr, list, .. } => expr.reads(col) || any(list),
            BoundExpr::Between { expr, low, high, .. } => {
                expr.reads(col) || low.reads(col) || high.reads(col)
            }
            BoundExpr::Like { expr, pattern, .. } => expr.reads(col) || pattern.reads(col),
            BoundExpr::Function { args, .. } => any(args),
            BoundExpr::Case { operand, when_then, else_expr } => {
                operand.iter().chain(else_expr).any(|e| e.reads(col))
                    || when_then.iter().any(|(when, then)| when.reads(col) || then.reads(col))
            }
        }
    }
}

pub fn bind_expr(
    expr: &Expr,
    layout: &RowLayout,
    params: &[Value],
) -> Result<BoundExpr> {
    match expr {
        Expr::Literal(lit) => Ok(BoundExpr::Literal(match lit {
            Literal::Null => Value::Null,
            Literal::Bool(b) => Value::Bool(*b),
            Literal::Int(n) => Value::Int64(*n),
            Literal::Float(f) => Value::Float64(*f),
            Literal::String(s) => Value::Text(s.clone()),
        })),
        Expr::Param(idx) => {
            if *idx == 0 || *idx > params.len() {
                return Err(DovetailError::InvalidArgument(format!(
                    "SQL parameter ${} out of bounds (provided {})",
                    idx,
                    params.len()
                )));
            }
            Ok(BoundExpr::Literal(params[*idx - 1].clone()))
        }
        Expr::Column { table, name } => {
            let col_idx = layout.resolve(table.as_deref(), name)?;
            Ok(BoundExpr::Column(col_idx))
        }
        Expr::BinaryOp { left, op, right } => Ok(BoundExpr::Binary {
            left: Box::new(bind_expr(left, layout, params)?),
            op: *op,
            right: Box::new(bind_expr(right, layout, params)?),
        }),
        Expr::UnaryOp { op, expr } => Ok(BoundExpr::Unary {
            op: *op,
            expr: Box::new(bind_expr(expr, layout, params)?),
        }),
        Expr::IsNull { expr, negated } => Ok(BoundExpr::IsNull {
            expr: Box::new(bind_expr(expr, layout, params)?),
            negated: *negated,
        }),
        Expr::InList {
            expr,
            list,
            negated,
        } => {
            let mut bound_list = Vec::with_capacity(list.len());
            for item in list {
                bound_list.push(bind_expr(item, layout, params)?);
            }
            Ok(BoundExpr::InList {
                expr: Box::new(bind_expr(expr, layout, params)?),
                list: bound_list,
                negated: *negated,
            })
        }
        Expr::InSubquery { .. } | Expr::Exists { .. } | Expr::ScalarSubquery(_) => {
            Err(DovetailError::InvalidArgument(
                "Subquery expression must be materialized before binding".into(),
            ))
        }
        Expr::Between {
            expr,
            low,
            high,
            negated,
        } => Ok(BoundExpr::Between {
            expr: Box::new(bind_expr(expr, layout, params)?),
            low: Box::new(bind_expr(low, layout, params)?),
            high: Box::new(bind_expr(high, layout, params)?),
            negated: *negated,
        }),
        Expr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => Ok(BoundExpr::Like {
            expr: Box::new(bind_expr(expr, layout, params)?),
            pattern: Box::new(bind_expr(pattern, layout, params)?),
            negated: *negated,
            case_insensitive: *case_insensitive,
        }),
        Expr::Cast { expr, data_type } => Ok(BoundExpr::Cast {
            expr: Box::new(bind_expr(expr, layout, params)?),
            data_type: *data_type,
        }),
        Expr::Function { name, args, .. } => {
            let mut bound_args = Vec::with_capacity(args.len());
            // A literal keeps its elements as they are written, `'{007}'` for example.
            if let (true, Some(Expr::Cast { expr, data_type: DataType::Array })) =
                (name == "__quantified", args.get(1))
            {
                if matches!(**expr, Expr::Literal(_) | Expr::Param(_)) {
                    let args = [args[0].clone(), (**expr).clone(), args[2].clone(), args[3].clone()];
                    return bind_expr(
                        &Expr::Function {
                            name: name.clone(),
                            args: args.to_vec(),
                            distinct: false,
                            filter: None,
                            over: None,
                        },
                        layout,
                        params,
                    );
                }
            }
            for a in args {
                bound_args.push(bind_expr(a, layout, params)?);
            }
            Ok(BoundExpr::Function {
                name: name.clone(),
                args: bound_args,
            })
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            let b_op = match operand {
                Some(e) => Some(Box::new(bind_expr(e, layout, params)?)),
                None => None,
            };
            let mut b_wt = Vec::with_capacity(when_then.len());
            for (w, t) in when_then {
                b_wt.push((bind_expr(w, layout, params)?, bind_expr(t, layout, params)?));
            }
            let b_else = match else_expr {
                Some(e) => Some(Box::new(bind_expr(e, layout, params)?)),
                None => None,
            };
            Ok(BoundExpr::Case {
                operand: b_op,
                when_then: b_wt,
                else_expr: b_else,
            })
        }
    }
}

/// Evaluates a pre-bound expression against a materialized row slice with full PostgreSQL JSONB support.
pub fn eval_bound(expr: &BoundExpr, row: &[Value], dict: &JsonKeyDict) -> Result<Value> {
    match expr {
        BoundExpr::Literal(v) => Ok(v.clone()),
        BoundExpr::Column(idx) => Ok(row[*idx].clone()),
        BoundExpr::Unary { op, expr } => {
            let v = eval_bound(expr, row, dict)?;
            match op {
                UnaryOp::Not => match v {
                    Value::Null => Ok(Value::Null),
                    Value::Bool(b) => Ok(Value::Bool(!b)),
                    _ => Err(DovetailError::TypeMismatch {
                        expected: "BOOL".into(),
                        actual: format!("{:?}", v.data_type()),
                    }),
                },
                UnaryOp::Neg => match v {
                    Value::Null => Ok(Value::Null),
                    Value::Int64(n) => Ok(Value::Int64(-n)),
                    Value::Float64(f) => Ok(Value::Float64(-f)),
                    Value::Decimal(d) => Ok(Value::Decimal(d.neg())),
                    _ => Err(DovetailError::TypeMismatch {
                        expected: "NUMBER".into(),
                        actual: format!("{:?}", v.data_type()),
                    }),
                },
            }
        }
        BoundExpr::IsNull { expr, negated } => {
            let is_null = matches!(eval_bound(expr, row, dict)?, Value::Null);
            Ok(Value::Bool(if *negated { !is_null } else { is_null }))
        }
        BoundExpr::InList {
            expr,
            list,
            negated,
        } => {
            let lhs = eval_bound(expr, row, dict)?;
            if matches!(lhs, Value::Null) {
                return Ok(Value::Null);
            }
            let mut found = false;
            let mut has_null = false;
            for item in list {
                let rhs = eval_bound(item, row, dict)?;
                if matches!(rhs, Value::Null) {
                    has_null = true;
                } else if compare_values(&lhs, &rhs) == Some(Ordering::Equal) {
                    found = true;
                    break;
                }
            }
            if found {
                Ok(Value::Bool(!*negated))
            } else if has_null {
                Ok(Value::Null)
            } else {
                Ok(Value::Bool(*negated))
            }
        }
        BoundExpr::InHashSet {
            expr,
            set,
            has_null,
            negated,
        } => {
            let lhs = eval_bound(expr, row, dict)?;
            if matches!(lhs, Value::Null) {
                return Ok(Value::Null);
            }
            let key = HashKey::from_value(&lhs);
            let found = set.contains(&key);
            if *negated {
                if found {
                    Ok(Value::Bool(false))
                } else if *has_null {
                    Ok(Value::Null)
                } else {
                    Ok(Value::Bool(true))
                }
            } else {
                Ok(Value::Bool(found))
            }
        }
        BoundExpr::Between {
            expr,
            low,
            high,
            negated,
        } => {
            let v = eval_bound(expr, row, dict)?;
            let lo = eval_bound(low, row, dict)?;
            let hi = eval_bound(high, row, dict)?;
            if matches!(v, Value::Null) || matches!(lo, Value::Null) || matches!(hi, Value::Null) {
                return Ok(Value::Null);
            }
            let ok = matches!(
                compare_values(&v, &lo),
                Some(Ordering::Greater | Ordering::Equal)
            ) && matches!(
                compare_values(&v, &hi),
                Some(Ordering::Less | Ordering::Equal)
            );
            Ok(Value::Bool(if *negated { !ok } else { ok }))
        }
        BoundExpr::Like {
            expr,
            pattern,
            negated,
            case_insensitive,
        } => {
            let lv = eval_bound(expr, row, dict)?;
            let rv = eval_bound(pattern, row, dict)?;
            match (lv, rv) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(s), Value::Text(pat)) => {
                    let matched = if *case_insensitive {
                        sql_like_match(&s.to_lowercase(), &pat.to_lowercase())
                    } else {
                        sql_like_match(&s, &pat)
                    };
                    Ok(Value::Bool(if *negated { !matched } else { matched }))
                }
                _ => Ok(Value::Bool(false)),
            }
        }
        BoundExpr::Cast { expr, data_type } => {
            let v = eval_bound(expr, row, dict)?;
            cast_value(v, *data_type, dict)
        }
        BoundExpr::Binary { left, op, right } => {
            // Short-circuit boolean logic
            if *op == BinaryOp::And {
                let l = eval_bound(left, row, dict)?;
                if matches!(l, Value::Bool(false)) {
                    return Ok(Value::Bool(false));
                }
                let r = eval_bound(right, row, dict)?;
                return match (l, r) {
                    (Value::Bool(true), Value::Bool(true)) => Ok(Value::Bool(true)),
                    (_, Value::Bool(false)) => Ok(Value::Bool(false)),
                    _ => Ok(Value::Null),
                };
            }
            if *op == BinaryOp::Or {
                let l = eval_bound(left, row, dict)?;
                if matches!(l, Value::Bool(true)) {
                    return Ok(Value::Bool(true));
                }
                let r = eval_bound(right, row, dict)?;
                return match (l, r) {
                    (Value::Bool(false), Value::Bool(false)) => Ok(Value::Bool(false)),
                    (_, Value::Bool(true)) => Ok(Value::Bool(true)),
                    _ => Ok(Value::Null),
                };
            }

            let lv = eval_bound(left, row, dict)?;
            let rv = eval_bound(right, row, dict)?;
            eval_binary_values(lv, *op, rv, dict)
        }
        BoundExpr::Function { name, args } => eval_scalar_function(name, args, row, dict),
        BoundExpr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op_expr) = operand {
                let target = eval_bound(op_expr, row, dict)?;
                for (w, t) in when_then {
                    let wv = eval_bound(w, row, dict)?;
                    if compare_values(&target, &wv) == Some(Ordering::Equal) {
                        return eval_bound(t, row, dict);
                    }
                }
            } else {
                for (w, t) in when_then {
                    if is_truthy(&eval_bound(w, row, dict)?) {
                        return eval_bound(t, row, dict);
                    }
                }
            }
            if let Some(el) = else_expr {
                eval_bound(el, row, dict)
            } else {
                Ok(Value::Null)
            }
        }
    }
}

#[inline]
pub fn is_truthy(v: &Value) -> bool {
    matches!(v, Value::Bool(true))
}

fn ensure_djb_bytes(v: &Value, dict: &JsonKeyDict) -> Result<Option<Vec<u8>>> {
    match v {
        Value::Null => Ok(None),
        Value::Jsonb(b) => Ok(Some(b.clone())),
        Value::Text(s) => Ok(Some(parse_json_to_djb(s, dict)?)),
        _ => Err(DovetailError::TypeMismatch {
            expected: "JSONB".into(),
            actual: format!("{:?}", v.data_type()),
        }),
    }
}

fn parse_pg_path_array(raw: &str) -> Vec<&str> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(trimmed);
    if inner.is_empty() {
        return Vec::new();
    }
    inner.split(',').map(|s| s.trim().trim_matches('"')).collect()
}

fn eval_binary_values(lv: Value, op: BinaryOp, rv: Value, dict: &JsonKeyDict) -> Result<Value> {
    if matches!(lv, Value::Null) || matches!(rv, Value::Null) {
        return Ok(Value::Null);
    }

    match op {
        BinaryOp::Eq => Ok(Value::Bool(
            compare_values(&lv, &rv) == Some(Ordering::Equal),
        )),
        BinaryOp::Ne => Ok(Value::Bool(
            compare_values(&lv, &rv) != Some(Ordering::Equal),
        )),
        BinaryOp::Lt => Ok(Value::Bool(
            compare_values(&lv, &rv) == Some(Ordering::Less),
        )),
        BinaryOp::Le => Ok(Value::Bool(matches!(
            compare_values(&lv, &rv),
            Some(Ordering::Less | Ordering::Equal)
        ))),
        BinaryOp::Gt => Ok(Value::Bool(
            compare_values(&lv, &rv) == Some(Ordering::Greater),
        )),
        BinaryOp::Ge => Ok(Value::Bool(matches!(
            compare_values(&lv, &rv),
            Some(Ordering::Greater | Ordering::Equal)
        ))),
        BinaryOp::Add => match (lv, rv) {
            (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a.wrapping_add(b))),
            (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(a + b)),
            (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(a as f64 + b)),
            (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(a + b as f64)),
            (Value::Decimal(a), Value::Decimal(b)) => Ok(Value::Decimal(a.checked_add(b)?)),
            (Value::Decimal(a), Value::Int64(b)) => {
                Ok(Value::Decimal(a.checked_add(Decimal::from_i64(b))?))
            }
            (Value::Int64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_i64(a).checked_add(b)?))
            }
            (Value::Decimal(a), Value::Float64(b)) => {
                Ok(Value::Decimal(a.checked_add(Decimal::from_f64(b)?)?))
            }
            (Value::Float64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_f64(a)?.checked_add(b)?))
            }
            (Value::Timestamp(t), Value::Int64(d)) | (Value::Int64(d), Value::Timestamp(t)) => {
                Ok(Value::Timestamp(t.wrapping_add(d)))
            }
            (Value::TimestampTz(t), Value::Int64(d)) | (Value::Int64(d), Value::TimestampTz(t)) => {
                Ok(Value::TimestampTz(t.wrapping_add(d)))
            }
            (Value::Date(d), Value::Int64(days)) | (Value::Int64(days), Value::Date(d)) => {
                Ok(Value::Date(d.wrapping_add(days as i32)))
            }
            (Value::Time(t), Value::Int64(secs)) | (Value::Int64(secs), Value::Time(t)) => {
                Ok(Value::Time(
                    (t + secs.saturating_mul(1_000_000)).rem_euclid(86_400 * 1_000_000),
                ))
            }
            _ => Err(DovetailError::TypeMismatch {
                expected: "NUMBER, DECIMAL, DATE, or TIMESTAMP".into(),
                actual: "non-numeric".into(),
            }),
        },
        BinaryOp::Sub => match (lv, rv) {
            (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a.wrapping_sub(b))),
            (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(a - b)),
            (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(a as f64 - b)),
            (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(a - b as f64)),
            (Value::Decimal(a), Value::Decimal(b)) => Ok(Value::Decimal(a.checked_sub(b)?)),
            (Value::Decimal(a), Value::Int64(b)) => {
                Ok(Value::Decimal(a.checked_sub(Decimal::from_i64(b))?))
            }
            (Value::Int64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_i64(a).checked_sub(b)?))
            }
            (Value::Decimal(a), Value::Float64(b)) => {
                Ok(Value::Decimal(a.checked_sub(Decimal::from_f64(b)?)?))
            }
            (Value::Float64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_f64(a)?.checked_sub(b)?))
            }
            (Value::Timestamp(t), Value::Int64(d)) => Ok(Value::Timestamp(t.wrapping_sub(d))),
            (Value::TimestampTz(t), Value::Int64(d)) => Ok(Value::TimestampTz(t.wrapping_sub(d))),
            (Value::Timestamp(a), Value::Timestamp(b))
            | (Value::TimestampTz(a), Value::TimestampTz(b))
            | (Value::Timestamp(a), Value::TimestampTz(b))
            | (Value::TimestampTz(a), Value::Timestamp(b)) => Ok(Value::Int64(a.wrapping_sub(b))),
            (Value::Date(d), Value::Int64(days)) => Ok(Value::Date(d.wrapping_sub(days as i32))),
            (Value::Date(a), Value::Date(b)) => Ok(Value::Int64((a as i64) - (b as i64))),
            (Value::Time(a), Value::Time(b)) => Ok(Value::Int64((a - b) / 1_000_000)),
            // PostgreSQL JSONB `-` operator (delete key or array index!)
            (Value::Jsonb(b), Value::Text(k)) => {
                let doc = DjbRef::new(&b)?;
                Ok(Value::Jsonb(op_delete_key(doc, &k, dict)))
            }
            (Value::Jsonb(b), Value::Int64(idx)) => {
                let doc = DjbRef::new(&b)?;
                Ok(Value::Jsonb(op_delete_index(doc, idx as isize, dict)))
            }
            _ => Err(DovetailError::TypeMismatch {
                expected: "NUMBER, DECIMAL, DATE, TIMESTAMP, or JSONB".into(),
                actual: "incompatible".into(),
            }),
        },
        BinaryOp::Mul => match (lv, rv) {
            (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a.wrapping_mul(b))),
            (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(a * b)),
            (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(a as f64 * b)),
            (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(a * b as f64)),
            (Value::Decimal(a), Value::Decimal(b)) => Ok(Value::Decimal(a.checked_mul(b)?)),
            (Value::Decimal(a), Value::Int64(b)) => {
                Ok(Value::Decimal(a.checked_mul(Decimal::from_i64(b))?))
            }
            (Value::Int64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_i64(a).checked_mul(b)?))
            }
            (Value::Decimal(a), Value::Float64(b)) => {
                Ok(Value::Decimal(a.checked_mul(Decimal::from_f64(b)?)?))
            }
            (Value::Float64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_f64(a)?.checked_mul(b)?))
            }
            _ => Err(DovetailError::TypeMismatch {
                expected: "NUMBER or DECIMAL".into(),
                actual: "non-numeric".into(),
            }),
        },
        BinaryOp::Div => match (lv, rv) {
            (Value::Int64(_), Value::Int64(0)) => {
                Err(DovetailError::InvalidArgument("Division by zero".into()))
            }
            (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a / b)),
            (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(a / b)),
            (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(a as f64 / b)),
            (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(a / b as f64)),
            (Value::Decimal(a), Value::Decimal(b)) => Ok(Value::Decimal(a.checked_div(b)?)),
            (Value::Decimal(a), Value::Int64(b)) => {
                Ok(Value::Decimal(a.checked_div(Decimal::from_i64(b))?))
            }
            (Value::Int64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_i64(a).checked_div(b)?))
            }
            (Value::Decimal(a), Value::Float64(b)) => {
                Ok(Value::Decimal(a.checked_div(Decimal::from_f64(b)?)?))
            }
            (Value::Float64(a), Value::Decimal(b)) => {
                Ok(Value::Decimal(Decimal::from_f64(a)?.checked_div(b)?))
            }
            _ => Err(DovetailError::TypeMismatch {
                expected: "NUMBER or DECIMAL".into(),
                actual: "non-numeric".into(),
            }),
        },
        BinaryOp::Mod => match (lv, rv) {
            (Value::Int64(_), Value::Int64(0)) => {
                Err(DovetailError::InvalidArgument("Modulo by zero".into()))
            }
            (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a % b)),
            _ => Err(DovetailError::TypeMismatch {
                expected: "BIGINT".into(),
                actual: "non-integer".into(),
            }),
        },
        BinaryOp::Concat => match (lv, rv) {
            (Value::Text(mut a), Value::Text(b)) => {
                a.push_str(&b);
                Ok(Value::Text(a))
            }
            (Value::Jsonb(a), Value::Jsonb(b)) => {
                Ok(Value::Jsonb(op_concat(DjbRef::new(&a)?, DjbRef::new(&b)?, dict)))
            }
            (Value::Jsonb(a), Value::Text(b)) => {
                let rb = parse_json_to_djb(&b, dict)?;
                Ok(Value::Jsonb(op_concat(DjbRef::new(&a)?, DjbRef::new(&rb)?, dict)))
            }
            (Value::Array(a), Value::Array(b)) => {
                Ok(Value::Array(op_concat(DjbRef::new(&a)?, DjbRef::new(&b)?, dict)))
            }
            (Value::Array(a), other) => {
                let elem_arr = sql_values_to_djb_array(&[other], dict)?;
                Ok(Value::Array(op_concat(DjbRef::new(&a)?, DjbRef::new(&elem_arr)?, dict)))
            }
            _ => Err(DovetailError::TypeMismatch {
                expected: "TEXT, JSONB, or ARRAY".into(),
                actual: "incompatible".into(),
            }),
        },

        // ---------- PostgreSQL JSONB Operators ----------
        BinaryOp::JsonArrow => {
            let Some(bytes) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let doc = DjbRef::new(&bytes)?;
            let res = match rv {
                Value::Text(k) if k.starts_with("$.") => {
                    dovetail_json::compile_json_path(&k, dict)
                        .and_then(|steps| doc.extract_compiled_path(&steps))
                }
                Value::Text(k) => op_arrow_key(doc, &k, dict),
                Value::Int64(idx) => op_arrow_idx(doc, idx as isize),
                _ => None,
            };
            Ok(match res {
                Some(r) => Value::Jsonb(r.as_bytes().to_vec()),
                None => Value::Null,
            })
        }
        BinaryOp::JsonArrowText => {
            let Some(bytes) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let doc = DjbRef::new(&bytes)?;
            let res = match rv {
                Value::Text(k) if k.starts_with("$.") => {
                    dovetail_json::compile_json_path(&k, dict)
                        .and_then(|steps| doc.extract_compiled_path(&steps))
                        .and_then(|v| v.to_pg_text(dict))
                }
                Value::Text(k) => op_arrow_text_key(doc, &k, dict),
                Value::Int64(idx) => op_arrow_text_idx(doc, idx as isize, dict),
                _ => None,
            };
            Ok(res.map(Value::Text).unwrap_or(Value::Null))
        }
        BinaryOp::JsonHashArrow => {
            let Some(bytes) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(path_str) = rv else {
                return Ok(Value::Null);
            };
            let segs = parse_pg_path_array(&path_str);
            let doc = DjbRef::new(&bytes)?;
            Ok(match op_hash_arrow(doc, &segs, dict) {
                Some(r) => Value::Jsonb(r.as_bytes().to_vec()),
                None => Value::Null,
            })
        }
        BinaryOp::JsonHashText => {
            let Some(bytes) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(path_str) = rv else {
                return Ok(Value::Null);
            };
            let segs = parse_pg_path_array(&path_str);
            let doc = DjbRef::new(&bytes)?;
            Ok(op_hash_arrow_text(doc, &segs, dict)
                .map(Value::Text)
                .unwrap_or(Value::Null))
        }
        BinaryOp::JsonContains => {
            let (Some(lb), Some(rb)) = (ensure_djb_bytes(&lv, dict)?, ensure_djb_bytes(&rv, dict)?) else {
                return Ok(Value::Null);
            };
            Ok(Value::Bool(op_contains(DjbRef::new(&lb)?, DjbRef::new(&rb)?)))
        }
        BinaryOp::JsonContainedBy => {
            let (Some(lb), Some(rb)) = (ensure_djb_bytes(&lv, dict)?, ensure_djb_bytes(&rv, dict)?) else {
                return Ok(Value::Null);
            };
            Ok(Value::Bool(op_contained_by(
                DjbRef::new(&lb)?,
                DjbRef::new(&rb)?,
            )))
        }
        BinaryOp::JsonKeyExists => {
            let Some(lb) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(k) = rv else {
                return Ok(Value::Bool(false));
            };
            Ok(Value::Bool(op_key_exists(DjbRef::new(&lb)?, &k, dict)))
        }
        BinaryOp::JsonAnyKey => {
            let Some(lb) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(keys_str) = rv else {
                return Ok(Value::Bool(false));
            };
            let keys = parse_pg_path_array(&keys_str);
            Ok(Value::Bool(op_any_key_exists(DjbRef::new(&lb)?, &keys, dict)))
        }
        BinaryOp::JsonAllKeys => {
            let Some(lb) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(keys_str) = rv else {
                return Ok(Value::Bool(false));
            };
            let keys = parse_pg_path_array(&keys_str);
            Ok(Value::Bool(op_all_keys_exist(DjbRef::new(&lb)?, &keys, dict)))
        }
        BinaryOp::JsonDeletePath => {
            let Some(lb) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(path_str) = rv else {
                return Ok(Value::Jsonb(lb));
            };
            let segs = parse_pg_path_array(&path_str);
            Ok(Value::Jsonb(op_delete_path(DjbRef::new(&lb)?, &segs, dict)))
        }
        BinaryOp::JsonPathExists => {
            let Some(lb) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(path_str) = rv else {
                return Ok(Value::Bool(false));
            };
            Ok(Value::Bool(op_path_exists(DjbRef::new(&lb)?, &path_str, dict)?))
        }
        BinaryOp::JsonPathMatch => {
            // PostgreSQL-style `@@`: Full-Text Search on TEXT columns, SQL/JSONPath match on JSONB!
            if let (Value::Text(doc), Value::Text(query)) = (&lv, &rv) {
                return Ok(Value::Bool(crate::fts::fts_match_doc(doc, query)));
            }
            if matches!(lv, Value::Null) || matches!(rv, Value::Null) {
                return Ok(Value::Null);
            }
            let Some(lb) = ensure_djb_bytes(&lv, dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(path_str) = rv else {
                return Ok(Value::Bool(false));
            };
            Ok(Value::Bool(op_path_match(DjbRef::new(&lb)?, &path_str, dict)?))
        }
        BinaryOp::RegexMatch
        | BinaryOp::RegexIMatch
        | BinaryOp::RegexNotMatch
        | BinaryOp::RegexNotIMatch => {
            if matches!(lv, Value::Null) || matches!(rv, Value::Null) {
                return Ok(Value::Null);
            }
            let (Value::Text(t), Value::Text(p)) = (lv, rv) else {
                return Ok(Value::Bool(false));
            };
            let ci = matches!(op, BinaryOp::RegexIMatch | BinaryOp::RegexNotIMatch);
            let neg = matches!(op, BinaryOp::RegexNotMatch | BinaryOp::RegexNotIMatch);
            let m = crate::exec::functions::regex_match(&t, &p, ci)?;
            Ok(Value::Bool(if neg { !m } else { m }))
        }
        BinaryOp::And | BinaryOp::Or => unreachable!(),
    }
}

/// Drops the rows that do not meet `filter`. A filter that cannot be evaluated is an error, not a
/// row that does not match.
pub(crate) fn retain_matching(
    rows: &mut Vec<Vec<Value>>,
    filter: &BoundExpr,
    dict: &JsonKeyDict,
) -> Result<()> {
    let mut failed = None;
    rows.retain(|row| {
        failed.is_none()
            && match eval_bound(filter, row, dict) {
                Ok(v) => is_truthy(&v),
                Err(e) => {
                    failed = Some(e);
                    false
                }
            }
    });
    failed.map_or(Ok(()), Err)
}

/// `value + interval`, with the interval as months and seconds.
fn add_interval(vals: &[Value]) -> Result<Value> {
    let whole = |v: &Value| match v {
        Value::Int64(n) => Ok(Some((*n, 0.0))),
        Value::Float64(f) => Ok(Some((f.trunc() as i64, f.fract()))),
        Value::Decimal(d) => Ok(Some((d.to_f64().trunc() as i64, d.to_f64().fract()))),
        Value::Null => Ok(None),
        _ => Err(DovetailError::InvalidArgument("INTERVAL needs a number as its factor".into())),
    };
    let (Some((months, part)), Some((secs, _))) = (whole(&vals[1])?, whole(&vals[2])?) else {
        return Ok(Value::Null);
    };
    // Like PostgreSQL, a part of a month counts as that part of 30 days.
    let secs = secs.wrapping_add((part * 30.0 * 86_400.0).round() as i64);
    let moved = |t: i64| {
        let t = if months == 0 { t } else { crate::exec::functions::add_months(t, months)? };
        t.checked_add(secs).ok_or_else(|| DovetailError::InvalidArgument("Timestamp out of range".into()))
    };
    match &vals[0] {
        Value::Null => Ok(Value::Null),
        Value::Timestamp(t) => Ok(Value::Timestamp(moved(*t)?)),
        Value::TimestampTz(t) => Ok(Value::TimestampTz(moved(*t)?)),
        Value::Date(d) => Ok(Value::Timestamp(moved(*d as i64 * 86_400)?)),
        time @ Value::Time(_) => {
            eval_binary_values(time.clone(), BinaryOp::Add, Value::Int64(secs), &JsonKeyDict::new())
        }
        // The difference of two timestamps, in seconds.
        Value::Int64(n) => Ok(Value::Int64(n.wrapping_add(months * 30 * 86_400).wrapping_add(secs))),
        other => Err(DovetailError::TypeMismatch {
            expected: "DATE, TIME or TIMESTAMP".into(),
            actual: format!("{:?}", other.data_type()),
        }),
    }
}

/// The elements of an array value. Those of a literal stay text until they are compared.
fn array_elements(array: &Value) -> Result<Vec<Value>> {
    match array {
        Value::Text(s) => crate::exec::functions::parse_array_elements(s),
        Value::Array(b) | Value::Jsonb(b) if DjbRef::new(b)?.tag() == dovetail_json::DjbTag::Array => {
            Ok(DjbRef::new(b)?.array_iter().into_iter().flatten().map(djb_ref_to_sql_value).collect())
        }
        other => Err(DovetailError::TypeMismatch {
            expected: "ARRAY".into(),
            actual: format!("{:?}", other.data_type()),
        }),
    }
}

/// The elements of `$1`, `'{1,2}'` or `'{1,2}'::int[]`, if `e` is one of these.
pub(crate) fn const_array_elements(e: &Expr, params: &[Value]) -> Option<Vec<Value>> {
    match e {
        Expr::Cast { expr, data_type: DataType::Array } => const_array_elements(expr, params),
        Expr::Literal(Literal::String(s)) => array_elements(&Value::Text(s.clone())).ok(),
        Expr::Param(i) => array_elements(params.get(i.checked_sub(1)?)?).ok(),
        _ => None,
    }
}

/// `lhs op ANY(array)` or `lhs op ALL(array)`; `vals` are lhs, array, operator and whether it is `ALL`.
fn eval_quantified(vals: &[Value], dict: &JsonKeyDict) -> Result<Value> {
    let [lhs, array, Value::Text(op), Value::Bool(all)] = vals else {
        return Err(DovetailError::InvalidArgument("ANY and ALL need an array".into()));
    };
    let op = match op.as_str() {
        "=" => BinaryOp::Eq,
        "<>" => BinaryOp::Ne,
        "<" => BinaryOp::Lt,
        "<=" => BinaryOp::Le,
        ">" => BinaryOp::Gt,
        _ => BinaryOp::Ge,
    };
    if matches!(array, Value::Null) {
        return Ok(Value::Null);
    }
    let mut unknown = false;
    for item in array_elements(array)? {
        // Array elements have no type of their own, so they take the one of the other side.
        let item = match (lhs.data_type(), item) {
            (Some(want), item) if item.data_type().is_some_and(|t| {
                t != want && (t == DataType::Text || want == DataType::Text)
            }) => cast_value(item, want, dict)?,
            (_, item) => item,
        };
        match eval_binary_values(lhs.clone(), op, item, dict)? {
            Value::Bool(b) if b != *all => return Ok(Value::Bool(b)),
            Value::Bool(_) => {}
            _ => unknown = true,
        }
    }
    Ok(if unknown { Value::Null } else { Value::Bool(*all) })
}

fn eval_scalar_function(
    name: &str,
    args: &[BoundExpr],
    row: &[Value],
    dict: &JsonKeyDict,
) -> Result<Value> {
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval_bound(a, row, dict)?);
    }
    match name {
        "fts_match" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "fts_match(text, query) takes 2 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Text(doc), Value::Text(q)) => {
                    Ok(Value::Bool(crate::fts::fts_match_doc(doc, q)))
                }
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                _ => Ok(Value::Bool(false)),
            }
        }
        "fts_rank" | "bm25" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "fts_rank(text, query) takes 2 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Text(doc), Value::Text(q)) => {
                    Ok(Value::Float64(crate::fts::fts_rank_doc(doc, q)))
                }
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Float64(0.0)),
                _ => Ok(Value::Float64(0.0)),
            }
        }
        "fts_snippet" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "fts_snippet(text, query) takes 2 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Text(doc), Value::Text(q)) => {
                    Ok(Value::Text(crate::fts::fts_snippet_doc(doc, q)))
                }
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                _ => Ok(Value::Null),
            }
        }
        "coalesce" => {
            for v in vals {
                if !matches!(v, Value::Null) {
                    return Ok(v);
                }
            }
            Ok(Value::Null)
        }
        "nullif" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "NULLIF(a, b) takes 2 arguments".into(),
                ));
            }
            if compare_values(&vals[0], &vals[1]) == Some(Ordering::Equal) {
                Ok(Value::Null)
            } else {
                Ok(vals[0].clone())
            }
        }
        "trim" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Text(s.trim().to_owned())),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("TRIM expects TEXT".into())),
        },
        "substr" | "substring" => {
            if vals.len() < 2 || vals.len() > 3 {
                return Err(DovetailError::InvalidArgument(
                    "SUBSTR(text, start [, len]) takes 2 or 3 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(s), Value::Int64(start_1)) => {
                    let chars: Vec<char> = s.chars().collect();
                    let start0 = (*start_1).max(1) as usize - 1;
                    if start0 >= chars.len() {
                        return Ok(Value::Text(String::new()));
                    }
                    let take = if vals.len() == 3 {
                        match vals[2] {
                            Value::Int64(l) if l >= 0 => l as usize,
                            Value::Null => return Ok(Value::Null),
                            _ => 0,
                        }
                    } else {
                        chars.len() - start0
                    };
                    let end = (start0 + take).min(chars.len());
                    Ok(Value::Text(chars[start0..end].iter().collect()))
                }
                _ => Err(DovetailError::InvalidArgument(
                    "SUBSTR expects (TEXT, INT [, INT])".into(),
                )),
            }
        }
        "replace" => {
            if vals.len() != 3 {
                return Err(DovetailError::InvalidArgument(
                    "REPLACE(text, from, to) takes 3 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1], &vals[2]) {
                (Value::Text(s), Value::Text(from), Value::Text(to)) => {
                    Ok(Value::Text(s.replace(from.as_str(), to.as_str())))
                }
                (Value::Null, _, _) | (_, Value::Null, _) | (_, _, Value::Null) => Ok(Value::Null),
                _ => Err(DovetailError::InvalidArgument(
                    "REPLACE expects 3 TEXT arguments".into(),
                )),
            }
        }
        "lower" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Text(s.to_lowercase())),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("LOWER expects TEXT".into())),
        },
        "upper" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Text(s.to_uppercase())),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("UPPER expects TEXT".into())),
        },
        "length" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Int64(s.chars().count() as i64)),
            Some(Value::Uuid(_)) => Ok(Value::Int64(36)),
            Some(Value::Array(b)) => Ok(jsonb_array_length(DjbRef::new(b)?)
                .map(|n| Value::Int64(n as i64))
                .unwrap_or(Value::Null)),
            Some(Value::Blob(b)) | Some(Value::Jsonb(b)) => Ok(Value::Int64(b.len() as i64)),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("LENGTH expects TEXT/BLOB/UUID/ARRAY".into())),
        },
        "abs" => match vals.first() {
            Some(Value::Int64(n)) => Ok(Value::Int64(n.abs())),
            Some(Value::Float64(f)) => Ok(Value::Float64(f.abs())),
            Some(Value::Decimal(d)) => Ok(Value::Decimal(d.abs())),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("ABS expects NUMBER".into())),
        },
        "jsonb" | "json" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Jsonb(parse_json_to_djb(s, dict)?)),
            Some(Value::Jsonb(b)) => Ok(Value::Jsonb(b.clone())),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("jsonb() expects TEXT".into())),
        },
        "json_extract" | "jsonb_extract" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument("json_extract(doc, path) takes 2 args".into()));
            }
            let Some(bytes) = ensure_djb_bytes(&vals[0], dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(ref path) = vals[1] else {
                return Ok(Value::Null);
            };
            let doc = DjbRef::new(&bytes)?;
            let Some(steps) = dovetail_json::compile_json_path(path, dict) else {
                return Ok(Value::Null);
            };
            match doc.extract_compiled_path(&steps) {
                Some(v) => Ok(match v.tag() {
                    dovetail_json::DjbTag::Null => Value::Null,
                    dovetail_json::DjbTag::False => Value::Bool(false),
                    dovetail_json::DjbTag::True => Value::Bool(true),
                    dovetail_json::DjbTag::Int64 => Value::Int64(v.as_i64().unwrap()),
                    dovetail_json::DjbTag::Float64 => Value::Float64(v.as_f64().unwrap()),
                    dovetail_json::DjbTag::String => Value::Text(v.as_str().unwrap().to_owned()),
                    _ => Value::Jsonb(v.as_bytes().to_vec()),
                }),
                None => Ok(Value::Null),
            }
        }
        "jsonb_typeof" => match vals.first() {
            Some(v) => match ensure_djb_bytes(v, dict)? {
                Some(b) => Ok(Value::Text(jsonb_typeof(DjbRef::new(&b)?).to_owned())),
                None => Ok(Value::Null),
            },
            None => Ok(Value::Null),
        },
        "jsonb_array_length" => match vals.first() {
            Some(v) => match ensure_djb_bytes(v, dict)? {
                Some(b) => Ok(jsonb_array_length(DjbRef::new(&b)?)
                    .map(|n| Value::Int64(n as i64))
                    .unwrap_or(Value::Null)),
                None => Ok(Value::Null),
            },
            None => Ok(Value::Null),
        },
        "jsonb_pretty" => match vals.first() {
            Some(v) => match ensure_djb_bytes(v, dict)? {
                Some(b) => Ok(Value::Text(jsonb_pretty(DjbRef::new(&b)?, dict))),
                None => Ok(Value::Null),
            },
            None => Ok(Value::Null),
        },
        "jsonb_strip_nulls" => match vals.first() {
            Some(v) => match ensure_djb_bytes(v, dict)? {
                Some(b) => Ok(Value::Jsonb(jsonb_strip_nulls(DjbRef::new(&b)?, dict))),
                None => Ok(Value::Null),
            },
            None => Ok(Value::Null),
        },
        "jsonb_set" => {
            if vals.len() < 3 {
                return Err(DovetailError::InvalidArgument("jsonb_set requires 3 or 4 args".into()));
            }
            let Some(lb) = ensure_djb_bytes(&vals[0], dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(ref path_str) = vals[1] else {
                return Ok(Value::Null);
            };
            let Some(nb) = ensure_djb_bytes(&vals[2], dict)? else {
                return Ok(Value::Null);
            };
            let create = match vals.get(3) {
                Some(Value::Bool(b)) => *b,
                _ => true,
            };
            let segs = parse_pg_path_array(path_str);
            Ok(Value::Jsonb(jsonb_set(
                DjbRef::new(&lb)?,
                &segs,
                DjbRef::new(&nb)?,
                create,
                dict,
            )))
        }
        "jsonb_insert" => {
            if vals.len() < 3 {
                return Err(DovetailError::InvalidArgument("jsonb_insert requires 3 or 4 args".into()));
            }
            let Some(lb) = ensure_djb_bytes(&vals[0], dict)? else {
                return Ok(Value::Null);
            };
            let Value::Text(ref path_str) = vals[1] else {
                return Ok(Value::Null);
            };
            let Some(nb) = ensure_djb_bytes(&vals[2], dict)? else {
                return Ok(Value::Null);
            };
            let after = match vals.get(3) {
                Some(Value::Bool(b)) => *b,
                _ => false,
            };
            let segs = parse_pg_path_array(path_str);
            Ok(Value::Jsonb(jsonb_insert(
                DjbRef::new(&lb)?,
                &segs,
                DjbRef::new(&nb)?,
                after,
                dict,
            )))
        }

        // ---------- Date / Time & Interval Functions ----------
        "now" | "current_timestamp" => {
            Ok(Value::Timestamp(crate::exec::functions::now_unix_secs()))
        }
        "current_date" => {
            let secs = crate::exec::functions::now_unix_secs();
            let day_secs = crate::exec::functions::date_trunc_secs("day", secs)?;
            Ok(Value::Timestamp(day_secs))
        }
        "__interval" => match vals.first() {
            Some(Value::Text(spec)) => Ok(Value::Int64(
                crate::exec::functions::parse_interval_secs(spec)?,
            )),
            _ => Err(DovetailError::InvalidArgument("INTERVAL expects TEXT".into())),
        },
        "__interval_months" | "__interval_secs" => match vals.first() {
            Some(Value::Text(spec)) => {
                let (months, secs) = crate::exec::functions::parse_interval(spec)?;
                Ok(Value::Int64(if name == "__interval_months" { months } else { secs }))
            }
            _ => Err(DovetailError::InvalidArgument("INTERVAL expects TEXT".into())),
        },
        "__add_interval" => add_interval(&vals),
        "__quantified" => eval_quantified(&vals, dict),
        "to_timestamp" | "timestamp" | "date" => match vals.first() {
            Some(v) => match crate::exec::functions::value_to_unix_secs(v)? {
                Some(s) => {
                    if name == "date" {
                        Ok(Value::Text(crate::exec::functions::format_iso_date(s)))
                    } else {
                        Ok(Value::Timestamp(s))
                    }
                }
                None => Ok(Value::Null),
            },
            None => Ok(Value::Null),
        },
        "to_char" if vals.len() == 2 => match (&vals[0], &vals[1]) {
            (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
            (
                v @ (Value::Timestamp(_) | Value::TimestampTz(_) | Value::Date(_) | Value::Text(_)),
                Value::Text(format),
            ) => match crate::exec::functions::value_to_unix_secs(v)? {
                Some(s) => {
                    Ok(Value::Text(crate::exec::functions::format_timestamp_pattern(s, format)?))
                }
                None => Ok(Value::Null),
            },
            _ => Err(DovetailError::InvalidArgument(
                "TO_CHAR(value, format) supports only dates and timestamps".into(),
            )),
        },
        "to_char" | "format_timestamp" => match vals.first() {
            Some(v) => match crate::exec::functions::value_to_unix_secs(v)? {
                Some(s) => Ok(Value::Text(crate::exec::functions::format_iso_timestamp(s))),
                None => Ok(Value::Null),
            },
            None => Ok(Value::Null),
        },
        "date_trunc" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "DATE_TRUNC(unit, ts) takes 2 arguments".into(),
                ));
            }
            let Value::Text(ref unit) = vals[0] else {
                return Ok(Value::Null);
            };
            match crate::exec::functions::value_to_unix_secs(&vals[1])? {
                Some(s) => Ok(Value::Timestamp(crate::exec::functions::date_trunc_secs(
                    unit, s,
                )?)),
                None => Ok(Value::Null),
            }
        }
        "extract" | "date_part" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "EXTRACT(field FROM ts) takes 2 arguments".into(),
                ));
            }
            let Value::Text(ref field) = vals[0] else {
                return Ok(Value::Null);
            };
            match crate::exec::functions::value_to_unix_secs(&vals[1])? {
                Some(s) => Ok(Value::Int64(crate::exec::functions::extract_field(
                    field, s,
                )?)),
                None => Ok(Value::Null),
            }
        }
        "age" => {
            if vals.is_empty() || vals.len() > 2 {
                return Err(DovetailError::InvalidArgument(
                    "AGE(ts1 [, ts2]) takes 1 or 2 arguments".into(),
                ));
            }
            let Some(t1) = crate::exec::functions::value_to_unix_secs(&vals[0])? else {
                return Ok(Value::Null);
            };
            let t2 = if vals.len() == 2 {
                match crate::exec::functions::value_to_unix_secs(&vals[1])? {
                    Some(v) => v,
                    None => return Ok(Value::Null),
                }
            } else {
                crate::exec::functions::now_unix_secs()
            };
            Ok(Value::Int64(t1 - t2))
        }

        // ---------- String Functions ----------
        "concat" => {
            let mut out = String::new();
            for v in vals {
                match v {
                    Value::Null => {} // PostgreSQL CONCAT skips NULLs!
                    Value::Text(s) => out.push_str(&s),
                    Value::Int64(n) => out.push_str(&n.to_string()),
                    Value::Float64(f) => out.push_str(&f.to_string()),
                    Value::Decimal(d) => out.push_str(&d.to_string()),
                    Value::Bool(b) => out.push_str(&b.to_string()),
                    Value::Timestamp(t) => {
                        out.push_str(&crate::exec::functions::format_iso_timestamp(t))
                    }
                    Value::TimestampTz(t) => {
                        out.push_str(&crate::exec::functions::format_iso_timestamptz(t))
                    }
                    Value::Date(d) => out.push_str(&format_date_days(d)),
                    Value::Time(t) => out.push_str(&format_time_micros(t)),
                    Value::Uuid(u) => out.push_str(&format_uuid(&u)),
                    Value::Jsonb(b) | Value::Array(b) => {
                        if let Ok(r) = DjbRef::new(&b) {
                            out.push_str(&r.to_owned_value(dict).to_json_string());
                        }
                    }
                    Value::Blob(b) => out.push_str(&format!("<{} bytes>", b.len())),
                }
            }
            Ok(Value::Text(out))
        }
        "concat_ws" => {
            if vals.is_empty() {
                return Err(DovetailError::InvalidArgument(
                    "CONCAT_WS(sep, ...) requires at least 1 argument".into(),
                ));
            }
            let Value::Text(ref sep) = vals[0] else {
                return Ok(Value::Null);
            };
            let mut parts = Vec::new();
            for v in &vals[1..] {
                match v {
                    Value::Null => {}
                    Value::Text(s) => parts.push(s.clone()),
                    Value::Int64(n) => parts.push(n.to_string()),
                    Value::Float64(f) => parts.push(f.to_string()),
                    Value::Decimal(d) => parts.push(d.to_string()),
                    Value::Bool(b) => parts.push(b.to_string()),
                    Value::Timestamp(t) => {
                        parts.push(crate::exec::functions::format_iso_timestamp(*t))
                    }
                    Value::TimestampTz(t) => {
                        parts.push(crate::exec::functions::format_iso_timestamptz(*t))
                    }
                    Value::Date(d) => parts.push(format_date_days(*d)),
                    Value::Time(t) => parts.push(format_time_micros(*t)),
                    Value::Uuid(u) => parts.push(format_uuid(u)),
                    _ => {}
                }
            }
            Ok(Value::Text(parts.join(sep)))
        }
        "ltrim" => match vals.first() {
            Some(Value::Text(s)) => {
                if let Some(Value::Text(chars)) = vals.get(1) {
                    Ok(Value::Text(
                        s.trim_start_matches(|c| chars.contains(c)).to_owned(),
                    ))
                } else {
                    Ok(Value::Text(s.trim_start().to_owned()))
                }
            }
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("LTRIM expects TEXT".into())),
        },
        "rtrim" => match vals.first() {
            Some(Value::Text(s)) => {
                if let Some(Value::Text(chars)) = vals.get(1) {
                    Ok(Value::Text(
                        s.trim_end_matches(|c| chars.contains(c)).to_owned(),
                    ))
                } else {
                    Ok(Value::Text(s.trim_end().to_owned()))
                }
            }
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("RTRIM expects TEXT".into())),
        },
        "left" | "right" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(format!(
                    "{}(text, n) takes 2 arguments",
                    name.to_uppercase()
                )));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(s), Value::Int64(n)) => {
                    let chars: Vec<char> = s.chars().collect();
                    let k = (*n).max(0) as usize;
                    let slice = if name == "left" {
                        &chars[..k.min(chars.len())]
                    } else {
                        let start = chars.len().saturating_sub(k);
                        &chars[start..]
                    };
                    Ok(Value::Text(slice.iter().collect()))
                }
                _ => Err(DovetailError::InvalidArgument("LEFT/RIGHT expects (TEXT, INT)".into())),
            }
        }
        "reverse" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Text(s.chars().rev().collect())),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("REVERSE expects TEXT".into())),
        },
        "repeat" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "REPEAT(text, n) takes 2 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(s), Value::Int64(n)) => {
                    Ok(Value::Text(s.repeat((*n).clamp(0, 100_000) as usize)))
                }
                _ => Err(DovetailError::InvalidArgument("REPEAT expects (TEXT, INT)".into())),
            }
        }
        "strpos" | "instr" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "STRPOS(text, sub) takes 2 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(hay), Value::Text(needle)) => {
                    let pos = hay
                        .find(needle.as_str())
                        .map(|byte_idx| hay[..byte_idx].chars().count() as i64 + 1)
                        .unwrap_or(0);
                    Ok(Value::Int64(pos))
                }
                _ => Err(DovetailError::InvalidArgument("STRPOS expects (TEXT, TEXT)".into())),
            }
        }
        "split_part" => {
            if vals.len() != 3 {
                return Err(DovetailError::InvalidArgument(
                    "SPLIT_PART(text, delim, field) takes 3 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1], &vals[2]) {
                (Value::Null, _, _) | (_, Value::Null, _) | (_, _, Value::Null) => Ok(Value::Null),
                (Value::Text(s), Value::Text(d), Value::Int64(field)) => {
                    if *field <= 0 {
                        return Ok(Value::Text(String::new()));
                    }
                    let part = s
                        .split(d.as_str())
                        .nth((*field as usize) - 1)
                        .unwrap_or("");
                    Ok(Value::Text(part.to_owned()))
                }
                _ => Err(DovetailError::InvalidArgument(
                    "SPLIT_PART expects (TEXT, TEXT, INT)".into(),
                )),
            }
        }
        "lpad" | "rpad" => {
            if vals.len() < 2 || vals.len() > 3 {
                return Err(DovetailError::InvalidArgument(
                    "LPAD/RPAD(text, len [, fill]) takes 2 or 3 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(s), Value::Int64(target_len)) => {
                    let fill = match vals.get(2) {
                        Some(Value::Text(f)) if !f.is_empty() => f.clone(),
                        Some(Value::Null) => return Ok(Value::Null),
                        _ => " ".to_string(),
                    };
                    let tlen = (*target_len).max(0) as usize;
                    let chars: Vec<char> = s.chars().collect();
                    if chars.len() >= tlen {
                        return Ok(Value::Text(chars[..tlen].iter().collect()));
                    }
                    let need = tlen - chars.len();
                    let fill_chars: Vec<char> = fill.chars().collect();
                    let pad: String = (0..need)
                        .map(|i| fill_chars[i % fill_chars.len()])
                        .collect();
                    if name == "lpad" {
                        Ok(Value::Text(format!("{}{}", pad, s)))
                    } else {
                        Ok(Value::Text(format!("{}{}", s, pad)))
                    }
                }
                _ => Err(DovetailError::InvalidArgument(
                    "LPAD/RPAD expects (TEXT, INT [, TEXT])".into(),
                )),
            }
        }

        // ---------- Math, Random & UUID Functions ----------
        "round" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int64(n)) => Ok(Value::Int64(*n)),
            Some(Value::Decimal(d)) => {
                let digits = match vals.get(1) {
                    Some(Value::Int64(s)) if *s >= 0 => (*s).min(28) as u8,
                    _ => 0,
                };
                Ok(Value::Decimal(d.rescale(digits)?))
            }
            Some(Value::Float64(f)) => {
                let digits = match vals.get(1) {
                    Some(Value::Int64(d)) => *d as i32,
                    _ => 0,
                };
                if digits == 0 {
                    Ok(Value::Float64(f.round()))
                } else {
                    let factor = 10f64.powi(digits);
                    Ok(Value::Float64((f * factor).round() / factor))
                }
            }
            _ => Err(DovetailError::InvalidArgument("ROUND expects NUMBER".into())),
        },
        "floor" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int64(n)) => Ok(Value::Int64(*n)),
            Some(Value::Float64(f)) => Ok(Value::Float64(f.floor())),
            _ => Err(DovetailError::InvalidArgument("FLOOR expects NUMBER".into())),
        },
        "ceil" | "ceiling" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int64(n)) => Ok(Value::Int64(*n)),
            Some(Value::Float64(f)) => Ok(Value::Float64(f.ceil())),
            _ => Err(DovetailError::InvalidArgument("CEIL expects NUMBER".into())),
        },
        "power" | "pow" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "POWER(base, exp) takes 2 arguments".into(),
                ));
            }
            let as_f = |v: &Value| -> Option<f64> {
                match v {
                    Value::Int64(n) => Some(*n as f64),
                    Value::Float64(f) => Some(*f),
                    _ => None,
                }
            };
            if matches!(vals[0], Value::Null) || matches!(vals[1], Value::Null) {
                return Ok(Value::Null);
            }
            match (as_f(&vals[0]), as_f(&vals[1])) {
                (Some(a), Some(b)) => Ok(Value::Float64(a.powf(b))),
                _ => Err(DovetailError::InvalidArgument("POWER expects 2 NUMBERs".into())),
            }
        }
        "sqrt" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int64(n)) => Ok(Value::Float64((*n as f64).sqrt())),
            Some(Value::Float64(f)) => Ok(Value::Float64(f.sqrt())),
            _ => Err(DovetailError::InvalidArgument("SQRT expects NUMBER".into())),
        },
        "mod" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument("MOD(a, b) takes 2 arguments".into()));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (_, Value::Int64(0)) => Err(DovetailError::InvalidArgument("Modulo by zero".into())),
                (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a % b)),
                (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(a % b)),
                (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64((*a as f64) % b)),
                (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(a % (*b as f64))),
                _ => Err(DovetailError::InvalidArgument("MOD expects 2 NUMBERs".into())),
            }
        }
        "ln" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int64(n)) => Ok(Value::Float64((*n as f64).ln())),
            Some(Value::Float64(f)) => Ok(Value::Float64(f.ln())),
            _ => Err(DovetailError::InvalidArgument("LN expects NUMBER".into())),
        },
        "log" | "log10" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int64(n)) => Ok(Value::Float64((*n as f64).log10())),
            Some(Value::Float64(f)) => Ok(Value::Float64(f.log10())),
            _ => Err(DovetailError::InvalidArgument("LOG expects NUMBER".into())),
        },
        "sign" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Int64(n)) => Ok(Value::Int64(n.signum())),
            Some(Value::Float64(f)) => Ok(Value::Float64(if *f == 0.0 {
                0.0
            } else {
                f.signum()
            })),
            _ => Err(DovetailError::InvalidArgument("SIGN expects NUMBER".into())),
        },
        "greatest" | "least" => {
            let mut best: Option<Value> = None;
            let want = if name == "greatest" {
                Ordering::Greater
            } else {
                Ordering::Less
            };
            for v in vals {
                if matches!(v, Value::Null) {
                    continue;
                }
                if best
                    .as_ref()
                    .map_or(true, |b| compare_values(&v, b) == Some(want))
                {
                    best = Some(v);
                }
            }
            Ok(best.unwrap_or(Value::Null))
        }
        "random" => {
            let r = (crate::exec::functions::next_random_u64() >> 11) as f64
                / ((1u64 << 53) as f64);
            Ok(Value::Float64(r))
        }
        "gen_random_uuid" => Ok(Value::Uuid(crate::exec::functions::gen_random_uuid_bytes())),
        "version" => Ok(Value::Text(
            concat!("PostgreSQL 15.0 (DovetailDB ", env!("CARGO_PKG_VERSION"), ")").into(),
        )),
        "current_database" => Ok(Value::Text("dovetail".into())),
        "current_schema" => Ok(Value::Text("public".into())),
        "current_schemas" => {
            let include_implicit = matches!(vals.first(), Some(Value::Bool(true)));
            let schemas = if include_implicit {
                vec![Value::Text("pg_catalog".into()), Value::Text("public".into())]
            } else {
                vec![Value::Text("public".into())]
            };
            Ok(Value::Array(sql_values_to_djb_array(&schemas, dict)?))
        }
        "current_user" | "session_user" => Ok(Value::Text("postgres".into())),
        "current_setting" => {
            let key = match vals.first() {
                Some(Value::Text(s)) => s.trim().to_ascii_lowercase(),
                _ => String::new(),
            };
            let val = match key.as_str() {
                "server_version" => concat!("15.0 (DovetailDB ", env!("CARGO_PKG_VERSION"), ")"),
                "server_version_num" => "150000",
                "server_encoding" | "client_encoding" => "UTF8",
                "standard_conforming_strings" | "integer_datetimes" | "is_superuser" => "on",
                "transaction_read_only" | "default_transaction_read_only" => "off",
                "transaction_isolation" | "default_transaction_isolation" => "repeatable read",
                "timezone" => "UTC",
                "datestyle" => "ISO, MDY",
                "search_path" => "\"$user\", public",
                "max_index_keys" => "32",
                "max_identifier_length" => "63",
                "bytea_output" => "hex",
                "lc_collate" | "lc_ctype" => "C.UTF-8",
                _ => "",
            };
            Ok(Value::Text(val.into()))
        }
        "set_config" => Ok(vals.get(1).cloned().unwrap_or(Value::Null)),
        "pg_backend_pid" => Ok(Value::Int64(std::process::id() as i64)),
        "pg_is_in_recovery" => Ok(Value::Bool(false)),
        "txid_current" | "pg_current_xact_id" => Ok(Value::Int64(1)),
        "pg_encoding_to_char" => Ok(Value::Text("UTF8".into())),
        "pg_get_userbyid" => Ok(Value::Text("postgres".into())),
        "pg_table_is_visible"
        | "pg_function_is_visible"
        | "pg_type_is_visible"
        | "pg_opclass_is_visible"
        | "pg_operator_is_visible"
        | "pg_collation_is_visible"
        | "has_schema_privilege"
        | "has_table_privilege"
        | "has_database_privilege"
        | "has_any_column_privilege"
        | "has_function_privilege"
        | "has_tablespace_privilege"
        | "pg_has_role" => Ok(Value::Bool(true)),
        "pg_database_size"
        | "pg_total_relation_size"
        | "pg_relation_size"
        | "pg_table_size"
        | "pg_indexes_size"
        | "pg_stat_get_numscans" => Ok(Value::Int64(0)),
        "pg_get_expr" => match vals.first() {
            Some(Value::Text(s)) => Ok(Value::Text(s.clone())),
            _ => Ok(Value::Null),
        },
        "pg_get_partkeydef"
        | "pg_get_serial_sequence"
        | "obj_description"
        | "col_description"
        | "shobj_description" => Ok(Value::Null),
        "pg_get_indexdef"
        | "pg_get_viewdef"
        | "pg_get_constraintdef"
        | "pg_get_triggerdef"
        | "pg_tablespace_location" => Ok(Value::Text(String::new())),
        "format_type" => {
            let oid = match vals.first() {
                Some(Value::Int64(n)) => *n,
                _ => 25,
            };
            let tname = match oid {
                16 => "boolean",
                17 => "bytea",
                18 => "\"char\"",
                19 => "name",
                20 => "bigint",
                21 => "smallint",
                23 => "integer",
                25 => "text",
                26 => "oid",
                114 => "json",
                700 => "real",
                701 => "double precision",
                1009 => "text[]",
                1042 => "character",
                1043 => "character varying",
                1082 => "date",
                1083 => "time without time zone",
                1114 => "timestamp without time zone",
                1184 => "timestamp with time zone",
                1700 => "numeric",
                2205 => "regclass",
                2950 => "uuid",
                3802 => "jsonb",
                _ => "text",
            };
            Ok(Value::Text(tname.into()))
        }
        "uuid" => match vals.first() {
            None => Ok(Value::Uuid(crate::exec::functions::gen_random_uuid_bytes())),
            Some(Value::Null) => Ok(Value::Null),
            Some(Value::Uuid(u)) => Ok(Value::Uuid(*u)),
            Some(Value::Text(s)) => Ok(Value::Uuid(parse_uuid_str(s)?)),
            _ => Err(DovetailError::InvalidArgument("UUID() expects TEXT".into())),
        },
        "decimal" | "numeric" => match vals.first() {
            None | Some(Value::Null) => Ok(Value::Null),
            Some(v) => cast_value(v.clone(), DataType::Decimal, dict),
        },
        "__array" => Ok(Value::Array(sql_values_to_djb_array(&vals, dict)?)),
        "__array_get" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument("Array subscript expects 2 args".into()));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Array(b) | Value::Jsonb(b), Value::Int64(idx_1)) => {
                    if *idx_1 <= 0 {
                        return Ok(Value::Null);
                    }
                    let doc = DjbRef::new(b)?;
                    Ok(op_arrow_idx(doc, (*idx_1 - 1) as isize)
                        .map(djb_ref_to_sql_value)
                        .unwrap_or(Value::Null))
                }
                _ => Ok(Value::Null),
            }
        }
        "array_length" | "cardinality" => match vals.first() {
            Some(Value::Null) | None => Ok(Value::Null),
            Some(Value::Array(b) | Value::Jsonb(b)) => Ok(jsonb_array_length(DjbRef::new(b)?)
                .map(|n| Value::Int64(n as i64))
                .unwrap_or(Value::Null)),
            _ => Ok(Value::Null),
        },
        "array_append" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "ARRAY_APPEND(arr, elem) takes 2 arguments".into(),
                ));
            }
            match &vals[0] {
                Value::Null => Ok(Value::Array(sql_values_to_djb_array(&vals[1..2], dict)?)),
                Value::Array(b) | Value::Jsonb(b) => {
                    let elem = sql_values_to_djb_array(&vals[1..2], dict)?;
                    Ok(Value::Array(op_concat(DjbRef::new(b)?, DjbRef::new(&elem)?, dict)))
                }
                _ => Err(DovetailError::InvalidArgument("ARRAY_APPEND expects ARRAY".into())),
            }
        }
        "array_cat" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "ARRAY_CAT(a, b) takes 2 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, Value::Array(b)) | (Value::Array(b), Value::Null) => {
                    Ok(Value::Array(b.clone()))
                }
                (Value::Array(a) | Value::Jsonb(a), Value::Array(b) | Value::Jsonb(b)) => {
                    Ok(Value::Array(op_concat(DjbRef::new(a)?, DjbRef::new(b)?, dict)))
                }
                _ => Ok(Value::Null),
            }
        }
        "array_contains" => {
            if vals.len() != 2 {
                return Err(DovetailError::InvalidArgument(
                    "ARRAY_CONTAINS(arr, elem) takes 2 arguments".into(),
                ));
            }
            match &vals[0] {
                Value::Null => Ok(Value::Null),
                Value::Array(b) | Value::Jsonb(b) => {
                    let elems = dovetail_json::jsonb_array_elements(DjbRef::new(b)?)?;
                    let found = elems.into_iter().any(|el| {
                        let sv = djb_ref_to_sql_value(el);
                        compare_values(&sv, &vals[1]) == Some(Ordering::Equal)
                    });
                    Ok(Value::Bool(found))
                }
                _ => Ok(Value::Bool(false)),
            }
        }
        "regexp_match" | "regexp_like" => {
            if vals.len() < 2 {
                return Err(DovetailError::InvalidArgument(
                    "REGEXP_LIKE(text, pattern [, flags]) takes 2 or 3 arguments".into(),
                ));
            }
            match (&vals[0], &vals[1]) {
                (Value::Null, _) | (_, Value::Null) => Ok(Value::Null),
                (Value::Text(t), Value::Text(p)) => {
                    let ci = matches!(vals.get(2), Some(Value::Text(f)) if f.contains('i'));
                    Ok(Value::Bool(crate::exec::functions::regex_match(t, p, ci)?))
                }
                _ => Ok(Value::Bool(false)),
            }
        }
        other => Err(DovetailError::InvalidArgument(format!(
            "Unknown SQL scalar function '{}'",
            other
        ))),
    }
}

pub fn cast_value(v: Value, dt: DataType, dict: &JsonKeyDict) -> Result<Value> {
    if matches!(v, Value::Null) {
        return Ok(Value::Null);
    }
    match (v, dt) {
        (Value::Int64(n), DataType::Int64) => Ok(Value::Int64(n)),
        (Value::Float64(f), DataType::Int64) => Ok(Value::Int64(f as i64)),
        (Value::Text(s), DataType::Int64) => {
            let trimmed = s.trim();
            if let Ok(n) = trimmed.parse::<i64>() {
                Ok(Value::Int64(n))
            } else if let Some(oid) = pg_regclass_oid(trimmed) {
                Ok(Value::Int64(oid))
            } else {
                Err(DovetailError::InvalidArgument(format!(
                    "Cannot cast '{}' to BIGINT",
                    s
                )))
            }
        }
        (Value::Bool(b), DataType::Int64) => Ok(Value::Int64(b as i64)),
        (Value::Decimal(d), DataType::Int64) => Ok(Value::Int64(d.to_i64())),

        (Value::Float64(f), DataType::Float64) => Ok(Value::Float64(f)),
        (Value::Int64(n), DataType::Float64) => Ok(Value::Float64(n as f64)),
        (Value::Decimal(d), DataType::Float64) => Ok(Value::Float64(d.to_f64())),
        (Value::Text(s), DataType::Float64) => s
            .trim()
            .parse::<f64>()
            .map(Value::Float64)
            .map_err(|_| DovetailError::InvalidArgument(format!("Cannot cast '{}' to DOUBLE", s))),

        (Value::Decimal(d), DataType::Decimal) => Ok(Value::Decimal(d)),
        (Value::Int64(n), DataType::Decimal) => Ok(Value::Decimal(Decimal::from_i64(n))),
        (Value::Float64(f), DataType::Decimal) => Ok(Value::Decimal(Decimal::from_f64(f)?)),
        (Value::Text(s), DataType::Decimal) => Ok(Value::Decimal(Decimal::parse_str(&s)?)),

        (Value::Date(d), DataType::Date) => Ok(Value::Date(d)),
        (Value::Timestamp(ts), DataType::Date) | (Value::TimestampTz(ts), DataType::Date) => {
            Ok(Value::Date(ts.div_euclid(86_400) as i32))
        }
        (Value::Text(s), DataType::Date) => Ok(Value::Date(parse_date_str(&s)?)),

        (Value::Time(t), DataType::Time) => Ok(Value::Time(t)),
        (Value::Text(s), DataType::Time) => Ok(Value::Time(parse_time_str(&s)?)),

        (Value::Uuid(u), DataType::Uuid) => Ok(Value::Uuid(u)),
        (Value::Text(s), DataType::Uuid) => Ok(Value::Uuid(parse_uuid_str(&s)?)),
        (Value::Blob(b), DataType::Uuid) if b.len() == 16 => {
            let mut u = [0u8; 16];
            u.copy_from_slice(&b);
            Ok(Value::Uuid(u))
        }

        (Value::Array(b), DataType::Array) | (Value::Jsonb(b), DataType::Array) => {
            Ok(Value::Array(b))
        }
        (Value::Text(s), DataType::Array) => {
            let trimmed = s.trim();
            let json_s = if trimmed.starts_with('[') {
                trimmed.to_owned()
            } else if trimmed.starts_with('{') && trimmed.ends_with('}') {
                // PostgreSQL `{a,b,c}` array literal -> JSON array
                let inner = &trimmed[1..trimmed.len() - 1];
                if inner.trim().is_empty() {
                    "[]".to_owned()
                } else {
                    let parts: Vec<String> = inner
                        .split(',')
                        .map(|p| {
                            let pt = p.trim();
                            if pt.parse::<i64>().is_ok()
                                || pt.parse::<f64>().is_ok()
                                || pt == "true"
                                || pt == "false"
                                || pt == "null"
                                || (pt.starts_with('"') && pt.ends_with('"'))
                            {
                                pt.to_owned()
                            } else {
                                format!("\"{}\"", pt.replace('"', "\\\""))
                            }
                        })
                        .collect();
                    format!("[{}]", parts.join(","))
                }
            } else {
                format!("[{}]", trimmed)
            };
            Ok(Value::Array(parse_json_to_djb(&json_s, dict)?))
        }

        (Value::Bool(b), DataType::Bool) => Ok(Value::Bool(b)),
        (Value::Text(s), DataType::Bool) => match s.trim().to_ascii_lowercase().as_str() {
            "true" | "t" | "1" | "yes" => Ok(Value::Bool(true)),
            "false" | "f" | "0" | "no" => Ok(Value::Bool(false)),
            _ => Err(DovetailError::InvalidArgument(format!(
                "Cannot cast '{}' to BOOL",
                s
            ))),
        },
        (Value::Int64(n), DataType::Bool) => Ok(Value::Bool(n != 0)),

        (Value::Text(s), DataType::Text) => Ok(Value::Text(s)),
        (Value::Int64(n), DataType::Text) => Ok(Value::Text(n.to_string())),
        (Value::Float64(f), DataType::Text) => Ok(Value::Text(f.to_string())),
        (Value::Decimal(d), DataType::Text) => Ok(Value::Text(d.to_string())),
        (Value::Bool(b), DataType::Text) => Ok(Value::Text(b.to_string())),
        (Value::Timestamp(t), DataType::Text) => {
            Ok(Value::Text(crate::exec::functions::format_iso_timestamp(t)))
        }
        (Value::TimestampTz(t), DataType::Text) => {
            Ok(Value::Text(crate::exec::functions::format_iso_timestamptz(t)))
        }
        (Value::Date(d), DataType::Text) => Ok(Value::Text(format_date_days(d))),
        (Value::Time(t), DataType::Text) => Ok(Value::Text(format_time_micros(t))),
        (Value::Uuid(u), DataType::Text) => Ok(Value::Text(format_uuid(&u))),
        (Value::Jsonb(b), DataType::Text) | (Value::Array(b), DataType::Text) => {
            let doc = DjbRef::new(&b)?;
            Ok(Value::Text(doc.to_owned_value(dict).to_json_string()))
        }

        (Value::Jsonb(b), DataType::Jsonb) | (Value::Array(b), DataType::Jsonb) => {
            Ok(Value::Jsonb(b))
        }
        (Value::Text(s), DataType::Jsonb) => Ok(Value::Jsonb(parse_json_to_djb(&s, dict)?)),

        (Value::Blob(b), DataType::Blob) => Ok(Value::Blob(b)),
        (Value::Uuid(u), DataType::Blob) => Ok(Value::Blob(u.to_vec())),
        (Value::Int64(n), DataType::Timestamp) => Ok(Value::Timestamp(n)),
        (Value::Timestamp(n), DataType::Timestamp) | (Value::TimestampTz(n), DataType::Timestamp) => {
            Ok(Value::Timestamp(n))
        }
        (Value::Date(d), DataType::Timestamp) => Ok(Value::Timestamp((d as i64) * 86_400)),
        (Value::Text(s), DataType::Timestamp) => Ok(Value::Timestamp(
            crate::exec::functions::parse_timestamp_str(&s)?,
        )),
        (Value::Int64(n), DataType::TimestampTz) => Ok(Value::TimestampTz(n)),
        (Value::Timestamp(n), DataType::TimestampTz)
        | (Value::TimestampTz(n), DataType::TimestampTz) => Ok(Value::TimestampTz(n)),
        (Value::Date(d), DataType::TimestampTz) => Ok(Value::TimestampTz((d as i64) * 86_400)),
        (Value::Text(s), DataType::TimestampTz) => Ok(Value::TimestampTz(
            crate::exec::functions::parse_timestamptz_str(&s)?,
        )),
        (val, target) => Err(DovetailError::TypeMismatch {
            expected: target.to_string(),
            actual: format!("{:?}", val.data_type()),
        }),
    }
}

/// Compares two values for `ORDER BY` respecting `ASC`/`DESC` and `NULLS FIRST`/`NULLS LAST`.
/// Default when `nulls_first` is `None`: `ASC` places `NULL` first, `DESC` places `NULL` last.
#[inline]
pub fn compare_order_by_values(
    a: &Value,
    b: &Value,
    desc: bool,
    nulls_first: Option<bool>,
) -> Ordering {
    match (a, b) {
        (Value::Null, Value::Null) => Ordering::Equal,
        (Value::Null, _) => {
            if nulls_first.unwrap_or(!desc) {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
        (_, Value::Null) => {
            if nulls_first.unwrap_or(!desc) {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        _ => {
            let ord = compare_values(a, b).unwrap_or(Ordering::Equal);
            if desc {
                ord.reverse()
            } else {
                ord
            }
        }
    }
}

pub fn compare_values(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, Value::Null) => Some(Ordering::Equal),
        (Value::Null, _) => Some(Ordering::Less),
        (_, Value::Null) => Some(Ordering::Greater),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Int64(x), Value::Int64(y)) => Some(x.cmp(y)),
        (Value::Timestamp(x), Value::Timestamp(y))
        | (Value::TimestampTz(x), Value::TimestampTz(y))
        | (Value::Timestamp(x), Value::TimestampTz(y))
        | (Value::TimestampTz(x), Value::Timestamp(y)) => Some(x.cmp(y)),
        (Value::Timestamp(x), Value::Int64(y))
        | (Value::Int64(x), Value::Timestamp(y))
        | (Value::TimestampTz(x), Value::Int64(y))
        | (Value::Int64(x), Value::TimestampTz(y)) => Some(x.cmp(y)),
        (Value::Timestamp(x), Value::Text(s)) => {
            crate::exec::functions::parse_timestamp_str(s).ok().map(|y| x.cmp(&y))
        }
        (Value::Text(s), Value::Timestamp(y)) => {
            crate::exec::functions::parse_timestamp_str(s).ok().map(|x| x.cmp(y))
        }
        (Value::TimestampTz(x), Value::Text(s)) => {
            crate::exec::functions::parse_timestamptz_str(s).ok().map(|y| x.cmp(&y))
        }
        (Value::Text(s), Value::TimestampTz(y)) => {
            crate::exec::functions::parse_timestamptz_str(s).ok().map(|x| x.cmp(y))
        }
        (Value::Float64(x), Value::Float64(y)) => x.partial_cmp(y),
        (Value::Int64(x), Value::Float64(y)) => (*x as f64).partial_cmp(y),
        (Value::Float64(x), Value::Int64(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Decimal(x), Value::Decimal(y)) => Some(x.cmp_exact(*y)),
        (Value::Decimal(x), Value::Int64(y)) => Some(x.cmp_exact(Decimal::from_i64(*y))),
        (Value::Int64(x), Value::Decimal(y)) => Some(Decimal::from_i64(*x).cmp_exact(*y)),
        (Value::Decimal(x), Value::Float64(y)) => {
            Decimal::from_f64(*y).ok().map(|dy| x.cmp_exact(dy))
        }
        (Value::Float64(x), Value::Decimal(y)) => {
            Decimal::from_f64(*x).ok().map(|dx| dx.cmp_exact(*y))
        }
        (Value::Date(x), Value::Date(y)) => Some(x.cmp(y)),
        (Value::Date(x), Value::Text(s)) => parse_date_str(s).ok().map(|y| x.cmp(&y)),
        (Value::Text(s), Value::Date(y)) => parse_date_str(s).ok().map(|x| x.cmp(y)),
        (Value::Date(x), Value::Timestamp(y)) | (Value::Date(x), Value::TimestampTz(y)) => {
            Some(((*x as i64) * 86_400).cmp(y))
        }
        (Value::Timestamp(x), Value::Date(y)) | (Value::TimestampTz(x), Value::Date(y)) => {
            Some(x.cmp(&((*y as i64) * 86_400)))
        }
        (Value::Time(x), Value::Time(y)) => Some(x.cmp(y)),
        (Value::Time(x), Value::Text(s)) => parse_time_str(s).ok().map(|y| x.cmp(&y)),
        (Value::Text(s), Value::Time(y)) => parse_time_str(s).ok().map(|x| x.cmp(y)),
        (Value::Uuid(x), Value::Uuid(y)) => Some(x.cmp(y)),
        (Value::Uuid(x), Value::Text(s)) => parse_uuid_str(s).ok().map(|y| x.cmp(&y)),
        (Value::Text(s), Value::Uuid(y)) => parse_uuid_str(s).ok().map(|x| x.cmp(y)),
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        (Value::Blob(x), Value::Blob(y)) => Some(x.cmp(y)),
        (Value::Jsonb(x), Value::Jsonb(y)) => Some(x.cmp(y)),
        (Value::Array(x), Value::Array(y)) => Some(x.cmp(y)),
        _ => None,
    }
}

pub(crate) fn djb_ref_to_sql_value(v: DjbRef<'_>) -> Value {
    match v.tag() {
        dovetail_json::DjbTag::Null => Value::Null,
        dovetail_json::DjbTag::False => Value::Bool(false),
        dovetail_json::DjbTag::True => Value::Bool(true),
        dovetail_json::DjbTag::Int64 => Value::Int64(v.as_i64().unwrap_or(0)),
        dovetail_json::DjbTag::Float64 => Value::Float64(v.as_f64().unwrap_or(0.0)),
        dovetail_json::DjbTag::String => Value::Text(v.as_str().unwrap_or("").to_owned()),
        dovetail_json::DjbTag::Array => Value::Array(v.as_bytes().to_vec()),
        dovetail_json::DjbTag::Object => Value::Jsonb(v.as_bytes().to_vec()),
    }
}

pub(crate) fn sql_values_to_djb_array(vals: &[Value], dict: &JsonKeyDict) -> Result<Vec<u8>> {
    let mut json_str = String::from("[");
    for (i, v) in vals.iter().enumerate() {
        if i > 0 {
            json_str.push(',');
        }
        match v {
            Value::Null => json_str.push_str("null"),
            Value::Bool(b) => json_str.push_str(if *b { "true" } else { "false" }),
            Value::Int64(n) | Value::Timestamp(n) | Value::TimestampTz(n) => {
                json_str.push_str(&n.to_string())
            }
            Value::Float64(f) => json_str.push_str(&f.to_string()),
            Value::Decimal(d) => json_str.push_str(&d.to_string()),
            Value::Date(d) => {
                json_str.push('"');
                json_str.push_str(&format_date_days(*d));
                json_str.push('"');
            }
            Value::Time(t) => {
                json_str.push('"');
                json_str.push_str(&format_time_micros(*t));
                json_str.push('"');
            }
            Value::Uuid(u) => {
                json_str.push('"');
                json_str.push_str(&format_uuid(u));
                json_str.push('"');
            }
            Value::Text(s) => {
                json_str.push('"');
                for ch in s.chars() {
                    match ch {
                        '"' => json_str.push_str("\\\""),
                        '\\' => json_str.push_str("\\\\"),
                        '\n' => json_str.push_str("\\n"),
                        '\r' => json_str.push_str("\\r"),
                        '\t' => json_str.push_str("\\t"),
                        other => json_str.push(other),
                    }
                }
                json_str.push('"');
            }
            Value::Jsonb(b) | Value::Array(b) => {
                if let Ok(r) = DjbRef::new(b) {
                    json_str.push_str(&r.to_owned_value(dict).to_json_string());
                } else {
                    json_str.push_str("null");
                }
            }
            Value::Blob(b) => {
                json_str.push_str(&format!("\"<{} bytes>\"", b.len()));
            }
        }
    }
    json_str.push(']');
    parse_json_to_djb(&json_str, dict)
}

fn sql_like_match(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '_' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '%' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '%' {
        pi += 1;
    }
    pi == p.len()
}

fn pg_regclass_oid(name: &str) -> Option<i64> {
    let clean = name
        .trim()
        .trim_matches('"')
        .to_ascii_lowercase();
    let bare = clean.strip_prefix("pg_catalog.").unwrap_or(&clean);
    match bare {
        "pg_class" => Some(1259),
        "pg_namespace" => Some(2615),
        "pg_constraint" => Some(2606),
        "pg_type" => Some(1247),
        "pg_proc" => Some(1255),
        "pg_trigger" => Some(2620),
        "pg_database" => Some(1262),
        "pg_attrdef" => Some(2604),
        "pg_index" => Some(2610),
        "pg_roles" | "pg_authid" => Some(1260),
        "pg_tablespace" => Some(1213),
        "pg_extension" => Some(3079),
        "pg_language" => Some(2612),
        "pg_collation" => Some(3456),
        "pg_am" => Some(2601),
        "pg_conversion" => Some(2607),
        "pg_rewrite" => Some(2618),
        "pg_operator" => Some(2617),
        "pg_opclass" => Some(2616),
        _ => None,
    }
}
