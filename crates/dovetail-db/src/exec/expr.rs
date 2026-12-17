use std::cmp::Ordering;
use std::collections::HashSet;

use dovetail_common::{DataType, DovetailError, Result, TableSchema, Value};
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
                .position(|(ta, cn)| ta.eq_ignore_ascii_case(t) && cn.eq_ignore_ascii_case(name))
                .ok_or_else(|| {
                    DovetailError::InvalidArgument(format!("Column '{}.{}' not found", t, name))
                })
        } else {
            let mut found = None;
            for (idx, (_, cn)) in self.columns.iter().enumerate() {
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
            for item in list {
                let rhs = eval_bound(item, row, dict)?;
                if compare_values(&lhs, &rhs) == Some(Ordering::Equal) {
                    found = true;
                    break;
                }
            }
            Ok(Value::Bool(if *negated { !found } else { found }))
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
            _ => Err(DovetailError::TypeMismatch {
                expected: "NUMBER".into(),
                actual: "non-numeric".into(),
            }),
        },
        BinaryOp::Sub => match (lv, rv) {
            (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a.wrapping_sub(b))),
            (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(a - b)),
            (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(a as f64 - b)),
            (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(a - b as f64)),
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
                expected: "NUMBER or JSONB".into(),
                actual: "incompatible".into(),
            }),
        },
        BinaryOp::Mul => match (lv, rv) {
            (Value::Int64(a), Value::Int64(b)) => Ok(Value::Int64(a.wrapping_mul(b))),
            (Value::Float64(a), Value::Float64(b)) => Ok(Value::Float64(a * b)),
            (Value::Int64(a), Value::Float64(b)) => Ok(Value::Float64(a as f64 * b)),
            (Value::Float64(a), Value::Int64(b)) => Ok(Value::Float64(a * b as f64)),
            _ => Err(DovetailError::TypeMismatch {
                expected: "NUMBER".into(),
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
            _ => Err(DovetailError::TypeMismatch {
                expected: "NUMBER".into(),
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
            _ => Err(DovetailError::TypeMismatch {
                expected: "TEXT or JSONB".into(),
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
        BinaryOp::And | BinaryOp::Or => unreachable!(),
    }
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
            Some(Value::Blob(b)) | Some(Value::Jsonb(b)) => Ok(Value::Int64(b.len() as i64)),
            Some(Value::Null) => Ok(Value::Null),
            _ => Err(DovetailError::InvalidArgument("LENGTH expects TEXT/BLOB".into())),
        },
        "abs" => match vals.first() {
            Some(Value::Int64(n)) => Ok(Value::Int64(n.abs())),
            Some(Value::Float64(f)) => Ok(Value::Float64(f.abs())),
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
        (Value::Text(s), DataType::Int64) => s
            .trim()
            .parse::<i64>()
            .map(Value::Int64)
            .map_err(|_| DovetailError::InvalidArgument(format!("Cannot cast '{}' to BIGINT", s))),
        (Value::Bool(b), DataType::Int64) => Ok(Value::Int64(b as i64)),

        (Value::Float64(f), DataType::Float64) => Ok(Value::Float64(f)),
        (Value::Int64(n), DataType::Float64) => Ok(Value::Float64(n as f64)),
        (Value::Text(s), DataType::Float64) => s
            .trim()
            .parse::<f64>()
            .map(Value::Float64)
            .map_err(|_| DovetailError::InvalidArgument(format!("Cannot cast '{}' to DOUBLE", s))),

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
        (Value::Bool(b), DataType::Text) => Ok(Value::Text(b.to_string())),
        (Value::Jsonb(b), DataType::Text) => {
            let doc = DjbRef::new(&b)?;
            Ok(Value::Text(doc.to_owned_value(dict).to_json_string()))
        }

        (Value::Jsonb(b), DataType::Jsonb) => Ok(Value::Jsonb(b)),
        (Value::Text(s), DataType::Jsonb) => Ok(Value::Jsonb(parse_json_to_djb(&s, dict)?)),

        (Value::Blob(b), DataType::Blob) => Ok(Value::Blob(b)),
        (Value::Int64(n), DataType::Timestamp) => Ok(Value::Timestamp(n)),
        (Value::Timestamp(n), DataType::Timestamp) => Ok(Value::Timestamp(n)),
        (val, target) => Err(DovetailError::TypeMismatch {
            expected: target.to_string(),
            actual: format!("{:?}", val.data_type()),
        }),
    }
}

pub fn compare_values(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, Value::Null) => Some(Ordering::Equal),
        (Value::Null, _) => Some(Ordering::Less),
        (_, Value::Null) => Some(Ordering::Greater),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Int64(x), Value::Int64(y)) => Some(x.cmp(y)),
        (Value::Timestamp(x), Value::Timestamp(y)) => Some(x.cmp(y)),
        (Value::Float64(x), Value::Float64(y)) => x.partial_cmp(y),
        (Value::Int64(x), Value::Float64(y)) => (*x as f64).partial_cmp(y),
        (Value::Float64(x), Value::Int64(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        (Value::Blob(x), Value::Blob(y)) => Some(x.cmp(y)),
        (Value::Jsonb(x), Value::Jsonb(y)) => Some(x.cmp(y)),
        _ => None,
    }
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
